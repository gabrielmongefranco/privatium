// This file is part of Privatium
// crates/privatium-core/src/store/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: One app's cache/<slug>.sqlite: the framework's connection that materializes it from the log
//          or from a snapshot (spec/protocol.md §5.3), the read-only sandboxed connection app
//          SQL gets (spec/app-contract.md §7), the incremental apply of this node's events
//          and, by rank, of other devices' (§4.5) and of the lines this node appended to its
//          own file since the tables were last current, the watermark that notices a log
//          someone appended to by hand, and the record of which restore tier built the tables.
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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;
use thiserror::Error;

use crate::config::Paths;

mod csv;
pub mod decimal;
pub(crate) mod events;
pub mod materialize;
pub mod normalize;
pub mod params;
pub(crate) mod query;
pub mod restore;
pub mod sandbox;
pub mod schema;
pub mod snapshot;
pub mod validate;

pub use decimal::Decimal;
pub use materialize::Rank;
pub use params::Params;
pub use restore::{Restored, SkipReason, Skipped, Tier};
pub use schema::{Column, Index, Kind, Schema, Table, View};
pub use snapshot::{
    LogRetention, Manifest, ManifestTable, Pruned, Retention, Snapshot, SnapshotError, SnapshotId,
    SnapshotJob, SnapshotPolicy, TableCheck, Verification,
};
pub use validate::{Violation, validate};

use events::Event;

/// The framework's own `schema.sql`, for `_sys`.
///
/// `_sys` is an app (`docs/plans/phase-1.md §2.6`) and gets no special machinery — only a
/// DDL that lives in the binary rather than in a folder, because it has no folder.
pub const SYS_DDL: &str = include_str!("sys.sql");

/// `§4.4`'s horizon: an event more than this far ahead is not materialized.
const MAX_FUTURE_HOURS: i64 = 24;

/// The framework's per-app health facts, in the `_sys` cache (`spec/data-dictionary.md §4`).
///
/// Node-local by nature — a restore tier is a fact about **this** node's cache — so it is a
/// table the framework writes into `cache/_sys.sqlite` rather than an event in the
/// replicated `_sys` log. Disposable, like everything in `cache/`.
const HEALTH_TABLE: &str = "pv_health";

/// What the framework keeps in the `_sys` cache beside the declared objects, as
/// `(type, name)`: the health view and the two tables behind it, which outlive a rebuild of
/// the `_sys` tables (`spec/data-dictionary.md §4`).
const SYS_FRAMEWORK_OBJECTS: [(&str, &str); 3] = [
    ("table", HEALTH_TABLE),
    ("table", "pv_peer"),
    ("view", "v_health"),
];

/// How long the framework's connection waits for a reader before a write fails.
const BUSY: Duration = Duration::from_secs(5);

/// Anything that can go wrong maintaining a cache database.
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite refused.
    #[error("sqlite: {0}")]
    Sql(#[source] rusqlite::Error),

    /// A `schema.sql` is not something that can be materialized, or a log directory could
    /// not be read.
    #[error("schema.sql: {problem}")]
    Schema {
        /// What is wrong with it.
        problem: String,
    },

    /// A snapshot directory could not be written, read, or pruned (`spec/protocol.md §5`).
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

/// Which tier built the tables, and from which snapshot (`spec/protocol.md §5.3`, "MUST
/// record which tier succeeded").
///
/// Node-local: it describes this node's cache and would be actively wrong on another
/// machine (`spec/data-dictionary.md §1`), which is why it lives in `local/state.jsonl`
/// through [`Materialized`] and is never an event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreRecord {
    /// The tier.
    pub tier: Tier,
    /// The newest snapshot at the time, whether or not the tier used it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// When, as a `ts`.
    pub at: String,
}

/// What was recorded about a materialization, so a later run can tell it is still valid.
///
/// Lives inside `local::Record` and therefore inside `local/state.jsonl` — the file
/// `spec/protocol.md §3` already names. No new file appears in `local/`, which is the same
/// rule `docs/plans/phase-1.md §2.2` applied to the CSRF secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Materialized {
    /// The `schema.sql` hash the tables were built from.
    ///
    /// `spec/app-contract.md §4.5`: changing `schema.sql` rematerializes from the logs.
    #[serde(default)]
    pub schema_hash: String,
    /// Segment file name → its length in bytes at the time of materialization.
    ///
    /// A hand-appended line changes a length, which is how `apps/hello/README.md`'s
    /// `echo >>` becomes visible without a restart.
    #[serde(default)]
    pub segments: BTreeMap<String, u64>,
    /// Which restore tier built the tables. `None` in a record that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreRecord>,
    /// The earliest `ts` among the events the tables leave out because it was more than
    /// `spec/protocol.md §4.4`'s horizon ahead when they were read, or `None`.
    ///
    /// Once the clock brings it inside the horizon, a replay would include that event
    /// although no segment changed, so the tables are stale from then on
    /// ([`Store::is_stale`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<String>,
}

impl Materialized {
    /// Whether the tables were built from the same schema and the same log bytes.
    ///
    /// The restore record is deliberately not compared: it says how the tables were built,
    /// not from what, and [`Store::refresh`] asks only the second question.
    #[must_use]
    pub fn same_inputs(&self, other: &Self) -> bool {
        self.schema_hash == other.schema_hash && self.segments == other.segments
    }

    /// Whether an event the tables left out for being too far ahead is now inside the
    /// horizon `cutoff`, so a replay would include it.
    #[must_use]
    pub fn deferred_due(&self, cutoff: &str) -> bool {
        let (Some(deferred), Ok(horizon)) =
            (self.deferred.as_deref(), cutoff.parse::<jiff::Timestamp>())
        else {
            return false;
        };
        deferred
            .parse::<jiff::Timestamp>()
            .is_ok_and(|at| at <= horizon)
    }

    /// Bytes across every segment — `v_health`'s `log_bytes`.
    #[must_use]
    pub fn log_bytes(&self) -> u64 {
        self.segments.values().sum()
    }
}

/// One reading of an app's log by [`Store::read_log_deferring`].
#[derive(Debug)]
pub(crate) struct LogRead {
    /// Every sane event, in file order.
    pub events: Vec<Event>,
    /// The earliest `ts` among the events left out for being past the cutoff
    /// (`spec/protocol.md §4.4`), or `None`.
    pub deferred: Option<String>,
    /// The file names of other devices' segments left out because they could not be
    /// read (`spec/protocol.md §10.5`).
    pub left_out: Vec<String>,
    /// Segment file name → the bytes read of it, which is the watermark a rebuild from
    /// this reading records (`events::LogRead::segments`).
    pub segments: BTreeMap<String, u64>,
}

