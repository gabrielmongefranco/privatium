// This file is part of Privatium
// crates/privatium-core/tests/unreadable_log.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: A log file of another device that cannot be read is left out of an app until it
//          can be read, and the owner is told once; for _sys the node does not start, and
//          the message says why (spec/protocol.md §10.5).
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

// File modes are how these tests make a file unreadable, and only Unix has them.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use common::{audit_rows, hand_append, ts_offset_secs, write_lua_app};
use privatium_core::{AppRoot, Error, Event, Node, sys};
use serde_json::json;

/// The app these tests write to.
const APP: &str = "notes";

/// The other device whose files these tests add.
const PEER: &str = "k7m2q9xf";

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

/// One line of the other device's `notes` log.
fn peer_line(seq: u64, id: &str) -> String {
    format!(
        r#"{{"seq":{seq},"lam":{seq},"ts":"{}","dev":"{PEER}","app":"{APP}","op":"put","tbl":"note","id":"{id}","d":{{"body":"Example"}}}}"#,
        ts_offset_secs(-60)
    )
}

/// The notes the app's tables hold, by id.
fn notes(node: &mut Node) -> Vec<String> {
    node.query(APP, "SELECT id FROM note ORDER BY id", &[])
        .unwrap()
        .into_iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Make `path` unreadable to this user. Returns `false` when it can still be read, as
/// it can for an administrator account, and then there is nothing to check.
fn make_unreadable(path: &Path) -> bool {
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    fs::File::open(path).is_err()
}

/// Make `path` readable again.
fn make_readable(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// A node whose `notes` log holds one note of its own, and the path of the other
/// device's `notes` log, which holds one note and is not yet unreadable.
fn with_peer(root: &Path) -> PathBuf {
    let mut node = open(root);
    node.append(APP, Event::put("note", "a", json!({ "body": "Example" })))
        .unwrap();
    let peer = node.paths().app_log_dir(APP).join(format!("{PEER}.jsonl"));
    hand_append(&peer, &peer_line(1, "p1"), "\n");
    peer
}

/// `§10.5` — another device's log file of an app that cannot be read is left out: the app
/// loads with this node's own records, takes writes, and the owner is told once, with the
/// device and the file. Once the file can be read, a change to it brings its records in
/// without a restart, and the next start reads it too.
#[test]
fn test_spec_10_5_an_unreadable_app_log_of_another_device_is_left_out_until_it_reads() {
    let root = tempfile::tempdir().unwrap();
    let peer = with_peer(root.path());
    if !make_unreadable(&peer) {
        return;
    }

    let mut node = open(root.path());
    assert!(node.app(APP).is_some(), "the app loaded");
    assert_eq!(notes(&mut node), ["a"]);
    node.append(APP, Event::put("note", "b", json!({ "body": "Example" })))
        .unwrap();
    assert_eq!(notes(&mut node), ["a", "b"]);

    let warnings = audit_rows(&node, sys::KIND_LOG_UNREADABLE);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["severity"], "warn");
    assert_eq!(warnings[0]["subject"], APP);
    let detail: serde_json::Value =
        serde_json::from_str(warnings[0]["detail"].as_str().unwrap()).unwrap();
    assert_eq!(detail["device"], PEER);
    assert_eq!(detail["segment"], format!("{PEER}.jsonl"));

    // The file can be read again, and the other device's next line arrives.
    make_readable(&peer);
    hand_append(&peer, &peer_line(2, "p2"), "\n");
    assert_eq!(notes(&mut node), ["a", "b", "p1", "p2"]);
    assert_eq!(audit_rows(&node, sys::KIND_LOG_UNREADABLE).len(), 1);
    drop(node);

    let mut node = open(root.path());
    assert_eq!(notes(&mut node), ["a", "b", "p1", "p2"]);
    assert_eq!(audit_rows(&node, sys::KIND_LOG_UNREADABLE).len(), 1);
}

/// `§10.5` — a file left out because it could not be read is not counted as read: once it
/// can be read, the next start builds the tables with its records, although its length
/// did not change.
#[test]
fn test_spec_10_5_an_unreadable_app_log_is_read_at_the_next_start() {
    let root = tempfile::tempdir().unwrap();
    let peer = with_peer(root.path());
    if !make_unreadable(&peer) {
        return;
    }
    {
        let mut node = open(root.path());
        assert_eq!(notes(&mut node), ["a"]);
        // Another read while it stays unreadable reports nothing new.
        assert_eq!(notes(&mut node), ["a"]);
        assert_eq!(audit_rows(&node, sys::KIND_LOG_UNREADABLE).len(), 1);
    }
    make_readable(&peer);

    let mut node = open(root.path());
    assert_eq!(notes(&mut node), ["a", "p1"]);
}

/// `§10.5` — another device's `_sys` log file that cannot be read stops the start, and
/// the message names the file, says why Privatium does not start without it, and what to
/// do. The node starts again once the file can be read.
#[test]
fn test_spec_10_5_an_unreadable_sys_log_of_another_device_stops_the_start() {
    let root = tempfile::tempdir().unwrap();
    let peer = {
        let node = Node::open(root.path()).unwrap();
        node.paths()
            .app_log_dir(sys::SLUG)
            .join(format!("{PEER}.jsonl"))
    };
    hand_append(&peer, "{}", "\n");
    if !make_unreadable(&peer) {
        return;
    }

    let error = Node::open(root.path()).unwrap_err();
    make_readable(&peer);
    assert!(
        matches!(error, Error::ForeignUnreadable { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains(&format!("{PEER}.jsonl")), "{message}");
    assert!(message.contains("removed from your space"), "{message}");
    assert!(message.contains("file sync program"), "{message}");
    assert!(message.contains("Then try again"), "{message}");

    Node::open(root.path()).unwrap();
}
