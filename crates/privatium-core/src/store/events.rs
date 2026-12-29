// This file is part of Privatium
// crates/privatium-core/src/store/events.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: The staged log: every sane event of one app, read from data/<slug>/log/*.jsonl once, and
//          spec/protocol.md §4.5's ranking over it. The materializer, the three restore tiers
//          and the snapshot writer all work from this one reading, which is what keeps the
//          incremental apply and the full replay structurally equal. Reading only: nothing
//          here writes or forwards a line (§4.2).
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

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::log::batch;
use crate::store::StoreError;

/// `op` (`spec/protocol.md §4.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Put,
    Del,
    /// A value `pv/1` does not know. It takes part in the ranking — `§4.2` says a later
    /// version's line is still a line — and, having won, neither inserts nor tombstones.
    Other,
}

/// One sane event, as `§4.5` needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    pub seq: u64,
    pub lam: u64,
    /// As written. Compared as text, which for RFC 3339 UTC is time order.
    pub ts: Option<String>,
    pub dev: String,
    pub op: Op,
    pub tbl: String,
    pub id: String,
    /// The raw JSON text of `d`, untouched, so a number keeps its own digits
    /// (`spec/data-dictionary.md §2.1`).
    pub d: Option<String>,
}

impl Event {
    /// `§4.5` step 3: `(lam, ts, dev)` ascending, and the last wins. `seq` is a final
    /// tie-break so two lines from one device that agree on all three still order the
    /// same way every time. The same key as [`Rank::key`](super::materialize::Rank).
    pub(crate) fn rank(&self) -> (u64, Option<&str>, &str, u64) {
        (self.lam, self.ts.as_deref(), &self.dev, self.seq)
    }
}

/// The envelope as a line spells it. Everything optional, because a line anyone may have
/// appended by hand is a line; `sane` below decides what qualifies.
#[derive(Deserialize)]
struct Line<'a> {
    seq: Option<u64>,
    lam: Option<u64>,
    ts: Option<String>,
    dev: Option<String>,
    app: Option<String>,
    op: Option<String>,
    tbl: Option<String>,
    id: Option<String>,
    /// `§4.1`'s batch marker.
    batch: Option<u64>,
    #[serde(borrow)]
    d: Option<&'a RawValue>,
}

/// Every sane event of `app` under `log_dir`, in file order.
///
/// **What disqualifies a line.** Three families, three reasons. A line that is not an
/// envelope — unparseable, or missing `seq`, `lam`, `tbl` or `id` — has no place in a
/// causal ordering and is skipped; `§4.2`'s unknown *fields* are kept by never being read.
/// `§4.4`: an event more than the horizon ahead of this node's clock must not win a row
/// permanently, so a `ts` past `cutoff` is skipped too — with the same mercy the log
/// reader grants, that a `ts` this node cannot parse carries no information and is accepted,
/// because rejecting it would be gap rejection by another name and `§4.1` forbids a
/// reader that. And `§4.1`'s batch rule: the lines of a batch that reached the disk short
/// are skipped as one, so a `pv.batch` is every event or none here as well as on the
/// write path.
///
/// No audit row is written from here. The log reader's `recover()` reports each rejection
/// and each short batch once.
pub(crate) fn read_log(log_dir: &Path, app: &str, cutoff: &str) -> Result<Vec<Event>, StoreError> {
    read_log_deferring(log_dir, app, cutoff).map(|read| read.events)
}

/// One reading of an app's whole log: its events, what it left out for being too far
/// ahead, and the segments it read.
#[derive(Debug, Default)]
pub(crate) struct LogRead {
    /// Every sane event, in file order ([`read_log`]).
    pub events: Vec<Event>,
    /// The earliest `ts` among the events left out because they were past the cutoff
    /// (`§4.4`), or `None` when none was.
    ///
    /// An event left out today is in the replay once the clock reaches it, and the
    /// segment that holds it may never grow again to say so. The cache records this
    /// instant so it can tell when it has fallen behind a replay without anything on disk
    /// changing (`Materialized::deferred`).
    pub deferred: Option<String>,
    /// Segment file name → the bytes read of it, a torn last line included.
    ///
    /// The cache records these as the lengths its tables were built from
    /// (`Materialized::segments`). They come from the same listing as the events, so a
    /// file that leaves the folder before the listing is in neither, and one that grows
    /// after it keeps the shorter length, which leaves the tables stale.
    pub segments: BTreeMap<String, u64>,
}

/// [`read_log`], together with what it left out for being past `cutoff` and the length
/// it read of each segment ([`LogRead`]).
pub(crate) fn read_log_deferring(
    log_dir: &Path,
    app: &str,
    cutoff: &str,
) -> Result<LogRead, StoreError> {
    read_log_leaving_out(log_dir, app, cutoff, None)
}

