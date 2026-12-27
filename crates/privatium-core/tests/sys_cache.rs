// This file is part of Privatium
// crates/privatium-core/tests/sys_cache.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-27
// Last Modified: 2026-12-27
// Summary: How the node keeps the `_sys` tables level with the `_sys` log: its own writes
//          applied to the tables one by one with the same result as the replay of
//          spec/protocol.md §4.5, and a rebuild whenever anything else moved (§10.5). After
//          a line that another program put on disk, in another device's file or the node's
//          own, the node's next `_sys` event takes the next `seq` (§4.1) and ranks past
//          every line that arrived (§4.3). Also the restore facts behind `v_health`
//          (spec/data-dictionary.md §4), which are written to the `_sys` cache only when
//          they changed, and the view itself, which every open puts in place. A write to
//          the cache that cannot commit past a reader fails without holding the file.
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
use privatium_core::store::Tier;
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

/// Append one `sys_setting` put to the node's own `_sys` file the way
/// `apps/hello/README.md` appends a line with `echo >>`: the next `seq` in the file and
/// the `lam` and `ts` given. Returns the `seq` the line took.
fn hand_append_own_setting(node: &Node, lam: u64, ts: &str, key: &str, value: &str) -> u64 {
    let own = node.id().as_str().to_owned();
    let seq = sys_lines(node).last().unwrap()["seq"].as_u64().unwrap() + 1;
    hand_append(
        &node.paths().app_log(sys::SLUG, node.id()),
        &sys_put(seq, lam, ts, &own, sys::SETTING, key, &setting(value)),
        "\n",
    );
    seq
}

/// Every `seq` in the node's own `_sys` file, in file order.
fn own_sys_seqs(node: &Node) -> Vec<u64> {
    sys_lines(node)
        .iter()
        .map(|line| line["seq"].as_u64().unwrap())
        .collect()
}

/// `spec/protocol.md §4.1` — "A **writer** MUST emit it gapless", and a `seq` the file
/// already holds is never written a second time.
///
/// A line appended by hand to the node's own `_sys` file while the node runs holds the
/// next `seq`. After the refresh that applies it, the node's next `_sys` event takes the
/// `seq` after it, so the file holds every `seq` once.
#[test]
fn test_spec_4_1_an_own_sys_event_takes_the_seq_after_a_line_appended_by_hand() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());

    mark(&node);
    let by_hand =
        hand_append_own_setting(&node, 1000, &ts_offset_secs(-60), "api.max_body", "5555");
    assert!(node.refresh().unwrap());
    assert!(has_marker(&node), "the line was applied in place");
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("5555")
    );

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    assert_eq!(
        own_sys_seqs(&node),
        (1..=by_hand + 1).collect::<Vec<u64>>(),
        "every seq once, the node's own after the one written by hand"
    );
}

/// `spec/protocol.md §4.1`, as the test above, for a line that cannot be applied in
/// place. The line appended by hand is stamped past the `§4.4` horizon, so the tables are
/// rebuilt and the line is audited as rejected. The audit row and the node's next `_sys`
/// event take the two `seq` values after it.
#[test]
fn test_spec_4_1_an_own_sys_event_takes_the_seq_after_a_hand_appended_line_that_is_rebuilt_from() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    assert!(!node.refresh().unwrap());

    mark(&node);
    let by_hand = hand_append_own_setting(
        &node,
        1000,
        &ts_offset_secs(3 * 24 * 60 * 60),
        "api.max_body",
        "5555",
    );
    assert!(node.refresh().unwrap());
    assert!(!has_marker(&node), "the tables were rebuilt");
    assert_eq!(setting_value(&node, "api.max_body"), None);
    assert_eq!(
        common::audit_rows(&node, sys::KIND_EVENT_REJECTED).len(),
        1,
        "the line past the horizon is reported"
    );

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    assert_eq!(
        own_sys_seqs(&node),
        (1..=by_hand + 2).collect::<Vec<u64>>(),
        "every seq once: the line by hand, its audit row, the node's own put"
    );
    node.refresh().unwrap();
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("2222")
    );
}

