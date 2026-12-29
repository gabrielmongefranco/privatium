// This file is part of Privatium
// crates/privatium-core/src/log/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: The append-only event log (spec/protocol.md §4). This module is the timestamp printer, the
//          `op` and envelope types, and AppLog — one app's log, which owns the §4.3 Lamport
//          counter and the single writer §3.1 allows this node.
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
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::value::RawValue;

use crate::config::Paths;
use crate::identity::NodeId;
use crate::local::State;
use crate::{Result, io_at};

pub(crate) mod batch;
mod envelope;
/// The append-only receiver for another device's original log bytes.
pub mod foreign;
mod lamport;
mod reader;
pub(crate) use reader::{parse_segment_name, recover};
mod writer;

pub use envelope::Op;
pub use lamport::Lamport;
pub use reader::{
    Incomplete, Line, Lines, Malformed, Reader, Recovered, Rejected, Segment, Skew, Unfinished,
    Unreadable,
};
pub use writer::{Batch, Durability, Writer};

/// Why this node's own log for an app takes no write of this node's for now
/// (`spec/protocol.md §4.1`, `§10.2`). Reads are not affected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// The node cannot be sure that every line it wrote here is on this disk, and
    /// writes nothing until it has completed a sync pass with another active node of
    /// its cluster, which brings back any of its own lines that node holds.
    Unconfirmed,
    /// A peer holds lines under this node's numbers that are not this node's own file's,
    /// so a new line could only add to the difference. The owner resolves it.
    Diverged,
}

/// One row kept while the log is held, to be written once it opens: a `put` of `d`, or
/// a tombstone when `d` is `None`. `d` is kept as the JSON text it serialized to.
#[derive(Debug, Clone)]
pub(crate) struct Kept {
    tbl: String,
    id: String,
    d: Option<Box<RawValue>>,
}

impl Kept {
    /// A `put` of `d` into `tbl` under `id`.
    pub(crate) fn put<D: Serialize>(tbl: &str, id: &str, d: &D) -> Result<Self> {
        Ok(Self {
            tbl: tbl.to_owned(),
            id: id.to_owned(),
            d: Some(serde_json::value::to_raw_value(d)?),
        })
    }

    /// A tombstone for `id` in `tbl`.
    pub(crate) fn del(tbl: &str, id: &str) -> Self {
        Self {
            tbl: tbl.to_owned(),
            id: id.to_owned(),
            d: None,
        }
    }
}

/// The most groups of rows a held log keeps in memory. Rows past it are dropped, so a
/// log that stays held for a long time cannot grow without bound.
const KEPT_LIMIT: usize = 1024;

/// RFC 3339 UTC with millisecond precision and a literal `Z` (`spec/protocol.md §4.1`).
///
/// Exactly three subsecond digits, always — the default printer trims trailing zeros,
/// which would make `ts` vary in width and break the greppability §4.1 asks for.
const TIMESTAMP: jiff::fmt::temporal::DateTimePrinter =
    jiff::fmt::temporal::DateTimePrinter::new().precision(Some(3));

/// The current instant, formatted as `ts`.
#[must_use]
pub fn now() -> String {
    format_ts(jiff::Timestamp::now())
}

/// Any instant, formatted as `ts`.
///
/// The `§4.4` horizon is compared against an envelope's `ts` as text, so both have to be
/// printed the same way or the comparison is between two spellings of one timestamp.
#[must_use]
pub fn format_ts(at: jiff::Timestamp) -> String {
    TIMESTAMP.timestamp_to_string(&at)
}

/// `then` in words relative to `now`, as a person reads it: `just now`, `5 minutes ago`,
/// `in 3 days`. Shared by Lua's `fmt.rel` and the framework's own pages.
#[must_use]
pub(crate) fn relative(then: jiff::Timestamp, now: jiff::Timestamp) -> String {
    let seconds = now.duration_since(then).as_secs();
    let (past, magnitude) = (seconds >= 0, seconds.unsigned_abs());
    let phrase = |n: u64, unit: &str| {
        let plural = if n == 1 { "" } else { "s" };
        if past {
            format!("{n} {unit}{plural} ago")
        } else {
            format!("in {n} {unit}{plural}")
        }
    };
    match magnitude {
        0..=44 => "just now".to_owned(),
        45..=3_599 => phrase(magnitude.div_ceil(60).max(1), "minute"),
        3_600..=86_399 => phrase(magnitude / 3_600, "hour"),
        86_400..=2_591_999 => phrase(magnitude / 86_400, "day"),
        2_592_000..=31_535_999 => phrase(magnitude / 2_592_000, "month"),
        _ => phrase(magnitude / 31_536_000, "year"),
    }
}

