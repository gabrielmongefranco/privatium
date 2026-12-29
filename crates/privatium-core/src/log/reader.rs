// This file is part of Privatium
// crates/privatium-core/src/log/reader.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: Reading an app's log: the segment list of spec/protocol.md §3.2, a line iterator per
//          segment, and the one startup scan that recovers `seq` and the Lamport counter and
//          applies §4.4's clock hygiene.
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
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::identity::NodeId;
use crate::log::envelope::Meta;
use crate::log::{Lamport, batch};
use crate::{Error, Result, io_at};

/// The extension every log segment carries. Plain JSONL, always, for the live tail.
const EXTENSION: &str = "jsonl";

/// `§4.4` — an event more than this far in the future is rejected on ingest.
const MAX_FUTURE_SECS: i64 = 24 * 60 * 60;

/// `§4.4` — the node SHOULD warn when its own clock appears to have moved backwards more
/// than this.
const MAX_BACKWARDS_SECS: i64 = 60;

/// One file of one device's log stream.
///
/// `<dev>.jsonl` is index 1 and `<dev>.<n>.jsonl` is index `n`, with `n` starting at 2
/// (`§3.2`). Ordering by that number rather than by filename is the whole point: lexically,
/// `<dev>.10.jsonl` sorts before `<dev>.2.jsonl`, and a reader that concatenated them in
/// that order would hand `§4.5` a stream that is not in `seq` order.
///
/// `dev` is a `String`, not a [`NodeId`]. `§2.1` says other nodes' IDs are opaque, and this
/// type does not validate the shape of one it did not derive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    path: PathBuf,
    dev: String,
    index: u32,
}

impl Segment {
    /// The device whose log this segment belongs to.
    #[must_use]
    pub fn dev(&self) -> &str {
        &self.dev
    }

    /// The rotation index. 1 for the live tail, 2 and up for sealed segments.
    #[must_use]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// The file on disk.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Iterate this segment's lines.
    ///
    /// This method is the seam `AGENTS.md` invariant 1 reserves. Sealed historical segments
    /// MAY later be compressed or stored as Parquet, and when that happens it is this
    /// function that learns to open them — every caller above asks a segment for lines and
    /// does not know what the segment is made of. **The live tail is always plain,
    /// uncompressed JSONL**, `pv/1` seals nothing, and no compression path exists here.
    pub fn lines(&self) -> Result<Lines> {
        let file = fs::File::open(&self.path).map_err(io_at(&self.path))?;
        Ok(Lines {
            reader: BufReader::new(file),
            path: self.path.clone(),
            offset: 0,
        })
    }
}

/// One line of one segment, as bytes.
///
/// Raw, and it stays raw. `§4.2` requires unknown fields to survive verbatim, and the way
/// to guarantee that is never to build a value that could be serialized back — so this
/// carries the original bytes, and `docs/plans/phase-1.md §5`'s rule ("raw lines are
/// `String`/`&[u8]` end to end") holds by construction rather than by discipline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    raw: Vec<u8>,
    offset: u64,
}

impl Line {
    /// The line's bytes, without its terminating newline.
    #[must_use]
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// The byte offset of the line's first byte within its segment.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }
}

/// An iterator over one segment's lines.
///
/// A trailing line with no newline yields [`Error::PartialLine`] naming the byte offset it
/// starts at. Nothing is truncated and nothing is repaired: `§3.1` forbids modifying a log
/// file, and a crash mid-append is exactly the case this has to report rather than tidy
/// away.
#[derive(Debug)]
pub struct Lines {
    reader: BufReader<fs::File>,
    path: PathBuf,
    offset: u64,
}

impl Iterator for Lines {
    type Item = Result<Line>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let mut raw = Vec::new();
            let read = match self.reader.read_until(b'\n', &mut raw) {
                Ok(read) => read,
                Err(error) => return Some(Err(io_at(&self.path)(error))),
            };
            if read == 0 {
                return None;
            }

            let start = self.offset;
            self.offset += read as u64;

            if raw.last() != Some(&b'\n') {
                return Some(Err(Error::PartialLine {
                    path: self.path.clone(),
                    offset: start,
                }));
            }
            raw.pop();

