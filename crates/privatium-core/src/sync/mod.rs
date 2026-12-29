// This file is part of Privatium
// crates/privatium-core/src/sync/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Node synchronization and durable foreign-log reception, as defined in spec/protocol.md
//          §10.2. Derived caches follow the source logs.
// Notes: See README file for documentation and full license information.
//
// Copyright © 2026 Gabriel Mongefranco
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

/// Where a peer might be reached and in what order to try, so a dead address fails
/// over quickly instead of hanging a pass (`spec/protocol.md §10.4`).
pub mod endpoints;
mod engine;
mod receive;
mod routes;
pub(crate) mod source;

pub use receive::ReceiveReport;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{Error, Node, Result, Standing, boxed, log, store, sys};

/// How many passes in a row with one peer must not complete before the owner is warned
/// that passes with it stopped completing. The engine retries a failed peer after 5 and
/// then 30 seconds, so a peer out of reach for half a minute, as at start before the
/// network is up, writes no warning (`spec/protocol.md §10.4`).
const ALERT_AFTER_FAILURES: u32 = 3;

/// Outcomes for the peers considered by one explicit synchronization pass.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SyncReport {
    /// Per-peer results; an empty list means no active peer was known.
    pub peers: Vec<PeerReport>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `spec/protocol.md §2.3.1`: a node renews its certificate by proving it is still
    /// part of a working cluster, so only a pass that finished counts. A pass that
    /// stopped part-way renews nothing, and one with time to spare renews nothing either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_spec_2_3_1_certificate_renews_after_a_completed_pass() {
        use axum::ServiceExt as _;
        let remote_root = tempfile::tempdir().unwrap();
        let remote = Arc::new(crate::Handler::new(
            Node::open(remote_root.path()).unwrap(),
            crate::LoadReport::default(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handler = remote.clone();
        let task = tokio::spawn(async move {
            let service = tower::service_fn(move |mut request: crate::Request| {
                let handler = handler.clone();
                async move {
                    request
                        .extensions_mut()
                        .insert(crate::Peer("192.0.2.10:4000".parse().unwrap()));
                    Ok::<_, std::convert::Infallible>(handler.handle(request).await)
                }
            });
            axum::serve(listener, service.into_make_service())
                .await
                .unwrap();
        });
        for (days_left, completes) in [(91, true), (89, true), (89, false)] {
            let root = tempfile::tempdir().unwrap();
            let mut node = Node::open(root.path()).unwrap();
            let code = remote
                .node()
                .lock()
                .unwrap()
                .pair_node(Duration::from_secs(120))
                .unwrap()
                .words
                .join(" ");
            let target = url.clone();
            node = tokio::task::spawn_blocking(move || {
                node.join(&target, crate::pair::Code::parse(&code).unwrap())
                    .unwrap();
                node
            })
            .await
            .unwrap();
            let issued =
                jiff::Timestamp::now() - jiff::SignedDuration::from_secs((180 - days_left) * 86400);
            let cert = node
                .identity
                .sign_certificate(&node.identity.verifying_key(), issued)
                .unwrap();
            std::fs::write(
                node.paths.identity_dir().join("node.cert"),
                serde_json::to_vec(&cert).unwrap(),
            )
            .unwrap();
            node.identity =
                crate::Identity::load_or_create_at(&node.paths.identity_dir(), issued).unwrap();
            if !completes {
                let mut peer = remote.node().lock().unwrap();
                peer.open_app("gap", "").unwrap();
                let path = peer.paths.app_log_dir("gap").join("aaaaaaaa.jsonl");
                std::fs::write(
                    path,
                    page("gap", 3, "item", "synthetic", serde_json::json!({})),
                )
                .unwrap();
            }
            let (mut node, report) = tokio::task::spawn_blocking(move || {
                let report = node.sync_now().unwrap();
                (node, report)
            })
            .await
            .unwrap();
            assert_eq!(
                report.peers.iter().any(|peer| peer.completed),
                completes,
                "{report:?}"
            );
            assert_eq!(
                node.identity.certificate().expires_at != cert.expires_at,
                completes && days_left < 90
            );
            node.refresh().unwrap();
            let audits: i64 = node
                .store
                .conn()
                .query_row(
                    "SELECT count(*) FROM sys_audit WHERE kind = 'cert.renewed' AND subject = ?",
                    [node.id().as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(audits, i64::from(completes && days_left < 90));
        }
        task.abort();
    }

    /// `spec/protocol.md §2.3.1`: a node whose certificate has expired serves its owner
    /// and opens no channel to a peer. It must refuse before spending a thread and a
    /// socket on a conversation every peer would close.
    #[test]
    fn test_spec_2_3_1_expired_membership_refuses_sync_without_starting_a_thread() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let issued = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(181 * 86400);
        let cert = node
            .identity
            .sign_certificate(&node.identity.verifying_key(), issued)
            .unwrap();
        std::fs::write(
            node.paths.identity_dir().join("node.cert"),
            serde_json::to_vec(&cert).unwrap(),
        )
        .unwrap();
        node.identity =
            crate::Identity::load_or_create_at(&node.paths.identity_dir(), jiff::Timestamp::now())
                .unwrap();
        assert!(matches!(
            node.start_sync(),
            Err(Error::CertificateExpired { .. })
        ));
        assert!(matches!(
            node.sync_now(),
            Err(Error::CertificateExpired { .. })
        ));
        assert!(node.sync.is_none());
    }

    fn page(app: &str, seq: u64, table: &str, id: &str, d: serde_json::Value) -> Vec<u8> {
        let line = serde_json::json!({
            "seq": seq, "lam": seq, "ts": log::now(), "dev": "aaaaaaaa",
            "app": app, "op": "put", "tbl": table, "id": id, "d": d
        });
        format!("{line}\n").into_bytes()
    }

    /// `spec/protocol.md §10.2`: what arrives from a peer waits in a bounded queue until
    /// the one holder of the data-root lock can land it, and the system log is landed
    /// first — a device's row has to exist before the rows it wrote mean anything.
    #[test]
    fn test_sync_inbox_is_drained_by_refresh_and_by_sync_now() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        node.state.remember_peer(crate::local::PeerHint {
            id: "cccccccc".into(),
            x25519_pub: STANDARD.encode([1u8; 32]),
            url: None,
        });
        let peer = node.peer_table().unwrap().peers["cccccccc"].clone();
        node.open_app(
            "hello",
            "CREATE TABLE item (id TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel(64);
        node.inbox = Some(Inbox { receiver });
        let mut answers = Vec::new();
        for (app, bytes) in [
            (
                "hello",
                page(
                    "hello",
                    1,
                    "item",
                    "one",
                    serde_json::json!({"value":"synthetic"}),
                ),
            ),
            (
                "_sys",
                page(
                    "_sys",
                    1,
                    "sys_device",
                    "bbbbbbbb",
                    serde_json::json!({"kind":"browser","replica":false}),
                ),
            ),
            (
                "hello",
                page(
                    "hello",
                    2,
                    "item",
                    "two",
                    serde_json::json!({"value":"synthetic"}),
                ),
            ),
        ] {
            let (done, answer) = oneshot::channel();
            sender
                .try_send(Item::Page {
                    peer: peer.clone(),
                    app: app.into(),
                    dev: "aaaaaaaa".into(),
                    bytes,
                    done,
                })
                .unwrap_or_else(|_| panic!("inbox full"));
            answers.push(answer);
        }
        node.refresh_app("hello").unwrap();
        for mut answer in answers {
            assert!(answer.try_recv().unwrap().is_ok());
        }
        let found: i64 = node
            .store
            .conn()
            .query_row(
                "SELECT count(*) FROM sys_device WHERE id = 'bbbbbbbb'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, 1);
        let found: i64 = node
            .app("hello")
            .unwrap()
            .store()
            .conn()
            .query_row("SELECT count(*) FROM item", [], |row| row.get(0))
            .unwrap();
        assert_eq!(found, 2);
        let state = node.paths.root().join("local/state.jsonl");
        let before = std::fs::read(&state).unwrap();
        node.refresh_app("hello").unwrap();
        assert_eq!(std::fs::read(&state).unwrap(), before);
        let before = std::fs::read(node.paths.app_log_dir("hello").join("aaaaaaaa.jsonl")).unwrap();
        let (done, mut refused) = oneshot::channel();
        sender
            .try_send(Item::Page {
                peer: peer.clone(),
                app: "hello".into(),
                dev: "aaaaaaaa".into(),
                bytes: page("hello", 3, "item", "refused", serde_json::json!({})),
                done,
            })
            .unwrap_or_else(|_| panic!("inbox full"));
        let (done, mut system) = oneshot::channel();
        sender
            .try_send(Item::Page {
                peer,
                app: "_sys".into(),
                dev: "aaaaaaaa".into(),
                bytes: page(
                    "_sys",
                    2,
                    "sys_node_revocation",
                    "cccccccc",
                    serde_json::json!({"revoked_at":log::now()}),
                ),
                done,
            })
            .unwrap_or_else(|_| panic!("inbox full"));
        node.refresh_app("hello").unwrap();
        assert!(system.try_recv().unwrap().is_ok());
        assert!(refused.try_recv().unwrap().is_err());
        assert_eq!(
            std::fs::read(node.paths.app_log_dir("hello").join("aaaaaaaa.jsonl")).unwrap(),
            before
        );
        node.inbox = None;
        node.start_sync().unwrap();
        assert!(node.sync_now().unwrap().peers.is_empty());
    }

    /// `AGENTS.md` 11, `spec/protocol.md §10.2`: how far a peer has got is this node's
    /// own bookkeeping and never becomes an event. Writing it to a log would replicate
    /// one node's view of another to everyone, and every pass would grow the log.
    #[test]
    fn test_spec_10_2_sync_state_is_never_an_event() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let own = node.paths.app_log("_sys", node.id());
        let before = std::fs::read(&own).unwrap();
        node.start_sync().unwrap();
        node.sync_now().unwrap();
        assert_eq!(std::fs::read(&own).unwrap(), before);
        let unsynced: Option<i64> = node
            .store
            .conn()
            .query_row(
                "SELECT unsynced_peers FROM v_health WHERE app_id = '_sys'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unsynced, Some(0));
        drop(node);
        let node = Node::open(root.path()).unwrap();
        let unsynced: Option<i64> = node
            .store
            .conn()
            .query_row(
                "SELECT unsynced_peers FROM v_health WHERE app_id = '_sys'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unsynced, None);
    }

    /// SQLite's file change counter for the `_sys` cache: bytes 24 to 27 of the database
    /// header, big-endian, raised by one on every write transaction that commits in
    /// rollback-journal mode.
    fn sys_commits(node: &Node) -> u32 {
        let header = std::fs::read(node.store.path()).unwrap();
        u32::from_be_bytes(header[24..28].try_into().unwrap())
    }

    /// Remember a node peer the engine has no address for: `peer_table` lists it, and
    /// nothing can be dialed, so no pass ever completes by itself.
    fn remember(node: &mut Node, id: &str) {
        node.state.remember_peer(crate::local::PeerHint {
            id: id.into(),
            x25519_pub: STANDARD.encode([1u8; 32]),
            url: None,
        });
    }

    /// Write the `sys_node_revocation` row that revokes `id` and bring the `_sys`
    /// tables level with it, without publishing the peer list.
    fn revoke(node: &mut Node, id: &str) {
        node.sys
            .put(
                sys::REVOCATION,
                id,
                &serde_json::json!({ "revoked_at": log::now() }),
            )
            .unwrap();
        assert!(node.refresh_sys(&store::cutoff_now()).unwrap());
    }

    /// Every `pv_peer` row as `(id, synced)`, in ID order.
    fn peer_rows(node: &Node) -> Vec<(String, i64)> {
        node.store
            .conn()
            .prepare("SELECT id, synced FROM pv_peer ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// `v_health.unsynced_peers` on the `_sys` row (`spec/data-dictionary.md §4`).
    fn unsynced_peers(node: &Node) -> Option<i64> {
        node.store
            .conn()
            .query_row(
                "SELECT unsynced_peers FROM v_health WHERE app_id = '_sys'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// `Node::refresh` runs once per request, and with automatic sync it publishes the
    /// peer list each time. A list that did not change is not written again: the `_sys`
    /// cache file takes no commit, however many refreshes follow.
    #[test]
    fn test_refresh_with_an_unchanged_peer_list_commits_nothing_to_the_sys_cache() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        remember(&mut node, "cccccccc");
        node.start_sync().unwrap();
        assert!(node.sync.as_ref().unwrap().automatic);
        let own = node.id().as_str().to_owned();
        let mut wanted = vec![("cccccccc".to_owned(), 0), (own, 1)];
        wanted.sort();
        assert_eq!(peer_rows(&node), wanted);

        let commits = sys_commits(&node);
        for _ in 0..3 {
            assert!(!node.refresh().unwrap());
        }
        assert_eq!(
            sys_commits(&node),
            commits,
            "a refresh with the same peer list wrote to the _sys cache"
        );
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(unsynced_peers(&node), Some(1));
    }

    /// A peer that completed a pass stays counted as synced for the life of the process
    /// (`spec/data-dictionary.md §4`): later refreshes, a repeated completion and another
    /// peer joining the list leave its mark alone. The new peer starts unsynced, and
    /// adding it is one commit.
    #[test]
    fn test_a_peers_synced_mark_survives_refreshes_and_another_peer_being_added() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let own = node.id().as_str().to_owned();
        remember(&mut node, "cccccccc");
        node.start_sync().unwrap();
        assert_eq!(unsynced_peers(&node), Some(1));

        node.store.note_peer_synced("cccccccc").unwrap();
        assert_eq!(unsynced_peers(&node), Some(0));
        let commits = sys_commits(&node);
        node.refresh().unwrap();
        node.store.note_peer_synced("cccccccc").unwrap();
        node.refresh().unwrap();
        assert_eq!(unsynced_peers(&node), Some(0));
        assert_eq!(
            sys_commits(&node),
            commits,
            "nothing changed, so nothing was written"
        );

        remember(&mut node, "dddddddd");
        node.refresh().unwrap();
        let mut wanted = vec![
            ("cccccccc".to_owned(), 1),
            ("dddddddd".to_owned(), 0),
            (own, 1),
        ];
        wanted.sort();
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(unsynced_peers(&node), Some(1));
        assert_eq!(
            sys_commits(&node),
            commits + 1,
            "one more peer is one commit"
        );

        node.refresh().unwrap();
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(sys_commits(&node), commits + 1);
    }

    /// "Invalid and revoked peers are removed" (`spec/data-dictionary.md §4`): the rows
    /// of two peers revoked together go away in one commit, a peer the list no longer
    /// names goes the same way, and the rows that stay keep their marks.
    #[test]
    fn test_a_revoked_or_removed_peers_row_goes_away_in_one_commit() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let own = node.id().as_str().to_owned();
        for id in ["cccccccc", "dddddddd", "eeeeeeee", "ffffffff"] {
            remember(&mut node, id);
        }
        node.start_sync().unwrap();
        node.store.note_peer_synced("eeeeeeee").unwrap();
        assert_eq!(unsynced_peers(&node), Some(3));

        revoke(&mut node, "cccccccc");
        revoke(&mut node, "dddddddd");
        let commits = sys_commits(&node);
        node.publish_peers().unwrap();
        let mut wanted = vec![
            ("eeeeeeee".to_owned(), 1),
            ("ffffffff".to_owned(), 0),
            (own.clone(), 1),
        ];
        wanted.sort();
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(unsynced_peers(&node), Some(1));
        assert_eq!(
            sys_commits(&node),
            commits + 1,
            "two revoked peers leave in one commit"
        );

        // A list that stops naming a peer, as it does when the peer's keys no longer
        // make a valid pin.
        node.store
            .note_peers(&own, &["eeeeeeee".to_owned()])
            .unwrap();
        let mut wanted = vec![("eeeeeeee".to_owned(), 1), (own, 1)];
        wanted.sort();
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(unsynced_peers(&node), Some(0));
        assert_eq!(sys_commits(&node), commits + 2);
    }

    /// The own-node row always reads as synced after the list is published, also when
    /// something had cleared its mark, and putting the mark back is one commit.
    #[test]
    fn test_publishing_the_peer_list_restores_the_own_rows_synced_mark() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let own = node.id().as_str().to_owned();
        remember(&mut node, "cccccccc");
        node.start_sync().unwrap();
        node.store
            .conn()
            .execute("UPDATE pv_peer SET synced = 0 WHERE id = ?", [&own])
            .unwrap();
        assert_eq!(unsynced_peers(&node), Some(2));

        let commits = sys_commits(&node);
        node.refresh().unwrap();
        let mut wanted = vec![("cccccccc".to_owned(), 0), (own, 1)];
        wanted.sort();
        assert_eq!(peer_rows(&node), wanted);
        assert_eq!(unsynced_peers(&node), Some(1));
        assert_eq!(sys_commits(&node), commits + 1);
    }

    /// A change to the peer list that cannot commit, because another connection is
    /// reading the `_sys` cache file for longer than the node waits, fails and leaves the
    /// node's connection outside any transaction. The same list published again once the
    /// reader is gone is written, where another connection can read it.
    #[test]
    fn test_a_peer_list_that_cannot_commit_past_a_reader_is_written_by_the_next_call() {
        let root = tempfile::tempdir().unwrap();
        let node = Node::open(root.path()).unwrap();
        let own = node.id().as_str().to_owned();
        let wait = std::time::Duration::from_millis(50);
        node.store.note_peers(&own, &[]).unwrap();
        // The node waits seconds for a reader; the test does not need to.
        node.store.conn().busy_timeout(wait).unwrap();

        let reader = rusqlite::Connection::open(node.store.path()).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM pv_peer", [], |row| row.get(0))
            .unwrap();
        let peers = ["cccccccc".to_owned()];
        assert!(
            node.store.note_peers(&own, &peers).is_err(),
            "the write cannot commit while the reader holds the file"
        );
        assert!(
            node.store.conn().is_autocommit(),
            "the failed commit left a transaction open on the _sys connection"
        );
        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        assert_eq!(peer_rows(&node), vec![(own.clone(), 1)]);

        node.store.note_peers(&own, &peers).unwrap();
        let outsider = rusqlite::Connection::open(node.store.path()).unwrap();
        outsider.busy_timeout(wait).unwrap();
        let rows: i64 = outsider
            .query_row(
                "SELECT count(*) FROM pv_peer WHERE id = 'cccccccc'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
    }

    /// The `sync.incomplete` rows about `peer`, as `(severity, detail)`.
    fn incomplete_rows(node: &Node, peer: &str) -> Vec<(String, String)> {
        node.store
            .conn()
            .prepare("SELECT severity, detail FROM sys_audit WHERE kind = ? AND subject = ?")
            .unwrap()
            .query_map([sys::KIND_SYNC_INCOMPLETE, peer], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// A pass that did not complete is kept as the peer's status at once. The owner is
    /// warned once passes with the peer have stopped completing, which is the third in a
    /// row, so a peer that was briefly out of reach at start writes nothing. The warning
    /// names the operation and the app, and is not written again until a pass completes.
    #[test]
    fn test_passes_that_stop_completing_warn_the_owner_once_until_one_completes() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        remember(&mut node, "cccccccc");
        let reason = "peer refused a push range; ask its heads on the next pass";
        let stopped = |failures| Control::Stopped {
            peer: "cccccccc".into(),
            reason,
            app: Some("notes".into()),
            failures,
        };
        let own = node.paths.app_log("_sys", node.id());
        let before = std::fs::read(&own).unwrap();
        for failures in 1..=2 {
            node.sync_control(stopped(failures)).unwrap();
        }
        let status = node.sync_status("cccccccc").unwrap();
        assert_eq!(
            status.stopped,
            Some(Stopped {
                reason,
                app: Some("notes".into())
            })
        );
        assert_eq!(status.completed_at, None);
        assert_eq!(
            std::fs::read(&own).unwrap(),
            before,
            "a pass that stopped once or twice is no event"
        );

        for failures in 3..=5 {
            node.sync_control(stopped(failures)).unwrap();
        }
        let rows = incomplete_rows(&node, "cccccccc");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "warn");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rows[0].1).unwrap(),
            serde_json::json!({ "reason": reason, "app": "notes" })
        );

        node.sync_control(Control::Completed("cccccccc".into()))
            .unwrap();
        let status = node.sync_status("cccccccc").unwrap();
        assert!(status.completed_at.is_some());
        assert_eq!(status.stopped, None);
        assert_eq!(incomplete_rows(&node, "cccccccc").len(), 1);

        for failures in 1..=4 {
            node.sync_control(stopped(failures)).unwrap();
        }
        assert_eq!(
            incomplete_rows(&node, "cccccccc").len(),
            2,
            "passes that stop completing again warn again"
        );
        assert!(node.sync_status("cccccccc").unwrap().completed_at.is_some());
    }

    /// One synthetic envelope of device `bbbbbbbb`'s `hello` log.
    fn foreign_line(seq: u64, id: &str) -> String {
        format!(
            "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-01-01T00:00:00.000Z\",\"dev\":\"bbbbbbbb\",\"app\":\"hello\",\"op\":\"put\",\"tbl\":\"item\",\"id\":\"{id}\",\"d\":{{}}}}\n"
        )
    }

    /// The `sync.diverged` rows about device `bbbbbbbb`, as `(severity, detail)`.
    fn diverged_rows(node: &Node) -> Vec<(String, serde_json::Value)> {
        node.store
            .conn()
            .prepare("SELECT severity, detail FROM sys_audit WHERE kind = ? AND subject = ?")
            .unwrap()
            .query_map([sys::KIND_SYNC_DIVERGED, "bbbbbbbb"], |row| {
                let detail: String = row.get(1)?;
                Ok((row.get(0)?, serde_json::from_str(&detail).unwrap()))
            })
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// `spec/protocol.md §10.2`: a foreign file that ends inside a line the origin sent
    /// differently is refused without writing, and the segment and offset are reported
    /// to the owner. The report is one `warn` row, written again only after a range for
    /// that log has landed.
    #[test]
    fn test_spec_10_2_a_diverged_foreign_tail_is_reported_to_the_owner_once() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let dir = node.paths.app_log_dir("hello");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bbbbbbbb.jsonl");
        let (first, second) = (foreign_line(1, "row-1"), foreign_line(2, "row-2"));
        let torn = &second[..second.len() - 10];
        std::fs::write(&path, [first.as_str(), torn].concat()).unwrap();
        let offset = first.len();

        let differing = foreign_line(2, "row-9");
        for _ in 0..2 {
            assert!(matches!(
                node.receive("hello", "bbbbbbbb", differing.as_bytes()),
                Err(Error::ForeignDiverged { .. })
            ));
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [first.as_bytes(), torn.as_bytes()].concat()
        );
        let rows = diverged_rows(&node);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "warn");
        assert_eq!(
            rows[0].1,
            serde_json::json!({
                "app": "hello",
                "segment": "bbbbbbbb.jsonl",
                "offset": offset,
            })
        );

        // The origin's own line lands, and a later divergence is reported again.
        node.receive("hello", "bbbbbbbb", second.as_bytes())
            .unwrap();
        let third = foreign_line(3, "row-3");
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, &third.as_bytes()[..third.len() - 10]).unwrap();
        drop(file);
        assert!(
            node.receive("hello", "bbbbbbbb", foreign_line(3, "row-8").as_bytes())
                .is_err()
        );
        assert_eq!(diverged_rows(&node).len(), 2);
    }

    /// `v_health.unsynced_peers` (`spec/data-dictionary.md §4`) through a process's life:
    /// NULL before `start_sync`, the count of peers with no completed pass after it, the
    /// same count after the `_sys` tables are rebuilt, lower once a peer completes, and
    /// NULL again in the next process.
    #[test]
    fn test_v_health_counts_unsynced_peers_after_open_a_rebuild_and_each_write() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        assert_eq!(unsynced_peers(&node), None, "before start_sync");
        remember(&mut node, "cccccccc");
        remember(&mut node, "dddddddd");
        node.flush().unwrap();
        node.start_sync().unwrap();
        assert_eq!(unsynced_peers(&node), Some(2));

        node.store.note_peer_synced("cccccccc").unwrap();
        assert_eq!(unsynced_peers(&node), Some(1));

        // A rebuild drops and builds every `_sys` table and view, and keeps the marks.
        node.restore(sys::SLUG).unwrap();
        assert_eq!(unsynced_peers(&node), Some(1));
        node.refresh().unwrap();
        assert_eq!(unsynced_peers(&node), Some(1));

        node.store
            .note_health(
                "hello",
                store::Tier::Replay,
                None,
                "2026-09-06T10:00:00.000Z",
                42,
            )
            .unwrap();
        let apps: i64 = node
            .store
            .conn()
            .query_row(
                "SELECT count(*) FROM v_health WHERE unsynced_peers = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(apps, 2, "every app's row carries the same count");

        node.store.note_peer_synced("dddddddd").unwrap();
        assert_eq!(unsynced_peers(&node), Some(0));

        drop(node);
        let node = Node::open(root.path()).unwrap();
        assert_eq!(
            unsynced_peers(&node),
            None,
            "a new process has seen no pass"
        );
        assert!(peer_rows(&node).is_empty());
    }
}

/// A pass result, with durable line counts and fixed refusal reasons.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PeerReport {
    /// Authenticated peer identity.
    pub id: String,
    /// Origin that answered, or the last origin attempted.
    pub url: String,
    /// Every advertised range completed and was durably received on both sides.
    pub completed: bool,
    /// Physical lines durably received locally.
    pub pulled_lines: usize,
    /// Physical lines acknowledged as durable by the peer.
    pub pushed_lines: usize,
    /// Fixed operation diagnostics, without remote text or row contents.
    pub refusals: Vec<String>,
}