/// What [`Store::refresh_own`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refreshed {
    /// The tables were current. Nothing was read past the stat and nothing was written.
    Current,
    /// The events this node appended to its own file since the tables were last current
    /// were applied to them. The restore record is as it was.
    Applied,
    /// The tables were rebuilt, as [`Store::refresh`] rebuilds them.
    Rebuilt,
}

/// What moved since the tables were last current, as [`Store::refresh_own`] sorts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moved {
    /// Nothing: the schema, every segment's length and the horizon are as they were.
    Nothing,
    /// One thing only: this device's own file is longer, `from` bytes then and `to` now.
    OwnTail { from: u64, to: u64 },
    /// Anything else. Only a rebuild answers for it.
    Other,
}

/// One app's materialized cache.
///
/// **Two connections, two jobs, one file.** The framework's connection ([`conn`](Self::conn))
/// reads the log and writes the tables. App SQL runs on a separate connection
/// ([`app_conn`](Self::app_conn)) opened read-only under the authorizer of
/// `spec/app-contract.md §7`; SQLite's locking lets it read while the framework writes,
/// so there is no privileged window to open and close — a rebuild, a restore and a
/// snapshot are ordinary calls on the store at any moment.
#[derive(Debug)]
pub struct Store {
    slug: String,
    path: PathBuf,
    log_dir: PathBuf,
    snap_dir: PathBuf,
    conn: Connection,
    schema: Schema,
    /// Whether this is `_sys`, which carries the framework's health table and view.
    is_sys: bool,
    /// `cache/_sys.sqlite`, attached as `sys` on every app connection
    /// (`spec/data-dictionary.md §4`). `None` for `_sys` itself.
    sys_path: Option<PathBuf>,
    watermark: Materialized,
    /// Whether `cache/<slug>.sqlite` did not exist when this store opened it, and no
    /// rebuild has happened since.
    ///
    /// `spec/protocol.md §3` calls `cache/` fully disposable and `§3.1` requires that
    /// deleting it loses nothing — and an owner who deletes it will usually leave `local/`
    /// alone, since `§3` says nothing about the two going together. A watermark read back
    /// from `local/state.jsonl` then describes tables that were in a file which no longer
    /// exists, and adopting it would let [`refresh`](Self::refresh) conclude an empty
    /// database is current. See [`restore_watermark`](Self::restore_watermark).
    fresh: bool,
    /// What the last [`restore`](Self::restore) on this instance did.
    restored: Option<Restored>,
    /// The device whose file a reading never leaves out, for an app's store that leaves
    /// out another device's file it cannot read (`spec/protocol.md §10.5`). `None`, as
    /// for `_sys`, leaves out nothing.
    own: Option<String>,
    /// The segments the last rebuild left out because they could not be read, by file
    /// name, with the length each had then. They are not in the watermark, so a restart
    /// reads them again, and a change of length makes the tables stale.
    unreadable: BTreeMap<String, u64>,
}

impl Store {
    /// Open — or create — `cache/<slug>.sqlite` with the framework's connection.
    pub fn open(paths: &Paths, slug: &str, ddl: &str) -> Result<Self, StoreError> {
        let schema = if ddl.trim().is_empty() {
            Schema::empty()
        } else {
            Schema::parse(ddl)?
        };
        Self::open_with(paths, slug, schema)
    }

    /// [`open`](Self::open) with a `schema.sql` that has already been parsed.
    ///
    /// The app loader parses the schema once, early, so a broken `schema.sql` is refused
    /// before a log is opened; parsing it again here would spin up a second in-memory
    /// database for nothing.
    pub fn open_with(paths: &Paths, slug: &str, schema: Schema) -> Result<Self, StoreError> {
        let path = paths.app_cache_db(slug);
        if let Some(parent) = path.parent() {
            crate::config::create_private_dir_all(parent).map_err(|source| StoreError::Schema {
                problem: format!("{}: {source}", parent.display()),
            })?;
        }

        // Before `Connection::open`, which creates the file if it is absent: afterwards
        // there is no way to tell a cache the owner deleted from one that was always here.
        let fresh = !path.is_file();
        let conn = Connection::open(&path).map_err(StoreError::Sql)?;
        Self::over(paths, slug, schema, conn, fresh)
    }