/// `spec/protocol.md §4.3`: `lam = max(lam_local, lam_max_seen) + 1` on write. A line
/// appended by hand to the node's own `_sys` file carries a `lam` far past the node's
/// counter. The next event the node writes to the same row takes a `lam` past it, so the
/// node's later write is the row's winner (`§4.5`).
#[test]
fn test_spec_4_3_an_own_sys_event_ranks_after_a_line_appended_by_hand_to_the_own_sys_file() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());

    hand_append_own_setting(&node, 1000, &ts_offset_secs(-60), "api.max_body", "5555");
    assert!(node.refresh().unwrap());
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("5555")
    );

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    node.refresh().unwrap();
    assert!(
        last_own_lam(&node) > 1000,
        "the node's event took lam {} and the line by hand has lam 1000",
        last_own_lam(&node)
    );
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("2222"),
        "the node's own later write is the row"
    );
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// `spec/protocol.md §4.3`, as the test above, when the node wrote an event of its own
/// between the line appended by hand and the refresh. The file then ends with the node's
/// own write, and the line by hand sits before it. The node's next event still takes a
/// `lam` past the line by hand.
#[test]
fn test_spec_4_3_an_own_sys_event_ranks_after_a_hand_appended_line_an_own_write_followed() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    assert!(!node.refresh().unwrap());

    hand_append_own_setting(&node, 1000, &ts_offset_secs(-60), "api.max_body", "5555");
    node.sys_log_mut()
        .put(sys::SETTING, "unrelated", &setting("1"))
        .unwrap();
    assert!(node.refresh().unwrap());
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("5555")
    );

    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    node.refresh().unwrap();
    assert!(
        last_own_lam(&node) > 1000,
        "the node's event took lam {} and the line by hand has lam 1000",
        last_own_lam(&node)
    );
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("2222"),
        "the node's own later write is the row"
    );
}