/// Which segments a reading may leave out when they cannot be opened or read
/// (`spec/protocol.md §10.5`): those of every device but `own`, whose file is never left
/// out. The file names of the segments it left out are added to `names`.
#[derive(Debug)]
pub(crate) struct LeaveOut<'a> {
    /// The device whose file is never left out.
    pub own: &'a str,
    /// The file names of the segments left out.
    pub names: Vec<String>,
}

impl LeaveOut<'_> {
    /// Whether `segment` belongs to another device than [`own`](Self::own).
    fn may_leave_out(&self, segment: &Path) -> bool {
        segment
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(crate::log::parse_segment_name)
            .is_some_and(|(dev, _)| dev != self.own)
    }
}

/// [`read_log_deferring`], leaving out another device's segment that cannot be opened or
/// read when `leave_out` says so, instead of failing.
pub(crate) fn read_log_leaving_out(
    log_dir: &Path,
    app: &str,
    cutoff: &str,
    leave_out: Option<&mut LeaveOut<'_>>,
) -> Result<LogRead, StoreError> {
    let mut segments: Vec<(PathBuf, u64)> = match fs::read_dir(log_dir) {
        Ok(entries) => listed(entries, log_dir)?
            .into_iter()
            .filter(is_segment)
            .map(|entry| {
                let len = segment_len(&entry).unwrap_or(u64::MAX);
                (entry.path(), len)
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LogRead::default());
        }
        Err(error) => {
            return Err(StoreError::Schema {
                problem: format!("{}: {error}", log_dir.display()),
            });
        }
    };
    segments.sort();
    let mut deferred = Deferred::default();
    let (events, read) = read_upto(&segments, app, cutoff, &mut deferred, leave_out)?;
    let segments = segments
        .iter()
        .zip(read)
        .filter_map(|((path, _), len)| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some((name, len))
        })
        .collect();
    Ok(LogRead {
        events,
        deferred: deferred.earliest.map(crate::log::format_ts),
        segments,
    })
}

/// Every entry of the listing of `dir`, or an error naming `dir` at the first entry that
/// could not be read, as the cache's stat of the same folder reports it. Skipping that
/// entry would leave its file's events out of a replay the watermark counts as complete.
fn listed<T>(
    entries: impl Iterator<Item = std::io::Result<T>>,
    dir: &Path,
) -> Result<Vec<T>, StoreError> {
    entries
        .map(|entry| {
            entry.map_err(|error| StoreError::Schema {
                problem: format!("{}: {error}", dir.display()),
            })
        })
        .collect()
}

/// A segment's length, read from the file rather than from the folder listing, without
/// following a link. On Windows a listing can give an older length for a file a handle
/// still has open; the cache's watermark and the replay must both see the length the
/// file has, or a replay would stop short of lines the watermark counts as read.
pub(crate) fn segment_len(entry: &fs::DirEntry) -> Option<u64> {
    fs::symlink_metadata(entry.path())
        .ok()
        .map(|meta| meta.len())
}

/// Whether a directory entry in `log/` is a segment (`spec/protocol.md §3.2`): a file
/// named `<dev>.jsonl` or `<dev>.<n>.jsonl`. Everything else beside the logs — a file
/// syncer's temporary file or conflict copy, an editor's backup, a directory — is not
/// history, by the same rule [`crate::log::Reader`] applies.
pub(crate) fn is_segment(entry: &fs::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .is_some_and(|name| crate::log::parse_segment_name(name).is_some())
        && entry.file_type().is_ok_and(|kind| kind.is_file())
}

/// [`read_log`] over segments named with a byte length each: every line inside the
/// first `len` bytes of the file, and nothing past them.
///
/// This is what lets a snapshot be read with no lock held. A log only grows, so the
/// lengths a caller took while it held the node's lock name a state of the log that
/// nothing appended afterwards can change; reading up to them later, while requests go
/// on appending, sees exactly that state. A length that cuts a line — a hand `echo` in
/// progress at the moment of the stat — leaves a fragment the parser skips, as it skips
/// any line that is not an envelope.
///
/// Returned with the events is the lowest `lam` among the events left out for being
/// past `cutoff` (`§4.4`), or `None` when none was. A snapshot must not claim to cover
/// such an event (`§5.2`), and this is the `lam` it has to stop below.
pub(crate) fn read_log_upto(
    segments: &[(PathBuf, u64)],
    app: &str,
    cutoff: &str,
) -> Result<(Vec<Event>, Option<u64>), StoreError> {
    let mut deferred = Deferred::default();
    let (events, _) = read_upto(segments, app, cutoff, &mut deferred, None)?;
    Ok((events, deferred.lowest_lam))
}

