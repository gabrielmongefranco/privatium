// This file is part of Privatium
// crates/privatium-core/tests/store.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: Materialization against spec/protocol.md §4.5 and §4.6 — last-write-wins at row granularity,
//          tombstones, the §4.4 horizon, the §2.1 encodings, a cache that can be deleted, a
//          log anyone may append to by hand, and the §2.5 property that the incremental apply,
//          the full replay, and a restore from a snapshot all agree, and the catch-up that
//          applies this device's own appended lines in place or rebuilds when it cannot.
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

// AGENTS.md, Style: unwrap() is permitted in tests, and a test that hides a failure
// behind `?` is worse than one that panics with a line number.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    APP, Fixture, HELLO_DDL, TYPED_DDL, commits_so_far, event, flip_byte, hand_append,
    ts_offset_secs,
};
use privatium_core::Node;
use privatium_core::local::State;
use privatium_core::log::{AppLog, Durability};
use privatium_core::store::{self, Rank, Refreshed, Schema, Store, Tier};

// ---------------------------------------------------------------------------------------
// §4.5 — replay and merge
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §4.5` step 3 — order by `(lam, ts, dev)` ascending, take the last.
///
/// Three writers on one `id`, arranged so that each key in turn is the one that decides:
/// a higher `lam` beats a lower one whatever its `ts`; equal `lam` falls to `ts`; equal
/// `lam` and `ts` fall to `dev`, which `§4.5` says is a deterministic tie-break carrying no
/// meaning. A materializer that ordered by `ts` first would pass the first case and fail
/// the second.
#[test]
fn test_spec_4_5_lww_by_lam_ts_dev() {
    let fixture = Fixture::open(HELLO_DDL);
    let early = ts_offset_secs(-600);
    let late = ts_offset_secs(-60);

    // `lam` decides, even though the loser is later in wall-clock time.
    fixture.append(&event(
        1,
        9,
        &late,
        "aaaaaaaa",
        "profile",
        "by-lam",
        Some(r#"{"display_name":"loser"}"#),
    ));
    fixture.append(&event(
        2,
        10,
        &early,
        "aaaaaaaa",
        "profile",
        "by-lam",
        Some(r#"{"display_name":"winner"}"#),
    ));

    // `lam` ties, so `ts` decides.
    fixture.append(&event(
        3,
        5,
        &early,
        "aaaaaaaa",
        "profile",
        "by-ts",
        Some(r#"{"display_name":"loser"}"#),
    ));
    fixture.append(&event(
        4,
        5,
        &late,
        "aaaaaaaa",
        "profile",
        "by-ts",
        Some(r#"{"display_name":"winner"}"#),
    ));

    // `lam` and `ts` both tie, so `dev` decides — lexicographically, highest wins.
    fixture.append(&event(
        5,
        7,
        &early,
        "aaaaaaaa",
        "profile",
        "by-dev",
        Some(r#"{"display_name":"loser"}"#),
    ));
    let other = fixture.log_path().with_file_name("zzzzzzzz.jsonl");
    hand_append(
        &other,
        &event(
            1,
            7,
            &early,
            "zzzzzzzz",
            "profile",
            "by-dev",
            Some(r#"{"display_name":"winner"}"#),
        ),
        "\n",
    );

    let mut fixture = fixture;
    fixture.rematerialize();

    assert_eq!(fixture.cell("profile", "by-lam", "display_name"), "winner");
    assert_eq!(fixture.cell("profile", "by-ts", "display_name"), "winner");
    assert_eq!(fixture.cell("profile", "by-dev", "display_name"), "winner");
}

/// `§4.5` — last-write-wins is at **row** granularity, not field granularity.
///
/// The second event omits a column the first supplied. The row is replaced by the later
/// `d`, so the omitted column is NULL; it is not merged forward. An app needing field-level
/// merge must model each field as its own row, and this is the assertion that keeps that
/// true.
#[test]
fn test_spec_4_5_row_granularity_not_field() {
    let ddl = "CREATE TABLE profile (
        id           VARCHAR PRIMARY KEY,
        display_name VARCHAR,
        nickname     VARCHAR
    );";
    let mut fixture = Fixture::open(ddl);
    let ts = ts_offset_secs(-60);

    fixture.append(&event(
        1,
        1,
        &ts,
        &fixture.dev.clone(),
        "profile",
        "r",
        Some(r#"{"display_name":"Gabriel","nickname":"Gabe"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &fixture.dev.clone(),
        "profile",
        "r",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.rematerialize();

    assert_eq!(fixture.cell("profile", "r", "display_name"), "Gabriel");
    assert_eq!(
        fixture.cell("profile", "r", "nickname"),
        "<NULL>",
        "§4.5 is row-granularity; the earlier field must not survive the later event"
    );
}

// ---------------------------------------------------------------------------------------
// §4.6 — deletion
// ---------------------------------------------------------------------------------------

/// `§4.6` — `op: "del"` writes a tombstone and the row does not exist.
#[test]
fn test_spec_4_6_tombstone_removes_row() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "gone",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "stays",
        Some(r#"{"display_name":"Ada"}"#),
    ));
    fixture.append(&event(3, 3, &ts, &dev, "profile", "gone", None));
    fixture.rematerialize();

    assert_eq!(fixture.cell("profile", "gone", "display_name"), "<MISSING>");
    assert_eq!(fixture.cell("profile", "stays", "display_name"), "Ada");
    assert_eq!(fixture.count("profile"), 1);

    // The tombstone is remembered, which is what the §4.6 rule below is enforced from.
    assert!(fixture.store.is_tombstoned("profile", "gone").unwrap());
    assert!(!fixture.store.is_tombstoned("profile", "stays").unwrap());
}

/// `§4.6` — a deleted `id` MUST NOT be reused, narrowed to what it protects.
///
/// The rule as written forbids a reference app: `apps/animals` deletes and recreates its
/// `'cursor'` singleton every round (`app.lua:113`, `:129` against `:51`, `:62`), and
/// `§4.1` explicitly blesses that key. So `§4.6` is about **minted** ids — a ULID that
/// belonged to one row must not become the key of a different one — and this PR amends the
/// spec to say so.
///
/// Three halves, and the split matters:
///
/// 1. The materializer **reports** the tombstone. That is the fact the data API refuses
///    on, since `spec/data-api.md §2` already restricts client-supplied ids to ULIDs, and
///    a browser is the only caller `§4.1` does not trust to choose a row key.
/// 2. A caller-supplied stable key may be re-asserted after a tombstone; the row returns.
/// 3. A hand-appended `put` after a `del` materializes per `§4.5`, because the materializer
///    follows `§4.5` and does not invent a rule of its own. Enforcement belongs on the
///    write path: `§4.4`'s clock hygiene is the only filter a reader is required to apply,
///    and `§4.1`'s mercy for a `seq` gap is the same principle.
#[test]
fn test_spec_4_6_deleted_id_not_reusable() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();
    let ulid = "01J9YQ2W7C8XKF3M0N5RTVB6ZP";

    // 1. A minted ULID, deleted. The tombstone is the fact the data API refuses on.
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        ulid,
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.append(&event(2, 2, &ts, &dev, "profile", ulid, None));
    fixture.rematerialize();
    assert!(
        fixture.store.is_tombstoned("profile", ulid).unwrap(),
        "a deleted ULID must be reportable, or nothing can enforce §4.6"
    );

    // 2. A caller-supplied stable key. `apps/animals` does this every round, and it must
    //    keep working: the row comes back.
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "profile",
        "cursor",
        Some(r#"{"display_name":"round one"}"#),
    ));
    fixture.append(&event(4, 4, &ts, &dev, "profile", "cursor", None));
    fixture.append(&event(
        5,
        5,
        &ts,
        &dev,
        "profile",
        "cursor",
        Some(r#"{"display_name":"round two"}"#),
    ));
    fixture.rematerialize();
    assert_eq!(
        fixture.cell("profile", "cursor", "display_name"),
        "round two"
    );
    assert!(
        !fixture.store.is_tombstoned("profile", "cursor").unwrap(),
        "a re-asserted key is no longer tombstoned"
    );

    // 3. §4.5 decides what a log says, even where §4.6 says the writer should not have.
    fixture.append(&event(
        6,
        6,
        &ts,
        &dev,
        "profile",
        ulid,
        Some(r#"{"display_name":"resurrected"}"#),
    ));
    fixture.rematerialize();
    assert_eq!(
        fixture.cell("profile", ulid, "display_name"),
        "resurrected",
        "the materializer follows §4.5; §4.6 is enforced on the write path"
    );
}

// ---------------------------------------------------------------------------------------
// §3.1 — the cache is disposable
// ---------------------------------------------------------------------------------------

/// `§3.1` and `§13`'s first conformance line — deleting `cache/` loses zero data.
///
/// `local/` goes too, because `§3` says it is not required for restore and `AGENTS.md`
/// says never to sync it: a node restored from a correct backup has neither. What comes
/// back must be identical, not merely similar, so the comparison is a digest of the whole
/// table rather than a row count.
#[test]
fn test_spec_3_1_delete_cache_loses_nothing() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "b",
        Some(r#"{"display_name":"Ada"}"#),
    ));
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Amended"}"#),
    ));
    fixture.append(&event(4, 4, &ts, &dev, "profile", "b", None));
    fixture.rematerialize();

    let before = fixture.digest("profile");
    let rows = fixture.count("profile");
    assert_eq!(rows, 1);

    // Drop the store without dropping the `TempDir`, which would take the whole data root
    // — including the logs this test is about — with it.
    let root = fixture.release();

    fs::remove_dir_all(root.path().join("cache")).unwrap();
    fs::remove_dir_all(root.path().join("local")).unwrap();
    assert!(!root.path().join("cache").exists());
    assert!(
        root.path().join("data").join(APP).join("log").exists(),
        "the log must survive"
    );

    let node = Node::open(root.path()).unwrap();
    let state = State::load(&node.paths().local_state()).unwrap();
    let (_log, _) = AppLog::open(node.paths(), APP, node.id(), Durability::Os, &state).unwrap();
    let mut store = Store::open(node.paths(), APP, HELLO_DDL).unwrap();
    store.materialize(&store::cutoff_now()).unwrap();

    let after = common::digest_via(store.conn(), "profile");
    assert_eq!(
        after, before,
        "the rebuilt table differs from the one deleted"
    );
}

/// `§3.1` again, with `local/` **kept** — which is what an owner actually does, since `§3`
/// calls `cache/` "fully disposable" and says nothing about the two going together.
///
/// The trap: `local/state.jsonl` still records the watermark the deleted tables were
/// built from, the logs have not moved, so a store that adopted that watermark would see
/// nothing to rebuild and leave a database with schemas and no tables. Both halves are
/// checked — `_sys` through `Node::open`, which restores the watermark itself, and an app
/// store through the same two calls the app loader makes.
#[test]
fn test_spec_3_1_delete_cache_only_still_materializes() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "b",
        Some(r#"{"display_name":"Ada"}"#),
    ));
    fixture.append(&event(3, 3, &ts, &dev, "profile", "b", None));
    fixture.rematerialize();
    let before = fixture.digest("profile");
    assert!(fixture.store.is_tombstoned("profile", "b").unwrap());

    // Record the watermark the way a running node does, so the reopen below has one to
    // restore. Without this line the test could not reproduce the bug.
    let mut state = State::load(&fixture.node.paths().local_state()).unwrap();
    fixture.store.save_to(&mut state);
    state.flush().unwrap();

    let root = fixture.release();

    fs::remove_dir_all(root.path().join("cache")).unwrap();
    assert!(
        root.path().join("local").join("state.jsonl").is_file(),
        "local/ must survive: the point is that only cache/ went"
    );

    // `_sys`: `Node::open` restores its own watermark and refreshes.
    let node = Node::open(root.path()).unwrap();
    for table in ["sys_device", "sys_node"] {
        let rows: i64 = node
            .store()
            .conn()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap_or_else(|error| panic!("{table} is missing after cache/ was deleted: {error}"));
        assert_eq!(rows, 1, "{table}");
    }

    // The app store, restored from the same `local/state.jsonl`.
    let state = State::load(&node.paths().local_state()).unwrap();
    let (_log, _) = AppLog::open(node.paths(), APP, node.id(), Durability::Os, &state).unwrap();
    let mut store = Store::open(node.paths(), APP, HELLO_DDL).unwrap();
    store.restore_watermark(state.get(APP).unwrap().materialized.clone());
    assert!(
        store.refresh(&store::cutoff_now()).unwrap(),
        "refresh trusted a watermark for tables that no longer exist"
    );

    let after = common::digest_via(store.conn(), "profile");
    assert_eq!(
        after, before,
        "the rebuilt table differs from the one deleted"
    );
    assert!(
        store.is_tombstoned("profile", "b").unwrap(),
        "pv_tombstone must exist and hold the same set"
    );
}

// ---------------------------------------------------------------------------------------
// §2.1 — the JSON encodings
// ---------------------------------------------------------------------------------------

/// `spec/data-dictionary.md §2.1` — `DECIMAL` crosses as a **string**, and arrives exact.
///
/// The materializer stores it as text at the declared scale (`docs/decisions/0006`), never
/// as SQLite's REAL. The second half is the one that would rot silently: a client that
/// wrongly sent a JSON *number* must still land exactly, because the reader keeps the
/// number's own digits rather than routing them through a double.
#[test]
fn test_decimal_arrives_as_string() {
    let mut fixture = Fixture::open(TYPED_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "thing",
        "s",
        Some(r#"{"copay_amount":"12.34"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "thing",
        "n",
        Some(r#"{"copay_amount":12.34}"#),
    ));
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "thing",
        "big",
        Some(r#"{"copay_amount":"99999999999.99"}"#),
    ));
    fixture.rematerialize();

    assert_eq!(fixture.cell("thing", "s", "copay_amount"), "12.34");
    assert_eq!(
        fixture.cell("thing", "n", "copay_amount"),
        "12.34",
        "a JSON number must not round-trip through a double"
    );
    assert_eq!(
        fixture.cell("thing", "big", "copay_amount"),
        "99999999999.99"
    );

    // Exact arithmetic through the framework's aggregate, which a float would report as
    // 24.680000000000003 on a longer sum; and a numeric sort under the decimal collation.
    let sum: String = fixture
        .store
        .conn()
        .query_row(
            "SELECT decimal_sum(copay_amount) FROM thing WHERE id IN ('s','n')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sum, "24.68");
    let first: String = fixture
        .store
        .conn()
        .query_row(
            "SELECT id FROM thing ORDER BY copay_amount DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        first, "big",
        "'99999999999.99' sorts above '12.34' numerically"
    );

    // Stored as text, never as a float, and the declared type is what the author wrote.
    let stored: String = fixture
        .store
        .conn()
        .query_row(
            "SELECT typeof(copay_amount) FROM thing WHERE id = 'n'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "text");
    let column = fixture.store.schema().table("thing").unwrap();
    let column = column
        .columns
        .iter()
        .find(|c| c.name == "copay_amount")
        .unwrap();
    assert_eq!(column.ty, "DECIMAL(18,2)");
}

/// `spec/data-dictionary.md §2.1` — one assertion per row of the encoding table.
#[test]
fn test_spec_2_1_json_encoding_round_trip() {
    let mut fixture = Fixture::open(TYPED_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    let d = r#"{"name":"Gabriel","copay_amount":"12.34","count":"9007199254740993",
                "ok":true,"filled_on":"2026-08-28","seen_at":"2026-08-28T14:03:11.412Z",
                "tags":["a","b"]}"#
        .replace('\n', "")
        .replace("                ", "");
    fixture.append(&event(1, 1, &ts, &dev, "thing", "x", Some(&d)));
    // Every column absent — §2.1 makes an omitted key equivalent to null.
    fixture.append(&event(2, 2, &ts, &dev, "thing", "empty", Some("{}")));
    fixture.rematerialize();

    assert_eq!(fixture.cell("thing", "x", "name"), "Gabriel");
    assert_eq!(fixture.cell("thing", "x", "copay_amount"), "12.34");
    // 2^53 + 1: a parser that took JSON numbers as doubles would return ...992.
    assert_eq!(fixture.cell("thing", "x", "count"), "9007199254740993");
    assert_eq!(fixture.cell("thing", "x", "ok"), "1", "BOOLEAN is 1 or 0");
    assert_eq!(fixture.cell("thing", "x", "filled_on"), "2026-08-28");
    assert_eq!(
        fixture.cell("thing", "x", "seen_at"),
        "2026-08-28T14:03:11.412Z",
        "a timestamp is the RFC 3339 text the event carried"
    );
    assert_eq!(
        fixture.cell("thing", "x", "tags"),
        "[\"a\",\"b\"]",
        "a list is its JSON"
    );

    for column in [
        "name",
        "copay_amount",
        "count",
        "ok",
        "filled_on",
        "seen_at",
        "tags",
    ] {
        assert_eq!(
            fixture.cell("thing", "empty", column),
            "<NULL>",
            "an omitted key must be NULL, not a default"
        );
    }
}

// ---------------------------------------------------------------------------------------
// §4.2 and §4.4 — what a log that anyone may append to contains
// ---------------------------------------------------------------------------------------

/// `§4.2` and `§4.5`'s projection paragraph — a `pv/2` line materializes its known columns
/// and keeps everything else in the log.
///
/// Preservation is a property of the file, which is never rewritten; projection simply does
/// not read what no column matches. Both halves are asserted, because passing one and
/// failing the other is exactly the bug `§4.5` warns about.
#[test]
fn test_spec_4_2_unknown_fields_do_not_break_materialization() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    let future_line = format!(
        r#"{{"seq":1,"lam":1,"ts":"{ts}","dev":"{dev}","app":"{APP}","op":"put","tbl":"profile","id":"a","d":{{"display_name":"Gabriel","mood":"curious"}},"origin":"pv/2","trace":[1,2,3]}}"#
    );
    fixture.append(&future_line);
    let before = fs::read(fixture.log_path()).unwrap();
    fixture.rematerialize();

    assert_eq!(fixture.cell("profile", "a", "display_name"), "Gabriel");
    assert_eq!(fixture.count("profile"), 1);
    assert_eq!(
        fs::read(fixture.log_path()).unwrap(),
        before,
        "materializing rewrote the log"
    );
}

/// `§4.4` — an event more than 24 hours ahead does not win its row.
///
/// The log reader excludes such an event from the Lamport fold, but the line is still in the file and
/// the materializer reads it. If it materialized it would own the row permanently, and a
/// rejection that only withholds a counter increment is not a rejection.
///
/// The second half is the mercy the log reader also grants: a `ts` this node cannot parse
/// carries no information and is **accepted**, because dropping it would be gap rejection
/// by another name and `§4.1` forbids a reader that.
#[test]
fn test_spec_4_4_future_event_does_not_win_the_row() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    let far_future = ts_offset_secs(48 * 60 * 60);

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "r",
        Some(r#"{"display_name":"honest"}"#),
    ));
    fixture.append(&event(
        2,
        9999,
        &far_future,
        &dev,
        "profile",
        "r",
        Some(r#"{"display_name":"FUTURE"}"#),
    ));
    fixture.append(&event(
        3,
        3,
        "not-a-timestamp",
        &dev,
        "profile",
        "odd",
        Some(r#"{"display_name":"unparseable ts"}"#),
    ));
    fixture.rematerialize();

    assert_eq!(
        fixture.cell("profile", "r", "display_name"),
        "honest",
        "a §4.4-rejected event took the row despite its huge lam"
    );
    assert_eq!(
        fixture.cell("profile", "odd", "display_name"),
        "unparseable ts",
        "an unparseable ts is accepted, exactly as the log reader accepts it"
    );

    // An event just inside the horizon is ordinary and must materialize.
    fixture.append(&event(
        4,
        10,
        &ts_offset_secs(60 * 60),
        &dev,
        "profile",
        "soon",
        Some(r#"{"display_name":"an hour ahead"}"#),
    ));
    fixture.rematerialize();
    assert_eq!(
        fixture.cell("profile", "soon", "display_name"),
        "an hour ahead"
    );
}

/// `§4.4` — materializing does not re-audit what the log reader already reported once.
///
/// A log cannot be edited to remove the offending line, so a node that reported it on every
/// materialization would append to `sys_audit` forever.
#[test]
fn test_a_future_event_is_not_audited_twice_by_materializing() {
    let root = tempfile::tempdir().unwrap();
    let (dev, sys_log) = {
        let node = Node::open(root.path()).unwrap();
        (
            node.id().as_str().to_owned(),
            node.paths().app_log("_sys", node.id()),
        )
    };

    hand_append(
        &sys_log,
        &format!(
            r#"{{"seq":3,"lam":9999,"ts":"{}","dev":"{dev}","app":"_sys","op":"put","tbl":"sys_setting","id":"x","d":{{}}}}"#,
            ts_offset_secs(48 * 60 * 60)
        ),
        "\n",
    );

    // Two opens. The first audits the rejection; the second must not.
    let _ = Node::open(root.path()).unwrap();
    let node = Node::open(root.path()).unwrap();

    let audits: i64 = node
        .store()
        .conn()
        .query_row("SELECT count(*) FROM sys_audit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(audits, 1, "the same rejection was audited twice");
}

// ---------------------------------------------------------------------------------------
// The `echo >>` acceptance property
// ---------------------------------------------------------------------------------------

/// `apps/hello/README.md` — append an event by hand, then reload the page.
///
/// Reload, not restart: the store has to notice a log file that grew behind it, which is
/// what `Store::refresh` is for.
///
/// Run twice, and the second time is the one that matters. PowerShell's `>>` terminates
/// lines with `0d 0a`, so a Windows owner following the README writes a `\r` the writer
/// never emits. The log reader tolerates it because JSON treats it as whitespace; the
/// materializer's own reader has to as well.
#[test]
fn test_hand_appended_line_appears() {
    for (label, terminator) in [("lf", "\n"), ("crlf", "\r\n")] {
        let mut fixture = Fixture::open(HELLO_DDL);
        let ts = ts_offset_secs(-60);
        let dev = fixture.dev.clone();

        hand_append(
            &fixture.log_path(),
            &event(
                1,
                1,
                &ts,
                &dev,
                "profile",
                "the-ulid",
                Some(r#"{"display_name":"Gabriel"}"#),
            ),
            terminator,
        );
        assert!(fixture.store.refresh(&store::cutoff_now()).unwrap());
        assert_eq!(
            fixture.cell("profile", "the-ulid", "display_name"),
            "Gabriel",
            "{label}: the first hand-appended line never appeared"
        );

        // The README's own example: the next unused seq, amending the same id.
        hand_append(
            &fixture.log_path(),
            &event(
                2,
                2,
                &ts,
                &dev,
                "profile",
                "the-ulid",
                Some(r#"{"display_name":"Someone Else"}"#),
            ),
            terminator,
        );
        assert!(
            fixture.store.refresh(&store::cutoff_now()).unwrap(),
            "{label}: refresh did not notice the log growing"
        );
        assert_eq!(
            fixture.cell("profile", "the-ulid", "display_name"),
            "Someone Else",
            "{label}: the amendment never appeared"
        );
        assert_eq!(
            fixture.count("profile"),
            1,
            "{label}: an amendment made a second row"
        );

        // And a refresh with nothing new does not rebuild.
        assert!(
            !fixture.store.refresh(&store::cutoff_now()).unwrap(),
            "{label}: refresh rebuilt with nothing to do"
        );

        // The CR is still in the file: §3.1 forbids repairing a log.
        if terminator == "\r\n" {
            let raw = fs::read(fixture.log_path()).unwrap();
            assert!(raw.contains(&b'\r'), "the hand-written CR was removed");
        }
    }
}

// ---------------------------------------------------------------------------------------
// §2.5 — the incremental path is an optimization, and the replay is the definition
// ---------------------------------------------------------------------------------------

/// `docs/plans/phase-1.md §2.5` — an incremental apply must produce identical table
/// contents to a full replay of the same log, and so must a restore from a snapshot plus
/// the log tail (`spec/protocol.md §5.3`), at every tier.
///
/// A pseudo-random stream per fixed seed: puts and dels over a small id space, so rows
/// are amended and resurrected rather than merely accumulated, spread over a declared
/// table **and one `schema.sql` does not declare**, because `spec/data-api.md §2` accepts
/// such writes and the tombstone set has to agree about them too. Values are chosen to
/// hurt the CSV tier — commas, quotes, newlines, empty strings, NULLs, lists of them.
///
/// Halfway through the stream a snapshot is taken from the log; the rest of the stream is
/// the tail. Then, in order: the incremental tables, a full replay, a tier-1 restore, a
/// tier-2 restore with the SQLite file corrupted on disk, and a tier-3 restore with the
/// CSV corrupted too — every one compared by digest against the replay, the table's
/// contents and the whole of `pv_tombstone`. If any of them ever differ, that path is
/// wrong — the replay is the definition.
///
/// Every run is handed the **same** cutoff. Reading the clock twice would let a test fail
/// because time passed rather than because two paths disagree.
///
/// Four fixed seeds by default; `PRIVATIUM_PROPERTY_SEEDS=<n>` runs `n` derived seeds so
/// "enough iterations to trust it" is a number in a PR rather than whoever last ran it.
#[test]
fn test_incremental_matches_full_replay() {
    let seeds: Vec<u64> = match std::env::var("PRIVATIUM_PROPERTY_SEEDS") {
        Ok(count) => {
            let count: u64 = count.parse().expect("PRIVATIUM_PROPERTY_SEEDS is a number");
            (0..count)
                .map(|i| 0x2026_0901_u64.wrapping_add(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
                .collect()
        }
        Err(_) => vec![0x2026_0901, 0x2026_0902, 0x0BAD_5EED, 0xDEAD_BEEF],
    };
    for seed in &seeds {
        incremental_matches_full_replay(*seed);
    }
    println!("§2.5 property held over {} seed(s)", seeds.len());
}

fn incremental_matches_full_replay(seed: u64) {
    let mut fixture = Fixture::open(TYPED_DDL);
    let now = jiff::Timestamp::now();
    let cutoff = store::cutoff_from(now);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);

    // A tiny xorshift, so the stream is identical on every platform and every run.
    let mut seed = seed;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let mut snapshot = None;
    // Events reach the cache in batches of one to four, as `append_batch` applies them.
    let mut pending: Vec<(&str, String, Option<serde_json::Value>)> = Vec::new();
    // The rank of the first pending event: each event's `seq` and `lam` are both `n`.
    let mut first = own(1, &ts, &dev);
    for n in 1..200u64 {
        if n == 100 {
            snapshot = Some(fixture.snapshot(now));
        }
        let roll = next();
        let id = format!("id-{}", roll % 12);
        let put = roll % 4 != 0;
        // `ghost` is not in `TYPED_DDL`. Its events reach the log and the tombstone set
        // and nothing else.
        let tbl = if (roll >> 32) % 3 == 0 {
            "ghost"
        } else {
            "thing"
        };
        let name = match roll % 5 {
            0 => String::new(),
            1 => format!("n{n}, \"quoted\"\nsecond line"),
            2 => format!("n{n} 'apostrophe' [bracket]"),
            _ => format!("n{n}"),
        };
        let mut d = serde_json::json!({
            "name": name,
            "copay_amount": format!("{}.{:02}", roll % 1000, roll % 100),
            "count": (roll % 9_007_199_254_740_993_u64).to_string(),
            "ok": roll % 2 == 0,
            "tags": [format!("t{}", roll % 5), "a,b", "", "q't"],
        });
        if roll % 7 == 0 {
            // §2.1: an omitted key is NULL.
            d.as_object_mut().unwrap().remove("name");
            d.as_object_mut().unwrap().remove("tags");
        }
        let d = serde_json::to_string(&d).unwrap();

        fixture.append(&event(n, n, &ts, &dev, tbl, &id, put.then_some(d.as_str())));
        let value = put.then(|| serde_json::from_str::<serde_json::Value>(&d).unwrap());
        if pending.is_empty() {
            first = own(n, &ts, &dev);
        }
        pending.push((tbl, id, value));
        if pending.len() as u64 > roll % 4 {
            fixture
                .store
                .apply_batch(
                    &first,
                    pending
                        .iter()
                        .map(|(tbl, id, d)| (*tbl, id.as_str(), d.as_ref())),
                )
                .unwrap();
            pending.clear();
        }
    }
    fixture
        .store
        .apply_batch(
            &first,
            pending
                .iter()
                .map(|(tbl, id, d)| (*tbl, id.as_str(), d.as_ref())),
        )
        .unwrap();
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.manifest.hi_lam, 99, "seed {seed:#x}");

    let incremental = fixture.digests("thing");
    let incremental_rows = fixture.count("thing");

    // Now the definition: a full replay of the very same log.
    fixture.store.materialize(&cutoff).unwrap();
    let replay = fixture.digests("thing");
    assert_eq!(
        fixture.count("thing"),
        incremental_rows,
        "seed {seed:#x}: row counts diverged"
    );
    assert_eq!(
        replay, incremental,
        "seed {seed:#x}: the incremental path and the full replay disagree (table, tombstones); §4.5 says the replay is right"
    );

    // Tier 1: the snapshot's SQLite file plus the tail written after the snapshot.
    let restored = fixture.store.restore(&cutoff).unwrap();
    assert_eq!(restored.tier, Tier::Sqlite, "seed {seed:#x}: {restored:?}");
    assert_eq!(
        restored.snapshot.as_deref(),
        Some(snapshot.id.to_string().as_str())
    );
    assert_eq!(
        fixture.digests("thing"),
        replay,
        "seed {seed:#x}: tier 1 and the full replay disagree"
    );

    // Tier 2: the SQLite file is corrupted on disk, so CSV plus schema.sql plus the tail.
    flip_byte(&snapshot.dir.join("thing.sqlite"));
    let restored = fixture.store.restore(&cutoff).unwrap();
    assert_eq!(restored.tier, Tier::Csv, "seed {seed:#x}: {restored:?}");
    assert_eq!(
        fixture.digests("thing"),
        replay,
        "seed {seed:#x}: tier 2 and the full replay disagree"
    );

    // Tier 3: both files gone bad; the replay, reported as unexpected.
    flip_byte(&snapshot.dir.join("thing.csv"));
    let restored = fixture.store.restore(&cutoff).unwrap();
    assert_eq!(restored.tier, Tier::Replay, "seed {seed:#x}: {restored:?}");
    assert!(restored.unexpected(), "seed {seed:#x}: {restored:?}");
    assert_eq!(
        fixture.digests("thing"),
        replay,
        "seed {seed:#x}: tier 3 is the replay"
    );

    // The undeclared table left tombstones and nothing else.
    assert_ne!(replay.1, "empty", "seed {seed:#x}: no tombstones at all");
    let ghost_tables: i64 = fixture
        .store
        .conn()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'ghost'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        ghost_tables, 0,
        "seed {seed:#x}: an undeclared table was created"
    );
}

/// `docs/plans/phase-1.md §2.3`, `spec/protocol.md §4.5` — the incremental apply of a batch
/// is one transaction. When a later event of the batch cannot be applied, nothing of the
/// earlier events is left in the cache, and the store knows its tables no longer match
/// the log: the watermark is stale, so the next read rebuilds rather than trusting a
/// cache the log has moved past.
#[test]
fn test_spec_4_5_failed_apply_leaves_no_half_batch_and_a_stale_watermark() {
    let mut fixture = Fixture::open(TYPED_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    // The log holds the batch before the cache is touched, as it does on every append.
    fixture.append(&event(1, 1, &ts, &dev, "ghost", "g1", None));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "thing",
        "t1",
        Some(r#"{"name":"n"}"#),
    ));
    // The cache table is gone underneath the store, so the second event's INSERT fails.
    fixture
        .store
        .conn()
        .execute_batch("DROP TABLE main.\"thing\"")
        .unwrap();
    let d = serde_json::json!({ "name": "n" });
    let error = fixture
        .store
        .apply_batch(
            &own(1, &ts, &dev),
            [("ghost", "g1", None), ("thing", "t1", Some(&d))],
        )
        .unwrap_err();
    assert!(error.to_string().contains("thing"), "{error}");

    let ghost_tombstones = |store: &Store| -> i64 {
        store
            .conn()
            .query_row(
                "SELECT count(*) FROM pv_tombstone WHERE tbl = 'ghost'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        ghost_tombstones(&fixture.store),
        0,
        "the first event of a failed batch is in the cache: half a batch"
    );
    assert!(
        fixture.store.is_stale().unwrap(),
        "a failed apply left the watermark claiming the tables match the log"
    );

    // The next read rebuilds, and the rebuild is the replay of the whole log.
    assert!(fixture.store.refresh(&store::cutoff_now()).unwrap());
    assert!(!fixture.store.is_stale().unwrap());
    assert_eq!(fixture.count("thing"), 1);
    assert_eq!(fixture.cell("thing", "t1", "name"), "n");
    assert_eq!(ghost_tombstones(&fixture.store), 1);
}

/// `spec/protocol.md §4.5` with `spec/app-contract.md §7` — a reader on the sandboxed
/// connection, which runs off the node lock, sees a batch before or after, never in the
/// middle: neither a row missing between its DELETE and its INSERT nor part of a batch.
#[test]
fn test_spec_4_5_a_reader_sees_a_batch_whole_or_not_at_all() {
    let mut fixture = Fixture::open(TYPED_DDL);
    let reader = fixture.store.app_conn().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(std::sync::Barrier::new(2));
    let seen: Arc<Mutex<BTreeSet<i64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let polling = {
        let stop = Arc::clone(&stop);
        let seen = Arc::clone(&seen);
        let ready = Arc::clone(&ready);
        std::thread::spawn(move || {
            let mut first = true;
            loop {
                // Read once after observing the commit, even if the writer finished
                // before this thread was scheduled again.
                let committed = stop.load(Ordering::Acquire);
                let count: i64 = reader
                    .query_row("SELECT count(*) FROM thing", [], |row| row.get(0))
                    .unwrap();
                seen.lock().unwrap().insert(count);
                if first {
                    first = false;
                    ready.wait();
                }
                if committed {
                    break;
                }
            }
        })
    };
    ready.wait();

    let d = serde_json::json!({ "name": "n" });
    let ids: Vec<String> = (0..200).map(|n| format!("t{n}")).collect();
    let changes: Vec<(&str, &str, Option<&serde_json::Value>)> = ids
        .iter()
        .map(|id| ("thing", id.as_str(), Some(&d)))
        .collect();
    let rank = own(1, &ts_offset_secs(-60), &fixture.dev);
    fixture.store.apply_batch(&rank, changes).unwrap();

    stop.store(true, Ordering::Release);
    polling.join().unwrap();
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().all(|count| *count == 0 || *count == 200),
        "a reader saw a half-applied batch: counts {seen:?}"
    );
    assert!(
        seen.contains(&200),
        "the reader never saw the applied batch"
    );
}

// ---------------------------------------------------------------------------------------
// spec/app-contract.md §4.5 — what schema.sql declares reaches the cache
// ---------------------------------------------------------------------------------------

/// `spec/app-contract.md §4.5` — a `CREATE INDEX` in `schema.sql` is a declaration the
/// cache honours: the index exists in `cache/<slug>.sqlite` after the replay, is used by
/// a query, survives an incremental apply, and is recreated by every restore tier.
#[test]
fn test_spec_app_contract_4_5_declared_indexes_exist_in_the_cache() {
    const INDEXED_DDL: &str =
        "CREATE TABLE thing (id VARCHAR PRIMARY KEY, name VARCHAR, made_on DATE);
         CREATE INDEX thing_made_on ON thing (made_on);
         CREATE INDEX thing_name_made_on ON thing (name, made_on);";
    let mut fixture = Fixture::open(INDEXED_DDL);
    let indexes = |store: &Store| -> Vec<String> {
        let mut statement = store
            .conn()
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'thing' \
                 AND sql IS NOT NULL ORDER BY name",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let expected = vec!["thing_made_on".to_owned(), "thing_name_made_on".to_owned()];
    assert_eq!(indexes(&fixture.store), expected, "after the replay");

    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "thing",
        "t1",
        Some(r#"{"name":"n","made_on":"2026-09-01"}"#),
    ));
    let d = serde_json::json!({ "name": "n", "made_on": "2026-09-01" });
    fixture
        .store
        .apply_batch(&own(1, &ts, &dev), [("thing", "t1", Some(&d))])
        .unwrap();
    assert_eq!(
        indexes(&fixture.store),
        expected,
        "after an incremental apply"
    );
    // Present and used: the planner picks it for the column it covers.
    let plan: String = fixture
        .store
        .conn()
        .query_row(
            "EXPLAIN QUERY PLAN SELECT id FROM thing WHERE made_on = '2026-09-01'",
            [],
            |row| row.get::<_, String>(3),
        )
        .unwrap();
    assert!(plan.contains("thing_made_on"), "{plan}");

    let now = jiff::Timestamp::now();
    let cutoff = store::cutoff_from(now);
    let snapshot = fixture.snapshot(now);
    let restored = fixture.store.restore(&cutoff).unwrap();
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(indexes(&fixture.store), expected, "after a tier-1 restore");
    flip_byte(&snapshot.dir.join("thing.sqlite"));
    let restored = fixture.store.restore(&cutoff).unwrap();
    assert_eq!(restored.tier, Tier::Csv, "{restored:?}");
    assert_eq!(indexes(&fixture.store), expected, "after a tier-2 restore");
    assert_eq!(fixture.count("thing"), 1);
}

/// `spec/app-contract.md §4.5` — `UNIQUE`, as a column constraint, a table constraint or
/// an index, is refused when the schema is read: the cache cannot enforce it, since two
/// devices' logs may both claim a value and `spec/protocol.md §4.5` keeps both rows, and a
/// check that held only within one batch would be a promise half kept. `id`'s primary
/// key and a plain index are not that.
#[test]
fn test_spec_app_contract_4_5_unique_is_refused_at_load() {
    for (ddl, names) in [
        (
            "CREATE TABLE t (id VARCHAR PRIMARY KEY, code VARCHAR UNIQUE);",
            "code",
        ),
        (
            "CREATE TABLE t (id VARCHAR PRIMARY KEY, a VARCHAR, b VARCHAR, UNIQUE (a, b));",
            "a, b",
        ),
        (
            "CREATE TABLE t (id VARCHAR PRIMARY KEY, code VARCHAR);
             CREATE UNIQUE INDEX t_code ON t (code);",
            "t_code",
        ),
    ] {
        let error = Schema::parse(ddl).unwrap_err().to_string();
        assert!(error.contains("UNIQUE"), "{ddl}: {error}");
        assert!(error.contains(names), "{ddl}: {error}");
        assert!(error.contains("§4.5"), "{ddl}: {error}");
    }
    let plain = Schema::parse(
        "CREATE TABLE t (id VARCHAR PRIMARY KEY, code VARCHAR);
         CREATE INDEX t_code ON t (code);",
    )
    .unwrap();
    assert_eq!(plain.indexes.len(), 1);
    assert_eq!(plain.indexes[0].name, "t_code");
    assert_eq!(plain.indexes[0].table, "t");
}

/// `spec/app-contract.md §4.5` — a table or column name is a plain identifier, and a
/// schema that declares any other name is refused when it is read.
///
/// A table name becomes a file name in a snapshot (`spec/protocol.md §5.1`), so a name
/// that is an absolute path, or that holds `..` or a separator, would point the snapshot
/// writer at a file outside the app's own data. The refusal names the offending name.
#[test]
fn test_spec_app_contract_4_5_a_name_that_is_not_a_plain_identifier_is_refused_at_load() {
    let too_long = "a".repeat(65);
    for name in [
        "/tmp/example/victim",
        "../../../escape",
        "..",
        "nested/table",
        "back\\slash",
        "two words",
        "1starts_with_a_digit",
        "",
        too_long.as_str(),
    ] {
        let as_table = format!("CREATE TABLE \"{name}\" (id VARCHAR PRIMARY KEY, v VARCHAR);");
        let error = Schema::parse(&as_table).unwrap_err().to_string();
        assert!(error.contains("table name"), "{as_table}: {error}");
        let start: String = name.chars().take(4).collect();
        assert!(error.contains(&start), "{as_table}: {error}");
        assert!(error.contains("Rename it"), "{as_table}: {error}");

        let as_column = format!("CREATE TABLE t (id VARCHAR PRIMARY KEY, \"{name}\" VARCHAR);");
        let error = Schema::parse(&as_column).unwrap_err().to_string();
        assert!(error.contains("column name"), "{as_column}: {error}");
        assert!(error.contains("table `t`"), "{as_column}: {error}");
        assert!(error.contains(&start), "{as_column}: {error}");
    }

    // The longest name allowed, a leading underscore, digits after the first character,
    // and a reserved word in quotes are all plain identifiers.
    let longest = "b".repeat(64);
    let plain = Schema::parse(&format!(
        "CREATE TABLE {longest} (id VARCHAR PRIMARY KEY, _note2 VARCHAR, \"order\" BIGINT);"
    ))
    .unwrap();
    assert_eq!(plain.tables[0].name, longest);
    assert_eq!(plain.tables[0].columns[0].name, "_note2");
    assert_eq!(plain.tables[0].columns[1].name, "order");
}

/// `spec/app-contract.md §4.5` — a table may not be named for a Windows device, in any
/// letter case, on any platform, and the refusal names the table.
///
/// A table name becomes a file name in a snapshot (`spec/protocol.md §5.1`), and Windows
/// opens the device instead of a file for `con.csv` or `nul.sqlite`. Refusing the name
/// everywhere means an app that loads on one computer loads on every other. A column or
/// a view never becomes a file, so either may still use such a name.
#[test]
fn test_spec_app_contract_4_5_a_table_named_for_a_windows_device_is_refused_at_load() {
    for name in [
        "con", "CON", "Prn", "aux", "nul", "NUL", "com1", "COM5", "com9", "lpt1", "Lpt7", "LPT9",
    ] {
        let schema = format!("CREATE TABLE {name} (id VARCHAR PRIMARY KEY, v VARCHAR);");
        let error = Schema::parse(&schema).unwrap_err().to_string();
        assert!(
            error.contains(&format!("table name `{name}`")),
            "{schema}: {error}"
        );
        assert!(error.contains("device"), "{schema}: {error}");
        assert!(error.contains("Rename it"), "{schema}: {error}");
    }

    let plain = Schema::parse(
        "CREATE TABLE console (id VARCHAR PRIMARY KEY, con VARCHAR, nul BIGINT);
         CREATE TABLE com10 (id VARCHAR PRIMARY KEY);
         CREATE TABLE lpt (id VARCHAR PRIMARY KEY);
         CREATE TABLE aux_notes (id VARCHAR PRIMARY KEY);
         CREATE VIEW prn AS SELECT id FROM console;",
    )
    .unwrap();
    let tables: Vec<&str> = plain.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tables, ["aux_notes", "com10", "console", "lpt"]);
    assert_eq!(plain.tables[2].columns[0].name, "con");
    assert_eq!(plain.views[0].name, "prn");
}

/// `spec/data-dictionary.md §5` — a name that starts with `pv_`, in any letter case, is
/// the framework's: a table, view or index an app declares with one is refused when the
/// schema is read, and the refusal names it.
///
/// The framework keeps its own tables, such as `pv_tombstone` and `pv_rank`, in each
/// app's cache. An app table of one of those names would be replaced by the framework's
/// on every rebuild, and its rows would quietly disappear from the cache.
#[test]
fn test_spec_data_dictionary_5_a_name_starting_pv_is_refused_at_load() {
    for (schema, kind, name) in [
        (
            "CREATE TABLE pv_rank (id VARCHAR PRIMARY KEY, label VARCHAR);",
            "table",
            "pv_rank",
        ),
        (
            "CREATE TABLE PV_Tombstone (id VARCHAR PRIMARY KEY);",
            "table",
            "PV_Tombstone",
        ),
        (
            "CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);
             CREATE VIEW Pv_notes AS SELECT id, body FROM note;",
            "view",
            "Pv_notes",
        ),
        (
            "CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);
             CREATE INDEX pV_note_body ON note (body);",
            "index",
            "pV_note_body",
        ),
    ] {
        let error = Schema::parse(schema).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{kind} name `{name}`")),
            "{schema}: {error}"
        );
        assert!(error.contains("pv_"), "{schema}: {error}");
        assert!(error.contains("Rename it"), "{schema}: {error}");
    }

    // `pv` alone, `pvx_` and a `pv_` that is not at the start are ordinary names.
    let plain = Schema::parse(
        "CREATE TABLE pv (id VARCHAR PRIMARY KEY, pv_note VARCHAR);
         CREATE TABLE pvx_item (id VARCHAR PRIMARY KEY);
         CREATE VIEW v_pv_items AS SELECT id FROM pvx_item;",
    )
    .unwrap();
    assert_eq!(plain.tables.len(), 2);
    assert_eq!(plain.views[0].name, "v_pv_items");
}

/// `spec/protocol.md §4.6` with `spec/data-api.md §2` — a `del` in an app with no
/// `schema.sql` is still a tombstone, and `is_tombstoned` reports it.
///
/// This is what the data API consults to refuse a client-supplied ULID naming a
/// deleted row, and `apps/sketch` is exactly such an app. Both paths are checked: the
/// replay, for a hand-appended `del`, and the incremental apply, for one this node wrote.
#[test]
fn test_spec_4_6_tombstone_reportable_without_schema() {
    let mut fixture = Fixture::open("");
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "stroke",
        "s1",
        Some(r#"{"points":[[0,0],[4,9]]}"#),
    ));
    fixture.append(&event(2, 2, &ts, &dev, "stroke", "s1", None));
    fixture.rematerialize();
    assert!(
        fixture.store.is_tombstoned("stroke", "s1").unwrap(),
        "a schema-less app's del must be reportable"
    );
    assert!(!fixture.store.is_tombstoned("stroke", "s2").unwrap());

    // The incremental path, for an event this node wrote.
    fixture
        .store
        .apply::<serde_json::Value>(&own(3, &ts, &dev), "stroke", "s2", None)
        .unwrap();
    assert!(fixture.store.is_tombstoned("stroke", "s2").unwrap());

    // And a re-asserted key clears it, on both paths alike.
    let value = serde_json::json!({"points": []});
    fixture
        .store
        .apply(&own(4, &ts, &dev), "stroke", "s2", Some(&value))
        .unwrap();
    assert!(!fixture.store.is_tombstoned("stroke", "s2").unwrap());

    // Still no table: the app has no schema.
    assert!(fixture.store.schema().tables.is_empty());
}

// ---------------------------------------------------------------------------------------
// spec/app-contract.md §7 — the sandbox
// ---------------------------------------------------------------------------------------

/// `spec/app-contract.md §7` — app SQL runs on a connection that can only read.
///
/// The boundary is the connection, not a window in time: the app's handle is read-only
/// at the file, `query_only` at the connection, and behind an authorizer that refuses
/// every write, every `PRAGMA`, `ATTACH` and extension loading. The framework's own
/// connection keeps writing — rebuilding, restoring, snapshotting — while the app's is
/// open, which is the whole simplification of `docs/decisions/0006`.
#[test]
fn test_spec_app_contract_7_app_connection_can_only_read() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let key = fixture
        .node
        .paths()
        .node_key()
        .display()
        .to_string()
        .replace('\\', "/");

    let app = fixture.store.app_conn().unwrap();

    // Reading the table it was made for works, decimal functions included.
    let rows: i64 = app
        .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    let sum: String = app
        .query_row("SELECT decimal_add('0.1', '0.2')", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sum, "0.3");

    // Everything that writes, reaches the filesystem, or changes the engine does not.
    // `identity/node.key` is the file §7 names as the reason this exists.
    for sql in [
        "INSERT INTO profile (id, display_name) VALUES ('x', 'y')".to_owned(),
        "UPDATE profile SET display_name = 'y'".to_owned(),
        "DELETE FROM profile".to_owned(),
        "DROP TABLE profile".to_owned(),
        "CREATE TABLE leak (id TEXT)".to_owned(),
        "DELETE FROM pv_tombstone".to_owned(),
        format!("ATTACH '{key}' AS leak"),
        "ATTACH ':memory:' AS scratch".to_owned(),
        format!("VACUUM INTO '{key}'"),
        "PRAGMA query_only = 0".to_owned(),
        "PRAGMA journal_mode = WAL".to_owned(),
        format!("SELECT load_extension('{key}')"),
    ] {
        assert!(
            app.execute_batch(&sql).is_err(),
            "app SQL was allowed to run: {sql}"
        );
    }
    assert_eq!(
        fs::read(fixture.node.paths().node_key()).unwrap().len(),
        32,
        "the key file was touched"
    );

    // The framework's connection is unaffected: with the app's handle still open, the
    // store rebuilds, snapshots and restores, and the app's handle sees the result.
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.store.materialize(&store::cutoff_now()).unwrap();
    fixture
        .store
        .snapshot(fixture.node.id(), jiff::Timestamp::now())
        .unwrap();
    fixture.store.restore(&store::cutoff_now()).unwrap();
    fixture.store.restore_dry_run(&store::cutoff_now()).unwrap();
    let name: String = app
        .query_row(
            "SELECT display_name FROM profile WHERE id = 'a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(name, "Gabriel");
}

/// `spec/app-contract.md §7` — app SQL cannot open a transaction. A read inside one would
/// keep its hold on the cache file after the statement ended, and every write the
/// framework makes — applying an event, a rebuild — would wait on it and then fail,
/// though the event is already in the log.
#[test]
fn test_spec_app_contract_7_app_sql_cannot_open_a_transaction() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let app = fixture.store.app_conn().unwrap();

    for sql in [
        "BEGIN",
        "BEGIN DEFERRED",
        "BEGIN IMMEDIATE",
        "BEGIN EXCLUSIVE",
        "SAVEPOINT held",
    ] {
        let refused = app.execute_batch(sql);
        assert!(refused.is_err(), "app SQL was allowed to run: {sql}");
        assert!(app.is_autocommit(), "{sql} left a transaction open");
    }

    // A read after the refused BEGIN lets go of the file when it ends, so the framework's
    // connection writes at once.
    let rows: i64 = app
        .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        &ts_offset_secs(-60),
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Ada"}"#),
    ));
    fixture.store.materialize(&store::cutoff_now()).unwrap();
    let rows: i64 = app
        .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

// ---------------------------------------------------------------------------------------
// schema.sql
// ---------------------------------------------------------------------------------------

/// An app whose log directory holds no segment yet still opens — schema-less or not.
///
/// The log directory does not exist yet, and the tombstone set is built for every app
/// rather than only those with declared tables, so this is the case that would fail
/// first: a `sketch` that nobody has drawn on. The declared-table half is the same guard.
#[test]
fn test_an_app_with_no_log_yet_still_opens() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    assert!(!node.paths().app_log_dir("sketch").exists());

    for (slug, ddl) in [("sketch", ""), ("blank", HELLO_DDL)] {
        let mut store = Store::open(node.paths(), slug, ddl).unwrap();
        store
            .materialize(&store::cutoff_now())
            .unwrap_or_else(|error| panic!("{slug}: {error}"));
        assert!(!store.is_tombstoned("stroke", "s1").unwrap());
        if !ddl.is_empty() {
            let rows: i64 = store
                .conn()
                .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rows, 0, "{slug}: a table from no log must be empty");
        }
    }
}

/// `spec/app-contract.md §4.5` and `§5.3` — an app with no `schema.sql` has no tables and
/// still has its log. This is `apps/sketch`.
#[test]
fn test_schemaless_app_materializes_no_tables() {
    let mut fixture = Fixture::open("");
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "stroke",
        "s1",
        Some(r#"{"points":[[0,0],[4,9]]}"#),
    ));
    fixture.rematerialize();

    assert!(fixture.store.schema().tables.is_empty());
    let tables: i64 = fixture
        .store
        .conn()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'pv_%' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "a schema-less app created a table");

    // The event is still in the log, which is the whole point of §5.3.
    let raw = fs::read_to_string(fixture.log_path()).unwrap();
    assert!(raw.contains("\"tbl\":\"stroke\""));
}

/// `spec/app-contract.md §4.5` — changing `schema.sql` rematerializes from the logs, and a
/// new column is NULL for events that predate it.
#[test]
fn test_a_changed_schema_rematerializes_and_new_columns_are_null() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.rematerialize();
    assert_eq!(fixture.cell("profile", "a", "display_name"), "Gabriel");

    let widened = "CREATE TABLE profile (
        id           VARCHAR PRIMARY KEY,
        display_name VARCHAR NOT NULL,
        nickname     VARCHAR
    );";
    let fixture = fixture.reopen(widened);

    assert_eq!(fixture.cell("profile", "a", "display_name"), "Gabriel");
    assert_eq!(
        fixture.cell("profile", "a", "nickname"),
        "<NULL>",
        "a column added later must be NULL for events that predate it"
    );
}

/// `spec/app-contract.md §5` and `spec/data-api.md §1` — a `CREATE VIEW` in `schema.sql`
/// resolves, and survives being materialized more than once.
///
/// Both halves are the point. Views are re-created from the author's own statement, so
/// this pins that the statement can be re-executed: if it could not, the second
/// materialization would fail with "view already exists" rather than quietly doing nothing,
/// and every rematerialize — a schema change, a restore, a hand-appended line — would break.
#[test]
fn test_a_view_resolves_and_survives_rematerializing() {
    let ddl = "CREATE TABLE node (
        id   VARCHAR PRIMARY KEY,
        kind VARCHAR,
        name VARCHAR
    );
    CREATE VIEW v_animals AS SELECT id, name FROM node WHERE kind = 'a';";

    let mut fixture = Fixture::open(ddl);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();

    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "node",
        "n1",
        Some(r#"{"kind":"a","name":"wombat"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "node",
        "n2",
        Some(r#"{"kind":"q","name":"does it swim?"}"#),
    ));
    fixture.rematerialize();

    let animals: i64 = fixture
        .store
        .conn()
        .query_row("SELECT count(*) FROM v_animals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        animals, 1,
        "the view did not resolve against the materialized table"
    );

    // Again. This is the assertion that would fail if the view SQL could not be re-run.
    fixture.rematerialize();
    fixture.rematerialize();
    let animals: i64 = fixture
        .store
        .conn()
        .query_row("SELECT count(*) FROM v_animals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(animals, 1);
}

/// Every table, view, index and trigger in the cache's `main` database, as `(type, name)`.
fn cache_objects(fixture: &Fixture) -> BTreeSet<(String, String)> {
    fixture
        .store
        .conn()
        .prepare(
            "SELECT type, name FROM main.sqlite_master WHERE name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn objects(list: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    list.iter()
        .map(|(kind, name)| ((*kind).to_owned(), (*name).to_owned()))
        .collect()
}

/// A table or view that `schema.sql` no longer declares leaves the cache at the next
/// rebuild, so app SQL cannot read rows that later events would have changed, and a
/// table that becomes a view of the same name, or the reverse, still loads
/// (`spec/app-contract.md §4.5`: changing `schema.sql` is safe at any time).
#[test]
fn test_a_table_or_view_the_schema_no_longer_declares_leaves_the_cache() {
    let first = "CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);
         CREATE INDEX note_body ON note (body);
         CREATE VIEW v_note AS SELECT id, body FROM note;";
    let mut fixture = Fixture::open(first);
    let ts = ts_offset_secs(-60);
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "note",
        "n1",
        Some(r#"{"body":"synthetic"}"#),
    ));
    fixture.rematerialize();
    assert_eq!(fixture.cell("v_note", "n1", "body"), "synthetic");

    // The table becomes a view of the same name, and the old view and index are gone.
    let second = "CREATE TABLE memo (id VARCHAR PRIMARY KEY, body VARCHAR);
         CREATE VIEW note AS SELECT id, body FROM memo;";
    let fixture = fixture.reopen(second);
    assert_eq!(
        cache_objects(&fixture),
        objects(&[
            ("table", "memo"),
            ("view", "note"),
            ("table", "pv_rank"),
            ("table", "pv_tombstone"),
        ])
    );
    assert_eq!(
        fixture.count("note"),
        0,
        "the old table's row is still readable"
    );

    // And back: the view becomes a table again, and the row comes back from the log.
    let fixture = fixture.reopen("CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);");
    assert_eq!(
        cache_objects(&fixture),
        objects(&[
            ("table", "note"),
            ("table", "pv_rank"),
            ("table", "pv_tombstone"),
        ])
    );
    assert_eq!(fixture.cell("note", "n1", "body"), "synthetic");
}

/// The same holds when a snapshot loads the tables: a cache built under another
/// `schema.sql` keeps none of its own objects once the snapshot's tier has loaded.
#[test]
fn test_a_snapshot_tier_removes_what_the_schema_no_longer_declares() {
    let first = "CREATE TABLE note (id VARCHAR PRIMARY KEY, body VARCHAR);";
    let mut fixture = Fixture::open(first);
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        "2026-08-28T14:03:11.412Z",
        &dev,
        "note",
        "n1",
        Some(r#"{"body":"synthetic"}"#),
    ));
    fixture.rematerialize();
    fixture.snapshot(common::at("2026-08-30T03:00:00Z"));

    let second = "CREATE TABLE memo (id VARCHAR PRIMARY KEY, body VARCHAR);
         CREATE VIEW note AS SELECT id, body FROM memo;";
    let fixture = fixture.reopen(second);
    let (fixture, restored) = fixture.reopen_restoring(first);
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(
        cache_objects(&fixture),
        objects(&[
            ("table", "note"),
            ("table", "pv_rank"),
            ("table", "pv_tombstone"),
        ])
    );
    assert_eq!(fixture.cell("note", "n1", "body"), "synthetic");
}

/// The system tables of `spec/data-dictionary.md §1` and `§3`, materialized by `Node::open`.
///
/// Step 4 of `docs/plans/phase-1.md §2.6`, checked through the two rows the bootstrap
/// wrote: they are events like any other, and they arrive in `sys` by the same §4.5 replay
/// an app's table gets.
#[test]
fn test_sys_materializes_the_bootstrap_rows() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();

    let kind: String = node
        .store()
        .conn()
        .query_row(
            "SELECT kind FROM sys_device WHERE id = ?",
            rusqlite::params![node.id().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kind, "node");

    let replica: bool = node
        .store()
        .conn()
        .query_row(
            "SELECT replica FROM sys_device WHERE id = ?",
            rusqlite::params![node.id().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(replica, "spec/protocol.md §1: nodes are always replicas");

    let protocol: String = node
        .store()
        .conn()
        .query_row("SELECT protocol FROM sys_node", [], |row| row.get(0))
        .unwrap();
    assert_eq!(protocol, "pv/1");

    // §1 of the data dictionary: every replicated table of §3, and nothing else of that
    // shape, in `cache/_sys.sqlite`.
    let tables: i64 = node
        .store()
        .conn()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'sys_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 10);

    // §4's views resolve, `v_health` included: a first run is the replay, with no snapshot.
    let devices: i64 = node
        .store()
        .conn()
        .query_row("SELECT count(*) FROM v_device_active", [], |row| row.get(0))
        .unwrap();
    assert_eq!(devices, 1);
    let (tier, snapshot): (i32, Option<String>) = node
        .store()
        .conn()
        .query_row(
            "SELECT restore_tier, snapshot_id FROM v_health WHERE app_id = '_sys'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(tier, 3);
    assert_eq!(snapshot, None);
    assert_eq!(node.restore_tier("_sys"), Some(Tier::Replay));
}

/// The rank of this node's event `n` in a test log, where `seq` and `lam` are both `n`.
fn own(n: u64, ts: &str, dev: &str) -> Rank {
    Rank {
        lam: n,
        ts: Some(ts.to_owned()),
        dev: dev.to_owned(),
        seq: n,
    }
}

// ---------------------------------------------------------------------------------------
// §4.5 — this device's own appended lines, applied in place
// ---------------------------------------------------------------------------------------

/// A `profile` row's `d`.
fn named(name: &str) -> String {
    format!(r#"{{"display_name":"{name}"}}"#)
}

/// `line` as the first line of a batch of `n` events (`spec/protocol.md §4.1`).
fn heading(line: &str, n: u64) -> String {
    line.replacen(r#""op""#, &format!(r#""batch":{n},"op""#), 1)
}

/// A store whose tables hold one own event, `profile/a`, and a row no log holds. Only a
/// rebuild removes that row, so finding it later shows the tables were not rebuilt, and
/// missing it shows they were. Returns the fixture, a `ts` a minute old, and the device.
fn marked() -> (Fixture, String, String) {
    let mut fixture = Fixture::open(HELLO_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(&named("first")),
    ));
    fixture.rematerialize();
    fixture
        .store
        .conn()
        .execute(
            "INSERT INTO profile (id, display_name) VALUES ('marker', 'not in any log')",
            [],
        )
        .unwrap();
    (fixture, ts, dev)
}

/// Whether the row [`marked`] put in is still there.
fn has_marker(fixture: &Fixture) -> bool {
    fixture.cell("profile", "marker", "display_name") == "not in any log"
}

/// Catch up with this device's own file, as a node does after its own writes.
fn catch_up(fixture: &mut Fixture) -> Refreshed {
    let dev = fixture.dev.clone();
    fixture
        .store
        .refresh_own(&dev, &store::cutoff_now())
        .unwrap()
}

/// The digests of what the tables hold now, and of what a replay of the whole log builds
/// in the same store (`spec/protocol.md §4.5`, the definition).
type Digests = (String, String, String);
fn held_and_replayed(fixture: &mut Fixture) -> (Digests, Digests) {
    let held = fixture.digests("profile");
    fixture.rematerialize();
    (held, fixture.digests("profile"))
}

/// `spec/protocol.md §4.5` — "An implementation that applies events one at a time instead
/// of replaying ... MUST give the same result as the replay."
///
/// The lines this device appended to its own file are applied to the tables without a
/// rebuild: the row no log holds is still there, the restore record is the one from
/// before, and the whole tail costs one commit. The tail holds a put, an amendment, a
/// delete, events for a table `schema.sql` does not declare, a whole batch, and three
/// lines the replay skips without a trace. What the tables then hold is what the replay
/// builds.
#[test]
fn test_spec_4_5_own_tail_applied_in_place_equals_the_replay() {
    let (mut fixture, ts, dev) = marked();
    let record = fixture.store.restore_record().cloned();
    let commits = commits_so_far(fixture.store.path());

    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "a",
        Some(&named("amended")),
    ));
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "profile",
        "b",
        Some(&named("gone soon")),
    ));
    fixture.append(&event(4, 4, &ts, &dev, "profile", "b", None));
    fixture.append(&event(5, 5, &ts, &dev, "ghost", "g1", Some("{}")));
    fixture.append(&event(6, 6, &ts, &dev, "ghost", "g2", None));
    fixture.append("not an envelope");
    fixture.append(
        &event(7, 7, &ts, &dev, "profile", "x", Some(&named("another app"))).replacen(
            r#""app":"hello""#,
            r#""app":"other""#,
            1,
        ),
    );
    fixture.append(
        &event(8, 8, &ts, &dev, "profile", "y", Some(&named("no seq"))).replacen(
            r#""seq":8,"#,
            "",
            1,
        ),
    );
    fixture.append(&heading(
        &event(8, 8, &ts, &dev, "profile", "c", Some(&named("batched"))),
        2,
    ));
    fixture.append(&event(
        9,
        9,
        &ts,
        &dev,
        "profile",
        "d",
        Some(&named("batched too")),
    ));

    assert_eq!(catch_up(&mut fixture), Refreshed::Applied);
    assert!(has_marker(&fixture), "the tables were rebuilt");
    assert_eq!(fixture.store.restore_record().cloned(), record);
    assert_eq!(
        commits_so_far(fixture.store.path()),
        commits + 1,
        "ten appended lines, one transaction"
    );
    assert_eq!(fixture.cell("profile", "a", "display_name"), "amended");
    assert_eq!(fixture.cell("profile", "d", "display_name"), "batched too");
    assert!(fixture.store.is_tombstoned("profile", "b").unwrap());
    assert!(fixture.store.is_tombstoned("ghost", "g2").unwrap());
    assert!(!fixture.store.is_stale().unwrap());

    // Nothing moved since, so nothing is read and nothing is written.
    assert_eq!(catch_up(&mut fixture), Refreshed::Current);
    assert_eq!(commits_so_far(fixture.store.path()), commits + 1);

    fixture
        .store
        .conn()
        .execute("DELETE FROM profile WHERE id = 'marker'", [])
        .unwrap();
    let (held, replayed) = held_and_replayed(&mut fixture);
    assert_eq!(held, replayed);
}

/// `spec/protocol.md §4.5` — "It MUST compare each event's `(lam, ts, dev)` against the
/// current winner of its row and apply the event only when it ranks later, for a `del` as
/// for a `put`."
///
/// Another device's events hold two rows at `lam` 50. This device then appends a put for
/// one and a delete for the other at `lam` 5, which a writer that had not read the other
/// file would do. Applied in place, neither changes its row, and the tables are what the
/// replay builds.
#[test]
fn test_spec_4_5_own_event_ranking_below_the_winner_does_not_overwrite_it() {
    let (mut fixture, ts, dev) = marked();
    let log_dir = fixture.log_path().parent().unwrap().to_owned();
    let other = log_dir.join("zzzzzzzz.jsonl");
    for (seq, id) in [(1, "kept"), (2, "kept too")] {
        hand_append(
            &other,
            &event(
                seq,
                50,
                &ts,
                "zzzzzzzz",
                "profile",
                id,
                Some(&named("theirs")),
            ),
            "\n",
        );
    }
    fixture.rematerialize();

    fixture.append(&event(
        2,
        5,
        &ts,
        &dev,
        "profile",
        "kept",
        Some(&named("ours, earlier")),
    ));
    fixture.append(&event(3, 6, &ts, &dev, "profile", "kept too", None));
    assert_eq!(catch_up(&mut fixture), Refreshed::Applied);
    assert_eq!(fixture.cell("profile", "kept", "display_name"), "theirs");
    assert_eq!(
        fixture.cell("profile", "kept too", "display_name"),
        "theirs"
    );
    assert!(!fixture.store.is_tombstoned("profile", "kept too").unwrap());
    assert_eq!(
        fixture.store.rank("profile", "kept").unwrap().unwrap().lam,
        50
    );

    let (held, replayed) = held_and_replayed(&mut fixture);
    assert_eq!(held, replayed);
}

/// `spec/protocol.md §10.5` — "A node MUST notice a segment that another program created,
/// grew or replaced under `data/`, and re-materialize".
///
/// Another device's file that appears, grows or vanishes beside this device's own
/// appended lines is not an own tail: the tables are rebuilt each time, and hold the
/// other device's rows as well as this device's.
#[test]
fn test_spec_10_5_a_foreign_segment_beside_an_own_tail_is_rebuilt() {
    let (mut fixture, ts, dev) = marked();
    let other = fixture.log_path().parent().unwrap().join("zzzzzzzz.jsonl");

    // It appears, while the own file grows too.
    hand_append(
        &other,
        &event(
            1,
            20,
            &ts,
            "zzzzzzzz",
            "profile",
            "theirs",
            Some(&named("one")),
        ),
        "\n",
    );
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "b",
        Some(&named("ours")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "theirs", "display_name"), "one");
    assert_eq!(fixture.cell("profile", "b", "display_name"), "ours");

    // It grows, and nothing else moves.
    hand_append(
        &other,
        &event(
            2,
            21,
            &ts,
            "zzzzzzzz",
            "profile",
            "theirs",
            Some(&named("two")),
        ),
        "\n",
    );
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert_eq!(fixture.cell("profile", "theirs", "display_name"), "two");

    // It vanishes, while the own file grows.
    fs::remove_file(&other).unwrap();
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "profile",
        "c",
        Some(&named("ours")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert_eq!(
        fixture.cell("profile", "theirs", "display_name"),
        "<MISSING>"
    );
    assert_eq!(fixture.cell("profile", "c", "display_name"), "ours");
    assert_eq!(catch_up(&mut fixture), Refreshed::Current);
}

/// An own file that is shorter than the tables were built from is not an append, and one
/// the tables were built without is not a tail: both are rebuilt.
#[test]
fn test_an_own_file_that_shrank_or_is_new_is_rebuilt() {
    let (mut fixture, ts, dev) = marked();
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "b",
        Some(&named("second")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Applied);
    assert!(has_marker(&fixture));

    // An older copy put back: the first line only.
    let whole = fs::read_to_string(fixture.log_path()).unwrap();
    let first = whole.split_inclusive('\n').next().unwrap();
    fs::write(fixture.log_path(), first).unwrap();
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "b", "display_name"), "<MISSING>");
    assert_eq!(fixture.cell("profile", "a", "display_name"), "first");

    // Tables built while this device had no file at all hold no length for it.
    let mut fresh = Fixture::open(HELLO_DDL);
    let dev = fresh.dev.clone();
    fs::remove_file(fresh.log_path()).unwrap();
    fresh.rematerialize();
    fresh.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(&named("first")),
    ));
    assert_eq!(catch_up(&mut fresh), Refreshed::Rebuilt);
    assert_eq!(fresh.cell("profile", "a", "display_name"), "first");
}

/// `spec/protocol.md §4.1` — a line without its newline is a torn append and no reader
/// takes it. A tail that ends in one is rebuilt, and so is the tail that later finishes
/// the line, because it begins inside a line.
#[test]
fn test_spec_4_1_an_own_tail_without_its_newline_is_rebuilt() {
    let (mut fixture, ts, dev) = marked();
    let line = event(2, 2, &ts, &dev, "profile", "b", Some(&named("torn")));
    let (head, rest) = line.split_at(line.len() / 2);
    hand_append(&fixture.log_path(), head, "");
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "b", "display_name"), "<MISSING>");
    assert_eq!(catch_up(&mut fixture), Refreshed::Current);

    hand_append(&fixture.log_path(), rest, "\n");
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert_eq!(fixture.cell("profile", "b", "display_name"), "torn");

    // A whole JSON object that lacks only its newline is torn all the same.
    hand_append(
        &fixture.log_path(),
        &event(3, 3, &ts, &dev, "profile", "c", Some(&named("no newline"))),
        "",
    );
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert_eq!(fixture.cell("profile", "c", "display_name"), "<MISSING>");
}

/// `spec/protocol.md §4.1` — "A reader MUST NOT materialize or serve the lines of such a
/// batch to an app".
///
/// A batch that reached the disk short in the own tail is rebuilt, and its lines are in
/// no table. When the lines that complete it arrive, the tail begins inside the batch;
/// it is rebuilt again, and the whole batch is in the tables as the replay has it.
#[test]
fn test_spec_4_1_a_short_batch_in_an_own_tail_is_rebuilt() {
    let (mut fixture, ts, dev) = marked();
    fixture.append(&heading(
        &event(
            2,
            2,
            &ts,
            &dev,
            "profile",
            "b",
            Some(&named("one of three")),
        ),
        3,
    ));
    fixture.append(&event(
        3,
        3,
        &ts,
        &dev,
        "profile",
        "c",
        Some(&named("two of three")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.count("profile"), 1, "a short batch reached a table");

    fixture.append(&event(
        4,
        4,
        &ts,
        &dev,
        "profile",
        "d",
        Some(&named("three of three")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert_eq!(fixture.cell("profile", "b", "display_name"), "one of three");
    assert_eq!(fixture.cell("profile", "c", "display_name"), "two of three");
    assert_eq!(
        fixture.cell("profile", "d", "display_name"),
        "three of three"
    );

    // The batch is whole now, so a line after it stands alone and is applied in place.
    fixture
        .store
        .conn()
        .execute(
            "INSERT INTO profile (id, display_name) VALUES ('marker', 'not in any log')",
            [],
        )
        .unwrap();
    fixture.append(&event(
        5,
        5,
        &ts,
        &dev,
        "profile",
        "e",
        Some(&named("after")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Applied);
    assert!(has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "e", "display_name"), "after");
}

/// `spec/protocol.md §4.5` — "An event left out under §4.4 for being too far ahead MUST be
/// applied once the clock brings it inside the horizon".
///
/// An own tail line more than the horizon ahead is rebuilt, not applied in place: the
/// rebuild is what records the instant the tables fall behind the replay. The line is in
/// no table now, and it is in the table once the horizon passes it.
#[test]
fn test_spec_4_5_an_own_tail_line_past_the_horizon_is_rebuilt_and_comes_due() {
    let (mut fixture, _ts, dev) = marked();
    let ahead = ts_offset_secs(3 * 24 * 60 * 60);
    fixture.append(&event(
        2,
        2,
        &ahead,
        &dev,
        "profile",
        "b",
        Some(&named("early")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "b", "display_name"), "<MISSING>");
    assert_eq!(catch_up(&mut fixture), Refreshed::Current);

    // Four days on, the line is inside the horizon; the cutoff is the clock a test can move.
    let later = store::cutoff_from(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(96));
    fixture.store.restore(&later).unwrap();
    assert_eq!(fixture.cell("profile", "b", "display_name"), "early");
}

/// `spec/app-contract.md §4.5` — changing `schema.sql` rematerializes from the logs. An
/// own tail beside a changed schema is rebuilt into the new tables, not applied to the
/// old ones.
#[test]
fn test_spec_app_contract_4_5_an_own_tail_under_a_changed_schema_is_rebuilt() {
    let (fixture, ts, dev) = marked();
    let mut state = State::load(&fixture.node.paths().local_state()).unwrap();
    fixture.store.save_to(&mut state);
    let recorded = state.get(APP).unwrap().materialized.clone();
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "profile",
        "b",
        Some(r#"{"display_name":"second","nickname":"two"}"#),
    ));
    let root = fixture.release();

    let widened = "CREATE TABLE profile (
        id           VARCHAR PRIMARY KEY,
        display_name VARCHAR NOT NULL,
        nickname     VARCHAR
    );";
    let mut fixture = Fixture::open_untouched(root, widened);
    fixture.store.restore_watermark(recorded);
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    assert_eq!(fixture.cell("profile", "b", "nickname"), "two");
    assert_eq!(fixture.cell("profile", "a", "nickname"), "<NULL>");
}

/// Two lines with one `(lam, ts, dev, seq)` have no order but the order the replay reads
/// them in, which an event applied in place does not know. A tail line that ties with
/// its row's winner is rebuilt, and the tables are what the replay builds.
#[test]
fn test_an_own_tail_line_that_ties_with_the_winner_is_rebuilt() {
    let (mut fixture, ts, dev) = marked();
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "profile",
        "a",
        Some(&named("the same rank")),
    ));
    assert_eq!(catch_up(&mut fixture), Refreshed::Rebuilt);
    assert!(!has_marker(&fixture));
    let (held, replayed) = held_and_replayed(&mut fixture);
    assert_eq!(held, replayed);
    assert_eq!(fixture.cell("profile", "a", "display_name"), "first");
}