/// Tell the owner on the error stream what [`recover`] found about this node's own head
/// for `slug`, and what follows from it: `held` says whether the log now waits for a
/// sync pass (`spec/protocol.md §4.1`). Says nothing when there is nothing to say.
pub(crate) fn report_own_head(slug: &str, recovered: &Recovered, held: bool) {
    if let Some(on_disk) = recovered.own_missing_after {
        let what_follows = if held {
            "The node saves nothing new in this app until it has synced with another node \
             of its cluster, and copies back any of the missing events that node holds \
             (spec/protocol.md §4.1)."
                .to_owned()
        } else {
            format!(
                "No other node of its cluster can supply them, so new events continue after \
                 number {} (spec/protocol.md §4.1). If a newer backup of the data folder holds \
                 the missing events, stop Privatium and run `privatium restore --from \
                 <backup> --app {slug}`. That works only while this node has saved nothing \
                 new here since it started; otherwise the restore stops without writing.",
                recovered.own_seq
            )
        };
        eprintln!(
            "privatium: {slug}: this node's own log ends at event number {on_disk}, but the \
             node has recorded that it used numbers up to {}, so some of its events are not \
             on this disk. {what_follows}",
            recovered.own_seq
        );
    }
    if let Some(ignored) = recovered.ignored_head {
        let what_follows = if held {
            "The node saves nothing new in this app until it has synced with another node \
             of its cluster (spec/protocol.md §4.1)."
                .to_owned()
        } else {
            format!(
                "New events continue after number {}, the last one in this node's own log \
                 (spec/protocol.md §4.1).",
                recovered.own_seq
            )
        };
        eprintln!(
            "privatium: {slug}: local/state.jsonl says this node used event numbers up to \
             {ignored}, which is more than it can have used, so the node ignores that number. \
             {what_follows} Nothing else needs to be done: the node saves the right number in \
             that file. If this message comes back at the next start, stop Privatium and \
             delete local/state.jsonl, which the node rebuilds from the data folder."
        );
    }
}

/// One app's event log: every segment on disk, the one this node writes, and the app's
/// Lamport counter.
///
/// This is the type every append goes through. It owns the [`Lamport`] counter because
/// `§4.3` makes that per **app** rather than per writer — with one writer per app the two
/// coincide, but a sync receiver folds another device's events into the same counter
/// without going through this node's writer.
///
/// Opening one is where `seq` and `lam` are recovered. What comes back beside it is a
/// [`Recovered`], which carries anything the scan found that the owner should hear about —
/// `§4.4` rejections and clock skew. Turning those into `sys_audit` rows is
/// [`Node`](crate::Node)'s job, not this type's: `_sys` has to be open before anything can
/// be audited, and a log that reached into another log to report itself would make that
/// order impossible to see.
#[derive(Debug)]
pub struct AppLog {
    slug: String,
    dev: NodeId,
    log_dir: PathBuf,
    writer: Writer,
    lamport: Lamport,
    heads: BTreeMap<String, u64>,
    /// Whether the last scan found an envelope that names another device than its
    /// file's: an event that no head counts.
    misfiled: bool,
    /// Whether the owner has been told that the file was replaced.
    replaced_reported: bool,
    /// Where the unfinished line starts, while this node's own file ends in the middle of
    /// a line (`§4.1`), as the last scan found it. Appends are refused meanwhile.
    unfinished: Option<u64>,
    /// The unfinished line the owner was last told about, so each is reported once.
    unfinished_reported: Option<u64>,
    /// Other devices' files the last scan left out because they could not be read
    /// (`spec/protocol.md §10.5`), so each is reported once while it stays unreadable.
    unreadable_reported: BTreeSet<PathBuf>,
    /// Why this node writes nothing to this log for now, if it does not.
    hold: Option<Hold>,
    /// Whether this node's own head here waits for a pass to confirm it. Kept apart from
    /// `hold` because a log that diverges while it waits has still not been confirmed,
    /// and recorded in `local/state.jsonl` so the next start holds the log again.
    unconfirmed: bool,
    /// Rows the node itself wrote while the log was held, each group one batch, written
    /// when it opens.
    kept: Vec<Vec<Kept>>,
}

/// What [`AppLog::set_aside_unfinished_line`] moved.
#[derive(Debug, Clone)]
pub struct SetAside {
    /// The file beside the log that now holds the bytes. Its name is not a segment's
    /// (`spec/protocol.md §3.2`), so no reader takes it for part of the log.
    pub file: PathBuf,
    /// How many bytes it holds.
    pub bytes: u64,
    /// What the scan after the move found, for the owner to hear about as at open.
    pub recovered: Recovered,
}

