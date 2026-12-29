// This file is part of Privatium
// crates/privatium-core/tests/sync.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Foreign log integrity, causal ordering, synchronization, and the rank-aware apply with
//          more than one writer, in spec/protocol.md §10.2, §4.3, §4.5 and §4.6.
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

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::fs;

use privatium_core::log::{Durability, foreign::Receiver};
use privatium_core::{Error, Node};
use sha2::{Digest, Sha256};

const APP: &str = "hello";
const DEV: &str = "aaaaaaaa";
const LIMIT: usize = 4096;
const DDL: &str = "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT);";

/// `spec/lua-api.md §3.4`: an app reacts to what other devices wrote, not only to its
/// own writes, and `pv.device()` names whoever wrote it — "when a fill lands, recompute
/// the refill window" only works if the callback fires for a fill that arrived by sync.
#[tokio::test]
async fn test_spec_lua_3_4_on_append_fires_for_synced_events_with_the_origin_device() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    common::write_lua_app(
        &node.paths().apps_dir(),
        APP,
        &[
            (
                "schema.sql",
                "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT); CREATE TABLE origin (id TEXT PRIMARY KEY, device TEXT);",
            ),
            (
                "app.lua",
                "local pv = require 'privatium'\npv.on('append', function(ev) if ev.tbl == 'profile' then pv.append('origin', ev.id, {device=pv.device()}) end end)\n",
            ),
        ],
    );
    let report = node
        .load_apps(&[privatium_core::AppRoot::local(node.paths().apps_dir())])
        .unwrap();
    node.receive(APP, DEV, &event(1)).unwrap();
    let handler = privatium_core::Handler::new(node, report);
    tokio::time::timeout(std::time::Duration::from_secs(5), handler.fire_pending(APP))
        .await
        .unwrap();
    let shared = handler.node();
    let node = shared.lock().unwrap();
    let origin: String = node
        .app(APP)
        .unwrap()
        .store()
        .conn()
        .query_row("SELECT device FROM origin", [], |row| row.get(0))
        .unwrap();
    assert_eq!(origin, DEV);
}

/// `spec/lua-api.md §3.4`: an app whose edit did not load is kept as last loaded until
/// the next edit. It must not stop the drain that follows a sync from bringing the other
/// apps up to date and running their callbacks for what arrived.
#[tokio::test]
async fn test_spec_lua_3_4_an_app_that_did_not_reload_does_not_hold_back_other_apps_callbacks() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    // The slug sorts before the app that has the callback, so a drain meets it first.
    let broken = common::write_lua_app(&node.paths().apps_dir(), "broken", &[]);
    common::write_lua_app(
        &node.paths().apps_dir(),
        APP,
        &[
            (
                "schema.sql",
                "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT); CREATE TABLE origin (id TEXT PRIMARY KEY, device TEXT);",
            ),
            (
                "app.lua",
                "local pv = require 'privatium'\npv.on('append', function(ev) if ev.tbl == 'profile' then pv.append('origin', ev.id, {device=pv.device()}) end end)\n",
            ),
        ],
    );
    let report = node
        .load_apps(&[privatium_core::AppRoot::local(node.paths().apps_dir())])
        .unwrap();
    fs::write(broken.join("app.lua"), "this is not lua (\n").unwrap();
    node.receive(APP, DEV, &event(1)).unwrap();
    let handler = privatium_core::Handler::new(node, report);
    tokio::time::timeout(std::time::Duration::from_secs(5), handler.drain_sync())
        .await
        .unwrap()
        .unwrap();
    let shared = handler.node();
    let mut node = shared.lock().unwrap();
    let origin: String = node
        .app(APP)
        .unwrap()
        .store()
        .conn()
        .query_row("SELECT device FROM origin", [], |row| row.get(0))
        .unwrap();
    assert_eq!(origin, DEV);
    // The app whose edit did not load still says so to whoever opens it.
    assert!(matches!(
        node.refresh_app("broken"),
        Err(Error::AppReloadFailed { .. })
    ));
}