/// `spec/protocol.md §10.5` — "A node MUST notice a segment that another program created,
/// grew or replaced under `data/`, and re-materialize."
///
/// Another program puts a longer file in place of the node's own `_sys` file, and the
/// scan of that file finds something the node would write an audit row for: a last line
/// stamped ahead of the node's clock, a line past the `§4.4` horizon, a batch that
/// reached the disk short (`§4.1`). The node appends nothing to a file it did not write
/// (`§3.1`), so the row cannot be written. The tables are rebuilt from the file all the
/// same, on the first check, and the next check finds them current.
#[test]
fn test_spec_10_5_a_replaced_own_sys_file_the_node_cannot_audit_is_rebuilt_from() {
    // What the added line is, its `ts` as seconds from now, whether it announces a batch
    // of three, and whether the replay materializes it.
    let cases = [
        ("a last line ahead of the clock", 600, false, true),
        ("a line past the horizon", 3 * 24 * 60 * 60, false, false),
        ("a short batch", -60, true, false),
    ];
    for (case, offset_secs, short_batch, materialized) in cases {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let own = node.id().as_str().to_owned();
        let own_file = node.paths().app_log(sys::SLUG, node.id());
        node.sys_log_mut()
            .put(sys::SETTING, "api.max_body", &setting("1111"))
            .unwrap();
        assert!(node.refresh().unwrap(), "{case}");
        mark(&node);

        let held = fs::read_to_string(&own_file).unwrap();
        let last = sys_lines(&node).pop().unwrap();
        assert_eq!(held.matches("\"1111\"").count(), 1, "{case}");
        let mut added = sys_put(
            last["seq"].as_u64().unwrap() + 1,
            last["lam"].as_u64().unwrap() + 1,
            &ts_offset_secs(offset_secs),
            &own,
            sys::SETTING,
            "added",
            &setting("1"),
        );
        if short_batch {
            added = added.replacen('{', r#"{"batch":3,"#, 1);
        }
        let replacement = format!("{}{added}\n", held.replace("\"1111\"", "\"9999\""));
        deliver_file(
            &node.paths().app_log_dir(sys::SLUG),
            &format!("{own}.jsonl"),
            replacement.as_bytes(),
        );

        let first = node.refresh().map_err(|error| error.to_string());
        assert_eq!(first, Ok(true), "{case}: the replaced file is noticed");
        assert!(!has_marker(&node), "{case}: the tables were rebuilt");
        assert_eq!(
            setting_value(&node, "api.max_body").as_deref(),
            Some("9999"),
            "{case}: the line that changed below the old length is read"
        );
        assert_eq!(
            setting_value(&node, "added").is_some(),
            materialized,
            "{case}"
        );
        assert_eq!(
            sys_digests(node.store().conn()),
            replayed_sys_digests(&node),
            "{case}"
        );
        let second = node.refresh().map_err(|error| error.to_string());
        assert_eq!(second, Ok(false), "{case}: the tables are current");
        assert_eq!(
            fs::read_to_string(&own_file).unwrap(),
            replacement,
            "{case}: nothing appended to the replaced file"
        );
    }
}

/// `spec/protocol.md §10.5` — "A node MUST notice a segment that another program created,
/// grew or replaced under `data/`, and re-materialize", and a torn tail is read to its
/// last whole line.
///
/// The node's own `_sys` file ends in a line that was never finished; the file was not
/// replaced. The tables are rebuilt from every whole line, and when another device's
/// `_sys` segment then arrives by file copy they are rebuilt again with its rows. Each
/// check succeeds, and the node appends nothing after the unfinished line.
#[test]
fn test_spec_10_5_a_foreign_sys_segment_is_rebuilt_from_while_the_own_sys_file_ends_mid_line() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let own_file = node.paths().app_log(sys::SLUG, node.id());
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());

    hand_append(&own_file, r#"{"seq":999,"lam":9"#, "");
    let torn = fs::read(&own_file).unwrap();
    let first = node.refresh().map_err(|error| error.to_string());
    assert_eq!(first, Ok(true), "the longer file is noticed");
    let again = node.refresh().map_err(|error| error.to_string());
    assert_eq!(again, Ok(false), "and the tables are then current");

    let other = foreign_dev();
    deliver_sys(
        &node,
        &other,
        &[sys_put(
            1,
            1000,
            &ts_offset_secs(-60),
            &other,
            sys::SETTING,
            "theirs",
            &setting("1"),
        )],
    );
    let arrived = node.refresh().map_err(|error| error.to_string());
    assert_eq!(arrived, Ok(true), "the copied segment is noticed");
    assert_eq!(setting_value(&node, "theirs").as_deref(), Some("1"));
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("1111")
    );
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
    let after = node.refresh().map_err(|error| error.to_string());
    assert_eq!(after, Ok(false), "and the tables are then current");
    assert_eq!(
        fs::read(&own_file).unwrap(),
        torn,
        "nothing appended after the unfinished line"
    );
}

/// The node's own `_sys` file ends in the first half of a line, as a copy made while a
/// line was being appended by hand leaves it, and the file was not replaced. An append
/// now would land after the unfinished line and be lost with it, so the node refuses to
/// write to `_sys` and leaves the file as it is (`spec/protocol.md §3.1`, `§4.1`). When
/// the rest of the line arrives, the node's next event takes the `seq` after it.
#[test]
fn an_own_sys_file_that_ends_mid_line_takes_no_append_until_the_line_is_whole() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let own = node.id().as_str().to_owned();
    let own_file = node.paths().app_log(sys::SLUG, node.id());
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("1111"))
        .unwrap();
    assert!(node.refresh().unwrap());

    let last = sys_lines(&node).pop().unwrap();
    let by_hand = last["seq"].as_u64().unwrap() + 1;
    let line = sys_put(
        by_hand,
        last["lam"].as_u64().unwrap() + 1,
        &ts_offset_secs(-60),
        &own,
        sys::SETTING,
        "by_hand",
        &setting("7"),
    );
    let (first_half, second_half) = line.split_at(line.len() / 2);
    hand_append(&own_file, first_half, "");
    let torn = fs::read(&own_file).unwrap();
    assert!(node.refresh().unwrap());

    let refused = node
        .sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap_err();
    assert!(
        matches!(refused, privatium_core::Error::PartialLine { .. }),
        "{refused}"
    );
    assert_eq!(
        fs::read(&own_file).unwrap(),
        torn,
        "nothing appended after the unfinished line"
    );

    hand_append(&own_file, second_half, "\n");
    node.sys_log_mut()
        .put(sys::SETTING, "api.max_body", &setting("2222"))
        .unwrap();
    assert_eq!(
        own_sys_seqs(&node),
        (1..=by_hand + 1).collect::<Vec<u64>>(),
        "every seq once, the node's own after the line finished by hand"
    );
    assert!(node.refresh().unwrap());
    assert_eq!(setting_value(&node, "by_hand").as_deref(), Some("7"));
    assert_eq!(
        setting_value(&node, "api.max_body").as_deref(),
        Some("2222")
    );
    assert_eq!(
        sys_digests(node.store().conn()),
        replayed_sys_digests(&node)
    );
}