/// Whether a scan of `slug`'s log leaves out another device's file it cannot read
/// (`spec/protocol.md §10.5`). Every app's does. `_sys`'s does not, because its files
/// hold the revocations that decide who may connect (`§2.3.4`), and building it without
/// one could let a removed device connect again.
fn skips_unreadable(slug: &str) -> bool {
    slug != crate::sys::SLUG
}

/// Say on standard error which of another device's files a scan of `slug` left out,
/// whose they are, and what the owner can do. The caller writes the audit row.
fn report_unreadable(slug: &str, left_out: &[Unreadable]) {
    for file in left_out {
        eprintln!(
            "privatium: {slug}: {}: this log file from another device ({}) cannot be read \
             ({}). Privatium shows this app without that device's records until it can read \
             the file. If a file sync program keeps this folder, let it download the file, \
             for example by keeping the folder on this computer. Otherwise check that your \
             user account may read the file. Privatium reads the file when it next starts, \
             or when this app's files next change.",
            file.segment.display(),
            file.dev,
            file.problem
        );
    }
}

impl AppLog {
    /// Open `data/<slug>/log/`, recovering `seq` and the Lamport counter.
    ///
    /// The log directory is created if absent, so an app's first append does not need a
    /// separate "make the app" step. `_sys` already has its directory from
    /// [`Paths::create_tree`](crate::Paths::create_tree), which has to run before any app is
    /// read (`docs/plans/phase-1.md §2.6`).
    pub fn open(
        paths: &Paths,
        slug: &str,
        dev: &NodeId,
        durability: Durability,
        state: &State,
    ) -> Result<(Self, Recovered)> {
        let log_dir = paths.app_log_dir(slug);
        crate::config::create_private_dir_all(&log_dir).map_err(io_at(&log_dir))?;

        let known = state.get(slug);
        let known_lam = known.map_or(0, |record| record.lam);
        let empty = BTreeMap::new();
        let known_heads = known.map_or(&empty, |record| &record.heads);

        let reader = Reader::open(&log_dir)?;
        let recovered = reader::recover(
            &reader,
            dev,
            known_lam,
            known_heads,
            jiff::Timestamp::now(),
            skips_unreadable(slug),
        )?;
        report_unreadable(slug, &recovered.unreadable);

        if let Some(unfinished) = &recovered.unfinished {
            eprintln!(
                "privatium: {slug}: {}",
                crate::Error::PartialLine {
                    path: unfinished.segment.clone(),
                    offset: unfinished.offset,
                }
            );
        }

        // `create` where there is no log yet, `open` where there is. Routing everything
        // through `open` would work and would quietly retire a guarantee worth keeping:
        // `create` cannot append to an existing stream, so "this is the first line of a new
        // log" stays a promise the type makes rather than a thing the caller hopes. A
        // file that is absent while a `seq` is on record is not a new log: it continues
        // after that `seq` (`§4.1`), and `open` creates the file.
        let path = paths.app_log(slug, dev);
        let writer = if path.exists() || recovered.own_seq > 0 {
            Writer::open(path, slug, dev, recovered.own_seq, durability)?
        } else {
            Writer::create(path, slug, dev, durability)?
        };

        let unfinished = recovered.unfinished.as_ref().map(|found| found.offset);
        let mut log = Self {
            slug: slug.to_owned(),
            dev: dev.clone(),
            log_dir,
            writer,
            lamport: recovered.lam,
            heads: recovered.heads.clone(),
            misfiled: recovered.misfiled > 0,
            replaced_reported: false,
            unfinished,
            // Reported by the caller from what comes back here.
            unfinished_reported: unfinished,
            unreadable_reported: recovered
                .unreadable
                .iter()
                .map(|left_out| left_out.segment.clone())
                .collect(),
            hold: None,
            unconfirmed: false,
            kept: Vec::new(),
        };
        // The whole lines before the unfinished one are read and served; nothing is
        // appended after it until it is finished or set aside (`§4.1`).
        if unfinished.is_some() {
            log.close_over_unfinished_line();
        }
        Ok((log, recovered))
    }

    /// Why this node writes nothing to this log for now, if it does not.
    #[must_use]
    pub fn hold(&self) -> Option<Hold> {
        self.hold
    }