/// `spec/data-api.md §3`: a subscriber sees an event that arrived from another device
/// even though its counter is below the mark the subscriber resumed from. Causal order
/// is not arrival order once more than one device writes, so a filter on `lam` would
/// drop exactly the events sync exists to deliver.
#[tokio::test]
async fn test_spec_data_3_live_sse_delivers_below_the_resume_mark() {
    use futures_util::StreamExt as _;
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    common::write_lua_app(&node.paths().apps_dir(), APP, &[("schema.sql", DDL)]);
    let report = node
        .load_apps(&[privatium_core::AppRoot::local(node.paths().apps_dir())])
        .unwrap();
    for _ in 0..5 {
        node.append(APP, privatium_core::Event::del("profile", "own"))
            .unwrap();
    }
    let handler = privatium_core::Handler::new(node, report);
    let response = handler
        .handle(
            axum::http::Request::builder()
                .uri("/a/hello/api/stream?after=5")
                .body(privatium_core::Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    handler
        .node()
        .lock()
        .unwrap()
        .receive(APP, DEV, &event(1))
        .unwrap();
    let data = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(data.starts_with(b"event: append\n"));
    assert!(data.windows(7).any(|w| w == b"\"lam\":1"));
}

/// `spec/protocol.md §10.2`, `§4.1`: a line without its newline is a line the origin
/// has not finished. It survives a restart untouched and reaches the tables only once
/// the origin sends the rest — never truncated, never half-read.
#[test]
fn test_spec_10_2_foreign_torn_tail_survives_restart_and_is_not_materialized() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let bytes = event(1);
    fs::write(path(&node), &bytes[..bytes.len() - 1]).unwrap();
    drop(node);
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(count(&node, "profile"), 0);
    node.receive(APP, DEV, &bytes).unwrap();
    assert_eq!(count(&node, "profile"), 1);
    assert_eq!(fs::read(path(&node)).unwrap(), bytes);
}

/// `spec/protocol.md §10.2`, `§4.6`: a peer that already holds this node's lines takes
/// the lines written after **Clear data** without a gap, because clearing wrote the next
/// `seq` and did not start the file again. The peer ends with the same rows.
#[test]
fn test_spec_10_2_events_after_clear_data_reach_a_peer() {
    let put = |id: &str| {
        privatium_core::Event::put(
            "profile",
            id,
            serde_json::json!({ "display_name": "example" }),
        )
    };
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    node.append(APP, put("synthetic-1")).unwrap();
    node.append(APP, put("synthetic-2")).unwrap();
    let origin = node.id().as_str().to_owned();
    let log = node.paths().app_log(APP, node.id());

    let peer_root = tempfile::tempdir().unwrap();
    let mut peer = Node::open(peer_root.path()).unwrap();
    peer.open_app(APP, DDL).unwrap();
    let first = fs::read(&log).unwrap();
    peer.receive(APP, &origin, &first).unwrap();
    assert_eq!(count(&peer, "profile"), 2);

    assert_eq!(node.clear_app(APP).unwrap().records, 2);
    node.append(APP, put("synthetic-3")).unwrap();
    let all = fs::read(&log).unwrap();
    assert!(all.starts_with(&first));
    peer.receive(APP, &origin, &all[first.len()..]).unwrap();

    assert_eq!(count(&peer, "profile"), 1);
    assert_eq!(count(&node, "profile"), 1);
    let peer_copy = peer
        .paths()
        .app_log_dir(APP)
        .join(format!("{origin}.jsonl"));
    assert_eq!(fs::read(peer_copy).unwrap(), all);
}

fn count(node: &Node, table: &str) -> i64 {
    node.app(APP)
        .unwrap()
        .store()
        .conn()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn audit_count(node: &Node, kind: &str) -> i64 {
    node.store()
        .conn()
        .query_row(
            "SELECT count(*) FROM sys_audit WHERE kind = ?",
            [kind],
            |row| row.get(0),
        )
        .unwrap()
}

/// `spec/protocol.md §4.1`, `§10.2`: what a crash left behind is copied to the peer
/// exactly as the origin holds it, and both nodes then skip the same lines for the same
/// reason. The owner hears about it once, not once per drain and once per restart.
#[test]
fn test_spec_10_2_a_short_batch_and_a_non_envelope_line_are_copied_and_skipped_everywhere() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let header = String::from_utf8(event(1))
        .unwrap()
        .replacen('{', "{\"batch\":3,", 1)
        .into_bytes();
    let bytes = [header, b"not json\n".to_vec(), event(2)].concat();
    node.receive(APP, DEV, &bytes).unwrap();
    assert_eq!(fs::read(path(&node)).unwrap(), bytes);
    assert_eq!(count(&node, "profile"), 0);
    assert_eq!(audit_count(&node, "batch.incomplete"), 1);
    node.refresh_app(APP).unwrap();
    assert_eq!(audit_count(&node, "batch.incomplete"), 1);
    drop(node);
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(count(&node, "profile"), 0);
    assert_eq!(audit_count(&node, "batch.incomplete"), 1);
}

/// `spec/protocol.md §10.2`: a node holds every app of its cluster, including apps it
/// has no folder for. Those logs are still checked and still audited, and receiving one
/// creates no cache and opens no writer of this node's own.
#[test]
fn test_spec_10_2_unmounted_logs_are_audited_without_a_local_writer() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let header = String::from_utf8(event(1))
        .unwrap()
        .replacen('{', "{\"batch\":3,", 1)
        .into_bytes();
    let bytes = [header, event(2)].concat();
    node.receive(APP, DEV, &bytes).unwrap();
    assert!(node.app(APP).is_none());
    assert!(
        !node
            .paths()
            .app_log_dir(APP)
            .join(format!("{}.jsonl", node.id()))
            .exists()
    );
    assert_eq!(audit_count(&node, "batch.incomplete"), 1);
    drop(node);
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(audit_count(&node, "batch.incomplete"), 1);
    assert_eq!(count(&node, "profile"), 0);
}

/// `spec/protocol.md §4.4`, `§10.2`: a line stamped in the future is kept as the origin
/// wrote it — the log is a record, not a judgement — while the tables leave it out and
/// the owner is told once. Discarding it would make the two nodes' files differ forever.
#[test]
fn test_spec_4_4_a_future_dated_synced_line_is_stored_skipped_and_audited_once() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let future = privatium_core::log::format_ts(
        jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::from_secs(25 * 3600))
            .unwrap(),
    );
    let bytes = String::from_utf8(event(1))
        .unwrap()
        .replace("2026-09-01T00:00:00.000Z", &future)
        .into_bytes();
    node.receive(APP, DEV, &bytes).unwrap();
    assert_eq!(fs::read(path(&node)).unwrap(), bytes);
    assert_eq!(count(&node, "profile"), 0);
    assert_eq!(audit_count(&node, "event.rejected"), 1);
    node.refresh_app(APP).unwrap();
    drop(node);
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(audit_count(&node, "event.rejected"), 1);
    assert_eq!(count(&node, "profile"), 0);
}

/// `spec/protocol.md §4.3`: a received event lifts this node's counter, so a later
/// local write always ranks after what it had already seen. That has to survive a
/// restart, or the node would mint counters a peer has already used.
#[test]
fn test_spec_4_3_lamport_folds_received_events_and_stays_monotonic_across_restart() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let bytes = String::from_utf8(event(1))
        .unwrap()
        .replace("\"lam\":1", "\"lam\":100")
        .into_bytes();
    node.receive(APP, DEV, &bytes).unwrap();
    let own = node
        .append(
            APP,
            privatium_core::Event::put(
                "profile",
                "own",
                serde_json::json!({"display_name":"local"}),
            ),
        )
        .unwrap();
    assert!(own.lam > 100);
    drop(node);
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert!(
        node.append(APP, privatium_core::Event::del("profile", "own"))
            .unwrap()
            .lam
            > own.lam
    );
}