/// What a reading left out for being past its cutoff (`§4.4`). Both fields are `None`
/// when it left nothing out.
#[derive(Debug, Default, Clone, Copy)]
struct Deferred {
    /// The earliest `ts` among those events: the instant the first of them comes due.
    earliest: Option<jiff::Timestamp>,
    /// The lowest `lam` among them.
    lowest_lam: Option<u64>,
}

/// [`read_log_upto`], lowering `deferred` to the `ts` and the `lam` of every event it
/// leaves out for being past `cutoff`. Returned with the events is the number of bytes
/// read of each segment, in the order of `segments`.
///
/// A segment that is gone, or holds fewer than its `len` bytes, is an error rather than
/// a shorter read. A log only grows, so either means another program, such as a file
/// syncer that deletes and recreates a file, is replacing it (`spec/protocol.md §10.5`).
/// The lengths the segments were listed at would count the missing lines as read
/// and the tables built without them as current. A `len` of `u64::MAX` reads the whole
/// file. With `leave_out`, another device's segment that cannot be opened or read is
/// left out and named there instead (`spec/protocol.md §10.5`).
fn read_upto(
    segments: &[(PathBuf, u64)],
    app: &str,
    cutoff: &str,
    deferred: &mut Deferred,
    mut leave_out: Option<&mut LeaveOut<'_>>,
) -> Result<(Vec<Event>, Vec<u64>), StoreError> {
    let horizon: Option<jiff::Timestamp> = cutoff.parse().ok();
    let mut events = Vec::new();
    let mut read = Vec::with_capacity(segments.len());
    for (segment, len) in segments {
        if *len == 0 {
            read.push(0);
            continue;
        }
        let bytes = match read_range(segment, 0, *len) {
            Ok(bytes) if *len == u64::MAX || bytes.len() as u64 >= *len => bytes,
            Ok(_) => return Err(replaced(segment)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(replaced(segment));
            }
            Err(error) => {
                if let Some(leave_out) = leave_out.as_deref_mut()
                    && leave_out.may_leave_out(segment)
                {
                    let name = segment.file_name().map(|name| name.to_string_lossy());
                    leave_out
                        .names
                        .extend(name.map(std::borrow::Cow::into_owned));
                    // Listed at its listed length, which the store sets aside for this
                    // segment rather than counting as read.
                    read.push(*len);
                    continue;
                }
                return Err(unreadable(segment)(error));
            }
        };
        read.push(bytes.len() as u64);
        let text = whole_lines(&bytes);
        let lines = envelopes(text);
        let short = batch::incomplete(&heads(&lines));
        keep(lines, &short, app, horizon, deferred, &mut events);
    }
    Ok((events, read))
}

/// How far ahead of a tail [`read_tail`] first looks for the header of a batch the
/// tail's first line could belong to. It reads four times as far each time that is not
/// far enough.
const TAIL_LOOKBACK: u64 = 4 * 1024;

/// The events in bytes `from..to` of one segment, read on their own, or `None` when
/// reading them on their own could differ from what [`read_log`] makes of the same bytes
/// as part of the whole segment.
///
/// This is how a cache that has applied the first `from` bytes of a segment catches up
/// with an append without reading the file from its start. The lines are read by the
/// rules [`read_log`] states, through the same functions. The answer is `None` when:
///
/// - the file no longer holds `to` bytes;
/// - `from` or `to` is not on a line boundary, so a line would be read in part;
/// - a batch among the lines reached the disk short (`§4.1`);
/// - a batch that began before `from` runs on past it, so its lines are every one or
///   none only when read together;
/// - a line's `ts` is past `cutoff` (`§4.4`), which the caller has to record.
///
/// A line the replay skips without a trace, such as another app's line or one that is
/// not an envelope, is skipped here the same way.
pub(crate) fn read_tail(
    segment: &Path,
    from: u64,
    to: u64,
    app: &str,
    cutoff: &str,
) -> Result<Option<Vec<Event>>, StoreError> {
    read_tail_within(segment, from, to, app, cutoff, TAIL_LOOKBACK)
}