    /// Take no write of this node's until [`confirm`](Self::confirm), because the node
    /// cannot be sure every line it wrote here is on this disk (`spec/protocol.md
    /// §4.1`). A log already held stays as it is.
    pub(crate) fn hold_until_confirmed(&mut self) {
        self.hold.get_or_insert(Hold::Unconfirmed);
        self.unconfirmed = true;
    }

    /// Take no write of this node's while it runs, because a peer holds other lines under
    /// this node's numbers, up to `peer_head` (`spec/protocol.md §10.2`). Those numbers
    /// are recorded as used, so the next start holds the log again rather than issue one
    /// of them; the Lamport counter is raised as far, since each of those lines took a
    /// `lam` at least as high as its `seq` (`§4.3`). The rows kept for later are dropped,
    /// since the log will not open.
    pub(crate) fn diverge(&mut self, peer_head: u64) {
        self.hold = Some(Hold::Diverged);
        self.kept.clear();
        self.writer.resume(peer_head);
        self.lamport.observe(peer_head);
        self.note_own_head(self.writer.seq());
    }

    /// Open a log held until confirmed, and write the rows kept while it was held.
    /// Returns whether the log was held this way. A log held because it diverged stays
    /// held.
    pub(crate) fn confirm(&mut self) -> Result<bool> {
        if !self.open_confirmed() {
            return Ok(false);
        }
        self.write_kept_rows()?;
        Ok(true)
    }

    /// [`confirm`](Self::confirm) without writing the kept rows, for a caller that writes
    /// rows of its own first and then calls [`write_kept_rows`](Self::write_kept_rows).
    pub(crate) fn open_confirmed(&mut self) -> bool {
        if self.hold != Some(Hold::Unconfirmed) {
            return false;
        }
        self.hold = None;
        self.unconfirmed = false;
        true
    }

    /// Write the rows kept while the log was held, in the order they were kept. While the
    /// log is still held, or this node's own file still ends in the middle of a line
    /// (`§4.1`), they stay kept: the caller that opens the log or sets the line aside
    /// writes them then.
    pub(crate) fn write_kept_rows(&mut self) -> Result<()> {
        if self.hold.is_some() || self.unfinished.is_some() {
            return Ok(());
        }
        for group in std::mem::take(&mut self.kept) {
            self.write_kept(&group)?;
        }
        Ok(())
    }

    /// Append `rows` as one batch now, or keep them until the log opens when it is held.
    /// For rows the node writes about itself, such as audit rows, which must not stop
    /// what the node is doing while its own log waits (`spec/protocol.md §4.1`).
    pub(crate) fn write_when_open(&mut self, rows: Vec<Kept>) -> Result<()> {
        if self.hold.is_none() {
            return self.write_kept(&rows);
        }
        if self.kept.len() < KEPT_LIMIT {
            self.kept.push(rows);
        }
        Ok(())
    }

    /// [`write_when_open`](Self::write_when_open) for one `put`.
    pub(crate) fn put_when_open<D: Serialize>(&mut self, tbl: &str, id: &str, d: &D) -> Result<()> {
        self.write_when_open(vec![Kept::put(tbl, id, d)?])
    }