/// `spec/data-api.md §3`, `spec/protocol.md §4.1`: an open page learns about another
/// device's writes as they land. The lines of a batch a crash left short are not among
/// them: no reader serves those to an app.
#[test]
fn test_spec_data_3_stream_carries_synced_events() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    for _ in 0..5 {
        node.append(APP, privatium_core::Event::del("profile", "own"))
            .unwrap();
    }
    let mut stream = node.subscribe(APP).unwrap();
    node.receive(APP, DEV, &event(1)).unwrap();
    assert!(matches!(
        stream.try_recv().unwrap(),
        privatium_core::StreamEvent::Append { lam: 1, .. }
    ));
    let header = String::from_utf8(event(2))
        .unwrap()
        .replacen('{', "{\"batch\":3,", 1)
        .into_bytes();
    node.receive(APP, DEV, &[header, event(3)].concat())
        .unwrap();
    assert!(stream.try_recv().is_err());
}

/// `spec/protocol.md §4.1`, `§10.2`: a batch crosses to a peer whole and inside one
/// bounded request, so an append past that bound is refused before it is written —
/// bytes in the log that no page could carry would never converge.
#[test]
fn test_spec_10_2_an_append_past_the_page_bound_is_refused_before_it_is_written() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    set_body_bound(&mut node, 16 * 1024);
    let own = node
        .paths()
        .app_log_dir(APP)
        .join(format!("{}.jsonl", node.id()));
    let fits = privatium_core::Event::put(
        "profile",
        "small",
        serde_json::json!({"display_name": "x".repeat(1024)}),
    );
    node.append(APP, fits).unwrap();
    let before = fs::read(&own).unwrap();

    // One row too large for a page, and a batch whose lines are together too large.
    let huge = privatium_core::Event::put(
        "profile",
        "huge",
        serde_json::json!({"display_name": "x".repeat(32 * 1024)}),
    );
    let many: Vec<_> = (0..64)
        .map(|n| {
            privatium_core::Event::put(
                "profile",
                format!("many-{n}"),
                serde_json::json!({"display_name": "x".repeat(1024)}),
            )
        })
        .collect();
    for events in [vec![huge], many] {
        let refused = node.append_batch(APP, events).unwrap_err();
        assert!(
            matches!(refused, Error::AppendTooLarge { limit, .. } if limit == 16 * 1024),
            "{refused}"
        );
        assert_eq!(fs::read(&own).unwrap(), before, "{refused}");
    }
    assert_eq!(count(&node, "profile"), 1);

    // The bound is the setting, so raising it lets the same batch through.
    set_body_bound(&mut node, 4 * 1024 * 1024);
    node.append(
        APP,
        privatium_core::Event::put(
            "profile",
            "huge",
            serde_json::json!({"display_name": "x".repeat(32 * 1024)}),
        ),
    )
    .unwrap();
    assert_eq!(count(&node, "profile"), 2);
}

/// Move `api.max_body` (`spec/data-dictionary.md §3.6`) and rebuild `_sys`.
fn set_body_bound(node: &mut Node, bytes: u64) {
    let at = privatium_core::log::now();
    node.sys_log_mut()
        .put(
            privatium_core::sys::SETTING,
            "api.max_body",
            &serde_json::json!({ "value": bytes.to_string(), "updated_at": at }),
        )
        .unwrap();
    node.refresh().unwrap();
}

fn event(seq: u64) -> Vec<u8> {
    format!(
        "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-09-01T00:00:00.000Z\",\"dev\":\"{DEV}\",\"app\":\"{APP}\",\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"synthetic-{seq}\",\"d\":{{\"display_name\":\"example\",\"future\":1}},\"unknown\": [1, 2]}}\n"
    ).into_bytes()
}

fn receiver(node: &Node) -> Receiver {
    Receiver::open(node.paths(), APP, DEV, node.id(), Durability::Sync, LIMIT).unwrap()
}

fn path(node: &Node) -> std::path::PathBuf {
    node.paths().app_log_dir(APP).join(format!("{DEV}.jsonl"))
}

/// `spec/protocol.md §10.2`: everything a peer sends is untrusted. A range that names
/// the wrong device or app, skips or repeats a sequence, or carries something that is
/// not an envelope is refused whole, and a device or app name that is not shaped like
/// one is refused before any path is built from it.
#[test]
fn test_spec_10_2_push_validates_dev_seq_app_and_envelope() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let mut receiver = receiver(&node);
    receiver.append(&event(1)).unwrap();
    let before = fs::read(path(&node)).unwrap();
    for bytes in [
        event(3),
        event(1),
        String::from_utf8(event(2))
            .unwrap()
            .replace(DEV, "bbbbbbbb")
            .into_bytes(),
        String::from_utf8(event(2))
            .unwrap()
            .replace(APP, "other")
            .into_bytes(),
        b"{\"seq\":2}\n".to_vec(),
        [vec![b'x'; LIMIT], vec![b'\n']].concat(),
        [event(2), event(4)].concat(),
    ] {
        assert!(receiver.append(&bytes).is_err());
        assert_eq!(receiver.head(), 1);
        assert_eq!(fs::read(path(&node)).unwrap(), before);
    }
    assert_eq!(receiver.append(b"").unwrap(), 1);
    for (app, dev) in [("_lint", DEV), ("../escape", DEV), (APP, "../x")] {
        assert!(
            Receiver::open(node.paths(), app, dev, node.id(), Durability::Sync, LIMIT).is_err()
        );
    }
    assert!(!root.path().join("data/_lint").exists());
    assert!(!root.path().join("escape").exists());
}