            // A stray blank line is a curiosity, not an outage. §4.1 forbids a reader from
            // repairing a log, and skipping whitespace is the reading equivalent of leaving
            // it alone. A `\r` before the newline lands here too: the writer never emits one
            // (§4.1 — 0x0A, never \r\n), but a file edited on Windows may carry one, and
            // JSON counts it as whitespace anyway.
            if raw.iter().all(u8::is_ascii_whitespace) {
                continue;
            }

            return Some(Ok(Line { raw, offset: start }));
        }
    }
}

/// Every segment of one app's log, across every device.
///
/// `§3.2`: `log/<device-id>*.jsonl` is one logical stream per device. Across devices there
/// is no single order and none is invented here — `§4.5` groups by `id` and orders by
/// `(lam, ts, dev)`, and `seq` means nothing between two writers.
#[derive(Debug, Clone, Default)]
pub struct Reader {
    segments: Vec<Segment>,
}

impl Reader {
    /// List the segments in `data/<slug>/log/`.
    ///
    /// A directory that does not exist yet reads as no segments rather than as an error: an
    /// app that has never been written to has no log, and that is an ordinary state.
    pub fn open(log_dir: &Path) -> Result<Self> {
        let entries = match fs::read_dir(log_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(io_at(log_dir)(error)),
        };

        let mut segments = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_at(log_dir))?;
            let path = entry.path();
            let Some(parsed) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(parse_segment_name)
                .map(|(dev, index)| (dev.to_owned(), index))
            else {
                continue;
            };
            if !entry.file_type().map_err(io_at(&path))?.is_file() {
                continue;
            }
            let (dev, index) = parsed;
            segments.push(Segment { path, dev, index });
        }

        // By device, then by rotation index — numerically, not lexically. See [`Segment`].
        segments.sort_by(|a, b| a.dev.cmp(&b.dev).then(a.index.cmp(&b.index)));
        Ok(Self { segments })
    }

    /// The segments, ordered by `(dev, rotation index)`.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// The segments belonging to one device, in rotation order.
    pub fn segments_for<'a>(&'a self, dev: &'a str) -> impl Iterator<Item = &'a Segment> {
        self.segments.iter().filter(move |seg| seg.dev == dev)
    }

    /// Every line of every segment, in `(dev, index, file)` order.
    ///
    /// **Not sorted by `seq`.** `§3.2` calls the concatenation of one device's segments a
    /// stream "ordered by `seq`", which is a property the writer guarantees by being gapless
    /// and append-only — not a sort a reader is entitled to impose. `§4.1` is explicit that
    /// a reader MUST NOT reorder, and a hand-edited log is exactly where the difference
    /// shows up.
    pub fn lines(&self) -> impl Iterator<Item = Result<Line>> {
        self.segments.iter().flat_map(|segment| {
            let lines: Box<dyn Iterator<Item = Result<Line>>> = match segment.lines() {
                Ok(lines) => Box::new(lines),
                Err(error) => Box::new(std::iter::once(Err(error))),
            };
            lines
        })
    }
}

/// `<dev>.jsonl` maps to `(dev, 1)`; `<dev>.<n>.jsonl` to `(dev, n)` for `n >= 2`.
///
/// Anything else in `log/` is not a segment and is ignored — an editor's backup file, a
/// `.tmp` from a half-finished copy, a directory. Being incurious here is deliberate: this
/// function decides what counts as history, and a permissive answer would let a stray file
/// become part of it.
pub(crate) fn parse_segment_name(name: &str) -> Option<(&str, u32)> {
    let stem = name.strip_suffix(EXTENSION)?.strip_suffix('.')?;
    if stem.is_empty() {
        return None;
    }

    match stem.rsplit_once('.') {
        None => Some((stem, 1)),
        Some((dev, number)) => {
            let index: u32 = number.parse().ok()?;
            // `n` starts at 2 (§3.2). A `<dev>.1.jsonl` is not something this node wrote,
            // and accepting it would give one device two files claiming the live tail.
            if index < 2 || dev.is_empty() {
                return None;
            }
            Some((dev, index))
        }
    }
}

/// An event excluded from recovery, and why (`§4.4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// The segment the line is in. The line itself stays exactly where it is.
    pub segment: PathBuf,
    /// Its byte offset within that segment.
    pub offset: u64,
    /// The writer that claimed it.
    pub dev: String,
    /// Its `seq`.
    pub seq: u64,
    /// The `ts` that failed the check.
    pub ts: String,
    /// How far ahead of this node's clock it is.
    pub ahead_secs: i64,
}