/// Public pairing facts supplied to the engine; keys can change only through the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerEntry {
    /// Registry ID.
    pub id: String,
    /// Pinned X25519 public key.
    pub x25519: [u8; 32],
    /// Origin remembered during joining, if any.
    pub url: Option<String>,
}

/// Active nodes and this node's current authorization horizon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerTable {
    /// Current request and log-line byte bound from the replicated API setting.
    pub max_body: usize,
    /// Active registry nodes and bootstrap hints that have no overriding registry row.
    pub peers: BTreeMap<String, PeerEntry>,
    /// Certificate expiry in UTC; absent if this node is revoked or invalid.
    pub until: Option<jiff::Timestamp>,
    /// Apps, `_sys` included, whose own log takes no write of this node's for now
    /// (`spec/protocol.md §4.1`). A pass compares this node's own file with each peer's
    /// copy of it there.
    pub held: BTreeSet<String>,
}

pub(crate) struct SyncFacts {
    paths: crate::Paths,
    id: String,
    cluster_id: String,
    cluster: ed25519_dalek::VerifyingKey,
    secret: x25519_dalek::StaticSecret,
    discovery: Option<Arc<crate::discover::Shared>>,
}

pub(crate) enum Item {
    Page {
        peer: PeerEntry,
        app: String,
        dev: String,
        bytes: Vec<u8>,
        done: oneshot::Sender<std::result::Result<ReceiveReport, &'static str>>,
    },
    Control {
        control: Control,
        done: oneshot::Sender<std::result::Result<(), &'static str>>,
    },
    /// A page of this node's own log as a peer holds it: the lines after envelope
    /// `after`, the peer's head for this node there being `peer_head`
    /// (`spec/protocol.md §10.2`). With `hold`, the writer for the log closes first and
    /// what lies past the file's end is received; without it, the page is only compared.
    Own {
        peer: PeerEntry,
        app: String,
        after: u64,
        peer_head: u64,
        bytes: Vec<u8>,
        hold: bool,
        done: oneshot::Sender<std::result::Result<ReceiveReport, &'static str>>,
    },
    /// A request for one log's length-frozen source. The node answers it between its
    /// own writes, so the source never ends inside a batch still being written.
    Source {
        app: String,
        dev: String,
        limit: usize,
        done: oneshot::Sender<std::result::Result<source::Source, &'static str>>,
    },
}