/// `spec/protocol.md §10.2`: the line bound is checked on the lines that arrive. A copy
/// whose last whole line is longer than a bound set later still says how far it goes and
/// still takes the lines after it, while an arriving line over the bound is refused. An
/// unfinished last line that long could never be completed, so that copy is refused.
#[test]
fn test_spec_10_2_the_line_bound_applies_to_arriving_lines_and_to_an_unfinished_tail() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    fs::create_dir_all(node.paths().app_log_dir(APP)).unwrap();
    let long = |seq| {
        String::from_utf8(event(seq))
            .unwrap()
            .replace("example", &"x".repeat(LIMIT))
            .into_bytes()
    };
    let held = [event(1), long(2)].concat();
    fs::write(path(&node), &held).unwrap();
    let mut receiver = receiver(&node);
    assert_eq!(receiver.head(), 2);
    assert!(matches!(
        receiver.append(&long(3)),
        Err(Error::ForeignLineTooLong { limit: LIMIT })
    ));
    assert_eq!(fs::read(path(&node)).unwrap(), held);
    assert_eq!(receiver.append(&event(3)).unwrap(), 3);
    assert_eq!(
        fs::read(path(&node)).unwrap(),
        [held.clone(), event(3)].concat()
    );

    fs::write(path(&node), [held, vec![b'x'; LIMIT]].concat()).unwrap();
    assert!(matches!(
        Receiver::open(node.paths(), APP, DEV, node.id(), Durability::Sync, LIMIT),
        Err(Error::ForeignLineTooLong { limit: LIMIT })
    ));
}

/// `spec/protocol.md §10.2`: a hole in a log is never left to be filled in later. The
/// range is refused until the missing part arrives, and only then does the file grow.
#[test]
fn test_spec_10_2_a_seq_gap_is_refused_and_the_range_is_pulled() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let mut receiver = receiver(&node);
    let prefix = (1..=3).flat_map(event).collect::<Vec<_>>();
    receiver.append(&prefix).unwrap();
    assert!(matches!(
        receiver.append(&event(5)),
        Err(Error::ForeignSeq {
            expected: 4,
            found: 5,
            ..
        })
    ));
    receiver.append(&[event(4), event(5)].concat()).unwrap();
    assert_eq!(
        Sha256::digest(fs::read(path(&node)).unwrap()),
        Sha256::digest((1..=5).flat_map(event).collect::<Vec<_>>())
    );
}

/// `spec/protocol.md §4.2`, `§10.2`: the copy is the original, byte for byte, including
/// fields this build does not know. Re-serializing would change what a later reader — or
/// a person with `grep` — sees, and no two nodes would agree on the bytes.
#[test]
fn test_spec_10_2_received_lines_land_in_the_origin_devices_file_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let bytes = [event(1), b"not json\n\n".to_vec(), event(2)].concat();
    receiver(&node).append(&bytes).unwrap();
    assert_eq!(
        Sha256::digest(fs::read(path(&node)).unwrap()),
        Sha256::digest(&bytes)
    );
    assert!(!bytes.contains(&b'\r'));
    assert_eq!(receiver(&node).head(), 2);
}

/// `AGENTS.md` 2, `spec/protocol.md §10.2`: one device appends to one file, forever.
/// Sync is the single exception, and it copies rather than writes. The search over the
/// crate makes a fourth append path a failing test rather than a discovery years later.
#[test]
fn test_spec_10_2_the_receiver_is_the_only_writer_of_another_devices_file() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    assert!(
        Receiver::open(
            node.paths(),
            APP,
            node.id().as_str(),
            node.id(),
            Durability::Sync,
            LIMIT
        )
        .is_err()
    );
    assert!(matches!(
        privatium_core::log::Writer::open(path(&node), APP, node.id(), 0, Durability::Sync),
        Err(Error::LogNotOurs { .. })
    ));
}

/// `spec/protocol.md §10.2`, `§3.1`: a copy cut mid-line is finished by adding the part
/// that is missing, never by cutting back to the last whole line. Bytes that do not
/// continue what is already there are refused and the owner is told where to look.
#[test]
fn test_spec_10_2_a_torn_foreign_segment_is_completed_by_its_suffix_never_truncated() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let first = event(1);
    let second = event(2);
    let cut = second.len() / 2;
    fs::create_dir_all(node.paths().app_log_dir(APP)).unwrap();
    let prefix = [first.clone(), second[..cut].to_vec()].concat();
    fs::write(path(&node), &prefix).unwrap();
    let mut receiver = receiver(&node);
    assert_eq!(receiver.head(), 1);
    assert_eq!(receiver.torn_tail(), &second[..cut]);
    assert!(receiver.append(&second).is_err());
    assert!(matches!(
        receiver.complete_torn(&event(3)),
        Err(Error::ForeignDiverged { .. })
    ));
    assert!(receiver.complete_torn(b"").is_err());
    assert_eq!(fs::read(path(&node)).unwrap(), prefix);
    receiver.complete_torn(&second).unwrap();
    assert_eq!(
        fs::read(path(&node)).unwrap(),
        [first.clone(), second].concat()
    );
    assert_eq!(receiver.head(), 2);

    // A segment torn before its first newline holds no complete line, so its head is 0
    // and the line it holds is the tail an origin completes.
    let other = tempfile::tempdir().unwrap();
    let node = Node::open(other.path()).unwrap();
    fs::create_dir_all(node.paths().app_log_dir(APP)).unwrap();
    let whole = first.len() - 1;
    fs::write(path(&node), &first[..whole]).unwrap();
    let mut torn = self::receiver(&node);
    assert_eq!(torn.head(), 0);
    assert_eq!(torn.torn_tail(), &first[..whole]);
    torn.complete_torn(&first).unwrap();
    assert_eq!(fs::read(path(&node)).unwrap(), first);
    assert_eq!(torn.head(), 1);
}

