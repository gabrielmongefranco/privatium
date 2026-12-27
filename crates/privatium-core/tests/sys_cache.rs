// This file is part of Privatium
// crates/privatium-core/tests/sys_cache.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-27
// Last Modified: 2026-12-27
// Summary: How the node keeps the `_sys` tables level with the `_sys` log: its own writes
//          applied to the tables one by one with the same result as the replay of
//          spec/protocol.md §4.5, and a rebuild whenever anything else moved (§10.5), after
//          which the node's next `_sys` event ranks past every line that arrived (§4.3).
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

use common::{
    commits_so_far, deliver_file, hand_append, replayed_sys_digests, sys_digests, sys_lines,
    sys_row, ts_offset_secs,
};
use privatium_core::{Node, sys};
use serde_json::{Value, json};

/// A device ID no node in these tests owns, in the form `spec/protocol.md §2.1` gives one:
/// the ID of a node opened in a data root of its own and closed again.
fn foreign_dev() -> String {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    node.id().as_str().to_owned()
}

/// One `_sys` put line as another device would have written it (`spec/protocol.md §4.1`).
fn sys_put(seq: u64, lam: u64, ts: &str, dev: &str, tbl: &str, id: &str, d: &Value) -> String {
    format!(
        r#"{{"seq":{seq},"lam":{lam},"ts":"{ts}","dev":"{dev}","app":"_sys","op":"put","tbl":"{tbl}","id":"{id}","d":{d}}}"#
    )
}

/// A `sys_setting` row (`spec/data-dictionary.md §3.6`).
fn setting(value: &str) -> Value {
    json!({ "value": value, "updated_at": "2026-09-06T10:00:00.000Z" })
}

/// The value of one `sys_setting` row in the node's `_sys` tables, as they stand.
fn setting_value(node: &Node, key: &str) -> Option<String> {
    sys_row(node, sys::SETTING, key).map(|row| row["value"].as_str().unwrap().to_owned())
}

/// Deliver `lines` as `dev`'s whole `_sys` segment in `node`'s log folder, as a file
/// syncer would (`spec/protocol.md §10.5`).
fn deliver_sys(node: &Node, dev: &str, lines: &[String]) {
    let mut bytes = String::new();
    for line in lines {
        bytes.push_str(line);
        bytes.push('\n');
    }
    deliver_file(
        &node.paths().app_log_dir(sys::SLUG),
        &format!("{dev}.jsonl"),
        bytes.as_bytes(),
    );
}

/// Put a row into `sys_setting` that no log line stands behind. A rebuild drops the table
/// and builds it again from the log, so the row is gone after one and still there after
/// anything else.
fn mark(node: &Node) {
    node.store()
        .conn()
        .execute(
            "INSERT INTO sys_setting (id, value, updated_at) \
             VALUES ('marker', 'not in any log', '2026-09-06T10:00:00.000Z')",
            [],
        )
        .unwrap();
}

/// Whether the row [`mark`] put is still in the tables.
fn has_marker(node: &Node) -> bool {
    setting_value(node, "marker").as_deref() == Some("not in any log")
}

/// The `lam` of the last line this node wrote to its own `_sys` log.
fn last_own_lam(node: &Node) -> u64 {
    sys_lines(node).last().unwrap()["lam"].as_u64().unwrap()
}

/// `spec/protocol.md §4.5` — "An implementation that applies events one at a time instead
/// of replaying ... MUST give the same result as the replay."
///
/// What the node writes to its own `_sys` log reaches the `_sys` tables without a
/// rebuild: a row no log holds is still there, the restore record is the one from before,
/// and several writes followed by one refresh cost one commit. The tables are then the
/// ones the full replay of the same log builds.
#[test]
fn test_spec_4_5_own_sys_writes_are_applied_without_a_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    assert!(!node.refresh().unwrap(), "a node just opened is current");
    let replayed_before = replayed_sys_digests(&node);
    assert_eq!(sys_digests(node.store().conn()), replayed_before);

    mark(&node);
    let record = node.store().restore_record().cloned();
    let commits = commits_so_far(node.store().path());

    for (key, value) in [("one", "1"), ("two", "2"), ("one", "11"), ("three", "3")] {
        node.sys_log_mut()
            .put(sys::SETTING, key, &setting(value))
            .unwrap();
    }
    node.sys_log_mut().del(sys::SETTING, "two").unwrap();

    assert!(node.refresh().unwrap(), "the tables changed");
    assert_eq!(setting_value(&node, "one").as_deref(), Some("11"));
    assert_eq!(setting_value(&node, "two"), None);
    assert_eq!(setting_value(&node, "three").as_deref(), Some("3"));
    assert!(has_marker(&node), "the tables were not rebuilt");
    assert_eq!(node.store().restore_record().cloned(), record);
    assert_eq!(
        commits_so_far(node.store().path()),
        commits + 1,
        "five own events and one refresh are one commit"
    );

    assert!(!node.refresh().unwrap(), "nothing more to apply");
    assert_eq!(commits_so_far(node.store().path()), commits + 1);

    // Without the marker, the tables are the replay's.
    node.store()
        .conn()
        .execute("DELETE FROM sys_setting WHERE id = 'marker'", [])
        .unwrap();
    let replayed = replayed_sys_digests(&node);
    assert_ne!(replayed, replayed_before);
    assert_eq!(sys_digests(node.store().conn()), replayed);
}