pub(crate) enum Control {
    PeerSeen(String),
    PeerExpired(String),
    Failover {
        peer: String,
        from: endpoints::Kind,
        to: endpoints::Kind,
    },
    Completed(String),
    /// A pass with `peer` did not complete. `reason` is the fixed text of the latest
    /// refusal, `app` the app whose log it concerned, and `failures` how many passes in
    /// a row with this peer have now not completed.
    Stopped {
        peer: String,
        reason: &'static str,
        app: Option<String>,
        failures: u32,
    },
    /// A pass with the peer reached this node's own log for the app and found or copied
    /// back every line of this node's own the peer holds there.
    Confirmed {
        peer: String,
        app: String,
    },
    Expired,
}

/// How copying with one peer went in this process (`spec/protocol.md §10.2`). Node-local
/// and in memory: it is one node's view of another and is never an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PeerStatus {
    /// When a pass with the peer last completed, in UTC.
    pub(crate) completed_at: Option<jiff::Timestamp>,
    /// Why the latest pass did not complete, while none has completed since.
    pub(crate) stopped: Option<Stopped>,
    /// Whether the owner has been told that passes with this peer stopped completing.
    alerted: bool,
}

/// The latest pass with a peer that did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopped {
    /// The fixed text of the refusal, which names the operation and never a line.
    pub(crate) reason: &'static str,
    /// The app whose log the refusal concerned, when it concerned one.
    pub(crate) app: Option<String>,
}