/// [`read_tail`], looking `lookback` bytes ahead of `from` at first.
fn read_tail_within(
    segment: &Path,
    from: u64,
    to: u64,
    app: &str,
    cutoff: &str,
    lookback: u64,
) -> Result<Option<Vec<Event>>, StoreError> {
    let ends_a_line = |bytes: &[u8]| bytes.last() == Some(&b'\n');
    let Some(tail) = read_present(segment, from, to)? else {
        return Ok(None);
    };
    if to <= from || tail.len() as u64 != to - from || !ends_a_line(&tail) {
        return Ok(None);
    }
    let text = whole_lines(&tail);
    let lines = envelopes(text);
    let tail_heads = heads(&lines);
    if !batch::incomplete(&tail_heads).is_empty() {
        return Ok(None);
    }

    let mut reach = lookback.max(1);
    loop {
        let start = from.saturating_sub(reach);
        let Some(before) = read_present(segment, start, from)? else {
            return Ok(None);
        };
        if before.len() as u64 != from - start || (from > 0 && !ends_a_line(&before)) {
            return Ok(None);
        }
        // A read that does not begin at the start of the file begins inside a line,
        // or just after one; either way what precedes the first newline is not a line.
        let cut = start > 0;
        let whole = match before.iter().position(|b| *b == b'\n') {
            Some(newline) if cut => &before[newline + 1..],
            None if cut => &[],
            _ => &before[..],
        };
        let earlier_text = whole_lines(whole);
        let earlier = envelopes(earlier_text);
        match batch::separable(&heads(&earlier), cut, &tail_heads) {
            Some(true) => break,
            Some(false) => return Ok(None),
            None => reach = reach.saturating_mul(4),
        }
    }

    let horizon: Option<jiff::Timestamp> = cutoff.parse().ok();
    let mut deferred = Deferred::default();
    let mut events = Vec::new();
    keep(lines, &[], app, horizon, &mut deferred, &mut events);
    Ok(deferred.earliest.is_none().then_some(events))
}

/// The error for a segment that could not be read.
fn unreadable(segment: &Path) -> impl Fn(std::io::Error) -> StoreError + '_ {
    move |error| StoreError::Schema {
        problem: format!("{}: {error}", segment.display()),
    }
}

/// The error for a segment that is gone, or shorter than it was listed at, when it is read.
fn replaced(segment: &Path) -> StoreError {
    StoreError::Schema {
        problem: format!(
            "{}: this log file was removed or shortened after it was listed, which \
             happens while another program such as a file syncer replaces it; try again \
             once that program has finished",
            segment.display()
        ),
    }
}

/// [`read_range`], or `None` when the file is gone. A tail of a file that is gone gives
/// no answer, and the caller rebuilds from a fresh listing.
fn read_present(segment: &Path, from: u64, to: u64) -> Result<Option<Vec<u8>>, StoreError> {
    match read_range(segment, from, to) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(segment)(error)),
    }
}

/// A segment's bytes up to its last newline. A syntactically complete JSON object
/// without its newline is still a torn append; the origin must finish it before replay
/// (`spec/protocol.md §4.1`).
fn whole_lines(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    &bytes[..end]
}

/// Every line of `bytes` that parses as an envelope, in file order. A blank line, a line
/// that is not UTF-8 and a line that is not JSON are not lines of the log, as the log
/// reader has it too. Decoding a bad byte as a replacement character instead would put
/// a changed value in the tables.
fn envelopes(bytes: &[u8]) -> Vec<Line<'_>> {
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|raw| std::str::from_utf8(raw).ok())
        .map(|raw| raw.trim_end_matches('\r'))
        .filter(|raw| !raw.trim().is_empty())
        .filter_map(|raw| serde_json::from_str::<Line<'_>>(raw).ok())
        .collect()
}