    fn write_kept(&mut self, rows: &[Kept]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.batch(|batch| {
            for row in rows {
                match &row.d {
                    Some(d) => batch.put(&row.tbl, &row.id, d)?,
                    None => batch.del(&row.tbl, &row.id)?,
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Refuse a write of this node's while the log is held.
    fn refuse_while_held(&self) -> Result<()> {
        match self.hold {
            Some(hold) => Err(crate::Error::OwnLogHeld {
                app: self.slug.clone(),
                hold,
            }),
            None => Ok(()),
        }
    }

    /// Append one `put`, returning its `seq`.
    pub fn put<D: Serialize>(&mut self, tbl: &str, id: &str, d: &D) -> Result<u64> {
        self.refuse_while_held()?;
        self.reconcile_if_poisoned()?;
        let seq = self.writer.put(&mut self.lamport, tbl, id, d)?;
        self.note_own_head(seq);
        Ok(seq)
    }

    /// Append one tombstone (`§4.6`), returning its `seq`.
    pub fn del(&mut self, tbl: &str, id: &str) -> Result<u64> {
        self.refuse_while_held()?;
        self.reconcile_if_poisoned()?;
        let seq = self.writer.del(&mut self.lamport, tbl, id)?;
        self.note_own_head(seq);
        Ok(seq)
    }

    /// Append several events atomically under one `ts` and contiguous `seq`, returning
    /// the lines as written, one per event and without the newline.
    ///
    /// See [`Writer::batch`] for what "atomically" can and cannot mean on a file that has to
    /// stay appendable by `echo`.
    /// Bound what one append may write, so a peer's bounded request body can carry it
    /// (`spec/protocol.md §10.2`). Unset, the writer keeps `api.max_body`'s default.
    pub(crate) fn set_append_bound(&mut self, bound: usize) {
        self.writer.set_append_bound(bound);
    }

    pub fn batch<F>(&mut self, build: F) -> Result<Vec<Vec<u8>>>
    where
        F: FnOnce(&mut Batch<'_>) -> Result<()>,
    {
        self.refuse_while_held()?;
        self.reconcile_if_poisoned()?;
        let lines = self.writer.batch(&mut self.lamport, build)?;
        let seq = self.writer.seq();
        self.note_own_head(seq);
        Ok(lines)
    }

    /// After a failed append (`§4.1`, [`Writer`]), or after the file was found to end in
    /// the middle of a line
    /// ([`close_over_unfinished_line`](Self::close_over_unfinished_line)): re-read the
    /// file before writing again. A file that ends on a line boundary tells the writer
    /// where to continue — whether the failed line landed whole or not at all — and the
    /// append goes ahead; a file that ends mid-line is
    /// [`Error::PartialLine`](crate::Error::PartialLine), the writer stays closed, and
    /// nothing is appended after the tear.
    fn reconcile_if_poisoned(&mut self) -> Result<()> {
        if self.writer.poisoned().is_some() {
            // The report of a replaced file is left for the caller, who sees the
            // refusal this scan may lead to ([`newly_replaced`](Self::newly_replaced)).
            self.scan()?;
        }
        Ok(())
    }

    /// Why the log refuses to append, if it does — see [`Writer::poisoned`].
    #[must_use]
    pub fn poisoned(&self) -> Option<&str> {
        self.writer.poisoned()
    }

    /// Why this node's own file is no longer its own, if another program replaced it —
    /// see [`Writer::replaced`]. Every append is refused from then on.
    #[must_use]
    pub fn replaced(&self) -> Option<&str> {
        self.writer.replaced()
    }

    /// [`replaced`](Self::replaced), the first time it is asked after the writer found
    /// the file replaced, and `None` every other time, so the owner is told once.
    pub(crate) fn newly_replaced(&mut self) -> Option<String> {
        if self.replaced_reported {
            return None;
        }
        let reason = self.writer.replaced()?.to_owned();
        self.replaced_reported = true;
        Some(reason)
    }

    /// Look at this node's own file now and say whether this log's counters account for
    /// every byte of it up to `len`: each line there is one this log wrote or one a scan
    /// has read — see [`Writer::has_read_to`]. It is `false` when another program
    /// replaced the file ([`Writer::replaced`]; found once, it stays found, and
    /// [`newly_replaced`](Self::newly_replaced) still has it to report), and `false` when
    /// the file holds a line appended by hand that no scan has read, which is the
    /// owner's line and not a replacement. [`rescan`](Self::rescan) reads such a line.
    pub(crate) fn own_file_read_to(&mut self, len: u64) -> Result<bool> {
        self.writer.note_if_replaced()?;
        Ok(self.writer.has_read_to(len))
    }

    /// Take no append until a scan has read this node's own file to its end on a line
    /// boundary, because the file was found to end in the middle of a line that no
    /// append of this log's left there. The next append scans first, as it does after a
    /// failed append ([`reconcile_if_poisoned`](Self::reconcile_if_poisoned)), and is
    /// refused with [`Error::PartialLine`](crate::Error::PartialLine) while the line
    /// stays unfinished (`§4.1`).
    pub(crate) fn close_over_unfinished_line(&mut self) {
        self.writer
            .close_until_reread("the file ends in the middle of a line");
    }

    /// Where the unfinished line at the end of this node's own file starts, while the
    /// file ends in the middle of a line (`§4.1`), as the last scan found it. Every
    /// append is refused with [`Error::PartialLine`](crate::Error::PartialLine) until the
    /// line is finished or [set aside](Self::set_aside_unfinished_line).
    #[must_use]
    pub fn unfinished_line(&self) -> Option<u64> {
        self.unfinished
    }

    /// [`unfinished_line`](Self::unfinished_line), the first time it is asked after a scan
    /// found that line, and `None` every other time, so the owner is told once.
    pub(crate) fn newly_unfinished(&mut self) -> Option<u64> {
        let found = self.unfinished?;
        if self.unfinished_reported == Some(found) {
            return None;
        }
        self.unfinished_reported = Some(found);
        Some(found)
    }

    /// Move the bytes after the last newline of this node's own file into a file beside
    /// it, then read the log again and take appends: the owner's confirmed action of
    /// `spec/protocol.md §3.1` and `§4.1`. Nothing before the last newline changes.
    ///
    /// Returns `None`, changing nothing, when the file ends on a line boundary. A file
    /// another program replaced is refused with
    /// [`Error::LogReplaced`](crate::Error::LogReplaced), because it is not this node's
    /// to change.
    pub fn set_aside_unfinished_line(&mut self) -> Result<Option<SetAside>> {
        let Some((file, bytes)) = self.writer.set_aside_tail(jiff::Timestamp::now())? else {
            return Ok(None);
        };
        let recovered = self.scan()?;
        Ok(Some(SetAside {
            file,
            bytes,
            recovered,
        }))
    }

    /// A fresh view of every segment on disk.
    ///
    /// Rebuilt on each call rather than cached: another process, a restore, or a hand-run
    /// `echo` can add a line between two calls, and a stale segment list is how a reader
    /// starts quietly missing the tail.
    pub fn reader(&self) -> Result<Reader> {
        Reader::open(&self.log_dir)
    }

    /// Scan the log again, as [`open`](Self::open) did, because it moved behind this
    /// writer — `apps/hello/README.md`'s `echo >>` while the node runs, or an append of
    /// its own that failed. The Lamport counter folds in every line it had not seen
    /// (`§4.3`), the per-device heads follow, and the writer continues past any `seq`
    /// that is now in its own file (`§4.1`: gapless, and never a duplicate) — and takes
    /// appends again if a failed commit had closed it, since the scan reached the end of
    /// the file on a line boundary. What the scan found that the owner should hear about
    /// comes back, as at open.
    ///
    /// Whether another program replaced this node's own file is decided before the scan,
    /// because a replacement that ends mid-line stops the scan (`§4.1`); the report then
    /// waits for [`newly_replaced`](Self::newly_replaced).
    pub fn rescan(&mut self) -> Result<Recovered> {
        self.writer.note_if_replaced()?;
        let mut recovered = self.scan()?;
        recovered.replaced = self.newly_replaced();
        Ok(recovered)
    }

    /// [`rescan`](Self::rescan), leaving a replaced file unreported.
    ///
    /// A file of this node's own that ends in the middle of a line is
    /// [`Error::PartialLine`](crate::Error::PartialLine), and the log takes no append
    /// until a later scan reads the file to its end on a line boundary (`§4.1`).
    fn scan(&mut self) -> Result<Recovered> {
        let reader = Reader::open(&self.log_dir)?;
        let mut recovered = reader::recover(
            &reader,
            &self.dev,
            self.lamport.get(),
            &self.heads,
            jiff::Timestamp::now(),
            skips_unreadable(&self.slug),
        )?;
        // Every whole line was read, so the counters follow them even while the writer
        // stays closed over an unfinished line.
        self.lamport = recovered.lam;
        self.heads = recovered.heads.clone();
        self.misfiled = recovered.misfiled > 0;
        if let Some(unfinished) = recovered.unfinished {
            self.unfinished = Some(unfinished.offset);
            self.close_over_unfinished_line();
            return Err(crate::Error::PartialLine {
                path: unfinished.segment,
                offset: unfinished.offset,
            });
        }
        self.unfinished = None;
        self.writer.reconcile(recovered.own_seq)?;
        // Only a file newly left out is reported; one that reads again is forgotten, so
        // it is reported again if it stops reading later.
        let previous = std::mem::replace(
            &mut self.unreadable_reported,
            recovered
                .unreadable
                .iter()
                .map(|left_out| left_out.segment.clone())
                .collect(),
        );
        recovered
            .unreadable
            .retain(|left_out| !previous.contains(&left_out.segment));
        report_unreadable(&self.slug, &recovered.unreadable);
        Ok(recovered)
    }

    /// Record what this log now knows into `local/state.jsonl`, including whether its own
    /// head still waits for a pass to confirm it.
    pub fn save_to(&self, state: &mut State) {
        state.set(&self.slug, self.lamport.get(), self.heads.clone());
        state.set_unconfirmed(&self.slug, self.unconfirmed);
    }

    /// The app slug.
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// This node's ID — the `dev` of every event this log writes.
    #[must_use]
    pub fn dev(&self) -> &NodeId {
        &self.dev
    }

    /// The `seq` of the last event this node wrote.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.writer.seq()
    }

    /// The Lamport counter (`§4.3`).
    #[must_use]
    pub fn lam(&self) -> u64 {
        self.lamport.get()
    }

    /// Fold a counter received from a peer into this app's (`§4.3`): the admitter's at
    /// admission, so that everything this node writes as a member is causally after it.
    /// Monotonic; a lower value changes nothing.
    pub fn observe_lam(&mut self, seen: u64) {
        self.lamport.observe(seen);
    }

    /// The highest `seq` seen per device, each from that device's own file.
    #[must_use]
    pub fn heads(&self) -> &BTreeMap<String, u64> {
        &self.heads
    }

    /// Whether no file of this log held an event at the last scan and this node has
    /// written none since. Answered from memory. A line that names another device than
    /// its file's moves no head (`§4.1`) and is still an event the materializer reads,
    /// so a log that holds one is not empty.
    #[must_use]
    pub fn holds_no_event(&self) -> bool {
        self.seq() == 0 && self.heads.is_empty() && !self.misfiled
    }

    /// Fold in a range the sync receiver just added to `dev`'s file, read from the added
    /// bytes alone instead of by a scan of the whole log (`spec/protocol.md §10.2`,
    /// `§4.3`): `head` is the file's new head, and `lam` the highest counter among the
    /// range's events.
    pub(crate) fn note_received(&mut self, dev: &str, head: u64, lam: u64) {
        self.lamport.observe(lam);
        let known = self.heads.entry(dev.to_owned()).or_default();
        *known = (*known).max(head);
    }

    /// `data/<slug>/log/`.
    #[must_use]
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// The file this node appends to.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.writer.path()
    }

    fn note_own_head(&mut self, seq: u64) {
        let head = self.heads.entry(self.dev.to_string()).or_default();
        *head = (*head).max(seq);
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn ts_has_exactly_three_subsecond_digits_and_a_literal_z() {
        // Whole seconds is the case a trailing-zero-trimming printer gets wrong.
        let whole = jiff::Timestamp::from_millisecond(1_756_000_000_000).unwrap();
        assert_eq!(
            TIMESTAMP.timestamp_to_string(&whole),
            "2025-08-24T01:46:40.000Z"
        );

        let fractional = jiff::Timestamp::from_millisecond(1_756_000_000_412).unwrap();
        assert_eq!(
            TIMESTAMP.timestamp_to_string(&fractional),
            "2025-08-24T01:46:40.412Z"
        );
    }

    #[test]
    fn now_matches_the_envelope_shape() {
        let ts = now();
        assert_eq!(ts.len(), "2026-08-28T14:03:11.412Z".len(), "{ts}");
        assert!(ts.ends_with('Z'), "{ts}");
        assert_eq!(&ts[23..24], "Z", "{ts}");
    }

    /// `now()` is what the writer stamps and what `§4.4` compares against, so it has to
    /// round-trip through the parser the reader uses. A printer and a parser that disagree
    /// would make every event look like a clock problem.
    #[test]
    fn now_parses_back_as_a_timestamp() {
        let ts = now();
        assert!(ts.parse::<jiff::Timestamp>().is_ok(), "{ts}");
    }

    fn a_log(root: &Path) -> AppLog {
        let paths = Paths::rooted(root);
        paths.create_tree().unwrap();
        let identity = crate::Identity::load_or_create(&paths.identity_dir()).unwrap();
        let state = State::load(&paths.local_state()).unwrap();
        AppLog::open(&paths, "hello", identity.id(), Durability::Os, &state)
            .unwrap()
            .0
    }

    /// `§4.1`: a writer closed by a failed append re-reads its file on the next append
    /// and, the file ending on a line boundary, continues from the `seq` it holds — the
    /// case where the failed line never landed, and the case where it landed whole.
    #[test]
    fn a_closed_writer_reopens_from_an_intact_file() {
        let root = tempfile::tempdir().unwrap();
        let mut log = a_log(root.path());
        log.put("note", "a", &serde_json::json!({})).unwrap();

        // Nothing landed: the next seq is the one the failed append would have taken.
        log.writer
            .poison_for_test("write failed: no space left on device");
        assert!(log.poisoned().is_some());
        assert_eq!(log.put("note", "b", &serde_json::json!({})).unwrap(), 2);
        assert!(log.poisoned().is_none());

        // The line landed whole but the flush failed: the scan finds it, and the writer
        // continues past it rather than minting its seq again.
        let line = r#"{"seq":3,"lam":3,"ts":"2026-09-05T00:00:00.000Z","dev":"DEV","app":"hello","op":"put","tbl":"note","id":"c","d":{}}"#
            .replace("DEV", log.dev().as_str());
        {
            use std::io::Write as _;
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            file.write_all(line.as_bytes()).unwrap();
            file.write_all(b"\n").unwrap();
        }
        log.writer
            .poison_for_test("flush failed: input/output error");
        assert_eq!(log.put("note", "d", &serde_json::json!({})).unwrap(), 4);
        assert_eq!(log.seq(), 4);
        assert_eq!(fs::read_to_string(log.path()).unwrap().lines().count(), 4);
    }

    /// `§4.1`, `§3.1`: a file that ends mid-line after a failed append stays closed —
    /// the append is refused naming the tear, nothing is written after it, and the
    /// writer never truncates it.
    #[test]
    fn a_closed_writer_stays_closed_over_a_torn_line() {
        let root = tempfile::tempdir().unwrap();
        let mut log = a_log(root.path());
        log.put("note", "a", &serde_json::json!({})).unwrap();
        {
            use std::io::Write as _;
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            file.write_all(br#"{"seq":2,"lam":2,"ts":"2026-09-05T00:0"#)
                .unwrap();
        }
        let before = fs::read(log.path()).unwrap();
        log.writer
            .poison_for_test("write failed: no space left on device");

        let error = log.put("note", "b", &serde_json::json!({})).unwrap_err();
        assert!(matches!(error, crate::Error::PartialLine { .. }), "{error}");
        assert!(log.poisoned().is_some(), "still closed");
        assert_eq!(
            fs::read(log.path()).unwrap(),
            before,
            "nothing after the tear"
        );
        assert!(matches!(
            log.del("note", "a").unwrap_err(),
            crate::Error::PartialLine { .. }
        ));
    }

    /// `§4.1`: a log can be closed both because its own head waits for a pass and because
    /// its own file ends in the middle of a line. Opening it after the pass leaves it closed
    /// over the line, and the rows kept meanwhile are neither lost nor written after the
    /// line; they are written once the owner sets the line aside.
    #[test]
    fn rows_kept_while_held_wait_for_an_unfinished_line_to_be_set_aside() {
        let root = tempfile::tempdir().unwrap();
        let path = {
            let mut log = a_log(root.path());
            log.put("note", "a", &serde_json::json!({})).unwrap();
            log.path().to_path_buf()
        };
        {
            use std::io::Write as _;
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(br#"{"seq":2,"lam":2,"ts":"2026-09-05T00:0"#)
                .unwrap();
        }
        let mut log = a_log(root.path());
        assert!(log.unfinished_line().is_some());
        log.hold_until_confirmed();

        log.put_when_open("note", "kept", &serde_json::json!({}))
            .unwrap();
        assert!(matches!(
            log.put("note", "b", &serde_json::json!({})).unwrap_err(),
            crate::Error::OwnLogHeld { .. }
        ));
        let before = fs::read(&path).unwrap();

        assert!(log.confirm().unwrap(), "the hold is lifted");
        assert_eq!(log.hold(), None);
        assert_eq!(fs::read(&path).unwrap(), before, "nothing after the tear");
        assert!(matches!(
            log.put("note", "b", &serde_json::json!({})).unwrap_err(),
            crate::Error::PartialLine { .. }
        ));

        assert!(log.set_aside_unfinished_line().unwrap().is_some());
        log.write_kept_rows().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.lines().nth(1).unwrap().contains(r#""id":"kept""#),
            "{text}"
        );
        assert_eq!(log.put("note", "b", &serde_json::json!({})).unwrap(), 3);
    }

    /// `§3.1`: a writer closed by a failed append whose file is then replaced by one it
    /// did not write refuses as a replaced file, not as a failed append, and the report
    /// is left for whoever sees that refusal, once.
    #[test]
    fn a_closed_writer_over_a_replaced_file_refuses_and_reports_it_once() {
        let root = tempfile::tempdir().unwrap();
        let mut log = a_log(root.path());
        log.put("note", "a", &serde_json::json!({})).unwrap();
        let other = r#"{"seq":1,"lam":1,"ts":"2026-09-05T00:00:00.000Z","dev":"DEV","app":"hello","op":"put","tbl":"note","id":"elsewhere","d":{}}"#
            .replace("DEV", log.dev().as_str());
        fs::write(log.path(), format!("{other}\n")).unwrap();
        log.writer
            .poison_for_test("write failed: no space left on device");

        for _ in 0..2 {
            let error = log.put("note", "b", &serde_json::json!({})).unwrap_err();
            assert!(matches!(error, crate::Error::LogReplaced { .. }), "{error}");
        }
        assert!(log.newly_replaced().is_some());
        assert!(log.newly_replaced().is_none());
        assert_eq!(
            fs::read_to_string(log.path()).unwrap(),
            format!("{other}\n")
        );
    }
}