/// A line that is not a `pv/1` envelope at all, or an envelope whose `dev` is not the
/// device its file is named for (`§4.1`).
///
/// Not audited. `§4.4` requires a *clock* rejection to reach `sys_audit`; a line that does
/// not parse is `§10.2`'s "envelope parses" validation, which belongs to the sync receiver
/// and can be acted on only there. Reporting it and carrying on is what a reader is
/// allowed to do (`§4.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    /// The segment the line is in.
    pub segment: PathBuf,
    /// Its byte offset within that segment.
    pub offset: u64,
    /// What the parser said, or that the line names another device than its file.
    pub problem: String,
}

/// A batch with fewer lines than its first line announced (`§4.1`): what a crash between
/// the write and the disk leaves behind. Reported once, never repaired — the lines stay
/// where they are, every reader skips them ([`batch`]), and the writer continues past
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incomplete {
    /// The segment the batch is in.
    pub segment: PathBuf,
    /// The byte offset of its first line.
    pub offset: u64,
    /// The writer that started it.
    pub dev: String,
    /// The `seq` of its first line.
    pub seq: u64,
    /// How many lines it announced.
    pub expected: u64,
    /// How many arrived.
    pub found: u64,
}

/// This node's clock appears to have moved backwards (`§4.4`, second sentence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skew {
    /// The `ts` of the last event this node wrote.
    pub tail_ts: String,
    /// How far behind that this node's clock now is, in seconds.
    pub behind_secs: i64,
}

/// What one scan of an app's log recovered.
#[derive(Debug, Clone, Default)]
pub struct Recovered {
    /// The highest `seq` this node has issued: the highest in its own segments, or the
    /// head `local/state.jsonl` recorded for it when that is higher and not above the
    /// Lamport counter. The next event it
    /// writes is this plus one, which keeps the writer gapless (`§4.1`) over a log that
    /// was appended to by hand, and keeps it from issuing a `seq` twice when its own file
    /// was lost or replaced by an older copy.
    pub own_seq: u64,
    /// Set when the recorded head for this node is past what its own segments hold: the
    /// highest `seq` the files do hold, 0 for none. The lines between that and
    /// [`own_seq`](Self::own_seq) are missing from this disk.
    pub own_missing_after: Option<u64>,
    /// Set when `local/state.jsonl` recorded a head for this node that no correct writer
    /// could have issued, because it is above the Lamport counter: that number. It was
    /// not continued from (`§4.1`).
    pub ignored_head: Option<u64>,
    /// The Lamport counter, folded over every event **accepted** (`§4.3`).
    pub lam: Lamport,
    /// The highest `seq` seen per device, accepted or not, counted only from lines in
    /// that device's own segments. See [`recover`].
    pub heads: BTreeMap<String, u64>,
    /// Events rejected by `§4.4`.
    pub rejected: Vec<Rejected>,
    /// Lines that are not envelopes, and envelopes that name another device than their
    /// file's.
    pub malformed: Vec<Malformed>,
    /// How many of [`malformed`](Self::malformed) are envelopes that name another device
    /// than their file's. They move no head, and the materializer still reads them.
    pub misfiled: u64,
    /// Batches with fewer lines than they announced (`§4.1`), not reported before.
    pub incomplete: Vec<Incomplete>,
    /// Set when this node's own clock looks to have gone backwards.
    pub skew: Option<Skew>,
    /// Set by [`AppLog::rescan`](super::AppLog::rescan), once, when it found that another
    /// program replaced this node's own file (`§3.1`): why. The log refuses appends from
    /// then on.
    pub replaced: Option<String>,
    /// Set when this node's own file ends in the middle of a line (`§4.1`): where that
    /// unfinished line starts. Every whole line before it was read.
    pub unfinished: Option<Unfinished>,
    /// Another device's files that could not be opened or read and were left out of this
    /// scan, when the caller asked for that (`§10.5`). Their devices keep the heads
    /// recorded before.
    pub unreadable: Vec<Unreadable>,
}

/// Another device's log file that could not be opened or read, such as one a file sync
/// program keeps online only, and was left out of a scan (`§10.5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    /// The segment.
    pub segment: PathBuf,
    /// The device it belongs to.
    pub dev: String,
    /// What the operating system said.
    pub problem: String,
}

