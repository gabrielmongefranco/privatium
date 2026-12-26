// This file is part of Privatium
// crates/privatium-core/tests/filesync.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-23
// Last Modified: 2026-12-26
// Summary: Logs that another program copies into data/ — Syncthing, rsync, a USB stick — with
//          network sync never started: spec/protocol.md §10.5 and spec/app-contract.md §6.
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

use privatium_core::{Error, Event, Node};
use serde_json::{Value, json};

const APP: &str = "hello";
const DDL: &str = "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT);";

/// A node in a fresh data root with the test app open. Network sync is never started on
/// any node in this file: every line another node wrote arrives as a file.
fn node() -> (tempfile::TempDir, Node) {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.open_app(APP, DDL).unwrap();
    (root, node)
}

fn put(node: &mut Node, id: &str, name: &str) {
    node.append(
        APP,
        Event::put("profile", id, json!({ "display_name": name })),
    )
    .unwrap();
}

/// Deliver `bytes` as `file` in `node`'s log folder the way Syncthing does: written whole
/// to a temporary name beside it, then renamed over the old copy.
fn deliver(node: &Node, file: &str, bytes: &[u8]) {
    let dir = node.paths().app_log_dir(APP);
    let temp = dir.join(format!(".syncthing.{file}.tmp"));
    fs::write(&temp, bytes).unwrap();
    let target = dir.join(file);
    if let Err(error) = fs::rename(&temp, &target) {
        // Windows refuses to rename over a file another handle holds open on some
        // versions; a syncer there writes the file in place instead, which is what this
        // does.
        assert!(cfg!(windows), "rename failed: {error}");
        fs::write(&target, bytes).unwrap();
        fs::remove_file(&temp).unwrap();
    }
}

/// Copy `from`'s own log into `to`'s log folder, as a file syncer would.
fn copy_own_log(from: &Node, to: &Node) {
    let file = format!("{}.jsonl", from.id());
    deliver(
        to,
        &file,
        &fs::read(from.paths().app_log(APP, from.id())).unwrap(),
    );
}

/// Every `profile` row as `id -> display_name`, read through `Node::query`.
fn names(node: &mut Node) -> Vec<(String, String)> {
    node.query(APP, "SELECT id, display_name FROM profile ORDER BY id", &[])
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row["id"].as_str().unwrap().to_owned(),
                row["display_name"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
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

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(id, name)| ((*id).to_owned(), (*name).to_owned()))
        .collect()
}

/// `spec/protocol.md §10.5`, file sync: two nodes whose logs are copied by hand both
/// ways, with sync never started on either, reach the same tables — rows written on both,
/// one row written on both and decided by rank, and a delete — and stay equal after a
/// second round of writes and copies.
#[test]
fn test_spec_10_5_copied_logs_converge_with_sync_disabled() {
    let (_a_root, mut a) = node();
    let (_b_root, mut b) = node();

    put(&mut a, "synthetic-1", "written on a");
    put(&mut a, "synthetic-shared", "a's name");
    put(&mut b, "synthetic-2", "written on b");
    put(&mut b, "synthetic-shared", "b's name");
    copy_own_log(&a, &b);
    copy_own_log(&b, &a);
    let first = names(&mut a);
    assert_eq!(first, names(&mut b));
    assert_eq!(first.len(), 3, "{first:?}");
    assert_eq!(digests(&a), digests(&b));

    a.append(APP, Event::del("profile", "synthetic-2")).unwrap();
    put(&mut b, "synthetic-3", "written on b later");
    put(&mut a, "synthetic-shared", "a's later name");
    copy_own_log(&a, &b);
    copy_own_log(&b, &a);
    let second = names(&mut a);
    assert_eq!(second, names(&mut b));
    assert_eq!(
        second,
        pairs(&[
            ("synthetic-1", "written on a"),
            ("synthetic-3", "written on b later"),
            ("synthetic-shared", "a's later name"),
        ])
    );
    assert_eq!(digests(&a), digests(&b));
}