/// A put, a tombstone and a batch appended through [`Node::sys_log_mut`] are each in the
/// tables after the next [`Node::refresh`].
#[test]
fn a_write_through_the_public_sys_log_is_in_the_tables_after_the_next_refresh() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("1111")
    );

    node.sys_log_mut()
        .del(sys::SETTING, "api.max_body")
        .unwrap();
    assert!(node.refresh().unwrap());
    assert_eq!(setting_value(&node, "api.max_body"), None);

    node.sys_log_mut()
        .batch(|batch| {
            batch.put(sys::SETTING, "one", &setting("1"))?;
            batch.put(sys::SETTING, "two", &setting("2"))?;
            Ok(())
        })
        .unwrap();
    assert!(node.refresh().unwrap());
    assert_eq!(setting_value(&node, "one").as_deref(), Some("1"));
    assert_eq!(setting_value(&node, "two").as_deref(), Some("2"));
    assert!(!node.refresh().unwrap());
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// `spec/protocol.md §10.5` — "A node MUST notice a segment that another program created,
/// grew or replaced under `data/`, and re-materialize."
///
/// Another device's `_sys` segment appears, and later grows while this node has an
/// unapplied write of its own. Each time the tables are rebuilt from every segment, so
/// the other device's rows are in them beside the node's own.
#[test]
fn test_spec_10_5_a_foreign_sys_segment_that_appears_or_grows_is_rebuilt_from() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let other = foreign_dev();
    let ts = ts_offset_secs(-60);
    let first = sys_put(1, 1, &ts, &other, sys::SETTING, "theirs.one", &setting("1"));
    let second = sys_put(2, 2, &ts, &other, sys::SETTING, "theirs.two", &setting("2"));

    mark(&node);
    deliver_sys(&node, &other, std::slice::from_ref(&first));
    assert!(node.refresh().unwrap(), "the new segment is noticed");
    assert!(!has_marker(&node), "the tables were rebuilt");
    assert_eq!(setting_value(&node, "theirs.one").as_deref(), Some("1"));

    mark(&node);
    node.sys_log_mut()
        .put(sys::SETTING, "mine", &setting("3"))
        .unwrap();
    deliver_sys(&node, &other, &[first, second]);
    assert!(node.refresh().unwrap(), "the grown segment is noticed");
    assert!(
        !has_marker(&node),
        "a foreign segment that grew beside an own write is a rebuild"
    );
    assert_eq!(setting_value(&node, "theirs.one").as_deref(), Some("1"));
    assert_eq!(setting_value(&node, "theirs.two").as_deref(), Some("2"));
    assert_eq!(setting_value(&node, "mine").as_deref(), Some("3"));
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// `spec/protocol.md §4.5` — "It MUST compare each event's `(lam, ts, dev)` against the
/// current winner of its row and apply the event only when it ranks later, for a `del`
/// as for a `put`."
///
/// A line in the node's own `_sys` file that ranks below what another device wrote to the
/// same row is applied in place and changes nothing: neither its put nor its tombstone
/// replaces the winner.
#[test]
fn test_spec_4_5_an_own_sys_event_ranking_below_the_winner_does_not_overwrite_it() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let own = node.id().as_str().to_owned();
    let other = foreign_dev();
    let ts = ts_offset_secs(-60);
    deliver_sys(
        &node,
        &other,
        &[sys_put(
            1,
            1000,
            &ts,
            &other,
            sys::SETTING,
            "api.max_body",
            &setting("1111"),
        )],
    );
    assert!(node.refresh().unwrap());
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("1111")
    );

    // Two lines in the node's own file with a `lam` far below the winner's, appended the
    // way `apps/hello/README.md` appends one.
    mark(&node);
    let own_file = node.paths().app_log(sys::SLUG, node.id());
    let seq = sys_lines(&node).last().unwrap()["seq"].as_u64().unwrap();
    hand_append(
        &own_file,
        &sys_put(
            seq + 1,
            2,
            &ts,
            &own,
            sys::SETTING,
            "api.max_body",
            &setting("2222"),
        ),
        "\n",
    );
    hand_append(
        &own_file,
        &format!(
            r#"{{"seq":{},"lam":3,"ts":"{ts}","dev":"{own}","app":"_sys","op":"del","tbl":"sys_setting","id":"api.max_body"}}"#,
            seq + 2
        ),
        "\n",
    );
    node.refresh().unwrap();
    assert!(has_marker(&node), "the own lines were applied in place");
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("1111"),
        "the later-ranked event of the other device is still the row"
    );
    node.store()
        .conn()
        .execute("DELETE FROM sys_setting WHERE id = 'marker'", [])
        .unwrap();
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// `spec/protocol.md §10.5` — "A node MUST notice a segment that another program created,
/// grew or replaced under `data/`, and re-materialize."
///
/// Another program puts a longer file in place of the node's own `_sys` file: the same
/// lines with the last one changed, and one more after it. Going by lengths the file only
/// grew, and the added bytes begin on a line boundary. The tables are rebuilt from the
/// whole file all the same, so the changed line is in them and not only the added one.
#[test]
fn test_spec_10_5_an_own_sys_file_replaced_by_a_longer_one_is_rebuilt_from() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let own = node.id().as_str().to_owned();
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());
    mark(&node);

    let held = fs::read_to_string(node.paths().app_log(sys::SLUG, node.id())).unwrap();
    let last = sys_lines(&node).pop().unwrap();
    assert_eq!(held.matches("\"1111\"").count(), 1);
    // The same length up to here, so the tables' line boundary is one in this file too.
    let mut replacement = held.replace("\"1111\"", "\"9999\"");
    replacement.push_str(&sys_put(
        last["seq"].as_u64().unwrap() + 1,
        last["lam"].as_u64().unwrap() + 1,
        &ts_offset_secs(-60),
        &own,
        sys::SETTING,
        "added",
        &setting("1"),
    ));
    replacement.push('\n');
    deliver_file(
        &node.paths().app_log_dir(sys::SLUG),
        &format!("{own}.jsonl"),
        replacement.as_bytes(),
    );

    assert!(node.refresh().unwrap(), "the replaced file is noticed");
    assert!(!has_marker(&node), "the tables were rebuilt");
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("9999"),
        "the line that changed below the old length is read"
    );
    assert_eq!(setting_value(&node, "added").as_deref(), Some("1"));
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// `spec/protocol.md §4.3`: `lam = max(lam_local, lam_max_seen) + 1` on write. A `_sys`
/// segment another device wrote arrives by file copy (`§10.5`) carrying a `lam` far past
/// this node's own. The next event this node writes to the same row takes a `lam` past
/// it, so the node's write is the row's winner (`§4.5`) and not lost behind the copy.
#[test]
fn test_spec_4_3_an_own_sys_event_ranks_after_a_foreign_sys_segment_that_arrived_by_file() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let other = foreign_dev();
    let ts = ts_offset_secs(-60);
    deliver_sys(
        &node,
        &other,
        &[sys_put(
            1,
            1000,
            &ts,
            &other,
            sys::SETTING,
            "api.max_body",
            &setting("1111"),
        )],
    );
    assert!(node.refresh().unwrap(), "the copied segment is noticed");
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("1111"),
        "the other device's row is in the tables"
    );

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    node.refresh().unwrap();
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("2222"),
        "the node's own later write is the row; it took lam {} and the copied event has lam 1000",
        last_own_lam(&node)
    );
    assert!(last_own_lam(&node) > 1000);
}

/// A file put in place of the node's own `_sys` file that ends in the middle of a line
/// cannot be read to its end (`spec/protocol.md §3.1`, `§4.1`). The check fails each time
/// it is made, and the node appends nothing to a file it did not write.
#[test]
fn a_replaced_own_sys_file_that_ends_mid_line_fails_the_refresh_and_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let own = node.paths().app_log(sys::SLUG, node.id());
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());

    let ours = fs::read(&own).unwrap();
    let torn = &ours[..ours.len() - 10];
    deliver_file(
        &node.paths().app_log_dir(sys::SLUG),
        &format!("{}.jsonl", node.id()),
        torn,
    );

    for _ in 0..2 {
        let error = node.refresh().unwrap_err();
        assert!(
            matches!(error, privatium_core::Error::PartialLine { .. }),
            "{error}"
        );
    }
    assert_eq!(fs::read(&own).unwrap(), torn, "nothing appended");
}