/// Bounded handoff from sockets to the root-lock owner. It owns no writer.
pub struct Inbox {
    receiver: mpsc::Receiver<Item>,
}

impl std::fmt::Debug for Inbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox")
            .field("queued", &self.receiver.len())
            .finish()
    }
}

/// Running engine and its watch channels. Dropping it cancels sockets and joins its thread.
pub struct SyncHandle {
    cluster_id: String,
    thread: Option<JoinHandle<()>>,
    stop: watch::Sender<bool>,
    peers: watch::Sender<PeerTable>,
    append: watch::Sender<u64>,
    events: watch::Receiver<u64>,
    requests: mpsc::Sender<oneshot::Sender<SyncReport>>,
    automatic: bool,
}

impl std::fmt::Debug for SyncHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncHandle")
            .field("automatic", &self.automatic)
            .finish_non_exhaustive()
    }
}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Node {
    /// Start automatic LAN synchronization (`spec/app-contract.md §6`). Idempotent;
    /// refuses expired or revoked membership. A dedicated runtime owns the sockets,
    /// and refresh/drain operations durably land its bounded incoming pages.
    pub fn start_sync(&mut self) -> Result<()> {
        self.require_sync_standing()?;
        if self
            .sync
            .as_ref()
            .is_some_and(|s| s.thread.as_ref().is_some_and(JoinHandle::is_finished))
        {
            self.sync.take();
            self.inbox.take();
        }
        if self.sync.is_some() {
            return Ok(());
        }
        self.launch_sync(true)
    }

    fn require_sync_standing(&self) -> Result<()> {
        match self.standing(jiff::Timestamp::now())? {
            Standing::Member => Ok(()),
            Standing::Revoked => Err(Error::NodeRevoked),
            Standing::Expired => Err(Error::CertificateExpired {
                alone: self.renews_alone()?,
            }),
        }
    }

    fn launch_sync(&mut self, automatic: bool) -> Result<()> {
        self.require_sync_standing()?;
        let table = self.peer_table()?;
        let facts = SyncFacts {
            paths: self.paths.clone(),
            id: self.id().to_string(),
            cluster_id: self.identity.cluster_id().to_string(),
            cluster: self.identity.cluster_public(),
            secret: self.identity.x25519_static(),
            discovery: self
                .discovery
                .as_ref()
                .map(crate::discover::Discovery::shared),
        };
        let (incoming, receiver) = mpsc::channel(64);
        let events_tx = if automatic {
            self.sync_wake
                .get_or_insert_with(|| watch::channel(0u64).0)
                .clone()
        } else {
            watch::channel(0u64).0
        };
        let events = events_tx.subscribe();
        let (peers, peer_rx) = watch::channel(table);
        let (append, append_rx) = watch::channel(self.local_mark());
        let (stop, mut stop_rx) = watch::channel(false);
        let (requests, request_rx) = mpsc::channel(8);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Error::Sync {
                problem: "could not build the synchronization runtime",
            })?;
        // The engine owns its sockets on a thread of its own and reaches the node only
        // through the channels above, so no lock and no writer crosses this boundary.
        let thread = std::thread::Builder::new()
            .name("privatium-sync".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let engine =
                        engine::Engine::new(facts, peer_rx, append_rx, incoming, events_tx);
                    tokio::select! {
                        _ = stop_rx.changed() => {}
                        () = engine.run(request_rx, automatic) => {}
                    }
                });
            })
            .map_err(|_| Error::Sync {
                problem: "could not start the synchronization thread",
            })?;
        self.inbox = Some(Inbox { receiver });
        self.sync = Some(SyncHandle {
            cluster_id: self.identity.cluster_id().to_string(),
            thread: Some(thread),
            stop,
            peers,
            append,
            events,
            requests,
            automatic,
        });
        self.publish_peers()
    }

    /// Run one pass and return peer outcomes, draining incoming logs before reporting
    /// completion. Uses a running engine or a temporary thread/runtime when stopped.
    /// This blocking call needs no caller runtime. Refuses invalid local membership.
    pub fn sync_now(&mut self) -> Result<SyncReport> {
        self.require_sync_standing()?;
        let temporary = self.sync.is_none();
        if temporary {
            self.launch_sync(false)?;
        }
        let result = self.wait_for_pass();
        if temporary {
            self.sync.take();
            self.inbox.take();
        }
        result
    }

    fn wait_for_pass(&mut self) -> Result<SyncReport> {
        self.publish_peers()?;
        let (sender, mut answer) = oneshot::channel();
        self.sync
            .as_ref()
            .ok_or(Error::Sync {
                problem: "engine stopped",
            })?
            .requests
            .try_send(sender)
            .map_err(|_| Error::Sync {
                problem: "engine request queue is unavailable",
            })?;
        // The engine cannot finish a pass until its pages are landed, and only this
        // thread holds what landing them needs, so the wait has to keep draining rather
        // than block on the answer.
        loop {
            self.drain()?;
            match answer.try_recv() {
                Ok(report) => {
                    self.drain()?;
                    return Ok(report);
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    return Err(Error::Sync {
                        problem: "engine stopped during the pass",
                    });
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    std::thread::park_timeout(Duration::from_millis(5))
                }
            }
        }
    }

    /// How copying with `peer` went in this process, if a pass with it has ended.
    pub(crate) fn sync_status(&self, peer: &str) -> Option<&PeerStatus> {
        self.sync_status.get(peer)
    }

    /// Subscribe to inbox arrivals after `start_sync`. Refresh loaded apps and deliver
    /// their pending callbacks after each wake; the watch identity is stable per start.
    #[must_use]
    pub fn sync_events(&self) -> Option<watch::Receiver<u64>> {
        self.sync
            .as_ref()
            .filter(|handle| handle.automatic)
            .map(|handle| handle.events.clone())
    }

    /// A number that changes whenever this node appends anything. It counts nothing an
    /// owner would recognize; the engine only compares it with the one it last saw.
    fn local_mark(&self) -> u64 {
        self.apps.values().fold(self.sys.seq(), |mark, app| {
            mark.saturating_add(app.log.seq())
        })
    }

    pub(crate) fn notify_append(&self) {
        if let Some(sync) = &self.sync {
            let mark = self.local_mark();
            sync.append.send_if_modified(|old| {
                if *old == mark {
                    false
                } else {
                    *old = mark;
                    true
                }
            });
        }
    }

    fn peer_table(&self) -> Result<PeerTable> {
        let hints = self.peer_hints();
        let mut ids: BTreeSet<String> = hints.iter().map(|hint| hint.id.clone()).collect();
        let mut statement = self
            .store
            .conn()
            .prepare("SELECT id FROM sys_device WHERE kind = 'node'")
            .map_err(store::StoreError::Sql)
            .map_err(boxed)?;
        for id in statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(store::StoreError::Sql)
            .map_err(boxed)?
        {
            ids.insert(id.map_err(store::StoreError::Sql).map_err(boxed)?);
        }
        let mut peers = BTreeMap::new();
        for id in ids {
            let Some((_, pins, kind)) = crate::wire::channel::peer_pins(self, &id) else {
                continue;
            };
            if pins.revoked || kind != crate::http::auth::SessionKind::Node {
                continue;
            }
            let Some(key) = pins
                .x25519
                .and_then(|key| STANDARD.decode(key).ok())
                .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            else {
                continue;
            };
            let url = hints
                .iter()
                .find(|hint| hint.id == id)
                .and_then(|hint| hint.url.clone());
            peers.insert(
                id.clone(),
                PeerEntry {
                    id,
                    x25519: key,
                    url,
                },
            );
        }
        let until = if self.standing(jiff::Timestamp::now())? == Standing::Member {
            self.identity.certificate().expires_at.parse().ok()
        } else {
            None
        };
        Ok(PeerTable {
            peers,
            until,
            max_body: crate::wire::ApiSettings::read(self).max_body,
            held: self.held_logs().into_keys().collect(),
        })
    }

    /// Publish current pairing and revocation facts to the engine. A revoked own node
    /// cancels its engine; public keys from discovery never become authentication pins.
    ///
    /// With automatic sync the active peers are also recorded in `pv_peer`, behind
    /// `v_health.unsynced_peers` (`spec/data-dictionary.md §4`). This runs on every
    /// [`refresh`](Self::refresh), and [`Store::note_peers`](store::Store::note_peers)
    /// writes to the `_sys` cache only when the list changed.
    pub(crate) fn publish_peers(&mut self) -> Result<()> {
        if self.sync.is_none() {
            return Ok(());
        }
        // A running engine holds the cluster key it started with, and joining another
        // cluster replaces that key: it has to start again or it would dial the old
        // cluster's peers with a certificate they refuse (`spec/protocol.md §2.3.1`).
        if let Some(handle) = &self.sync
            && handle.cluster_id != self.identity.cluster_id().as_str()
        {
            let automatic = handle.automatic;
            self.sync.take();
            self.inbox.take();
            return self.launch_sync(automatic);
        }
        // An engine stops itself when this node's standing lapses; re-admission gives
        // it back, and only a fresh engine holds the new certificate (`§2.3.1`).
        let table = self.peer_table()?;
        if let Some(handle) = &self.sync
            && *handle.stop.borrow()
            && table.until.is_some()
        {
            let automatic = handle.automatic;
            self.sync.take();
            self.inbox.take();
            return self.launch_sync(automatic);
        }
        if let Some(sync) = &self.sync {
            if sync.automatic {
                self.store
                    .note_peers(
                        self.id().as_str(),
                        &table.peers.keys().cloned().collect::<Vec<_>>(),
                    )
                    .map_err(boxed)?;
            }
            sync.peers.send_if_modified(|old| {
                if *old == table {
                    false
                } else {
                    *old = table.clone();
                    true
                }
            });
            if table.until.is_none() {
                sync.stop.send_replace(true);
            }
        }
        self.notify_append();
        Ok(())
    }

    /// Where the page served for `after` of `app`'s log of `dev` should start, when an
    /// earlier page ended there. Taken, so a second peer asking for the same lines scans
    /// from the start, which gives the same page.
    pub(crate) fn take_pull_resume(
        &mut self,
        app: &str,
        dev: &str,
        after: u64,
    ) -> Option<source::Resume> {
        self.pull_resume
            .remove(&(app.to_owned(), dev.to_owned(), after))
    }

    /// Remember where a served page ended, for the peer's next request. A finished or
    /// abandoned catch-up leaves its entry behind, so once there are too many the entry
    /// that sorts first by app, device and sequence is dropped. A page whose entry was
    /// dropped is read from the start of the log, which gives the same page.
    pub(crate) fn keep_pull_resume(&mut self, app: &str, dev: &str, resume: source::Resume) {
        const KEPT: usize = 64;
        while self.pull_resume.len() >= KEPT {
            self.pull_resume.pop_first();
        }
        self.pull_resume
            .insert((app.to_owned(), dev.to_owned(), resume.after), resume);
    }

    /// Drain one bounded inbox window, system logs first. Draining all touched apps
    /// prevents an unopened app's pages from accumulating outside the bounded inbox.
    pub(crate) fn drain(&mut self) -> Result<bool> {
        if self.draining {
            return Ok(false);
        }
        let mut items = Vec::new();
        if let Some(inbox) = &mut self.inbox {
            for _ in 0..64 {
                match inbox.receiver.try_recv() {
                    Ok(item) => items.push(item),
                    Err(_) => break,
                }
            }
        }
        if items.is_empty() {
            return Ok(false);
        }
        type Pending = (
            PeerEntry,
            Vec<u8>,
            oneshot::Sender<std::result::Result<ReceiveReport, &'static str>>,
        );
        let mut grouped: BTreeMap<String, BTreeMap<String, Vec<Pending>>> = BTreeMap::new();
        let mut controls = Vec::new();
        let mut sources = Vec::new();
        let mut owns = Vec::new();
        for item in items {
            match item {
                Item::Page {
                    peer,
                    app,
                    dev,
                    bytes,
                    done,
                } => {
                    let entry = grouped.entry(app).or_default().entry(dev).or_default();
                    entry.push((peer, bytes, done));
                }
                Item::Control { control, done } => controls.push((control, done)),
                Item::Own {
                    peer,
                    app,
                    after,
                    peer_head,
                    bytes,
                    hold,
                    done,
                } => owns.push((peer, app, after, peer_head, bytes, hold, done)),
                Item::Source {
                    app,
                    dev,
                    limit,
                    done,
                } => sources.push((app, dev, limit, done)),
            }
        }
        let has_pages_or_sources = !grouped.is_empty() || !sources.is_empty();
        for (app, dev, limit, done) in sources {
            let opened = source::Source::open(&self.paths, &app, &dev, limit)
                .map_err(|_| "local log source could not be opened");
            let _ = done.send(opened);
        }
        let mut groups = Vec::new();
        if let Some(system) = grouped.remove(sys::SLUG) {
            groups.push((sys::SLUG.to_owned(), system));
        }
        groups.extend(grouped);
        self.draining = true;
        let result = (|| {
            // Pages of this node's own log, in the order they came: a pass sends the next
            // only once this one is answered.
            for (peer, app, after, peer_head, bytes, hold, done) in owns {
                let table = self.peer_table()?;
                if table
                    .until
                    .is_none_or(|until| jiff::Timestamp::now() >= until)
                    || table.peers.get(&peer.id) != Some(&peer)
                {
                    let _ = done.send(Err("range sender expired, was revoked, or changed pins"));
                    continue;
                }
                let report = match self.receive_own(&app, &peer.id, after, &bytes, peer_head, hold)
                {
                    Ok(report) => Ok(report),
                    Err(crate::Error::OwnLogHeld {
                        hold: log::Hold::Diverged,
                        ..
                    }) => Err("this node's own log differs from the peer's copy"),
                    Err(_) => Err("this node's own lines could not be validated and received"),
                };
                let _ = done.send(report);
            }
            for (app, group) in groups {
                // The preceding system range may revoke a sender whose app page was
                // already queued. Recheck pins here, before any destination is opened.
                let table = self.peer_table()?;
                let mut ranges = BTreeMap::new();
                let mut replies = BTreeMap::new();
                for (dev, pending) in group {
                    for (peer, bytes, done) in pending {
                        if table
                            .until
                            .is_none_or(|until| jiff::Timestamp::now() >= until)
                            || table.peers.get(&peer.id) != Some(&peer)
                        {
                            let _ = done
                                .send(Err("range sender expired, was revoked, or changed pins"));
                            continue;
                        }
                        ranges
                            .entry(dev.clone())
                            .or_insert_with(Vec::new)
                            .extend_from_slice(&bytes);
                        replies
                            .entry(dev.clone())
                            .or_insert_with(Vec::new)
                            .push(done);
                    }
                }
                // The peer is told only a fixed reason, so the error itself goes to
                // standard error, where the person running the node can read it.
                let mut reports = match self.receive_ranges(&app, &ranges) {
                    Ok(reports) => reports,
                    Err(error) => {
                        eprintln!(
                            "privatium: could not receive synchronized lines for app {app}: {error}"
                        );
                        BTreeMap::new()
                    }
                };
                for (dev, done) in replies {
                    let report = match reports.remove(&dev) {
                        Some(Ok(report)) => Ok(report),
                        Some(Err(error)) => {
                            // A diverged tail was reported where it was found.
                            if !matches!(error, Error::ForeignDiverged { .. }) {
                                eprintln!(
                                    "privatium: refused synchronized lines of device {dev} for app {app}: {error}"
                                );
                            }
                            Err("received range could not be durably validated and applied")
                        }
                        None => Err("received range could not be durably validated and applied"),
                    };
                    for done in done {
                        let _ = done.send(report);
                    }
                }
            }
            // A control that wrote nothing, such as a peer's status kept in memory, is
            // not a change the caller has to act on.
            let mut changed = has_pages_or_sources;
            for (control, done) in controls {
                let result = self
                    .sync_control(control)
                    .map(|wrote| changed |= wrote)
                    .map_err(|_| "synchronization control could not be recorded");
                let _ = done.send(result);
            }
            self.publish_peers()?;
            Ok(changed)
        })();
        self.draining = false;
        result
    }

    /// Record what the engine reported, and say whether anything was written.
    fn sync_control(&mut self, control: Control) -> Result<bool> {
        match control {
            Control::Completed(peer) => {
                self.require_sync_standing()?;
                if !self.peer_table()?.peers.contains_key(&peer) {
                    return Err(Error::Sync {
                        problem: "peer was revoked during the pass",
                    });
                }
                if self.sync.as_ref().is_some_and(|s| s.automatic) {
                    self.store.note_peer_synced(&peer).map_err(boxed)?;
                }
                self.sync_status.insert(
                    peer.clone(),
                    PeerStatus {
                        completed_at: Some(jiff::Timestamp::now()),
                        stopped: None,
                        alerted: false,
                    },
                );
                // Every log this node holds for its own head has been compared with that
                // member's copy, and its lines copied back (`spec/protocol.md §4.1`).
                let now = jiff::Timestamp::now();
                if self.is_active_member(&peer, now)? {
                    self.confirm_own_logs()?;
                }
                self.renew_certificate_if_due(now)?;
            }
            Control::PeerSeen(peer) => {
                if self.sync_seen.contains(&peer) {
                    return Ok(false);
                }
                self.sys.put_when_open(
                    sys::AUDIT,
                    &crate::new_ulid(),
                    &sys::AuditRow::info(&log::now(), sys::KIND_SYNC_PEER_SEEN, Some(&peer), "{}"),
                )?;
                self.sync_seen.insert(peer);
            }
            Control::PeerExpired(peer) => {
                if self.sync_expired.contains(&peer) {
                    return Ok(false);
                }
                self.sys.put_when_open(
                    sys::AUDIT,
                    &crate::new_ulid(),
                    &sys::AuditRow::warn(&log::now(), sys::KIND_CERT_EXPIRED, Some(&peer), "{}"),
                )?;
                self.sync_expired.insert(peer);
            }
            Control::Failover { peer, from, to } => {
                let detail =
                    serde_json::json!({"from_kind":from.to_string(),"to_kind":to.to_string()})
                        .to_string();
                self.sys.put_when_open(
                    sys::AUDIT,
                    &crate::new_ulid(),
                    &sys::AuditRow::info(
                        &log::now(),
                        sys::KIND_ENDPOINT_FAILOVER,
                        Some(&peer),
                        &detail,
                    ),
                )?;
            }
            Control::Stopped {
                peer,
                reason,
                app,
                failures,
            } => {
                let status = self.sync_status.entry(peer.clone()).or_default();
                status.stopped = Some(Stopped {
                    reason,
                    app: app.clone(),
                });
                // Only the warning below is written anywhere; a status change alone
                // costs no write.
                if status.alerted || failures < ALERT_AFTER_FAILURES {
                    return Ok(false);
                }
                let mut detail = serde_json::json!({ "reason": reason });
                if let Some(app) = app {
                    detail["app"] = app.into();
                }
                self.sys.put_when_open(
                    sys::AUDIT,
                    &crate::new_ulid(),
                    &sys::AuditRow::warn(
                        &log::now(),
                        sys::KIND_SYNC_INCOMPLETE,
                        Some(&peer),
                        &detail.to_string(),
                    ),
                )?;
                if let Some(status) = self.sync_status.get_mut(&peer) {
                    status.alerted = true;
                }
            }
            Control::Confirmed { peer, app } => {
                if self.is_active_member(&peer, jiff::Timestamp::now())? {
                    self.confirm_own_log(&app)?;
                }
            }
            Control::Expired => {
                self.audit_standing(jiff::Timestamp::now())?;
            }
        }
        self.refresh_sys(&store::cutoff_now())?;
        self.flush()?;
        self.publish_peers()?;
        Ok(true)
    }
}