/// `spec/protocol.md §10.5`, `§3.2`: only `<dev>.jsonl` and `<dev>.<n>.jsonl` are
/// history. Syncthing's temporary file, its conflict copy, an editor's backup, an empty
/// segment and a directory with a segment's name sit beside the logs and change nothing,
/// and the node keeps reading and writing.
#[test]
fn test_spec_10_5_a_temp_file_beside_a_log_is_ignored() {
    let (_a_root, mut a) = node();
    let (_b_root, mut b) = node();
    put(&mut a, "synthetic-1", "from a");
    copy_own_log(&a, &b);
    let expected = names(&mut b);
    let before = digests(&b);

    // Lines from a device no real file names, so any of them showing up is a failure.
    let stray = "{\"seq\":1,\"lam\":9,\"ts\":\"2026-12-01T00:00:00.000Z\",\"dev\":\"strayzzz\",\"app\":\"hello\",\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"synthetic-stray\",\"d\":{\"display_name\":\"must not appear\"}}\n";
    let dir = b.paths().app_log_dir(APP);
    let a_file = format!("{}.jsonl", a.id());
    for name in [
        format!(".syncthing.{a_file}.tmp"),
        ".syncthing.strayzzz.jsonl.tmp".to_owned(),
        "strayzzz.sync-conflict-20261223-120000-ABCDEFG.jsonl".to_owned(),
        "strayzzz.jsonl~".to_owned(),
        "strayzzz.jsonl.bak".to_owned(),
        "strayzzz.1.jsonl".to_owned(),
    ] {
        fs::write(dir.join(name), stray).unwrap();
    }
    fs::write(dir.join("emptyzzz.jsonl"), b"").unwrap();
    fs::create_dir(dir.join("dirzzzzz.jsonl")).unwrap();

    assert_eq!(names(&mut b), expected);
    assert_eq!(digests(&b), before);
    put(&mut b, "synthetic-2", "from b");
    let mut after = expected.clone();
    after.push(("synthetic-2".to_owned(), "from b".to_owned()));
    assert_eq!(names(&mut b), after);
}

/// `spec/protocol.md §10.5`: a foreign segment that grows on disk is applied on the next
/// request — even when this node appended an event of its own in between, which must not
/// count the other file's new lines as applied.
#[test]
fn test_spec_10_5_a_foreign_segment_that_grows_on_disk_is_applied_on_the_next_request() {
    let (_a_root, mut a) = node();
    let (_b_root, mut b) = node();
    put(&mut a, "synthetic-1", "first");
    copy_own_log(&a, &b);
    assert_eq!(names(&mut b), pairs(&[("synthetic-1", "first")]));

    put(&mut a, "synthetic-2", "second");
    put(&mut a, "synthetic-1", "first, renamed");
    copy_own_log(&a, &b);
    put(&mut b, "synthetic-3", "b's own");
    assert_eq!(
        names(&mut b),
        pairs(&[
            ("synthetic-1", "first, renamed"),
            ("synthetic-2", "second"),
            ("synthetic-3", "b's own"),
        ])
    );

    // The same through a request's own refresh.
    put(&mut a, "synthetic-4", "fourth");
    copy_own_log(&a, &b);
    assert!(b.refresh_app(APP).unwrap(), "the grown file is applied");
    assert_eq!(names(&mut b).len(), 4);
}

/// `spec/protocol.md §10.5`, `§4.1`: a foreign segment copied while its last line was
/// still being written is read to its last whole line, the node keeps writing its own
/// log meanwhile, and the copy that completes the line is applied in full.
#[test]
fn test_spec_10_5_a_foreign_segment_that_arrives_torn_is_read_to_its_last_whole_line_and_completed_later()
 {
    let (_a_root, mut a) = node();
    let (_b_root, mut b) = node();
    put(&mut a, "synthetic-1", "whole");
    put(&mut a, "synthetic-2", "torn in the first copy");
    let whole = fs::read(a.paths().app_log(APP, a.id())).unwrap();
    let file = format!("{}.jsonl", a.id());
    deliver(&b, &file, &whole[..whole.len() - 10]);

    assert_eq!(names(&mut b), pairs(&[("synthetic-1", "whole")]));
    put(&mut b, "synthetic-3", "b's own");
    assert_eq!(names(&mut b).len(), 2);

    deliver(&b, &file, &whole);
    assert_eq!(
        names(&mut b),
        pairs(&[
            ("synthetic-1", "whole"),
            ("synthetic-2", "torn in the first copy"),
            ("synthetic-3", "b's own"),
        ])
    );
    assert_eq!(
        fs::read(b.paths().app_log_dir(APP).join(&file)).unwrap(),
        whole
    );
}