/// A received page is read from the bytes it added. The lines the copy already held are
/// not read again, so a page costs the same however long the log has grown, and a line
/// damaged earlier in the file does not stop the pages after it from being applied.
#[test]
fn test_a_received_page_is_read_from_the_bytes_it_added() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    node.receive(APP, DEV, &[event(1), event(2)].concat())
        .unwrap();
    assert_eq!(count(&node, "profile"), 2);

    // The first line is damaged in place, keeping its length: it now names another device.
    let first = event(1);
    let damaged = String::from_utf8(first.clone())
        .unwrap()
        .replace(DEV, "zzzzzzzz");
    let mut bytes = fs::read(path(&node)).unwrap();
    bytes[..first.len()].copy_from_slice(damaged.as_bytes());
    fs::write(path(&node), &bytes).unwrap();

    let report = node.receive(APP, DEV, &event(3)).unwrap();
    assert_eq!(report.head, 3);
    assert_eq!(count(&node, "profile"), 3);
}

/// A copy of the origin's log that holds `stored`, in a data root of its own.
fn copy_holding(stored: &[u8]) -> (tempfile::TempDir, Node) {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    fs::create_dir_all(node.paths().app_log_dir(APP)).unwrap();
    fs::write(path(&node), stored).unwrap();
    (root, node)
}

/// `spec/protocol.md §10.2`: a range for a copy at head 1 starts with every line without
/// a `seq` that the origin holds before event 2. A write that stopped part-way leaves
/// some of those lines whole in the copy, and the same range arrives again on the next
/// pass. The copy must end as the origin's bytes: nothing written twice, and a line cut
/// short completed by its missing part.
#[test]
fn test_spec_10_2_a_range_cut_short_after_a_line_without_seq_is_completed_not_repeated() {
    let filler = b"not an envelope\n".to_vec();
    let range = [filler.clone(), event(2)].concat();
    let whole = [event(1), filler.clone(), event(2)].concat();
    let cut = event(2).len() / 2;

    // The write stopped inside event 2.
    let stored = [event(1), filler.clone(), event(2)[..cut].to_vec()].concat();
    let (_root, node) = copy_holding(&stored);
    let mut torn = receiver(&node);
    assert_eq!(torn.head(), 1);
    assert_eq!(torn.torn_tail(), &event(2)[..cut]);
    assert_eq!(torn.complete_torn(&range).unwrap(), 2);
    assert_eq!(fs::read(path(&node)).unwrap(), whole);
    assert_eq!(receiver(&node).head(), 2);

    // The write stopped right after the line without a `seq`.
    let (_root, node) = copy_holding(&[event(1), filler.clone()].concat());
    let mut level = receiver(&node);
    assert_eq!(level.append(&range).unwrap(), 2);
    assert_eq!(fs::read(path(&node)).unwrap(), whole);

    // A line the same receiver wrote at the end of one range is not written again when
    // the next range starts with it.
    let early = [event(3), filler.clone()].concat();
    assert_eq!(level.append(&early).unwrap(), 3);
    assert_eq!(
        level.append(&[filler.clone(), event(4)].concat()).unwrap(),
        4
    );
    assert_eq!(
        fs::read(path(&node)).unwrap(),
        [whole.clone(), event(3), filler.clone(), event(4)].concat()
    );

    // An origin that holds the same line twice is still copied as it is.
    let (_root, node) = copy_holding(&[event(1), filler.clone()].concat());
    let twice = [filler.clone(), filler.clone(), event(2)].concat();
    assert_eq!(receiver(&node).append(&twice).unwrap(), 2);
    assert_eq!(
        fs::read(path(&node)).unwrap(),
        [event(1), twice.clone()].concat()
    );

    // A stored line the origin does not send still stops the completion, and nothing
    // is written.
    let stored = [
        event(1),
        b"another line\n".to_vec(),
        event(2)[..cut].to_vec(),
    ]
    .concat();
    let (_root, node) = copy_holding(&stored);
    assert!(matches!(
        receiver(&node).complete_torn(&range),
        Err(Error::ForeignDiverged { .. })
    ));
    assert_eq!(fs::read(path(&node)).unwrap(), stored);
}

// ---------------------------------------------------------------------------------------
// spec/protocol.md §4.5 with more than one writer
// ---------------------------------------------------------------------------------------

const ALPHA: &str = "aaaaaaaa";
const BRAVO: &str = "bbbbbbbb";
const ZULU: &str = "zzzzzzzz";

/// A line another device wrote, spelled as `spec/protocol.md §4.1` spells one. `op` is
/// taken as given, so an `op` this version does not know can be sent too; `d` is left
/// out when it is `None`.
#[allow(clippy::too_many_arguments)]
fn line(
    seq: u64,
    lam: u64,
    ts: &str,
    dev: &str,
    op: &str,
    tbl: &str,
    id: &str,
    d: Option<&str>,
) -> String {
    let d = d.map(|d| format!(",\"d\":{d}")).unwrap_or_default();
    format!(
        "{{\"seq\":{seq},\"lam\":{lam},\"ts\":\"{ts}\",\"dev\":\"{dev}\",\"app\":\"{APP}\",\"op\":\"{op}\",\"tbl\":\"{tbl}\",\"id\":\"{id}\"{d}}}\n"
    )
}

/// A put of `name` into `profile`, from another device.
fn named(seq: u64, lam: u64, ts: &str, dev: &str, id: &str, name: &str) -> String {
    line(
        seq,
        lam,
        ts,
        dev,
        "put",
        "profile",
        id,
        Some(&format!("{{\"display_name\":\"{name}\"}}")),
    )
}

