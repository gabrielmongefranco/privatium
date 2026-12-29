// This file is part of Privatium
// crates/privatium-core/src/local.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: local/state.jsonl — the node-local state of spec/protocol.md §3. Never synced, never backed
//          up, and never required for restore. It holds one record per app — the Lamport
//          counter, the highest `seq` seen per device, and whether the node's own head still
//          waits for a pass to confirm it — the peer hints of
//          spec/data-dictionary.md §3.7, and whether the first-start question of
//          spec/app-contract.md §9 still waits for the owner's answer.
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

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Result, io_at};

/// What this node knows about one app's log without having to read it.
///
/// Everything here is **recoverable from the logs**, and that is the point: nothing about
/// correctness may depend on this file. `spec/protocol.md §3` says `local/` is not required
/// for restore, `AGENTS.md` says never sync it, and `docs/backup-and-restore.md` tells
/// owners to copy `data/` and nothing else. A node whose `local/` has been deleted must come
/// back with the same Lamport counter, and
/// `test_spec_4_3_lamport_survives_restart` checks exactly that, twice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The app slug this record is about.
    pub app: String,
    /// The Lamport counter as of the last flush (`§4.3`).
    pub lam: u64,
    /// The highest `seq` seen per device, whether the event was accepted or not.
    ///
    /// Two jobs. It tells a later start which lines it has already looked at, so a
    /// `§4.4` rejection is reported once rather than on every restart; and it is what a
    /// peer's heads are compared against (`§10.1`).
    #[serde(default)]
    pub heads: BTreeMap<String, u64>,
    /// What the app's `cache/<slug>.sqlite` was last built from.
    ///
    /// The `schema.sql` hash and a length per log segment. Two jobs, both of them
    /// "notice that the tables are stale": a changed hash is `spec/app-contract.md §4.5`'s
    /// rematerialize-on-schema-change, and a changed length is a line someone appended by
    /// hand, which `apps/hello/README.md` blesses and expects to see on the next page load
    /// rather than the next restart.
    ///
    /// It goes here rather than in a file of its own because `spec/protocol.md §3` shows
    /// `local/` holding `state.jsonl` and nothing else, and because it is a cache in
    /// exactly the way the rest of this record is: lose it and the next start
    /// rematerializes, which costs work and no data.
    ///
    ///
    /// It also carries which restore tier built the tables and from which snapshot
    /// (`store::RestoreRecord`). Node-local for the same reason as the rest: a tier is a
    /// fact about this node's cache, and copying it to another machine would be a lie.
    ///
    /// `#[serde(default)]` so a `state.jsonl` written without this field still loads.
    #[serde(default)]
    pub materialized: crate::store::Materialized,
    /// Whether this node's own head in the log still waits for a completed sync pass with
    /// another member of its cluster to confirm it (`spec/protocol.md §4.1`).
    ///
    /// The one fact in a record that the logs cannot give back: once the recovered heads
    /// are written beside it, a later start finds them matching the files and has no
    /// other way to know the head was never confirmed. Set while the log is held for
    /// confirmation and cleared by the pass that confirms it. Written only while set, and
    /// `#[serde(default)]` so a record without it reads as confirmed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
    /// When the record was written. For a human reading the file; nothing parses it.
    pub at: String,
}

/// One remembered peer (`spec/data-dictionary.md §3.7`): the node that admitted this one,
/// or one the owner named. A hint and never authority — a `sys_device` row for the peer
/// supersedes it — and it holds no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHint {
    /// The peer's Node ID.
    pub id: String,
    /// The peer's X25519 static public key, base64, which a channel to it is keyed on.
    pub x25519_pub: String,
    /// The URL it was joined at or the owner typed, when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// The `peers` line of `local/state.jsonl`: every hint, in one record apart from the
/// per-app ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PeersLine {
    peers: Vec<PeerHint>,
    /// When the line was written. For a human reading the file; nothing parses it.
    #[serde(default)]
    at: String,
}

/// The `welcome` line of `local/state.jsonl`, present only while the first-start question
/// of `spec/app-contract.md §9` waits for the owner's answer.
///
/// Unlike the rest of this file it cannot be rebuilt from the logs. Losing it only means
/// the question is not asked, and no example record is ever added without an answer, so
/// a lost line costs the owner a question and never adds data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WelcomeLine {
    welcome: WelcomeState,
    /// When the line was written. For a human reading the file; nothing parses it.
    #[serde(default)]
    at: String,
}