/// `spec/app-contract.md §6`, `query`: an embedder's read stats the app first, as a
/// request does, so a log another machine delivered is seen without any other call.
#[test]
fn test_spec_app_contract_6_query_sees_a_segment_that_appeared_on_disk() {
    let (_a_root, mut a) = node();
    let (_b_root, mut b) = node();
    assert!(names(&mut b).is_empty());
    put(&mut a, "synthetic-1", "delivered");
    copy_own_log(&a, &b);
    let rows = b
        .query(
            APP,
            "SELECT display_name FROM profile WHERE id = ?",
            &[json!("synthetic-1")],
        )
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["display_name"], json!("delivered"));
}

/// `spec/protocol.md §10.5`: this node's own appends leave the cache current, so the next
/// request reads the tables as they are instead of rebuilding them from the log. The
/// length the store records after an append is measured the way the next check measures
/// it; on Windows a folder listing can show an older length for a file still open.
#[test]
fn test_spec_10_5_an_own_append_leaves_the_cache_current() {
    let (_root, mut node) = node();
    put(&mut node, "synthetic-1", "first");
    put(&mut node, "synthetic-2", "second");
    assert!(
        !node.app(APP).unwrap().store().is_stale().unwrap(),
        "an own append left the tables marked as behind the log"
    );
}

/// `spec/protocol.md §3.1`, `§10.5`: a file another machine delivered under this node's
/// own ID — a second computer running a copy of this node's data folder — is not this
/// node's history. The node stops writing to it, tells the owner once with an alert, and
/// appends nothing, however often it is asked.
#[test]
fn test_spec_10_5_a_segment_named_for_this_node_that_was_not_written_by_it_is_refused() {
    let (_root, mut node) = node();
    put(&mut node, "synthetic-1", "written here");
    put(&mut node, "synthetic-2", "written here too");
    let own = node.paths().app_log(APP, node.id());
    let id = node.id().as_str().to_owned();

    // The other machine's file: the same ID and the same numbers, other events.
    let theirs: String = (1..=3)
        .map(|seq| {
            format!(
                "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-12-0{seq}T08:00:00.000Z\",\"dev\":\"{id}\",\"app\":\"{APP}\",\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"synthetic-other-{seq}\",\"d\":{{\"display_name\":\"written elsewhere\"}}}}\n"
            )
        })
        .collect();
    deliver(&node, &format!("{id}.jsonl"), theirs.as_bytes());

    // Reads still work: the file is what is on disk. The alert is in `_sys` by the next
    // request, which is when the node page would show it.
    let _ = names(&mut node);
    node.refresh().unwrap();
    let alerts = common::audit_rows(&node, "log.replaced");
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["severity"], json!("alert"));
    assert_eq!(alerts[0]["subject"], json!(APP));
    let detail: Value = serde_json::from_str(alerts[0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["app"], json!(APP));

    for _ in 0..2 {
        let refused = node
            .append(
                APP,
                Event::put(
                    "profile",
                    "synthetic-9",
                    json!({ "display_name": "refused" }),
                ),
            )
            .unwrap_err();
        assert!(matches!(refused, Error::LogReplaced { .. }), "{refused}");
        assert_eq!(
            fs::read_to_string(&own).unwrap(),
            theirs,
            "nothing appended"
        );
        let _ = node.refresh_app(APP);
    }
    node.refresh().unwrap();
    assert_eq!(
        common::audit_rows(&node, "log.replaced").len(),
        1,
        "told once"
    );
}