/// One app's row in `v_health` (`spec/data-dictionary.md §4`): the restore tier, the
/// snapshot, when the tables were built and the log size.
fn health_row(node: &Node, app: &str) -> Option<(i64, Option<String>, String, i64)> {
    node.store()
        .conn()
        .query_row(
            "SELECT restore_tier, snapshot_id, restored_at, log_bytes FROM v_health WHERE app_id = ?",
            [app],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()
}

/// An app's restore facts are written again after every range it receives and after
/// every catch-up. Facts that did not change are not written: the `_sys` cache file takes
/// no commit. Facts that changed, and an app's first row, take exactly one, and
/// `v_health` shows them.
#[test]
fn note_health_commits_nothing_for_an_unchanged_row_and_once_for_a_changed_one() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let at = "2026-09-06T10:00:00.000Z";
    let note = |tier: Tier, snapshot: Option<&str>, at: &str, bytes: u64| {
        node.store()
            .note_health("hello", tier, snapshot, at, bytes)
            .unwrap();
    };
    assert_eq!(health_row(&node, "hello"), None);

    let commits = commits_so_far(node.store().path());
    note(Tier::Replay, None, at, 100);
    assert_eq!(
        commits_so_far(node.store().path()),
        commits + 1,
        "an app's first row is one commit"
    );
    assert_eq!(
        health_row(&node, "hello"),
        Some((3, None, at.to_owned(), 100))
    );

    for _ in 0..3 {
        note(Tier::Replay, None, at, 100);
    }
    assert_eq!(
        commits_so_far(node.store().path()),
        commits + 1,
        "the same facts again wrote to the _sys cache"
    );

    // Each field by itself is a change, the NULL snapshot included.
    let later = "2026-09-07T10:00:00.000Z";
    let snapshot = Some("01JSYNTHETICSNAPSHOT000000");
    for (step, (tier, snapshot, at, bytes)) in [
        (Tier::Replay, None, at, 250),
        (Tier::Replay, None, later, 250),
        (Tier::Csv, None, later, 250),
        (Tier::Csv, snapshot, later, 250),
        (Tier::Csv, None, later, 250),
    ]
    .into_iter()
    .enumerate()
    {
        note(tier, snapshot, at, bytes);
        note(tier, snapshot, at, bytes);
        assert_eq!(
            commits_so_far(node.store().path()),
            commits + 2 + u32::try_from(step).unwrap(),
            "one commit for the changed row, none for its repeat"
        );
        assert_eq!(
            health_row(&node, "hello"),
            Some((
                i64::from(tier.as_u8()),
                snapshot.map(str::to_owned),
                at.to_owned(),
                i64::try_from(bytes).unwrap()
            ))
        );
    }

    // Another app's row is its own.
    assert_eq!(health_row(&node, "_sys").map(|row| row.0), Some(3));
}