/// `profile`'s `display_name` for `id`, or `None` when there is no such row.
fn name_of(node: &Node, id: &str) -> Option<String> {
    node.app(APP)
        .unwrap()
        .store()
        .conn()
        .query_row(
            "SELECT display_name FROM profile WHERE id = ?",
            [id],
            |row| row.get(0),
        )
        .ok()
}

/// Put a row in the cache that no log holds. Only a rebuild from the log removes it, so
/// finding it again later shows that every event since was applied one by one.
fn mark(node: &Node) {
    node.app(APP)
        .unwrap()
        .store()
        .conn()
        .execute(
            "INSERT INTO profile (id, display_name) VALUES ('marker', 'not in any log')",
            [],
        )
        .unwrap();
}

/// Remove the row [`mark`] put in, and say whether it was still there.
fn unmark(node: &Node) -> bool {
    node.app(APP)
        .unwrap()
        .store()
        .conn()
        .execute("DELETE FROM profile WHERE id = 'marker'", [])
        .unwrap()
        == 1
}

/// The table, the tombstone set and the rank table of the node's cache, as digests.
fn digests(node: &Node) -> (String, String, String) {
    let conn = node.app(APP).unwrap().store().conn();
    (
        common::digest_via(conn, "profile"),
        common::digest_rows(conn, "SELECT tbl, id FROM pv_tombstone ORDER BY tbl, id"),
        common::rank_digest(conn),
    )
}

/// The same three digests from a full replay of the node's log (`§4.5`, the definition),
/// built in a second store over a copy of the data root, so the node's own cache is
/// untouched.
fn replayed(node: &Node, ddl: &str) -> (String, String, String) {
    let copy = tempfile::tempdir().unwrap();
    let paths = privatium_core::Paths::rooted(copy.path());
    let from = node.paths().app_log_dir(APP);
    let to = paths.app_log_dir(APP);
    fs::create_dir_all(&to).unwrap();
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
    let mut store = privatium_core::store::Store::open(&paths, APP, ddl).unwrap();
    store
        .materialize(&privatium_core::store::cutoff_now())
        .unwrap();
    let conn = store.conn();
    (
        common::digest_via(conn, "profile"),
        common::digest_rows(conn, "SELECT tbl, id FROM pv_tombstone ORDER BY tbl, id"),
        common::rank_digest(conn),
    )
}

/// Three writers — this node and two others — writing the same few rows of a declared
/// table and of one `schema.sql` does not declare, with `lam` values that collide across
/// devices so `ts` and then `dev` decide, a `del` now and then, an `op` this version does
/// not know, and batches. The other devices' lines arrive in small ranges, interleaved
/// with this node's own writes, in an order that is not their rank order. Returns the
/// node and its data root once every line has arrived, with [`mark`]'s row in its cache.
fn three_writers(seed: u64) -> (tempfile::TempDir, Node) {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    mark(&node);

    // A tiny xorshift, so the stream is identical on every platform and every run.
    let mut state = seed;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let stamps = [
        "2026-09-01T00:00:00.000Z",
        "2026-09-01T00:00:01.000Z",
        "2026-09-01T00:00:02.000Z",
    ];
    // Per other device: its next `seq` and the `lam` it last wrote.
    let mut heads = [(ALPHA, 0_u64, 0_u64), (BRAVO, 0, 0)];
    let mut clock = 0_u64;
    for _ in 0..120 {
        let roll = next();
        clock += 1;
        let id = format!("synthetic-{}", roll % 6);
        let tbl = if (roll >> 40) % 4 == 0 {
            "ghost"
        } else {
            "profile"
        };
        if roll % 5 == 0 {
            // This node's own write, which takes the next `lam` above everything it has seen.
            let event = if (roll >> 8) % 4 == 0 {
                privatium_core::Event::del(tbl, &id)
            } else {
                privatium_core::Event::put(
                    tbl,
                    &id,
                    serde_json::json!({ "display_name": format!("own-{clock}") }),
                )
            };
            node.append(APP, event).unwrap();
            continue;
        }
        let head = &mut heads[usize::from((roll >> 16) % 2 == 0)];
        let (dev, seq, lam) = (head.0, &mut head.1, &mut head.2);
        // A `lam` near the shared clock, often equal to another device's, and always
        // above this device's last one (`§4.3`).
        let wanted = clock.saturating_sub((roll >> 20) % 3).max(*lam + 1);
        let ts = stamps[usize::try_from((roll >> 24) % 3).unwrap()];
        let count = if (roll >> 28) % 6 == 0 { 3 } else { 1 };
        let mut bytes = String::new();
        for offset in 0..count {
            *seq += 1;
            *lam = wanted + offset;
            let op = match (roll >> 32).wrapping_add(offset) % 7 {
                0 | 1 => "del",
                2 => "amend",
                _ => "put",
            };
            let d = (op != "del").then(|| format!("{{\"display_name\":\"{dev}-{seq}\"}}"));
            let id = format!("synthetic-{}", (roll >> 36).wrapping_add(offset) % 6);
            let mut text = line(*seq, *lam, ts, dev, op, tbl, &id, d.as_deref());
            if count > 1 && offset == 0 {
                text = text.replacen('{', &format!("{{\"batch\":{count},"), 1);
            }
            bytes.push_str(&text);
        }
        node.receive(APP, dev, bytes.as_bytes()).unwrap();
    }
    (root, node)
}

