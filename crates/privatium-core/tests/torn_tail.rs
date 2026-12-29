// This file is part of Privatium
// crates/privatium-core/tests/torn_tail.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: A node whose own log file ends in an incomplete line starts, serves the whole
//          lines, refuses writes with a message that says what to do and tells the owner
//          (spec/protocol.md §4.1); the owner's confirmed action moves exactly the bytes
//          after the last newline into a file beside the log and writes work again (§3.1).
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
use std::path::{Path, PathBuf};

use common::{audit_rows, hand_append, sys_row, write_lua_app};
use privatium_core::{AppRoot, Error, Event, Node, sys};
use serde_json::json;

/// The app these tests write to.
const APP: &str = "notes";

/// What a write cut short leaves at the end of a file: the first bytes of a line.
const TORN: &str = r#"{"seq":3,"lam":3,"ts":"2026-12-"#;

/// A node with the `notes` app loaded.
fn open(root: &Path) -> Node {
    let mut node = Node::open(root).unwrap();
    let apps = node.paths().apps_dir();
    write_lua_app(
        &apps,
        APP,
        &[(
            "schema.sql",
            "CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);",
        )],
    );
    let report = node.load_apps(&[AppRoot::local(apps)]).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    node
}

/// A node whose `notes` log holds two records and then the start of a third line, and the
/// path of that log. The node is restarted after the tear, as after a power cut.
fn torn_app(root: &Path) -> (Node, PathBuf) {
    let log = {
        let mut node = open(root);
        for id in ["a", "b"] {
            node.append(APP, Event::put("note", id, json!({ "body": "Example" })))
                .unwrap();
        }
        node.paths().app_log(APP, node.id())
    };
    hand_append(&log, TORN, "");
    (open(root), log)
}

/// The notes the app's tables hold, by id.
fn notes(node: &mut Node) -> Vec<String> {
    node.query(APP, "SELECT id FROM note ORDER BY id", &[])
        .unwrap()
        .into_iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Every file in `dir` whose name ends in `.incomplete`.
fn side_files(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".incomplete"))
        .collect();
    found.sort();
    found
}

/// `§4.1` — this node's own app log ends in an incomplete line at start. The app loads
/// and reads its records from the whole lines, a write is refused with a message that
/// says what to do, the file is not changed, and a `log.unfinished` alert names the app.
#[test]
fn test_spec_4_1_an_app_whose_own_log_ends_mid_line_loads_and_refuses_writes() {
    let root = tempfile::tempdir().unwrap();
    let (mut node, log) = torn_app(root.path());
    let before = fs::read(&log).unwrap();

    assert!(node.app(APP).is_some(), "the app loaded");
    let whole = before.iter().rposition(|b| *b == b'\n').unwrap() as u64 + 1;
    assert_eq!(node.app(APP).unwrap().log().unfinished_line(), Some(whole));
    assert_eq!(notes(&mut node), ["a", "b"]);

    let refused = node
        .append(APP, Event::put("note", "c", json!({ "body": "Example" })))
        .unwrap_err();
    assert!(matches!(refused, Error::PartialLine { .. }), "{refused}");
    let message = refused.to_string();
    assert!(message.contains("incomplete line"), "{message}");
    assert!(message.contains("has not changed the file"), "{message}");
    assert!(
        message.contains("choose Set aside the incomplete line on the Apps page")
            || message.contains("the Apps page and choose Set aside the incomplete line"),
        "{message}"
    );
    assert_eq!(fs::read(&log).unwrap(), before, "nothing was written");

    let alerts = audit_rows(&node, sys::KIND_LOG_UNFINISHED);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["severity"], "alert");
    assert_eq!(alerts[0]["subject"], APP);
    let detail: serde_json::Value =
        serde_json::from_str(alerts[0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["offset"], whole);

    // Another read and another refused write tell the owner nothing new.
    assert_eq!(notes(&mut node), ["a", "b"]);
    assert!(node.append(APP, Event::del("note", "a")).is_err());
    assert_eq!(audit_rows(&node, sys::KIND_LOG_UNFINISHED).len(), 1);
}

/// `§4.1` — this node's own `_sys` log ends in an incomplete line at start. The node
/// starts, its tables are read from the whole lines, apps load, and a `_sys` write is
/// refused with a message that names the Space page.
#[test]
fn test_spec_4_1_a_node_whose_own_sys_log_ends_mid_line_starts_and_refuses_writes() {
    let root = tempfile::tempdir().unwrap();
    let (sys_log, id) = {
        let node = open(root.path());
        (
            node.paths().app_log(sys::SLUG, node.id()),
            node.id().as_str().to_owned(),
        )
    };
    hand_append(&sys_log, TORN, "");
    let before = fs::read(&sys_log).unwrap();

    let mut node = open(root.path());
    assert!(node.sys_log().unfinished_line().is_some());
    assert!(
        sys_row(&node, sys::DEVICE, &id).is_some(),
        "the tables hold this node's own row"
    );
    assert!(node.app(APP).is_some(), "the app loaded");
    assert!(notes(&mut node).is_empty());

    let refused = node
        .sys_log_mut()
        .put(sys::SETTING, "ui.date_format", &json!({ "value": "dmy" }))
        .unwrap_err();
    assert!(matches!(refused, Error::PartialLine { .. }), "{refused}");
    assert!(
        refused.to_string().contains("go to the Space page"),
        "{refused}"
    );
    assert_eq!(fs::read(&sys_log).unwrap(), before, "nothing was written");
    // The app's own log is not affected.
    node.append(APP, Event::put("note", "a", json!({ "body": "Example" })))
        .unwrap();
    assert_eq!(notes(&mut node), ["a"]);
}