/// The one value a `welcome` line holds. Any other value fails to parse, so the line is
/// skipped as unreadable and the question is not asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WelcomeState {
    Pending,
}

/// `local/state.jsonl`, loaded.
///
/// One JSON object per line, last record wins per app — which is what the extension means.
/// Rewritten whole on [`flush`](Self::flush) rather than appended to: the file holds one
/// line per app, a full rewrite compacts it for free, and `AGENTS.md` invariant 3's
/// append-only rule governs **log files** under `data/`, not this. One further line,
/// present only once a peer is known, holds the peer hints of
/// `spec/data-dictionary.md §3.7`, and another, present only while the first-start
/// question waits for an answer, is the [`WelcomeLine`].
#[derive(Debug, Clone)]
pub struct State {
    path: PathBuf,
    records: BTreeMap<String, Record>,
    peers: Vec<PeerHint>,
    welcome_pending: bool,
    dirty: bool,
}

impl State {
    /// Read `local/state.jsonl`, or start empty if it is absent.
    ///
    /// A line that does not parse, including one that is not valid UTF-8, is skipped
    /// rather than fatal. This is a cache: refusing to start because a disposable file got
    /// scrambled would turn a shrug into an outage, and the logs hold everything this file
    /// remembers anyway.
    pub fn load(path: &Path) -> Result<Self> {
        let mut state = Self {
            path: path.to_path_buf(),
            records: BTreeMap::new(),
            peers: Vec::new(),
            welcome_pending: false,
            dirty: false,
        };

        // Read as bytes and decoded line by line, so one damaged byte costs one line.
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(state),
            Err(error) => return Err(io_at(path)(error)),
        };

        let mut lines = 0usize;
        let mut peer_lines = 0usize;
        let mut welcome_lines = 0usize;
        for raw in bytes
            .split(|byte| *byte == b'\n')
            .filter(|raw| !raw.trim_ascii().is_empty())
        {
            lines += 1;
            let Ok(line) = std::str::from_utf8(raw.strip_suffix(b"\r").unwrap_or(raw)) else {
                continue;
            };
            if let Ok(record) = serde_json::from_str::<Record>(line) {
                state.records.insert(record.app.clone(), record);
            } else if let Ok(peers) = serde_json::from_str::<PeersLine>(line) {
                state.peers = peers.peers;
                peer_lines += 1;
            } else if serde_json::from_str::<WelcomeLine>(line).is_ok() {
                state.welcome_pending = true;
                welcome_lines += 1;
            }
        }