/// `spec/protocol.md §4.5`, `docs/plans/phase-1.md §2.5` — with three writers, applying
/// each event as it arrives, in arrival order, leaves exactly what a full replay of the
/// same logs builds: the table, the tombstone set and every row's winning rank. The
/// replay is the definition; any difference means the incremental path is wrong.
///
/// Four fixed seeds by default; `PRIVATIUM_PROPERTY_SEEDS=<n>` runs `n` derived seeds.
#[test]
fn test_spec_4_5_incremental_apply_of_interleaved_devices_equals_replay() {
    let seeds: Vec<u64> = match std::env::var("PRIVATIUM_PROPERTY_SEEDS") {
        Ok(count) => {
            let count: u64 = count.parse().expect("PRIVATIUM_PROPERTY_SEEDS is a number");
            (0..count)
                .map(|i| 0x2026_1222_u64.wrapping_add(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
                .collect()
        }
        Err(_) => vec![0x2026_1222, 0x2026_1223, 0x0BAD_5EED, 0xDEAD_BEEF],
    };
    for seed in &seeds {
        let (_root, node) = three_writers(*seed);
        assert!(
            unmark(&node),
            "seed {seed:#x}: every line was applied as it arrived, without a rebuild"
        );
        assert_eq!(
            digests(&node),
            replayed(&node, DDL),
            "seed {seed:#x}: the incremental path and the full replay disagree \
             (table, tombstones, ranks); §4.5 says the replay is right"
        );
    }
    println!("§4.5 with three writers held over {} seed(s)", seeds.len());
}

/// `spec/protocol.md §4.5` — an event from another device that ranks below the row's
/// winner changes nothing, whichever key decides: a lower `lam`, an equal `lam` with an
/// earlier `ts`, an equal `lam` and `ts` with a lower `dev`. An event for a row with no
/// rank recorded yet is applied.
#[test]
fn test_spec_4_5_a_lower_ranked_received_event_does_not_overwrite_the_winner() {
    let early = "2026-09-01T00:00:00.000Z";
    let late = "2026-09-01T00:00:05.000Z";
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    mark(&node);

    // No rank yet: the first event for a row wins it.
    node.receive(
        APP,
        ZULU,
        named(1, 10, late, ZULU, "by-lam", "winner").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "by-lam").as_deref(), Some("winner"));

    // A lower `lam`, arriving later.
    node.receive(
        APP,
        ALPHA,
        named(1, 9, late, ALPHA, "by-lam", "loser").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "by-lam").as_deref(), Some("winner"));

    // An equal `lam`, broken by `ts`.
    node.receive(
        APP,
        ZULU,
        named(2, 20, late, ZULU, "by-ts", "winner").as_bytes(),
    )
    .unwrap();
    node.receive(
        APP,
        ALPHA,
        named(2, 20, early, ALPHA, "by-ts", "loser").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "by-ts").as_deref(), Some("winner"));

    // An equal `lam` and `ts`, broken by `dev`.
    node.receive(
        APP,
        ZULU,
        named(3, 30, early, ZULU, "by-dev", "winner").as_bytes(),
    )
    .unwrap();
    node.receive(
        APP,
        ALPHA,
        named(3, 30, early, ALPHA, "by-dev", "loser").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "by-dev").as_deref(), Some("winner"));

    // And the other way round, so a later rank arriving later does win.
    node.receive(
        APP,
        BRAVO,
        named(1, 31, early, BRAVO, "by-dev", "newer").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "by-dev").as_deref(), Some("newer"));

    let rank = node
        .app(APP)
        .unwrap()
        .store()
        .rank("profile", "by-lam")
        .unwrap()
        .unwrap();
    assert_eq!((rank.lam, rank.dev.as_str(), rank.seq), (10, ZULU, 1));
    assert!(unmark(&node), "no event here needed a rebuild");
    assert_eq!(digests(&node), replayed(&node, DDL));
}

/// `spec/protocol.md §4.5`, `§4.6` — a tombstone is ranked like any other event. A put
/// from another device that ranks after a synced `del` brings the row back and clears
/// the tombstone, whichever arrives first; a `del` that ranks before a put removes
/// nothing.
#[test]
fn test_spec_4_6_a_synced_tombstone_and_a_later_put_from_another_device_resolve_by_rank() {
    let ts = "2026-09-01T00:00:00.000Z";
    let del = |seq: u64, lam: u64, dev: &str, id: &str| {
        line(seq, lam, ts, dev, "del", "profile", id, None)
    };
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    mark(&node);
    let tombstoned = |node: &Node, id: &str| {
        node.app(APP)
            .unwrap()
            .store()
            .is_tombstoned("profile", id)
            .unwrap()
    };

    // The tombstone first, then the later put.
    node.receive(APP, ALPHA, del(1, 5, ALPHA, "first-del").as_bytes())
        .unwrap();
    assert!(tombstoned(&node, "first-del"));
    node.receive(
        APP,
        BRAVO,
        named(1, 6, ts, BRAVO, "first-del", "back").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "first-del").as_deref(), Some("back"));
    assert!(!tombstoned(&node, "first-del"));

    // The later put first, then the tombstone that ranks before it.
    node.receive(
        APP,
        BRAVO,
        named(2, 8, ts, BRAVO, "first-put", "kept").as_bytes(),
    )
    .unwrap();
    node.receive(APP, ALPHA, del(2, 7, ALPHA, "first-put").as_bytes())
        .unwrap();
    assert_eq!(name_of(&node, "first-put").as_deref(), Some("kept"));
    assert!(!tombstoned(&node, "first-put"));

    // A tombstone that ranks after the put removes the row, arriving after it.
    node.receive(APP, ALPHA, del(3, 9, ALPHA, "first-put").as_bytes())
        .unwrap();
    assert_eq!(name_of(&node, "first-put"), None);
    assert!(tombstoned(&node, "first-put"));

    assert!(unmark(&node), "no event here needed a rebuild");
    assert_eq!(digests(&node), replayed(&node, DDL));
}