/// What `§4.1`'s batch rule reads of each line.
fn heads<'a>(lines: &'a [Line<'_>]) -> Vec<batch::Head<'a>> {
    lines
        .iter()
        .map(|line| batch::Head {
            seq: line.seq.unwrap_or(0),
            ts: line.ts.as_deref(),
            batch: line.batch,
        })
        .collect()
}

/// Push every sane event among `lines` onto `events`, leaving out the lines of the
/// incomplete batches `short` and lowering `deferred` as [`sane`] does.
fn keep(
    lines: Vec<Line<'_>>,
    short: &[std::ops::Range<usize>],
    app: &str,
    horizon: Option<jiff::Timestamp>,
    deferred: &mut Deferred,
    events: &mut Vec<Event>,
) {
    for (index, line) in lines.into_iter().enumerate() {
        if batch::covered(short, index) {
            continue;
        }
        if let Some(event) = sane(line, app, horizon, deferred) {
            events.push(event);
        }
    }
}

/// Bytes `from..to` of a file, or as many of them as it holds; all of it from `from`
/// when `to` is `u64::MAX`. A file that is gone is a `NotFound` error, for the caller to
/// decide about: a segment listed a moment ago and gone now is being replaced.
fn read_range(path: &Path, from: u64, to: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = fs::File::open(path)?;
    if from > 0 {
        file.seek(SeekFrom::Start(from))?;
    }
    let len = to.saturating_sub(from);
    let mut bytes = Vec::with_capacity(usize::try_from(len.min(1 << 24)).unwrap_or(0));
    file.take(len).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn sane(
    line: Line<'_>,
    app: &str,
    horizon: Option<jiff::Timestamp>,
    deferred: &mut Deferred,
) -> Option<Event> {
    if line.app.as_deref() != Some(app) {
        return None;
    }
    let (seq, lam, tbl, id) = (line.seq?, line.lam?, line.tbl?, line.id?);
    if let (Some(ts), Some(horizon)) = (line.ts.as_deref(), horizon)
        && let Ok(at) = ts.parse::<jiff::Timestamp>()
        && at > horizon
    {
        deferred.earliest = Some(deferred.earliest.map_or(at, |earliest| earliest.min(at)));
        deferred.lowest_lam = Some(deferred.lowest_lam.map_or(lam, |lowest| lowest.min(lam)));
        return None;
    }
    let op = match line.op.as_deref() {
        Some("put") => Op::Put,
        Some("del") => Op::Del,
        _ => Op::Other,
    };
    Some(Event {
        seq,
        lam,
        ts: line.ts,
        dev: line.dev.unwrap_or_default(),
        op,
        tbl,
        id,
        d: line.d.map(|d| d.get().to_owned()),
    })
}

/// `§4.5` steps 2 and 3 over every table at once: the winning event per `(tbl, id)`.
pub(crate) fn winners(events: &[Event]) -> BTreeMap<(&str, &str), &Event> {
    let mut out: BTreeMap<(&str, &str), &Event> = BTreeMap::new();
    for event in events {
        let key = (event.tbl.as_str(), event.id.as_str());
        match out.get(&key) {
            Some(current) if current.rank() >= event.rank() => {}
            _ => {
                out.insert(key, event);
            }
        }
    }
    out
}

/// The highest `lam` among `events` — `hi_lam` (`spec/protocol.md §5.2`) — or 0.
pub(crate) fn hi_lam(events: &[Event]) -> u64 {
    events.iter().map(|e| e.lam).max().unwrap_or(0)
}

/// The highest `seq` per device — `hi_seq`. A line with no `dev` counts for no device.
pub(crate) fn hi_seq(events: &[Event]) -> BTreeMap<String, u64> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    for event in events {
        if event.dev.is_empty() {
            continue;
        }
        let head = out.entry(event.dev.clone()).or_default();
        *head = (*head).max(event.seq);
    }
    out
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: u64, lam: u64, ts: &str, dev: &str, op: Op, id: &str) -> Event {
        Event {
            seq,
            lam,
            ts: Some(ts.to_owned()),
            dev: dev.to_owned(),
            op,
            tbl: "t".to_owned(),
            id: id.to_owned(),
            d: None,
        }
    }

    /// `§4.5` step 3, one key at a time.
    #[test]
    fn the_winner_is_by_lam_then_ts_then_dev() {
        let events = vec![
            event(1, 9, "2026-01-02T00:00:00.000Z", "a", Op::Put, "by-lam"),
            event(2, 10, "2026-01-01T00:00:00.000Z", "a", Op::Del, "by-lam"),
            event(3, 5, "2026-01-01T00:00:00.000Z", "a", Op::Put, "by-ts"),
            event(4, 5, "2026-01-02T00:00:00.000Z", "a", Op::Del, "by-ts"),
            event(5, 7, "2026-01-01T00:00:00.000Z", "a", Op::Put, "by-dev"),
            event(1, 7, "2026-01-01T00:00:00.000Z", "z", Op::Del, "by-dev"),
        ];
        let winners = winners(&events);
        assert_eq!(winners[&("t", "by-lam")].op, Op::Del);
        assert_eq!(winners[&("t", "by-ts")].op, Op::Del);
        assert_eq!(winners[&("t", "by-dev")].op, Op::Del);
        assert_eq!(hi_lam(&events), 10);
        assert_eq!(hi_seq(&events)["a"], 5);
        assert_eq!(hi_seq(&events)["z"], 1);
    }

    /// The reader: unknown fields kept by not being read, a line that is not an envelope
    /// skipped, `\r` tolerated, `§4.4` applied, and a number's digits kept verbatim.
    #[test]
    fn reading_a_log_anyone_may_append_to() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        fs::create_dir_all(&log).unwrap();
        fs::write(
            log.join("aaaaaaaa.jsonl"),
            concat!(
                r#"{"seq":1,"lam":1,"ts":"2026-01-01T00:00:00.000Z","dev":"aaaaaaaa","app":"hello","op":"put","tbl":"profile","id":"a","d":{"n":12.340,"origin":"pv/2"},"trace":[1]}"#,
                "\r\n",
                "not json\n",
                r#"{"seq":2,"lam":2,"ts":"2999-01-01T00:00:00.000Z","dev":"aaaaaaaa","app":"hello","op":"put","tbl":"profile","id":"future","d":{}}"#,
                "\n",
                r#"{"seq":3,"lam":3,"ts":"not a timestamp","dev":"aaaaaaaa","app":"hello","op":"del","tbl":"profile","id":"odd"}"#,
                "\n",
                r#"{"seq":4,"lam":4,"ts":"2026-01-01T00:00:00.000Z","dev":"aaaaaaaa","app":"other","op":"put","tbl":"profile","id":"x","d":{}}"#,
                "\n",
                r#"{"lam":5,"ts":"2026-01-01T00:00:00.000Z","dev":"aaaaaaaa","app":"hello","op":"put","tbl":"profile","id":"noseq","d":{}}"#,
                "\n",
            ),
        )
        .unwrap();
        let events = read_log(&log, "hello", "2026-06-01T00:00:00.000Z").unwrap();
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a", "odd"]);
        assert_eq!(
            events[0].d.as_deref(),
            Some(r#"{"n":12.340,"origin":"pv/2"}"#),
            "the digits are the line's own"
        );
        assert_eq!(events[1].op, Op::Del);
        assert!(
            read_log(
                &dir.path().join("absent"),
                "hello",
                "2026-06-01T00:00:00.000Z"
            )
            .unwrap()
            .is_empty()
        );
    }

    /// A line that is not UTF-8 (`spec/protocol.md §4.1`) is skipped, as the log reader
    /// skips it, rather than read with its bad bytes replaced, which would put a changed
    /// value in the tables. The lines around it are read as written.
    #[test]
    fn a_line_that_is_not_utf8_is_skipped_not_altered() {
        const CUTOFF: &str = "2026-06-01T00:00:00.000Z";
        let one = "2026-01-01T00:00:00.000Z";
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        fs::create_dir_all(&log).unwrap();
        let path = log.join("aaaaaaaa.jsonl");
        let mut bytes = line(1, one, None, "a").into_bytes();
        bytes.extend_from_slice(
            br#"{"seq":2,"lam":2,"ts":"2026-01-01T00:00:00.000Z","dev":"aaaaaaaa","app":"hello","op":"put","tbl":"t","id":"b","d":{"name":"Synthetic "#,
        );
        bytes.push(0xFF);
        bytes.extend_from_slice(b"\"}}\n");
        bytes.extend_from_slice(line(3, one, None, "c").as_bytes());
        fs::write(&path, &bytes).unwrap();

        let ids =
            |events: Vec<Event>| -> Vec<String> { events.into_iter().map(|e| e.id).collect() };
        assert_eq!(ids(read_log(&log, "hello", CUTOFF).unwrap()), ["a", "c"]);
        let tail = read_tail(&path, 0, bytes.len() as u64, "hello", CUTOFF).unwrap();
        assert_eq!(ids(tail.unwrap()), ["a", "c"]);
    }

    /// An entry of the log folder that cannot be read fails the listing, naming the
    /// folder, as the cache's own stat of the folder does. Skipping it would leave that
    /// file's events out of a replay the watermark counts as complete.
    #[test]
    fn a_folder_entry_that_cannot_be_read_fails_the_listing() {
        let dir = Path::new("synthetic/log");
        let entries = vec![
            Ok(1),
            Err(std::io::Error::other("synthetic read failure")),
            Ok(3),
        ];
        let error = listed(entries.into_iter(), dir).unwrap_err().to_string();
        assert!(error.contains("synthetic/log"), "{error}");
        assert!(error.contains("synthetic read failure"), "{error}");
        assert_eq!(listed(vec![Ok(1), Ok(2)].into_iter(), dir).unwrap(), [1, 2]);
    }

    /// `spec/protocol.md §10.5`: a node MUST notice a segment another program replaced, and
    /// re-materialize. A listed segment that is gone, or shorter than it was listed at, by
    /// the time it is read is one a file syncer is replacing. Read as empty or short, it
    /// would build tables that the lengths it was listed at then count as current,
    /// so it is an error and no watermark is saved.
    #[test]
    fn test_spec_10_5_a_listed_segment_gone_or_shorter_when_read_is_an_error() {
        const CUTOFF: &str = "2026-06-01T00:00:00.000Z";
        let one = "2026-01-01T00:00:00.000Z";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aaaaaaaa.jsonl");
        let text = [line(1, one, None, "a"), line(2, one, None, "b")].concat();
        fs::write(&path, &text).unwrap();
        let total = text.len() as u64;
        let read = |segments: &[(PathBuf, u64)]| {
            read_log_upto(segments, "hello", CUTOFF).map(|(events, _)| events)
        };

        let gone = dir.path().join("bbbbbbbb.jsonl");
        let error = read(&[(path.clone(), total), (gone.clone(), 40)])
            .unwrap_err()
            .to_string();
        assert!(error.contains("bbbbbbbb.jsonl"), "{error}");
        let error = read(&[(path.clone(), total + 1)]).unwrap_err().to_string();
        assert!(error.contains("aaaaaaaa.jsonl"), "{error}");

        assert_eq!(read(&[(path.clone(), total)]).unwrap().len(), 2);
        assert_eq!(
            read(&[(path.clone(), u64::MAX)]).unwrap().len(),
            2,
            "a segment whose length could not be read is read to its end"
        );
        assert!(
            read(&[(gone.clone(), 0)]).unwrap().is_empty(),
            "nothing to read of a segment listed as empty"
        );
        assert_eq!(
            read_tail(&gone, 0, 40, "hello", CUTOFF).unwrap(),
            None,
            "a tail of a file that is gone gives no answer"
        );
    }

    /// `spec/protocol.md §10.5`: a node MUST notice a segment another program created, grew
    /// or replaced. The cache compares each segment's length with what the tables were built
    /// from, so the reading of the log reports the segments it listed and the bytes it read
    /// of each, from one listing. A file that leaves the folder before that listing is then
    /// absent from both the replay and the lengths, rather than counted as read.
    #[test]
    fn test_spec_10_5_a_replay_reports_the_segments_and_lengths_it_read() {
        const CUTOFF: &str = "2026-06-01T00:00:00.000Z";
        let one = "2026-01-01T00:00:00.000Z";
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        fs::create_dir_all(&log).unwrap();
        let whole = [line(1, one, None, "a"), line(2, one, None, "b")].concat();
        // A line still being written counts toward the length, as a stat of the file does,
        // and is left out of the replay until its newline arrives.
        let torn = format!("{whole}{{\"seq\":3");
        fs::write(log.join("aaaaaaaa.jsonl"), &torn).unwrap();
        fs::write(log.join("bbbbbbbb.jsonl"), "").unwrap();
        fs::write(log.join("aaaaaaaa.jsonl.tmp"), &whole).unwrap();
        fs::create_dir(log.join("cccccccc.jsonl")).unwrap();

        let read = read_log_deferring(&log, "hello", CUTOFF).unwrap();
        assert_eq!(read.events.len(), 2);
        assert_eq!(read.deferred, None);
        assert_eq!(
            read.segments,
            BTreeMap::from([
                ("aaaaaaaa.jsonl".to_owned(), torn.len() as u64),
                ("bbbbbbbb.jsonl".to_owned(), 0),
            ])
        );

        fs::remove_file(log.join("aaaaaaaa.jsonl")).unwrap();
        let read = read_log_deferring(&log, "hello", CUTOFF).unwrap();
        assert!(read.events.is_empty());
        assert_eq!(
            read.segments,
            BTreeMap::from([("bbbbbbbb.jsonl".to_owned(), 0)]),
            "a file gone before the listing is in neither the replay nor the lengths"
        );

        let absent = read_log_deferring(&dir.path().join("absent"), "hello", CUTOFF).unwrap();
        assert!(absent.events.is_empty() && absent.segments.is_empty());
    }

    /// One line of app `hello`, table `t`, written by device `aaaaaaaa`.
    fn line(seq: u64, ts: &str, batch: Option<u64>, id: &str) -> String {
        let batch = batch.map_or(String::new(), |n| format!(r#""batch":{n},"#));
        format!(
            r#"{{"seq":{seq},"lam":{seq},"ts":"{ts}","dev":"aaaaaaaa","app":"hello",{batch}"op":"put","tbl":"t","id":"{id}","d":{{}}}}"#
        ) + "\n"
    }

    /// Check [`read_tail`] against [`read_log_upto`] at every line boundary of a segment
    /// made of `lines`: where it answers, the events of the first part followed by the
    /// tail's are the events of the whole; and it answers exactly where `answers` says.
    /// The look behind the tail starts at one byte, so every case that needs more of the
    /// segment is met.
    fn check_every_split(lines: &[String], answers: &[bool]) {
        const CUTOFF: &str = "2026-06-01T00:00:00.000Z";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aaaaaaaa.jsonl");
        fs::write(&path, lines.concat()).unwrap();
        let total = lines.concat().len() as u64;
        let (whole, _) = read_log_upto(&[(path.clone(), total)], "hello", CUTOFF).unwrap();

        let mut from = 0u64;
        for (index, line) in lines.iter().enumerate() {
            let (first, _) = read_log_upto(&[(path.clone(), from)], "hello", CUTOFF).unwrap();
            for lookback in [1, TAIL_LOOKBACK] {
                let tail = read_tail_within(&path, from, total, "hello", CUTOFF, lookback).unwrap();
                assert_eq!(
                    tail.is_some(),
                    answers[index],
                    "a tail that starts at line {index}, looking {lookback} bytes behind"
                );
                if let Some(tail) = tail {
                    let together: Vec<Event> = first.iter().cloned().chain(tail).collect();
                    assert_eq!(together, whole, "a tail that starts at line {index}");
                }
            }
            from += line.len() as u64;
        }
    }

    /// A tail read on its own gives what the replay makes of the same lines, at every
    /// split that is not inside a batch; inside a batch it gives no answer.
    #[test]
    fn a_tail_read_alone_agrees_with_the_whole_segment() {
        let (one, two, three) = (
            "2026-01-01T00:00:00.000Z",
            "2026-01-02T00:00:00.000Z",
            "2026-01-03T00:00:00.000Z",
        );
        let lines = [
            line(1, one, None, "a"),
            line(2, one, None, "b"),
            line(3, two, Some(3), "c"),
            line(4, two, None, "d"),
            line(5, two, None, "e"),
            "not json\n".to_owned(),
            line(6, two, None, "f").replace(r#""app":"hello""#, r#""app":"other""#),
            "\r\n".to_owned(),
            line(7, three, Some(2), "g"),
            line(8, three, None, "h"),
            line(9, three, None, "i"),
            line(10, three, None, "j").replace(r#""seq":10,"#, ""),
        ];
        let inside_a_batch = [3, 4, 9];
        let answers: Vec<bool> = (0..lines.len())
            .map(|index| !inside_a_batch.contains(&index))
            .collect();
        check_every_split(&lines, &answers);
    }

    /// A batch that reached the disk short is left out by the replay. A tail that holds
    /// it, or begins inside it, gives no answer; so does one that begins inside a line.
    #[test]
    fn a_tail_with_a_short_batch_or_a_cut_line_gives_no_answer() {
        let (one, two) = ("2026-01-01T00:00:00.000Z", "2026-01-02T00:00:00.000Z");
        let lines = [
            line(1, one, None, "a"),
            line(2, two, Some(4), "b"),
            line(3, two, None, "c"),
            line(4, two, None, "d"),
        ];
        check_every_split(&lines, &[false, false, false, false]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aaaaaaaa.jsonl");
        let text = [line(1, one, None, "a"), line(2, one, None, "b")].concat();
        fs::write(&path, &text).unwrap();
        let (cutoff, total) = ("2026-06-01T00:00:00.000Z", text.len() as u64);
        let boundary = line(1, one, None, "a").len() as u64;
        let read = |from, to| read_tail(&path, from, to, "hello", cutoff).unwrap();
        assert_eq!(read(boundary, total).map(|events| events.len()), Some(1));
        assert!(read(boundary - 1, total).is_none(), "begins on a newline");
        assert!(read(boundary + 1, total).is_none(), "begins inside a line");
        assert!(read(boundary, total - 1).is_none(), "ends inside a line");
        assert!(read(boundary, total + 1).is_none(), "the file is shorter");
        assert!(read(total, total).is_none(), "nothing to read");
    }

    /// A line past the horizon is one the caller has to record (`§4.4`), so a tail that
    /// holds one gives no answer; another app's line with such a `ts` is no event of
    /// this app and changes nothing.
    #[test]
    fn a_tail_with_a_line_past_the_horizon_gives_no_answer() {
        let (now, far) = ("2026-01-01T00:00:00.000Z", "2999-01-01T00:00:00.000Z");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aaaaaaaa.jsonl");
        let foreign = line(2, far, None, "b").replace(r#""app":"hello""#, r#""app":"other""#);
        let text = [line(1, now, None, "a"), foreign, line(3, now, None, "c")].concat();
        fs::write(&path, &text).unwrap();
        let cutoff = "2026-06-01T00:00:00.000Z";
        let tail = read_tail(&path, 0, text.len() as u64, "hello", cutoff).unwrap();
        assert_eq!(tail.map(|events| events.len()), Some(2));

        let text = [line(1, now, None, "a"), line(2, far, None, "b")].concat();
        fs::write(&path, &text).unwrap();
        let tail = read_tail(&path, 0, text.len() as u64, "hello", cutoff).unwrap();
        assert!(tail.is_none());
    }
}