/// A `_sys` cache file written by an earlier build can hold a `v_health` with other
/// columns, or none, and no table of peers. Opening the node puts the current view and
/// its tables in place without rebuilding anything else, and the restore facts written
/// afterwards leave the view as it is.
#[test]
fn opening_a_node_replaces_an_older_v_health_in_the_sys_cache() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let cache = node.store().path().to_owned();
    mark(&node);
    drop(node);

    for older in [
        "DROP VIEW v_health; DROP TABLE pv_peer;
         CREATE VIEW v_health AS SELECT app_id, restore_tier FROM pv_health;",
        "DROP VIEW v_health; DROP TABLE pv_peer; DROP TABLE pv_health;",
    ] {
        let conn = rusqlite::Connection::open(&cache).unwrap();
        conn.execute_batch(older).unwrap();
        drop(conn);

        let node = Node::open(root.path()).unwrap();
        assert!(has_marker(&node), "the tables were not rebuilt");
        let read = || {
            node.store()
                .conn()
                .query_row(
                    "SELECT restore_tier, unsynced_peers FROM v_health WHERE app_id = '_sys'",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
                )
                .unwrap()
        };
        assert_eq!(read(), (3, None));
        node.store()
            .note_health("hello", Tier::Replay, None, "2026-09-06T10:00:00.000Z", 1)
            .unwrap();
        assert_eq!(read(), (3, None));
        assert_eq!(health_row(&node, "hello").map(|row| row.3), Some(1));
    }
}

/// Opening a node whose `_sys` cache is level with the log writes to the cache file
/// once: the peers the last process observed are cleared and `v_health` is put in place
/// together, and the restore facts of `_sys`, which did not change, are not written.
#[test]
fn reopening_a_node_with_a_current_sys_cache_commits_once() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let cache = node.store().path().to_owned();
    let facts = health_row(&node, "_sys");
    assert!(facts.is_some());
    mark(&node);
    drop(node);

    let commits = commits_so_far(&cache);
    let node = Node::open(root.path()).unwrap();
    assert!(has_marker(&node), "the tables were not rebuilt");
    assert_eq!(health_row(&node, "_sys"), facts);
    assert_eq!(commits_so_far(&cache), commits + 1);
}

/// A write to the `_sys` cache that cannot commit, because another connection is reading
/// the file for longer than the node waits, fails by itself. The node's connection is
/// left outside any transaction, so once the reader is gone the same write goes through,
/// the node's own `_sys` writes and a rebuild of the `_sys` tables still work, and
/// another connection can read the file again.
#[test]
fn a_sys_cache_write_that_cannot_commit_past_a_reader_fails_alone() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let cache = node.store().path().to_owned();
    let at = "2026-09-06T10:00:00.000Z";
    // The node waits seconds for a reader; the test does not need to.
    node.store()
        .conn()
        .busy_timeout(std::time::Duration::from_millis(50))
        .unwrap();

    let reader = rusqlite::Connection::open(&cache).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM sys_node", [], |row| row.get(0))
        .unwrap();
    assert!(
        node.store()
            .note_health("hello", Tier::Replay, None, at, 1)
            .is_err(),
        "the write cannot commit while the reader holds the file"
    );
    assert!(
        node.store().conn().is_autocommit(),
        "the failed commit left a transaction open on the _sys connection"
    );
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);

    assert_eq!(health_row(&node, "hello"), None, "nothing of it stayed");
    node.store()
        .note_health("hello", Tier::Replay, None, at, 1)
        .unwrap();
    assert_eq!(health_row(&node, "hello").map(|row| row.3), Some(1));

    node.sys_log_mut()
        .put(sys::SETTING, "one", &setting("1"))
        .unwrap();
    node.refresh().unwrap();
    node.restore(sys::SLUG).unwrap();

    let outsider = rusqlite::Connection::open(&cache).unwrap();
    outsider
        .busy_timeout(std::time::Duration::from_millis(50))
        .unwrap();
    let rows: i64 = outsider
        .query_row(
            "SELECT count(*) FROM pv_health WHERE app_id = 'hello'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
}