/// `spec/protocol.md §3.1` — with three writers, deleting `cache/` loses nothing: a
/// restart rebuilds the same table, tombstones and ranks from the logs alone.
#[test]
fn test_spec_3_1_delete_cache_loses_nothing_with_three_writers() {
    let (root, node) = three_writers(0x2026_1222);
    assert!(unmark(&node));
    let before = digests(&node);
    let cache = node.paths().app_cache_db(APP);
    drop(node);
    fs::remove_dir_all(cache.parent().unwrap()).unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(digests(&node), before);
}

/// `spec/protocol.md §4.5` — the rank table is rebuilt with the tables: a restore, and a
/// changed `schema.sql`, which rematerializes (`spec/app-contract.md §4.5`), both leave
/// every row's winning rank as the events applied one by one left it, and the next
/// received event is still judged against it.
#[test]
fn test_spec_4_5_rank_table_survives_a_rebuild_and_a_schema_change() {
    let (root, node) = three_writers(0x0BAD_5EED);
    assert!(unmark(&node));
    let ranks = digests(&node).2;
    let cache = node.paths().app_cache_db(APP);
    drop(node);

    // A rebuild from the logs alone.
    fs::remove_file(&cache).unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    assert_eq!(digests(&node).2, ranks, "after a rebuild");
    drop(node);

    let wider = "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT, note TEXT);";
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, wider).unwrap();
    assert_eq!(digests(&node).2, ranks, "after a changed schema.sql");
    assert_eq!(digests(&node), replayed(&node, wider));

    // A received event that ranks below a winner the rebuild recorded changes nothing.
    let rank = node
        .app(APP)
        .unwrap()
        .store()
        .rank("profile", "synthetic-1")
        .unwrap()
        .expect("the stream wrote synthetic-1");
    let before = name_of(&node, "synthetic-1");
    let head = fs::read_to_string(node.paths().app_log_dir(APP).join(format!("{ZULU}.jsonl")))
        .map(|text| text.lines().count() as u64)
        .unwrap_or(0);
    let loser = named(
        head + 1,
        rank.lam.saturating_sub(1).max(1),
        "2026-09-01T00:00:00.000Z",
        ZULU,
        "synthetic-1",
        "loser",
    );
    node.receive(APP, ZULU, loser.as_bytes()).unwrap();
    assert_eq!(name_of(&node, "synthetic-1"), before);
    assert_eq!(digests(&node), replayed(&node, wider));
}

/// `spec/protocol.md §4.4`, `§4.5` — an event received while it was more than the horizon
/// ahead is left out, and once the clock brings it inside, the cache counts as behind the
/// log although no file changed. The next range that arrives rebuilds instead of applying
/// only its own lines, so the event is in the tables as a replay would put it there.
#[test]
fn test_spec_4_4_a_received_event_inside_the_horizon_later_is_applied_by_the_next_receive() {
    const AHEAD_SECS: i64 = 24 * 3600 + 2;
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let stale = |node: &Node| node.app(APP).unwrap().store().is_stale().unwrap();

    let ahead = common::ts_offset_secs(AHEAD_SECS);
    node.receive(
        APP,
        ALPHA,
        named(1, 1, &ahead, ALPHA, "ahead", "later").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "ahead"), None, "past the horizon, left out");
    assert!(!stale(&node), "nothing a replay would add yet");

    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(
        stale(&node),
        "the clock has reached the event that was left out"
    );

    let now = common::ts_offset_secs(0);
    node.receive(
        APP,
        BRAVO,
        named(1, 2, &now, BRAVO, "other", "now").as_bytes(),
    )
    .unwrap();
    assert_eq!(name_of(&node, "ahead").as_deref(), Some("later"));
    assert_eq!(name_of(&node, "other").as_deref(), Some("now"));
    assert!(!stale(&node));
    assert_eq!(digests(&node), replayed(&node, DDL));
}

/// `spec/protocol.md §4.3`, `§4.1` — a line appended by hand before a range arrives still moves the counters: the next local event ranks above it and, in this node's own file, follows its `seq`.
#[test]
fn test_spec_4_3_a_range_received_after_a_hand_appended_line_keeps_the_counters_past_it() {
    let ts = "2026-09-01T00:00:00.000Z";
    let hand_append = |node: &Node, dev: &str, text: &str| {
        use std::io::Write as _;
        let file = node.paths().app_log_dir(APP).join(format!("{dev}.jsonl"));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    };
    let local = |node: &mut Node| {
        node.append(
            APP,
            privatium_core::Event::put(
                "profile",
                "own",
                serde_json::json!({"display_name": "local"}),
            ),
        )
        .unwrap()
    };

    // Another device's file, appended to by another program.
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    node.receive(APP, ZULU, named(1, 1, ts, ZULU, "zulu", "first").as_bytes())
        .unwrap();
    hand_append(&node, ZULU, &named(2, 500, ts, ZULU, "zulu", "by hand"));
    node.receive(
        APP,
        BRAVO,
        named(1, 2, ts, BRAVO, "bravo", "sent").as_bytes(),
    )
    .unwrap();
    let own = local(&mut node);
    assert!(
        own.lam > 500,
        "lam {} is not above the line by hand",
        own.lam
    );
    assert_eq!(name_of(&node, "zulu").as_deref(), Some("by hand"));
    drop(node);

    // This node's own file, appended to by another program.
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    let dev = node.id().to_string();
    assert_eq!(local(&mut node).seq, 1);
    hand_append(&node, &dev, &named(2, 600, ts, &dev, "mine", "by hand"));
    node.receive(
        APP,
        BRAVO,
        named(1, 2, ts, BRAVO, "bravo", "sent").as_bytes(),
    )
    .unwrap();
    let own = local(&mut node);
    assert_eq!(own.seq, 3, "the next seq after the line by hand");
    assert!(
        own.lam > 600,
        "lam {} is not above the line by hand",
        own.lam
    );
}