    /// A store whose tables are an in-memory database, over this app's log and snapshots
    /// where they are. Opening it creates and writes nothing under the data root, which
    /// is what [`predict_restore`] needs on a root no node has open.
    fn detached(paths: &Paths, slug: &str, schema: Schema) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(StoreError::Sql)?;
        Self::over(paths, slug, schema, conn, true)
    }

    /// The framework's connection, set up, and the store around it.
    fn over(
        paths: &Paths,
        slug: &str,
        schema: Schema,
        conn: Connection,
        fresh: bool,
    ) -> Result<Self, StoreError> {
        let path = paths.app_cache_db(slug);
        conn.busy_timeout(BUSY).map_err(StoreError::Sql)?;
        decimal::register(&conn).map_err(StoreError::Sql)?;
        // A view may read `$name` (`params`); on the framework's own connection every
        // placeholder is NULL, which is all a rebuild or a snapshot ever needs of one.
        params::register(&conn).map_err(StoreError::Sql)?;

        let is_sys = slug == crate::sys::SLUG;
        Ok(Self {
            slug: slug.to_owned(),
            path,
            log_dir: paths.app_log_dir(slug),
            snap_dir: paths.app_snap_dir(slug),
            conn,
            schema,
            is_sys,
            sys_path: (!is_sys).then(|| paths.app_cache_db(crate::sys::SLUG)),
            watermark: Materialized::default(),
            fresh,
            restored: None,
            own: None,
            unreadable: BTreeMap::new(),
        })
    }

    /// Leave out another device's segment that cannot be opened or read, such as a file a
    /// sync program keeps online only, instead of failing the read (`spec/protocol.md
    /// §10.5`). `own` is this node's device, whose file is never left out. For an app's
    /// store only: `_sys` decides who may connect and is never built without a file.
    pub(crate) fn leave_out_unreadable_except(&mut self, own: &str) {
        self.own = Some(own.to_owned());
    }

    /// Rebuild every table from the log — `spec/protocol.md §4.5`, in full. Tier 3.
    ///
    /// This is the definition. The incremental path in [`apply`](Self::apply) and the
    /// snapshot tiers in [`restore`](Self::restore) are optimizations that must agree with
    /// it (`docs/plans/phase-1.md §2.5`), and when in doubt this is the one that is right.
    pub fn materialize(&mut self, cutoff: &str) -> Result<(), StoreError> {
        // The watermark is the lengths the replay read, so a file that a file syncer
        // removes or grows around the read (`spec/protocol.md §10.5`) leaves the tables
        // stale rather than counted as read.
        let read = self.read_log_deferring(cutoff)?;
        self.replay_events(&read.events)?;
        self.watermark.segments = read.segments;
        self.watermark.deferred = read.deferred;
        self.note_left_out(read.left_out);
        Ok(())
    }

    /// The file names of the segments of other devices the last rebuild left out because
    /// they could not be read (`spec/protocol.md §10.5`), so a page can say which
    /// records it does not show.
    pub fn left_out(&self) -> impl Iterator<Item = &str> {
        self.unreadable.keys().map(String::as_str)
    }

    /// Take the segments a rebuild left out of the watermark, and remember the length
    /// each has now, so the tables count as current until one changes and a restart
    /// reads them again.
    pub(crate) fn note_left_out(&mut self, left_out: Vec<String>) {
        self.unreadable = left_out
            .into_iter()
            .filter_map(|name| {
                let len = self.watermark.segments.remove(&name)?;
                Some((name, len))
            })
            .collect();
    }

    /// The replay over an already-staged log, in one transaction.
    pub(crate) fn replay_events(&mut self, events: &[Event]) -> Result<(), StoreError> {
        self.in_transaction(|| {
            self.drop_undeclared()
                .and_then(|()| materialize::replay(&self.conn, &self.schema.tables, events))
                .and_then(|()| materialize::rebuild_winners(&self.conn, events))
                .and_then(|()| self.create_indexes())
                .and_then(|()| self.create_views())
        })?;
        self.note_rebuilt(Tier::Replay, None);
        Ok(())
    }

    /// Run `body` on the framework's connection in one immediate transaction: commit what
    /// it wrote, or roll it all back and return the error, whether `body` failed or the
    /// commit did. A rebuild writes a row per winning event, and each statement committed
    /// on its own would write and flush a journal file of its own while the node holds
    /// its lock.
    pub(crate) fn in_transaction(
        &self,
        body: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(StoreError::Sql)?;
        let done = body().and_then(|()| self.conn.execute_batch("COMMIT").map_err(StoreError::Sql));
        if done.is_err() {
            // SQLite keeps the transaction, and its lock on the file, open after a commit
            // that another connection's read made fail. Left open, it would refuse every
            // later transaction on this connection and every other connection's read.
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        done
    }

    /// Rematerialize if anything the tables were built from has changed.
    ///
    /// `apps/hello/README.md` blesses appending an event with `echo` and then **reloading
    /// the page** — not restarting the node. So the read path has to notice a log file
    /// that grew behind it. Comparing a stat of each segment against the watermark is
    /// cheap enough to do per request and is the whole mechanism.
    ///
    /// A rebuild goes through [`restore`](Self::restore), so a snapshot is used when one
    /// applies; [`restored`](Self::restored) says which tier did the work.
    ///
    /// Whatever moved, this rebuilds. [`refresh_own`](Self::refresh_own) is the same
    /// question with one cheaper answer, for a caller that knows which device's file its
    /// own writer appends to.
    ///
    /// Returns whether it rebuilt.
    pub fn refresh(&mut self, cutoff: &str) -> Result<bool, StoreError> {
        if !self.is_stale()? {
            return Ok(false);
        }
        self.restore(cutoff)?;
        Ok(true)
    }

    /// [`refresh`](Self::refresh) for the store of a log that device `dev` appends to
    /// without applying each event as it writes it: the node's own `_sys` log. Says what
    /// it did.
    ///
    /// When the one thing that moved is `dev`'s own file, and it only grew, the lines
    /// added to it are applied to the tables in one transaction and nothing is rebuilt.
    /// That path is taken only when all of this holds ([`moved`](Self::moved)):
    ///
    /// - the tables were built from this `schema.sql` (`spec/app-contract.md §4.5`);
    /// - no event left out for being past `spec/protocol.md §4.4`'s horizon has come
    ///   inside it, since only a rebuild brings such an event in;
    /// - every other segment is present with the length it had, and `<dev>.jsonl` was
    ///   there before and is longer now;
    /// - the added bytes end on a line boundary and, read by the rules the replay reads a
    ///   whole segment by ([`events::read_tail`]), hold no batch that reached the disk
    ///   short (`§4.1`) and no line past the horizon.
    ///
    /// Anything else rebuilds through [`restore`](Self::restore), exactly as
    /// [`refresh`](Self::refresh) does.
    ///
    /// **Each line is compared by rank before it is applied** (`§4.5`,
    /// [`materialize::apply`] with `compare` set). The node's `_sys` log is not scanned
    /// again before each append the way an app's log is, so its Lamport counter can be
    /// behind a line of another device that the tables already hold, and an own `_sys`
    /// event is not guaranteed to outrank the row's recorded winner. Compared, the result
    /// is the replay's for every case but one: a line whose rank equals the recorded
    /// winner's in all four parts, where the replay keeps whichever of the two it reads
    /// first and that depends on which files they are in. Such a line rebuilds.
    ///
    /// On success the watermark's entry for the file is the length that was read, not a
    /// later stat, so a line appended meanwhile is still ahead of it. The restore record
    /// and [`Materialized::deferred`] stay as they were. When the transaction fails the
    /// tables are rebuilt, and an error names both failures if the rebuild fails too.
    pub fn refresh_own(&mut self, dev: &str, cutoff: &str) -> Result<Refreshed, StoreError> {
        match self.moved(dev)? {
            Moved::Nothing => Ok(Refreshed::Current),
            Moved::OwnTail { from, to } => self.apply_own_range(dev, from, to, cutoff),
            Moved::Other => self.restore(cutoff).map(|_| Refreshed::Rebuilt),
        }
    }

    /// The part of [`refresh_own`](Self::refresh_own) that follows a
    /// [`Moved::OwnTail`] answer: apply bytes `from..to` of `dev`'s own file, or rebuild
    /// when they cannot be applied in place.
    ///
    /// Takes the lengths [`moved`](Self::moved) read and does not read them again, so a
    /// caller that decided something on that answer acts on the same lengths. When the
    /// lines are applied in place, a segment of another device that changed after those
    /// lengths were read is left ahead of the watermark, for the next check to find.
    pub(crate) fn apply_own_range(
        &mut self,
        dev: &str,
        from: u64,
        to: u64,
        cutoff: &str,
    ) -> Result<Refreshed, StoreError> {
        let name = format!("{dev}.jsonl");
        let segment = self.log_dir.join(&name);
        let Some(tail) = events::read_tail(&segment, from, to, &self.slug, cutoff)? else {
            return self.restore(cutoff).map(|_| Refreshed::Rebuilt);
        };
        match self.apply_own_tail(&tail) {
            Ok(true) => {
                self.watermark.segments.insert(name, to);
                Ok(Refreshed::Applied)
            }
            Ok(false) => self.restore(cutoff).map(|_| Refreshed::Rebuilt),
            Err(apply) => {
                self.watermark = Materialized::default();
                self.restore(cutoff)
                    .map(|_| Refreshed::Rebuilt)
                    .map_err(|rebuild| StoreError::Schema {
                        problem: format!(
                            "the lines this device appended could not be applied ({apply}) \
                             and the rebuild that followed failed too: {rebuild}"
                        ),
                    })
            }
        }
    }

    /// Apply `tail`, in file order, each event only when it ranks after its row's
    /// recorded winner, in one immediate transaction. `Ok(false)` when an event's rank
    /// equals the recorded winner's: nothing is written, and the caller rebuilds.
    fn apply_own_tail(&self, tail: &[Event]) -> Result<bool, StoreError> {
        if tail.is_empty() {
            // Lines the replay skips too. Nothing to write, and no transaction to open.
            return Ok(true);
        }
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(StoreError::Sql)?;
        let applied = (|| {
            for event in tail {
                let recorded = materialize::stored_rank(&self.conn, &event.tbl, &event.id)?;
                if recorded.is_some_and(|recorded| recorded.key() == event.rank()) {
                    return Ok(false);
                }
                materialize::apply(
                    &self.conn,
                    self.schema.table(&event.tbl),
                    &event.change(),
                    true,
                )?;
            }
            Ok(true)
        })()
        .and_then(|whole| {
            if whole {
                self.conn.execute_batch("COMMIT").map_err(StoreError::Sql)?;
            }
            Ok(whole)
        });
        if !matches!(applied, Ok(true)) {
            // Nothing of a tail that was not applied whole may stay. The caller rebuilds
            // next, and a rollback that failed shows there: the rebuild cannot begin its
            // own transaction while this one is open, and its error is returned.
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        applied
    }

    /// What moved since the tables were last current, with `own` as the device whose file
    /// may have grown by this node's own writes. A stat of every segment and a clock
    /// read, no SQL.
    ///
    /// [`Moved::OwnTail`] is a statement about lengths only. Whether the added bytes can
    /// be applied in place is decided when they are read
    /// ([`refresh_own`](Self::refresh_own)).
    pub(crate) fn moved(&self, own: &str) -> Result<Moved, StoreError> {
        let current = self.inputs_now()?;
        if self.watermark.schema_hash.is_empty()
            || self.watermark.schema_hash != current.schema_hash
            || self.watermark.deferred_due(&cutoff_now())
        {
            return Ok(Moved::Other);
        }
        if current.segments == self.watermark.segments {
            return Ok(Moved::Nothing);
        }
        let name = format!("{own}.jsonl");
        let (Some(&from), Some(&to)) = (
            self.watermark.segments.get(&name),
            current.segments.get(&name),
        ) else {
            return Ok(Moved::Other);
        };
        let others_as_they_were = current.segments.len() == self.watermark.segments.len()
            && current.segments.iter().all(|(segment, len)| {
                *segment == name || self.watermark.segments.get(segment) == Some(len)
            });
        if to > from && others_as_they_were {
            Ok(Moved::OwnTail { from, to })
        } else {
            Ok(Moved::Other)
        }
    }

    /// Whether [`refresh`](Self::refresh) would rebuild: the log or `schema.sql` has moved
    /// since the tables were built, nothing has been built yet, or an event the tables
    /// left out for being too far ahead is now inside `spec/protocol.md §4.4`'s horizon
    /// ([`Materialized::deferred`]). A stat and a clock read, no SQL.
    pub fn is_stale(&self) -> Result<bool, StoreError> {
        let current = self.inputs_now()?;
        Ok(!current.same_inputs(&self.watermark)
            || self.watermark.schema_hash.is_empty()
            || self.watermark.deferred_due(&cutoff_now()))
    }

    /// Apply one event this node just appended, without replaying the log. `rank` is the
    /// event's own (`spec/protocol.md §4.5`).
    ///
    /// See [`materialize::apply`] for why this node's own event is applied without
    /// comparing ranks.
    pub fn apply<D: Serialize>(
        &mut self,
        rank: &Rank,
        tbl: &str,
        id: &str,
        d: Option<&D>,
    ) -> Result<(), StoreError> {
        self.apply_batch(rank, [(tbl, id, d)])
    }

    /// Apply a batch this node just appended — `(tbl, id, d)` per event — without
    /// replaying the log, in one transaction: a reader on the sandboxed connection sees
    /// the batch whole or not at all, never a row between its `DELETE` and its `INSERT`
    /// and never half a batch. `first` is the rank of the batch's first event; the others
    /// follow it by `spec/protocol.md §4.1` ([`Rank::nth`]).
    ///
    /// When the transaction fails, the log already holds the batch and the tables no
    /// longer match it. The watermark is cleared, so [`is_stale`](Self::is_stale) says so
    /// and the next [`refresh`](Self::refresh) rebuilds from the log; nothing is left to
    /// describe a cache that is wrong as one that is current.
    pub fn apply_batch<'a, D, I>(&mut self, first: &Rank, changes: I) -> Result<(), StoreError>
    where
        D: Serialize + 'a,
        I: IntoIterator<Item = (&'a str, &'a str, Option<&'a D>)>,
    {
        self.in_apply([first.dev.as_str()], |store| {
            for (offset, (tbl, id, d)) in (0_u64..).zip(changes) {
                let text = d.map(serde_json::to_string).transpose().map_err(|source| {
                    StoreError::Schema {
                        problem: source.to_string(),
                    }
                })?;
                let rank = first.nth(offset);
                let change = materialize::Change {
                    tbl,
                    id,
                    op: if text.is_some() {
                        events::Op::Put
                    } else {
                        events::Op::Del
                    },
                    d: text.as_deref(),
                    rank: rank.key(),
                };
                materialize::apply(&store.conn, store.schema.table(tbl), &change, false)?;
            }
            Ok(())
        })
    }

    /// The earliest `ts` the tables left out for being past `spec/protocol.md §4.4`'s
    /// horizon, as last recorded ([`Materialized::deferred`]).
    pub(crate) fn deferred(&self) -> Option<String> {
        self.watermark.deferred.clone()
    }

    /// Apply events other devices wrote, which arrived since the tables were last
    /// current, without replaying the log: each changes its row only when it ranks after
    /// the row's recorded winner (`spec/protocol.md §4.5`, [`materialize::apply`]). One
    /// transaction, and the same failure rule as [`apply_batch`](Self::apply_batch).
    ///
    /// The caller passes only events the log did not hold when the tables were last
    /// current, read by [`events::read_log_deferring`] so a batch that reached the disk
    /// short and a line past `§4.4`'s horizon are left out exactly as the replay leaves
    /// them out, and `deferred` is what that read of the whole log reported. Events read
    /// from the added bytes alone by [`events::read_tail`] qualify too, with `deferred`
    /// as [`deferred`](Self::deferred) has it, since that read leaves nothing out. Call it only
    /// while [`is_stale`](Self::is_stale) was false before the new lines arrived: an event
    /// that was left out earlier and has since come inside the horizon is not new, and
    /// only a rebuild brings it in. `devs` are the devices whose files the new lines
    /// went into.
    pub(crate) fn apply_received<'a, I>(
        &mut self,
        received: I,
        deferred: Option<String>,
        devs: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), StoreError>
    where
        I: IntoIterator<Item = &'a Event>,
    {
        self.watermark.deferred = deferred;
        self.in_apply(devs, |store| {
            for event in received {
                materialize::apply(
                    &store.conn,
                    store.schema.table(&event.tbl),
                    &event.change(),
                    true,
                )?;
            }
            Ok(())
        })
    }

    /// Run `body` in one immediate transaction, then move the watermark to the files of
    /// `devs` as they now stand; on failure, roll back and clear the watermark.
    ///
    /// Only those files move. Another device's file that a file syncer grew meanwhile
    /// (`spec/protocol.md §10.5`) keeps its old length in the watermark, so the tables
    /// stay stale until a rebuild reads its new lines.
    fn in_apply<'a>(
        &mut self,
        devs: impl IntoIterator<Item = &'a str>,
        body: impl FnOnce(&Self) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(StoreError::Sql)?;
        let applied =
            body(self).and_then(|()| self.conn.execute_batch("COMMIT").map_err(StoreError::Sql));
        match applied {
            Ok(()) => {
                // The inputs move; how the tables were originally built does not.
                self.watermark.schema_hash = self.schema.hash.clone();
                for dev in devs {
                    // `pv/1` rolls nothing, so a device's lines are in `<dev>.jsonl`.
                    let name = format!("{dev}.jsonl");
                    // A file the last rebuild left out was never read, so the tables do
                    // not count it as read; once it changes, the next refresh rebuilds.
                    if self.unreadable.contains_key(&name) {
                        continue;
                    }
                    // Not followed through a link, as `take_inputs` does not follow one.
                    match fs::symlink_metadata(self.log_dir.join(&name)) {
                        Ok(meta) if meta.is_file() => {
                            self.watermark.segments.insert(name, meta.len());
                        }
                        // A file that is gone, or is not a file, matches no entry; one
                        // that cannot be read leaves the tables stale, and the next refresh
                        // rebuilds.
                        _ => {
                            self.watermark.segments.remove(&name);
                        }
                    }
                }
                Ok(())
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                self.watermark = Materialized::default();
                Err(error)
            }
        }
    }

    /// The rank of `(tbl, id)`'s winning event (`spec/protocol.md §4.5`), or `None` when
    /// the log names no such row. Read from the cache, so it answers for the log only
    /// while [`is_stale`](Self::is_stale) is false.
    pub fn rank(&self, tbl: &str, id: &str) -> Result<Option<Rank>, StoreError> {
        materialize::stored_rank(&self.conn, tbl, id)
    }

    /// Whether `(tbl, id)`'s winning event is a tombstone (`spec/protocol.md §4.6`).
    ///
    /// `§4.6` forbids reusing a **minted** id — a ULID that belonged to one row must not
    /// become the key of a different one. It does not forbid re-asserting a
    /// caller-supplied stable key: `sys_node` and `sys_device` are keyed by Node ID, and
    /// `apps/animals` deletes and recreates its `'cursor'` singleton every round, both
    /// blessed by `§4.1`. So this reports the fact and does not decide policy. The data
    /// API — the only caller that accepts an id from something untrusted, and which
    /// `spec/data-api.md §2` already restricts to ULIDs — is where the refusal lives.
    pub fn is_tombstoned(&self, tbl: &str, id: &str) -> Result<bool, StoreError> {
        let found: i64 = self
            .conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM {} WHERE tbl = ? AND id = ?",
                    materialize::TOMBSTONE_TABLE
                ),
                rusqlite::params![tbl, id],
                |row| row.get(0),
            )
            .map_err(StoreError::Sql)?;
        Ok(found > 0)
    }

    /// A connection for app SQL (`spec/app-contract.md §7`): read-only at the file,
    /// `query_only` at the connection, and an authorizer that refuses every write, every
    /// `PRAGMA`, `ATTACH` and extension loading — with `cache/_sys.sqlite` attached
    /// read-only as `sys` first (`spec/data-dictionary.md §4`). Fresh each time; drop it
    /// when the request is done.
    pub fn app_conn(&self) -> Result<Connection, StoreError> {
        self.app_conn_bound().map(|(conn, _)| conn)
    }

    /// [`app_conn`](Self::app_conn) together with the table its `$name` placeholders
    /// read from (`spec/data-api.md §1`) — what `/api/q/<view>` binds before it queries.
    pub fn app_conn_bound(&self) -> Result<(Connection, Params), StoreError> {
        sandbox::open_readonly(&self.path, self.sys_path.as_deref()).map_err(StoreError::Sql)
    }

    /// The framework's connection, for its own reads and writes.
    #[must_use]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// What `schema.sql` declared.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The app.
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// `cache/<slug>.sqlite`.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `data/<slug>/snap/`.
    #[must_use]
    pub fn snap_dir(&self) -> &Path {
        &self.snap_dir
    }

    /// What the last [`restore`](Self::restore) on this instance did, if one ran.
    #[must_use]
    pub fn restored(&self) -> Option<&Restored> {
        self.restored.as_ref()
    }

    /// Which tier built the tables now in the cache — from this instance's own restore, or
    /// from the record `local/state.jsonl` carried over a restart.
    #[must_use]
    pub fn restore_tier(&self) -> Option<Tier> {
        self.watermark.restore.as_ref().map(|r| r.tier)
    }

    /// The restore record the watermark carries.
    #[must_use]
    pub fn restore_record(&self) -> Option<&RestoreRecord> {
        self.watermark.restore.as_ref()
    }

    /// Bytes across every segment of the app's log, as of the last stat.
    pub fn log_bytes(&self) -> Result<u64, StoreError> {
        Ok(self.take_inputs()?.log_bytes())
    }

    /// Whether the cache file was absent at open and nothing has rebuilt it since.
    pub(crate) fn is_fresh(&self) -> bool {
        self.fresh
    }

    pub(crate) fn set_restored(&mut self, restored: Restored) {
        self.restored = Some(restored);
    }

    /// Record what the read that built the tables left out for being too far ahead
    /// ([`Materialized::deferred`]).
    pub(crate) fn set_deferred(&mut self, deferred: Option<String>) {
        self.watermark.deferred = deferred;
    }

    /// Every sane event of this app, read from the log once (`events::read_log`),
    /// leaving out what [`read_log_deferring`](Self::read_log_deferring) leaves out.
    pub(crate) fn read_log(&self, cutoff: &str) -> Result<Vec<Event>, StoreError> {
        self.read_log_deferring(cutoff).map(|read| read.events)
    }

    /// [`read_log`](Self::read_log), with the earliest `ts` it left out for being past
    /// `cutoff` (`events::read_log_deferring`), and the file names of the segments of
    /// other devices it left out because they could not be read, for a store that
    /// [leaves them out](Self::leave_out_unreadable_except).
    pub(crate) fn read_log_deferring(&self, cutoff: &str) -> Result<LogRead, StoreError> {
        let mut leave_out = self.own.as_deref().map(|own| events::LeaveOut {
            own,
            names: Vec::new(),
        });
        let read =
            events::read_log_leaving_out(&self.log_dir, &self.slug, cutoff, leave_out.as_mut())?;
        Ok(LogRead {
            events: read.events,
            deferred: read.deferred,
            segments: read.segments,
            left_out: leave_out
                .map(|leave_out| leave_out.names)
                .unwrap_or_default(),
        })
    }

    /// Every segment of this app's log with its length now — a stat per file, no read.
    /// What a snapshot job takes under the lock, so that it can read exactly this state
    /// of the log later with no lock at all (`events::read_log_upto`).
    pub(crate) fn log_segments(&self) -> Result<Vec<(PathBuf, u64)>, StoreError> {
        let mut segments: Vec<(PathBuf, u64)> = self
            .take_inputs()?
            .segments
            .into_iter()
            .map(|(name, len)| (self.log_dir.join(name), len))
            .collect();
        segments.sort();
        Ok(segments)
    }

    /// The tables were just rebuilt, by `tier`: take the watermark and stamp the record.
    pub(crate) fn note_rebuilt(&mut self, tier: Tier, snapshot: Option<String>) {
        let inputs = self.take_inputs().unwrap_or_default();
        self.watermark = Materialized {
            schema_hash: inputs.schema_hash,
            segments: inputs.segments,
            restore: Some(RestoreRecord {
                tier,
                snapshot,
                at: crate::log::now(),
            }),
            deferred: None,
        };
        self.fresh = false;
    }

    /// Drop every table, view, index and trigger in the cache that `schema.sql` does not
    /// declare as that kind of object, except the framework's own.
    ///
    /// Runs first in every rebuild, inside its transaction, so the tiers decide where the
    /// rows come from and nothing an earlier `schema.sql` made survives. Such an object
    /// would keep its last rows, readable through app SQL and changed by no later event,
    /// and a name the new file declares as a view where the cache holds a table, or the
    /// reverse, could not be dropped by the statement meant for the new kind. Each object
    /// is dropped by the kind the catalog reports, and under `main.` because a tier-1
    /// load has the snapshot's files attached.
    pub(crate) fn drop_undeclared(&self) -> Result<(), StoreError> {
        let found = self
            .conn
            .prepare(
                "SELECT type, name FROM main.sqlite_master \
                 WHERE type IN ('table', 'view', 'index', 'trigger') \
                 AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND sql IS NOT NULL",
            )
            .map_err(StoreError::Sql)?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(StoreError::Sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::Sql)?;
        // Views and triggers before the tables they read, and an index before its table,
        // whose drop would take the index with it.
        for kind in ["view", "trigger", "index", "table"] {
            for (_, name) in found
                .iter()
                .filter(|(found, name)| found == kind && !self.keeps(kind, name))
            {
                self.conn
                    .execute_batch(&format!(
                        "DROP {} IF EXISTS main.{};",
                        kind.to_ascii_uppercase(),
                        materialize::quote_ident(name)
                    ))
                    .map_err(StoreError::Sql)?;
            }
        }
        Ok(())
    }

    /// Whether a rebuild keeps the cache object `name` of type `kind`: `schema.sql`
    /// declares it as that kind, or the framework made it.
    fn keeps(&self, kind: &str, name: &str) -> bool {
        let declared = match kind {
            "table" => self.schema.table(name).is_some(),
            "view" => self.schema.views.iter().any(|view| view.name == name),
            "index" => self.schema.indexes.iter().any(|index| index.name == name),
            _ => false,
        };
        declared
            || (kind == "table"
                && (name == materialize::TOMBSTONE_TABLE || name == materialize::RANK_TABLE))
            || (self.is_sys && SYS_FRAMEWORK_OBJECTS.contains(&(kind, name)))
    }

    /// Every index `schema.sql` declared, recreated from the author's own statement
    /// (`spec/app-contract.md §4.5`). After the tables: a rebuild drops and recreates
    /// them, and their indexes go with them. Not inside a tier-1 load, whose snapshot
    /// files are still attached — an unqualified name in the author's statement has to
    /// mean `main`.
    pub(crate) fn create_indexes(&self) -> Result<(), StoreError> {
        for index in &self.schema.indexes {
            self.conn
                .execute_batch(&format!(
                    "DROP INDEX IF EXISTS main.{};\n{};",
                    materialize::quote_ident(&index.name),
                    index.sql.trim_end_matches(';')
                ))
                .map_err(StoreError::Sql)?;
        }
        Ok(())
    }

    /// Every view `schema.sql` declared, recreated from the author's own statement, plus
    /// the framework's health view for `_sys`.
    pub(crate) fn create_views(&self) -> Result<(), StoreError> {
        for view in &self.schema.views {
            self.conn
                .execute_batch(&format!(
                    "DROP VIEW IF EXISTS {};\n{};",
                    materialize::quote_ident(&view.name),
                    view.sql.trim_end_matches(';')
                ))
                .map_err(StoreError::Sql)?;
        }
        if self.is_sys {
            self.ensure_health()?;
        }
        Ok(())
    }

    /// `v_health` (`spec/data-dictionary.md §4`) and the tables behind it.
    ///
    /// Created here rather than in `sys.sql`, because `Schema::parse` runs that file in an
    /// in-memory database that has no `pv_health` for a view to bind against. The tables
    /// survive rebuilds (`IF NOT EXISTS`); the view is dropped and created again, so a
    /// cache file an earlier build wrote ends up with the view this build defines.
    ///
    /// Four columns the dictionary asks for: the restore tier in use, the last snapshot's
    /// age, the log size, and `unsynced_peers`, which stays NULL until there are peers to
    /// count.
    ///
    /// Dropping and creating the view writes to the file every time, so this runs only
    /// inside a transaction its caller opened: after a rebuild
    /// ([`create_views`](Self::create_views)) and once at node open
    /// ([`reset_peers`](Self::reset_peers)).
    fn ensure_health(&self) -> Result<(), StoreError> {
        self.ensure_health_tables()?;
        self.conn
            .execute_batch(&format!(
                "DROP VIEW IF EXISTS v_health;
                 -- One row per app whose cache has restore facts.
                 CREATE VIEW v_health AS
                 SELECT h.app_id,
                        h.restore_tier,
                        h.snapshot_id,
                        h.restored_at,
                        s.last_snapshot_at,
                        CAST(julianday('now') - julianday(s.last_snapshot_at) AS INTEGER)
                            AS snapshot_age_days,
                        h.log_bytes,
                        CASE WHEN EXISTS (SELECT 1 FROM pv_peer)
                             THEN (SELECT count(*) FROM pv_peer WHERE synced = 0)
                             ELSE NULL END AS unsynced_peers
                 FROM {HEALTH_TABLE} h
                 LEFT JOIN (SELECT app_id, max(created_at) AS last_snapshot_at
                            FROM sys_snapshot GROUP BY app_id) s
                   ON h.app_id = s.app_id;"
            ))
            .map_err(StoreError::Sql)
    }

    /// The two tables `v_health` reads, created when the file does not have them yet.
    /// When it has them, SQLite changes nothing and commits nothing.
    fn ensure_health_tables(&self) -> Result<(), StoreError> {
        self.conn
            .execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {HEALTH_TABLE} (
                     app_id       TEXT PRIMARY KEY,
                     restore_tier INTEGER,
                     snapshot_id  TEXT,
                     restored_at  TEXT,
                     log_bytes    INTEGER
                 );
                 -- One row per peer remembered during this process, including an own-node marker.
                 CREATE TABLE IF NOT EXISTS pv_peer (id TEXT PRIMARY KEY, synced INTEGER NOT NULL);"
            ))
            .map_err(StoreError::Sql)
    }

    /// Forget every peer observed by the process that last had this cache open, and put
    /// the current `v_health` and its tables in place, in one transaction. A node calls
    /// this once when it opens, which is what gives a cache file written by an earlier
    /// build the view this build defines when nothing else needs rebuilding. Source logs
    /// are untouched.
    pub(crate) fn reset_peers(&self) -> Result<(), StoreError> {
        self.in_transaction(|| {
            self.ensure_health()?;
            self.conn
                .execute("DELETE FROM pv_peer", [])
                .map_err(StoreError::Sql)?;
            Ok(())
        })
    }

    /// Make `pv_peer` hold one row for this node and one for each of `peers`, the active
    /// node peers (`spec/data-dictionary.md §4`).
    ///
    /// A row that is already there keeps its `synced` mark, so a peer that completed a
    /// pass stays counted as synced for the life of the process, through every later
    /// call and through a rebuild of the `_sys` tables, which leaves `pv_peer` alone. A
    /// peer seen for the first time starts unsynced, a row for an ID no longer wanted is
    /// deleted, and this node's own row always ends up marked synced.
    ///
    /// The table is read first. A node calls this on every refresh, so when the rows are
    /// already the wanted ones nothing is written and no transaction is opened.
    /// Otherwise every change is made in one transaction.
    pub(crate) fn note_peers(&self, own: &str, peers: &[String]) -> Result<(), StoreError> {
        let stored = self
            .conn
            .prepare("SELECT id, synced FROM pv_peer")
            .map_err(StoreError::Sql)?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(StoreError::Sql)?
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map_err(StoreError::Sql)?;
        let wanted: BTreeSet<&str> = peers
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(own))
            .collect();
        let own_is_marked = stored.get(own) == Some(&1);
        if own_is_marked && stored.keys().map(String::as_str).eq(wanted.iter().copied()) {
            return Ok(());
        }
        self.in_transaction(|| {
            for id in stored.keys().filter(|id| !wanted.contains(id.as_str())) {
                self.conn
                    .execute("DELETE FROM pv_peer WHERE id = ?", [id])
                    .map_err(StoreError::Sql)?;
            }
            if !own_is_marked {
                self.conn
                    .execute(
                        "INSERT OR REPLACE INTO pv_peer (id,synced) VALUES (?,1)",
                        [own],
                    )
                    .map_err(StoreError::Sql)?;
            }
            // `OR IGNORE` covers an ID that `peers` names twice, and this node's own.
            for id in peers.iter().filter(|id| !stored.contains_key(*id)) {
                self.conn
                    .execute(
                        "INSERT OR IGNORE INTO pv_peer (id,synced) VALUES (?,0)",
                        [id],
                    )
                    .map_err(StoreError::Sql)?;
            }
            Ok(())
        })
    }

    /// Mark a peer as having completed a pass in this process. The caller reports a peer
    /// only after the whole pass is durable. A peer with no row is left without one, and
    /// a row already marked is not written again.
    pub(crate) fn note_peer_synced(&self, id: &str) -> Result<(), StoreError> {
        self.conn
            .execute(
                "UPDATE pv_peer SET synced = 1 WHERE id = ? AND synced <> 1",
                [id],
            )
            .map_err(StoreError::Sql)?;
        Ok(())
    }

    /// Record one app's restore facts in `v_health`. Only the `_sys` store has the table;
    /// on any other this is a no-op.
    ///
    /// A replace, which is `docs/plans/phase-1.md §2.3`: this is a table in `cache/`, not a
    /// log, and `AGENTS.md` invariant 3 does not reach it.
    ///
    /// A node calls this after every range an app receives and after every catch-up, so
    /// the stored row is compared first: facts equal to the ones already there are not
    /// written, and changed ones are written in one transaction. The view itself is left
    /// alone; a rebuild and [`reset_peers`](Self::reset_peers) are what create it.
    pub fn note_health(
        &self,
        app: &str,
        tier: Tier,
        snapshot: Option<&str>,
        restored_at: &str,
        log_bytes: u64,
    ) -> Result<(), StoreError> {
        if !self.is_sys {
            return Ok(());
        }
        self.ensure_health_tables()?;
        let facts = rusqlite::params![
            app,
            i32::from(tier.as_u8()),
            snapshot,
            restored_at,
            i64::try_from(log_bytes).unwrap_or(i64::MAX)
        ];
        // `IS` rather than `=`, so that a NULL snapshot equals a NULL snapshot.
        let unchanged: bool = self
            .conn
            .query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM {HEALTH_TABLE}
                      WHERE app_id = ?1 AND restore_tier IS ?2 AND snapshot_id IS ?3
                        AND restored_at IS ?4 AND log_bytes IS ?5)"
                ),
                facts,
                |row| row.get(0),
            )
            .map_err(StoreError::Sql)?;
        if unchanged {
            return Ok(());
        }
        self.in_transaction(|| {
            self.conn
                .execute(
                    &format!("INSERT OR REPLACE INTO {HEALTH_TABLE} VALUES (?1, ?2, ?3, ?4, ?5)"),
                    facts,
                )
                .map_err(StoreError::Sql)?;
            Ok(())
        })
    }

    /// [`take_inputs`](Self::take_inputs) without each segment the last rebuild left out
    /// that still has the length it had then, so it does not make the tables stale.
    fn inputs_now(&self) -> Result<Materialized, StoreError> {
        let mut current = self.take_inputs()?;
        for (name, len) in &self.unreadable {
            if current.segments.get(name) == Some(len) {
                current.segments.remove(name);
            }
        }
        Ok(current)
    }

    /// Stat every segment, so a later run can tell whether the log moved underneath it.
    fn take_inputs(&self) -> Result<Materialized, StoreError> {
        let mut segments = BTreeMap::new();
        match fs::read_dir(&self.log_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|source| StoreError::Schema {
                        problem: format!("{}: {source}", self.log_dir.display()),
                    })?;
                    if !events::is_segment(&entry) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    // From the file, as `in_apply` and the replay read it.
                    let len = events::segment_len(&entry).unwrap_or_default();
                    segments.insert(name, len);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(StoreError::Schema {
                    problem: format!("{}: {error}", self.log_dir.display()),
                });
            }
        }
        Ok(Materialized {
            schema_hash: self.schema.hash.clone(),
            segments,
            restore: None,
            deferred: None,
        })
    }

    /// Record what this store now knows into `local/state.jsonl`.
    pub fn save_to(&self, state: &mut crate::local::State) {
        state.set_materialized(&self.slug, self.watermark.clone());
    }

    /// Adopt a watermark read back from `local/state.jsonl` — unless the cache file it
    /// describes is gone.
    ///
    /// The watermark says "the tables were built from these segments at these lengths".
    /// That is only a fact about a database that still exists. If `cache/<slug>.sqlite`
    /// was absent when this store opened, `Connection::open` has just created an empty
    /// one, and the recorded segments match the untouched logs exactly — so
    /// [`refresh`](Self::refresh) would find nothing changed and leave the owner with a
    /// database that has no tables. Ignoring the record here, rather than teaching
    /// `refresh` a second reason to rebuild, keeps `refresh`'s contract simple: watermark
    /// equals disk means the tables are current, and a fresh file has no watermark. A
    /// no-op costs one restore, which is what deleting `cache/` is documented to cost
    /// (`docs/backup-and-restore.md`) — and which a snapshot makes cheap.
    pub fn restore_watermark(&mut self, recorded: Materialized) {
        if self.fresh {
            return;
        }
        self.watermark = recorded;
    }
}

/// `§4.4`'s horizon, as a `ts` the reader can compare against.
///
/// Passed into [`Store::materialize`] rather than read inside it, so that a full replay
/// and an incremental apply compared against each other cannot disagree merely because
/// time passed between them (`docs/plans/phase-1.md §2.5`).
#[must_use]
pub fn cutoff_from(now: jiff::Timestamp) -> String {
    let horizon = now + jiff::SignedDuration::from_hours(MAX_FUTURE_HOURS);
    crate::log::format_ts(horizon)
}

/// Which tier [`Store::restore`] would use for `slug` as its log and snapshots stand —
/// the prediction `spec/cli.md §7` gives `--dry-run` — for a caller with no node open.
///
/// The tables are an in-memory database and the tiers are only checked, never loaded, so
/// the data root is read and nothing in it is created or written, not even the root.
pub fn predict_restore(paths: &Paths, slug: &str, schema: Schema) -> Result<Restored, StoreError> {
    Store::detached(paths, slug, schema)?.restore_dry_run(&cutoff_now())
}

/// `§4.4`'s horizon relative to this node's clock, now.
#[must_use]
pub fn cutoff_now() -> String {
    cutoff_from(jiff::Timestamp::now())
}