/// `§3.1`, `§4.1` — the owner's action moves exactly the bytes after the last newline of
/// the app's log into a file beside it that no reader takes for a segment, every whole
/// line stays, and the next write takes the next number. A second request finds nothing
/// to move.
#[test]
fn test_spec_3_1_setting_aside_moves_only_the_bytes_after_the_last_newline() {
    let root = tempfile::tempdir().unwrap();
    let (mut node, log) = torn_app(root.path());
    let before = fs::read(&log).unwrap();
    let whole = before.iter().rposition(|b| *b == b'\n').unwrap() + 1;

    let done = node.set_aside_unfinished_line(APP).unwrap().unwrap();
    assert_eq!(done.bytes, TORN.len() as u64);
    assert_eq!(
        fs::read(&log).unwrap(),
        before[..whole],
        "every whole line stays"
    );
    assert_eq!(fs::read(&done.file).unwrap(), TORN.as_bytes());
    assert_eq!(
        side_files(log.parent().unwrap()),
        std::slice::from_ref(&done.file)
    );
    let reader = privatium_core::log::Reader::open(log.parent().unwrap()).unwrap();
    assert_eq!(reader.segments().len(), 1, "the new file is not a segment");
    assert_eq!(node.app(APP).unwrap().log().unfinished_line(), None);

    let appended = node
        .append(APP, Event::put("note", "c", json!({ "body": "Example" })))
        .unwrap();
    assert_eq!(appended.seq, 3);
    assert_eq!(notes(&mut node), ["a", "b", "c"]);

    assert!(node.set_aside_unfinished_line(APP).unwrap().is_none());
    assert_eq!(side_files(log.parent().unwrap()).len(), 1);
}

/// `§3.1`, `§4.1` — the same action for `_sys` reopens the node's own records to writes.
#[test]
fn test_spec_3_1_setting_aside_the_sys_line_takes_writes_again() {
    let root = tempfile::tempdir().unwrap();
    let sys_log = {
        let node = open(root.path());
        node.paths().app_log(sys::SLUG, node.id())
    };
    hand_append(&sys_log, TORN, "");
    let before = fs::read(&sys_log).unwrap();
    let whole = before.iter().rposition(|b| *b == b'\n').unwrap() + 1;

    let mut node = open(root.path());
    let done = node.set_aside_unfinished_line(sys::SLUG).unwrap().unwrap();
    assert_eq!(fs::read(&sys_log).unwrap(), before[..whole]);
    assert_eq!(fs::read(&done.file).unwrap(), TORN.as_bytes());
    assert_eq!(node.sys_log().unfinished_line(), None);

    node.sys_log_mut()
        .put(sys::SETTING, "ui.date_format", &json!({ "value": "dmy" }))
        .unwrap();
    node.refresh().unwrap();
    assert!(sys_row(&node, sys::SETTING, "ui.date_format").is_some());
}

/// A node with nothing unfinished moves nothing, and an app that is not loaded is named.
#[test]
fn setting_aside_without_an_incomplete_line_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(root.path());
    node.append(APP, Event::put("note", "a", json!({ "body": "Example" })))
        .unwrap();
    let log = node.paths().app_log(APP, node.id());
    let before = fs::read(&log).unwrap();

    assert!(node.set_aside_unfinished_line(APP).unwrap().is_none());
    assert!(node.set_aside_unfinished_line(sys::SLUG).unwrap().is_none());
    assert_eq!(fs::read(&log).unwrap(), before);
    assert!(side_files(log.parent().unwrap()).is_empty());
    assert!(matches!(
        node.set_aside_unfinished_line("missing").unwrap_err(),
        Error::AppNotLoaded { .. }
    ));
}

/// One line of another device's `notes` log.
fn peer_line(dev: &str, seq: u64, id: &str) -> String {
    format!(
        r#"{{"seq":{seq},"lam":{seq},"ts":"{}","dev":"{dev}","app":"{APP}","op":"put","tbl":"note","id":"{id}","d":{{"body":"Example"}}}}"#,
        common::ts_offset_secs(-60)
    )
}

/// `§4.1` — while this node's own app log ends in an incomplete line, another device's
/// lines still arrive and are served, even when the tables were behind the log before
/// they came, and the owner is told about the line no more than once.
#[test]
fn test_spec_4_1_lines_from_another_device_arrive_while_the_own_log_ends_mid_line() {
    let root = tempfile::tempdir().unwrap();
    let (mut node, log) = torn_app(root.path());
    // A file syncer adds a line to a third device's file, so the tables are behind.
    hand_append(
        &log.with_file_name("m3n4p5q6.jsonl"),
        &peer_line("m3n4p5q6", 1, "q1"),
        "\n",
    );
    let line = format!("{}\n", peer_line("k7m2q9xf", 1, "p1"));
    node.receive(APP, "k7m2q9xf", line.as_bytes()).unwrap();
    assert_eq!(notes(&mut node), ["a", "b", "p1", "q1"]);
    assert!(node.app(APP).unwrap().log().unfinished_line().is_some());
    assert_eq!(audit_rows(&node, sys::KIND_LOG_UNFINISHED).len(), 1);
}