/// `spec/protocol.md §3.1`, `§10.5`: a copy of this node's own file that kept every line
/// this node wrote and grew elsewhere is renamed over it. Nothing this node wrote is
/// missing, so the file is still its history, as a line appended by hand is: the next
/// event goes into that file, after the new lines, and is not lost with the file that
/// was renamed away.
#[test]
fn test_spec_10_5_an_own_log_that_grew_elsewhere_is_continued_and_nothing_is_lost() {
    let (_root, mut node) = node();
    put(&mut node, "synthetic-1", "written here");
    let own = node.paths().app_log(APP, node.id());
    let id = node.id().as_str().to_owned();
    let mut grown = fs::read_to_string(&own).unwrap();
    grown.push_str(&format!(
        "{{\"seq\":2,\"lam\":2,\"ts\":\"2026-12-01T08:00:00.000Z\",\"dev\":\"{id}\",\"app\":\"{APP}\",\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"synthetic-2\",\"d\":{{\"display_name\":\"appended elsewhere\"}}}}\n"
    ));
    deliver(&node, &format!("{id}.jsonl"), grown.as_bytes());

    put(&mut node, "synthetic-3", "written here after");
    let lines = common::log_lines(&own);
    assert_eq!(lines.len(), 3, "the new line is in the file a reader sees");
    assert_eq!(lines[2]["seq"], json!(3));
    assert_eq!(lines[2]["id"], json!("synthetic-3"));
    assert_eq!(names(&mut node).len(), 3);
    node.refresh().unwrap();
    assert!(common::audit_rows(&node, "log.replaced").is_empty());
}

/// `spec/protocol.md §3.1`: a replacement of exactly the same length, whose last line
/// differs from this node's only in its envelope — another row's `id` — before a value
/// long enough to fill the end of the line, is still found, and nothing is appended.
#[test]
fn test_spec_10_5_a_replaced_own_log_of_the_same_length_is_refused() {
    let (_root, mut node) = node();
    let long = "x".repeat(400);
    put(&mut node, "synthetic-1", &long);
    let own = node.paths().app_log(APP, node.id());
    let ours = fs::read_to_string(&own).unwrap();
    let theirs = ours.replace("synthetic-1", "synthetic-9");
    assert_eq!(theirs.len(), ours.len());
    deliver(&node, &format!("{}.jsonl", node.id()), theirs.as_bytes());

    let refused = node
        .append(
            APP,
            Event::put(
                "profile",
                "synthetic-2",
                json!({ "display_name": "refused" }),
            ),
        )
        .unwrap_err();
    assert!(matches!(refused, Error::LogReplaced { .. }), "{refused}");
    assert_eq!(
        fs::read_to_string(&own).unwrap(),
        theirs,
        "nothing appended"
    );
    node.refresh().unwrap();
    assert_eq!(common::audit_rows(&node, "log.replaced").len(), 1);
}

/// `spec/protocol.md §3.1`, `§4.1`: a replacement that ends in the middle of a line cannot
/// be read to its end, and this node's own torn tail stops its reads and writes until the
/// owner acts. The owner is still told that the file was replaced, once.
#[test]
fn test_spec_10_5_a_replaced_own_log_that_ends_mid_line_is_reported() {
    let (_root, mut node) = node();
    put(&mut node, "synthetic-1", "written here");
    put(&mut node, "synthetic-2", "written here too");
    let own = node.paths().app_log(APP, node.id());
    let ours = fs::read(&own).unwrap();
    let torn = &ours[..ours.len() / 2];
    deliver(&node, &format!("{}.jsonl", node.id()), torn);

    for _ in 0..2 {
        assert!(node.query(APP, "SELECT 1", &[]).is_err());
        assert!(
            node.append(
                APP,
                Event::put(
                    "profile",
                    "synthetic-3",
                    json!({ "display_name": "refused" })
                ),
            )
            .is_err()
        );
    }
    assert_eq!(fs::read(&own).unwrap(), torn, "nothing appended");
    node.refresh().unwrap();
    assert_eq!(common::audit_rows(&node, "log.replaced").len(), 1);
}