        // More lines than records means an older build appended rather than rewrote, or a
        // record was dropped. Marking it dirty makes the next flush compact the file.
        state.dirty = lines != state.records.len() + peer_lines.min(1) + welcome_lines.min(1);
        Ok(state)
    }

    /// What is known about one app, if anything.
    #[must_use]
    pub fn get(&self, app: &str) -> Option<&Record> {
        self.records.get(app)
    }

    /// The remembered peers (`spec/data-dictionary.md §3.7`), by ID.
    #[must_use]
    pub fn peers(&self) -> &[PeerHint] {
        &self.peers
    }

    /// Remember a peer, replacing what was held for its ID; a hint with a URL keeps it
    /// when the new one names none.
    pub fn remember_peer(&mut self, hint: PeerHint) {
        let mut hint = hint;
        if let Some(index) = self.peers.iter().position(|p| p.id == hint.id) {
            if hint.url.is_none() {
                hint.url.clone_from(&self.peers[index].url);
            }
            if self.peers[index] == hint {
                return;
            }
            self.peers[index] = hint;
        } else {
            self.peers.push(hint);
            self.peers.sort_by(|a, b| a.id.cmp(&b.id));
        }
        self.dirty = true;
    }

    /// Whether the first-start question of `spec/app-contract.md §9` waits for the
    /// owner's answer.
    #[must_use]
    pub fn welcome_pending(&self) -> bool {
        self.welcome_pending
    }

    /// Mark the first-start question as waiting for an answer, or as settled.
    pub fn set_welcome_pending(&mut self, pending: bool) {
        if self.welcome_pending != pending {
            self.welcome_pending = pending;
            self.dirty = true;
        }
    }

    /// Record what is now known about one app's log.
    ///
    /// Leaves the materialization watermark alone: the log counter and the cache's state
    /// are set by different callers at different moments, and folding them into one write
    /// would mean whichever ran second erased the other.
    pub fn set(&mut self, app: &str, lam: u64, heads: BTreeMap<String, u64>) {
        self.update(app, |record| {
            record.lam = lam;
            record.heads = heads;
        });
    }

    /// Record whether one app's own head still waits for a pass to confirm it.
    pub fn set_unconfirmed(&mut self, app: &str, unconfirmed: bool) {
        self.update(app, |record| record.unconfirmed = unconfirmed);
    }

    /// Record what one app's `cache/<slug>.sqlite` was built from.
    pub fn set_materialized(&mut self, app: &str, materialized: crate::store::Materialized) {
        self.update(app, |record| record.materialized = materialized);
    }

    /// Amend one app's record in place, marking the file dirty only if something changed.
    ///
    /// The comparison deliberately ignores `at`. It is a human-readable breadcrumb that
    /// nothing parses, and including it would make every call a change — which would
    /// rewrite `local/state.jsonl` on every request, because the read path calls
    /// `refresh`.
    fn update<F: FnOnce(&mut Record)>(&mut self, app: &str, amend: F) {
        let existing = self.records.get(app);
        let mut amended = existing.cloned().unwrap_or_else(|| Record {
            app: app.to_owned(),
            ..Record::default()
        });
        amend(&mut amended);

        // Compare with `at` held equal, so only the facts count.
        amended
            .at
            .clone_from(&existing.map(|r| r.at.clone()).unwrap_or_default());
        if existing == Some(&amended) {
            return;
        }

        amended.at = crate::log::now();
        self.records.insert(app.to_owned(), amended);
        self.dirty = true;
    }

    /// Write the file, if anything changed.
    ///
    /// Temp file then rename, so a crash mid-write leaves the previous state rather than
    /// half of this one. The temp file is not fsynced first: a `local/` that loses its last
    /// update is a `local/` that makes the next start do a little more work, which is the
    /// worst thing that can happen to a cache. The directory is flushed after the rename
    /// where the platform can (`crate::durable`), which costs nothing and keeps the
    /// replacement from being the half that is lost.
    pub fn flush(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }

        let mut out = String::new();
        for record in self.records.values() {
            out.push_str(&serde_json::to_string(record)?);
            out.push('\n');
        }
        if !self.peers.is_empty() {
            out.push_str(&serde_json::to_string(&PeersLine {
                peers: self.peers.clone(),
                at: crate::log::now(),
            })?);
            out.push('\n');
        }
        if self.welcome_pending {
            out.push_str(&serde_json::to_string(&WelcomeLine {
                welcome: WelcomeState::Pending,
                at: crate::log::now(),
            })?);
            out.push('\n');
        }

        let temp = self.path.with_extension("jsonl.tmp");
        fs::write(&temp, out.as_bytes()).map_err(io_at(&temp))?;
        fs::rename(&temp, &self.path).map_err(io_at(&self.path))?;
        if let Some(dir) = self.path.parent() {
            crate::durable::sync_dir(dir).map_err(io_at(dir))?;
        }

        self.dirty = false;
        Ok(())
    }

    /// The file this state came from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_file_loads_as_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::load(&dir.path().join("state.jsonl")).unwrap();
        assert!(state.get("_sys").is_none());
    }

    #[test]
    fn a_record_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");

        let mut state = State::load(&path).unwrap();
        state.set("_sys", 42, BTreeMap::from([("as3nn9tm".to_owned(), 7)]));
        state.flush().unwrap();

        let reloaded = State::load(&path).unwrap();
        let record = reloaded.get("_sys").unwrap();
        assert_eq!(record.lam, 42);
        assert_eq!(record.heads.get("as3nn9tm"), Some(&7));
    }

    /// Last record wins, and the rewrite compacts. A file that has accumulated several
    /// records for one app must load as one and be written back as one.
    #[test]
    fn duplicate_records_collapse_and_the_file_is_compacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        fs::write(
            &path,
            "{\"app\":\"_sys\",\"lam\":1,\"at\":\"x\"}\n{\"app\":\"_sys\",\"lam\":9,\"at\":\"y\"}\n",
        )
        .unwrap();

        let mut state = State::load(&path).unwrap();
        assert_eq!(state.get("_sys").unwrap().lam, 9);

        state.flush().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    /// A scrambled cache is a shrug, not an outage.
    #[test]
    fn a_line_that_does_not_parse_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        fs::write(
            &path,
            "not json at all\n{\"app\":\"hello\",\"lam\":3,\"at\":\"z\"}\n",
        )
        .unwrap();

        let state = State::load(&path).unwrap();
        assert_eq!(state.get("hello").unwrap().lam, 3);
    }

    /// A line that is not valid UTF-8 is skipped like any other line that does not parse,
    /// the records on the other lines are kept, and the next flush leaves the line out.
    #[test]
    fn a_line_that_is_not_utf8_is_skipped_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        let mut bytes = b"{\"app\":\"_sys\",\"lam\":4,\"at\":\"x\"}\r\n".to_vec();
        bytes.extend_from_slice(b"{\"app\":\"\xff\xfe\",\"lam\":8,\"at\":\"y\"}\n");
        bytes.extend_from_slice(b"{\"app\":\"hello\",\"lam\":3,\"at\":\"z\"}");
        fs::write(&path, &bytes).unwrap();

        let mut state = State::load(&path).unwrap();
        assert_eq!(state.get("_sys").unwrap().lam, 4);
        assert_eq!(state.get("hello").unwrap().lam, 3);
        assert_eq!(state.records.len(), 2);
        assert!(
            state.dirty,
            "a skipped line must mark the file for rewriting"
        );

        state.flush().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    /// The peers line rides beside the app records, survives a reload, and is replaced
    /// per ID rather than appended to (`spec/data-dictionary.md §3.7`).
    #[test]
    fn peer_hints_round_trip_beside_the_app_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        let mut state = State::load(&path).unwrap();
        state.set("_sys", 3, BTreeMap::new());
        state.remember_peer(PeerHint {
            id: "as3nn9tm".into(),
            x25519_pub: "AAAA".into(),
            url: Some("http://192.0.2.5:8420".into()),
        });
        state.flush().unwrap();

        let mut reloaded = State::load(&path).unwrap();
        assert_eq!(reloaded.get("_sys").unwrap().lam, 3);
        assert_eq!(reloaded.peers().len(), 1);
        assert_eq!(
            reloaded.peers()[0].url.as_deref(),
            Some("http://192.0.2.5:8420")
        );
        assert!(!reloaded.dirty, "a clean reload must not rewrite the file");

        // A later hint without a URL keeps the one held; a new key replaces the old.
        reloaded.remember_peer(PeerHint {
            id: "as3nn9tm".into(),
            x25519_pub: "BBBB".into(),
            url: None,
        });
        assert_eq!(reloaded.peers()[0].x25519_pub, "BBBB");
        assert_eq!(
            reloaded.peers()[0].url.as_deref(),
            Some("http://192.0.2.5:8420")
        );
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
    }

    /// The welcome line survives a reload beside the other lines and disappears once the
    /// question is settled (`spec/app-contract.md §9`).
    #[test]
    fn the_welcome_line_round_trips_and_is_removed_once_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        let mut state = State::load(&path).unwrap();
        state.set("_sys", 3, BTreeMap::new());
        state.set_welcome_pending(true);
        state.flush().unwrap();

        let mut reloaded = State::load(&path).unwrap();
        assert!(reloaded.welcome_pending());
        assert!(!reloaded.dirty, "a clean reload must not rewrite the file");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);

        reloaded.set_welcome_pending(false);
        reloaded.flush().unwrap();
        let settled = State::load(&path).unwrap();
        assert!(!settled.welcome_pending());
        assert_eq!(settled.get("_sys").unwrap().lam, 3);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    /// A `welcome` line with a value this build does not know asks nothing.
    #[test]
    fn an_unknown_welcome_value_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        fs::write(&path, "{\"welcome\":\"answered\",\"at\":\"x\"}\n").unwrap();
        assert!(!State::load(&path).unwrap().welcome_pending());
    }

    /// The pending confirmation survives a reload, is left alone by a change of heads,
    /// and leaves the line as an older build wrote it once cleared.
    #[test]
    fn the_unconfirmed_flag_round_trips_and_defaults_to_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");
        fs::write(&path, "{\"app\":\"_sys\",\"lam\":2,\"at\":\"x\"}\n").unwrap();
        let mut state = State::load(&path).unwrap();
        assert!(!state.get("_sys").unwrap().unconfirmed);

        state.set_unconfirmed("_sys", true);
        state.set("_sys", 5, BTreeMap::new());
        state.flush().unwrap();
        let mut reloaded = State::load(&path).unwrap();
        assert!(reloaded.get("_sys").unwrap().unconfirmed);

        reloaded.set_unconfirmed("_sys", false);
        reloaded.flush().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("unconfirmed"), "{text}");
    }

    #[test]
    fn flushing_unchanged_state_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.jsonl");

        let mut state = State::load(&path).unwrap();
        state.flush().unwrap();
        assert!(!path.exists(), "an empty, unchanged state created a file");
    }
}