/// This node's own file ends in the middle of a line (`§4.1`): what a power cut, a crash
/// or a full disk during an append leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    /// The segment.
    pub segment: PathBuf,
    /// Where the unfinished line starts, which is just after the file's last newline.
    pub offset: u64,
}

/// One envelope of a segment, as recovery reads it: owned, so a whole segment can be
/// held at once for the batch rule.
struct Parsed {
    seq: u64,
    lam: u64,
    ts: String,
    dev: String,
    batch: Option<u64>,
    offset: u64,
}

/// Scan every segment, recovering `seq` and the Lamport counter and applying `§4.4`.
///
/// **Why a full scan.** `local/state.jsonl` caches `lam` and the per-device heads, and the
/// obvious optimization is to resume from a byte offset. That is not what `known_lam` and
/// `known_heads` are for. They exist so the counter stays monotonic when the *files* move
/// backwards — a log restored from an older copy, a `snap/` rolled back — which a scan alone
/// cannot notice, and so that a line already reported once is not reported again on every
/// restart. A scan is cheap while logs are small; when that stops being true, the thing to
/// add is a byte cursor, not a second meaning for these two.
///
/// **On `heads`.** A head advances past a rejected line. That reads wrong for a moment and
/// is right: `seq` is a position in a file, `lam` is causal order. Refusing to acknowledge a
/// rejected line's *position* would make the writer emit a `seq` the file already contains —
/// a duplicate, which is worse than the bad line — and would re-report the same rejection on
/// every start. Its `lam` is what stays excluded, and that is the half `§4.4` is about.
///
/// **On a line that names another device than its file.** `§4.1` requires `dev` to equal
/// the log filename, and one device writes one file (`§3.1`). A line that breaks this is
/// reported in [`Recovered::malformed`] and moves no head: the bytes of another device's
/// file must not decide the `seq` this node continues from, and a line in this node's
/// file must not decide how much of a peer's log this node believes it holds. Its `lam`
/// is still folded, because the materializer reads the line.
///
/// **On this node's own torn tail.** The scan reads every whole line before it and records
/// where it starts in [`Recovered::unfinished`]; what to do about it is the caller's
/// decision (`§4.1`).
///
/// **On another device's file that cannot be read.** With `skip_unreadable`, which an
/// app's log passes, the whole file is left out and named in [`Recovered::unreadable`]
/// (`§10.5`). Without it, as for `_sys`, whose files decide who may connect, the scan
/// stops with [`Error::ForeignUnreadable`]. This node's own file is never left out.
pub(crate) fn recover(
    reader: &Reader,
    own: &NodeId,
    known_lam: u64,
    known_heads: &BTreeMap<String, u64>,
    now: jiff::Timestamp,
    skip_unreadable: bool,
) -> Result<Recovered> {
    let mut out = Recovered {
        lam: Lamport::new(known_lam),
        ..Recovered::default()
    };
    let mut own_tail_ts: Option<String> = None;

    // Every segment's envelopes first, in order, so the batch rule (§4.1) sees each
    // header with the lines that followed it, and so the file's own heads are known
    // before anything is judged against the recorded ones.
    let mut segments: Vec<(&Segment, Vec<Parsed>)> = Vec::new();
    for segment in reader.segments() {
        let mut parsed: Vec<Parsed> = Vec::new();
        let foreign = segment.dev() != own.as_str();
        // A file of another device that cannot be read is most often one a file syncer
        // has not downloaded, so the error says whose file it is and what to do.
        let named = |error: Error| match error {
            Error::Io { path, source } if foreign => Error::ForeignUnreadable { path, source },
            other => other,
        };
        // Left out whole, as the tables leave it out (`store::events`), so the counters
        // and the tables agree on what was read.
        let skip = |out: &mut Recovered, source: &std::io::Error| {
            out.unreadable.push(Unreadable {
                segment: segment.path().to_path_buf(),
                dev: segment.dev().to_owned(),
                problem: source.to_string(),
            });
        };
        let lines = match segment.lines() {
            Ok(lines) => lines,
            Err(Error::Io { source, .. })
                if foreign && skip_unreadable && source.kind() != std::io::ErrorKind::NotFound =>
            {
                skip(&mut out, &source);
                continue;
            }
            Err(error) => return Err(named(error)),
        };
        let mut readable = true;
        for line in lines {
            // Another device's torn tail is a line its origin has not finished; the
            // receiver completes it when the rest arrives (`§10.2`), so the scan stops
            // there. This node's own torn tail is its own failed append (`§4.1`).
            let line = match line {
                Err(Error::PartialLine { .. }) if foreign => break,
                Err(Error::PartialLine { path, offset }) => {
                    out.unfinished = Some(Unfinished {
                        segment: path,
                        offset,
                    });
                    break;
                }
                Err(Error::Io { source, .. }) if foreign && skip_unreadable => {
                    skip(&mut out, &source);
                    readable = false;
                    break;
                }
                other => other.map_err(named)?,
            };
            let meta: Meta<'_> = match serde_json::from_slice(line.raw()) {
                Ok(meta) => meta,
                Err(error) => {
                    out.malformed.push(Malformed {
                        segment: segment.path().to_path_buf(),
                        offset: line.offset(),
                        problem: error.to_string(),
                    });
                    continue;
                }
            };
            if meta.dev != segment.dev() {
                out.misfiled += 1;
                out.malformed.push(Malformed {
                    segment: segment.path().to_path_buf(),
                    offset: line.offset(),
                    problem: "the line's `dev` is not the device this file is named for".to_owned(),
                });
            }
            parsed.push(Parsed {
                seq: meta.seq,
                lam: meta.lam,
                ts: meta.ts.into_owned(),
                dev: meta.dev.into_owned(),
                batch: meta.batch,
                offset: line.offset(),
            });
        }
        if readable {
            segments.push((segment, parsed));
        }
    }
    let mut on_disk: BTreeMap<&str, u64> = BTreeMap::new();
    for (segment, parsed) in &segments {
        for meta in parsed.iter().filter(|meta| meta.dev == segment.dev()) {
            let head = on_disk.entry(meta.dev.as_str()).or_default();
            *head = (*head).max(meta.seq);
        }
    }

    for (segment, parsed) in &segments {
        let heads: Vec<batch::Head<'_>> = parsed
            .iter()
            .map(|p| batch::Head {
                seq: p.seq,
                ts: Some(p.ts.as_str()),
                batch: p.batch,
            })
            .collect();
        for range in batch::incomplete(&heads) {
            let header = &parsed[range.start];
            // A header that names another device than its file is reported as malformed,
            // and no head records it, so it would be reported here on every scan.
            if header.dev != segment.dev() {
                continue;
            }
            // Reported before if an earlier scan recorded a head at or past this header
            // — and that head is still inside the file. A recorded head *past* the
            // file's own is the crash itself: the state was flushed after the batch, and
            // the disk kept less than the process wrote, so this is the first look.
            let file_head = on_disk.get(header.dev.as_str()).copied().unwrap_or(0);
            let already_reported = known_heads
                .get(&header.dev)
                .is_some_and(|seen| header.seq <= *seen && *seen <= file_head);
            if !already_reported {
                out.incomplete.push(Incomplete {
                    segment: segment.path().to_path_buf(),
                    offset: header.offset,
                    dev: header.dev.clone(),
                    seq: header.seq,
                    expected: header.batch.unwrap_or(0),
                    found: range.len() as u64,
                });
            }
        }
    }

    for (segment, parsed) in segments {
        // A line of an incomplete batch still counts here: its `seq` is a position in
        // the file the writer continues past, and its `lam` was minted by this counter
        // and must not be minted again. What it is excluded from is materialization,
        // which every reader decides with `batch::incomplete` (store::events, wire::data).
        for meta in parsed {
            let dev = meta.dev;
            // Only a device's own file says how far that device has written (`§4.1`).
            let in_its_own_file = dev == segment.dev();
            let is_ours = in_its_own_file && dev == own.as_str();
            if in_its_own_file {
                let head = out.heads.entry(dev.clone()).or_default();
                *head = (*head).max(meta.seq);
            }
            if is_ours {
                out.own_seq = out.own_seq.max(meta.seq);
            }

            // §4.4. A `ts` this node cannot parse is not a clock problem, so the event is
            // accepted and its `ts` simply carries no information. Rejecting it would be
            // gap rejection by another name, which §4.1 forbids a reader.
            let ahead = match meta.ts.parse::<jiff::Timestamp>() {
                Ok(stamped) => stamped.duration_since(now).as_secs(),
                Err(_) => 0,
            };

            if ahead > MAX_FUTURE_SECS {
                let already_reported = known_heads.get(&dev).is_some_and(|seen| meta.seq <= *seen);
                if in_its_own_file && !already_reported {
                    out.rejected.push(Rejected {
                        segment: segment.path().to_path_buf(),
                        offset: meta.offset,
                        dev,
                        seq: meta.seq,
                        ts: meta.ts,
                        ahead_secs: ahead,
                    });
                }
                // Excluded from the Lamport fold, and from the tail this node dates itself
                // against. That exclusion is the whole of what "rejected" means here.
                continue;
            }

            out.lam.observe(meta.lam);
            if is_ours {
                own_tail_ts = Some(meta.ts);
            }
        }
    }

    // A device whose file was left out keeps the head recorded before, so what it
    // wrote is not reported again once the file reads.
    for left_out in &out.unreadable {
        if let Some(&known) = known_heads.get(&left_out.dev) {
            let head = out.heads.entry(left_out.dev.clone()).or_default();
            *head = (*head).max(known);
        }
    }

    // §4.1: a `seq` this node recorded is never issued again. A peer may already hold
    // the lines this disk lost, and a second line under one of their numbers would be
    // refused by that peer for as long as both exist (`§10.2`). Every line a writer
    // issues takes a `lam` at least as high as its `seq`, so a recorded head above the
    // counter was never issued and is not continued from.
    if let Some(recorded) = known_heads.get(own.as_str()).copied()
        && recorded > out.own_seq
    {
        if recorded > out.lam.get() {
            out.ignored_head = Some(recorded);
        } else {
            out.own_missing_after = Some(out.own_seq);
            out.own_seq = recorded;
            out.heads.insert(own.as_str().to_owned(), recorded);
        }
    }

    out.skew = own_tail_ts.and_then(|tail_ts| {
        let stamped = tail_ts.parse::<jiff::Timestamp>().ok()?;
        let behind = stamped.duration_since(now).as_secs();
        (behind > MAX_BACKWARDS_SECS).then_some(Skew {
            tail_ts,
            behind_secs: behind,
        })
    });

    Ok(out)
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_tail_is_index_one_and_rolled_files_start_at_two() {
        assert_eq!(parse_segment_name("k7m2q9xf.jsonl"), Some(("k7m2q9xf", 1)));
        assert_eq!(
            parse_segment_name("k7m2q9xf.2.jsonl"),
            Some(("k7m2q9xf", 2))
        );
        assert_eq!(
            parse_segment_name("k7m2q9xf.10.jsonl"),
            Some(("k7m2q9xf", 10))
        );
    }

    /// §3.2 starts `n` at 2, so a second file claiming index 1 is not a segment.
    #[test]
    fn a_file_claiming_index_one_or_zero_is_not_a_segment() {
        assert_eq!(parse_segment_name("k7m2q9xf.1.jsonl"), None);
        assert_eq!(parse_segment_name("k7m2q9xf.0.jsonl"), None);
    }

    #[test]
    fn anything_that_is_not_a_segment_is_ignored() {
        assert_eq!(parse_segment_name("k7m2q9xf.jsonl.tmp"), None);
        assert_eq!(parse_segment_name("k7m2q9xf.bak.jsonl"), None);
        assert_eq!(parse_segment_name("README.md"), None);
        assert_eq!(parse_segment_name(".jsonl"), None);
    }

    /// Lexical ordering puts `.10` before `.2`. That is the bug the numeric index exists to
    /// prevent, so it is pinned rather than assumed.
    #[test]
    fn segments_order_numerically_not_lexically() {
        let mut segments: Vec<Segment> = ["dev.10.jsonl", "dev.2.jsonl", "dev.jsonl"]
            .into_iter()
            .map(|name| {
                let (dev, index) = parse_segment_name(name).unwrap();
                Segment {
                    path: PathBuf::from(name),
                    dev: dev.to_owned(),
                    index,
                }
            })
            .collect();
        segments.sort_by(|a, b| a.dev.cmp(&b.dev).then(a.index.cmp(&b.index)));

        let order: Vec<u32> = segments.iter().map(Segment::index).collect();
        assert_eq!(order, vec![1, 2, 10]);
    }
}
