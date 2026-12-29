// This file is part of Privatium
// crates/privatium-core/src/log/foreign.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Byte-preserving reception of another device's log, with contiguous sequence validation and
//          append-only torn-line completion (spec/protocol.md §10.2).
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

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Durability, Reader};
use crate::{Error, NodeId, Paths, Result, io_at};

/// The sole append path for another device's bytes (`spec/protocol.md §10.2`).
/// The owner must hold the data-root lock and serialize receivers for the same log.
#[derive(Debug)]
pub struct Receiver {
    path: PathBuf,
    app: String,
    dev: String,
    head: u64,
    torn: Vec<u8>,
    offset: u64,
    // Where the whole lines after the head envelope sit, in file order: path, start and
    // end. None of them has a `seq`, and the origin sends them again with its next
    // envelope, so a range that starts with them must not write them a second time.
    held: Vec<(PathBuf, u64, u64)>,
    durability: Durability,
    line_limit: usize,
    poisoned: bool,
}

impl Receiver {
    /// Inspect the foreign stream under `paths` without creating anything. Refuses this
    /// node's `own` ID, unsafe names, an unreadable tail, or an unfinished last line of
    /// `line_limit` bytes or more. `durability` governs the flush after each accepted
    /// range, and `line_limit` bounds every line of a range.
    pub fn open(
        paths: &Paths,
        app: &str,
        dev: &str,
        own: &NodeId,
        durability: Durability,
        line_limit: usize,
    ) -> Result<Self> {
        if dev == own.as_str() {
            return Err(invalid("cannot receive this node's own log"));
        }
        Self::open_stream(paths, app, dev, durability, line_limit)
    }

    /// Inspect this node's own stream, to receive lines of its own that a peer holds and
    /// this disk lacks (`spec/protocol.md §10.2`). The caller holds this node's writer
    /// for the log closed while the receiver is in use, and has checked that the file is
    /// a byte prefix of the peer's copy; the range is then validated as any origin's is.
    pub(crate) fn open_own(
        paths: &Paths,
        app: &str,
        own: &NodeId,
        durability: Durability,
        line_limit: usize,
    ) -> Result<Self> {
        Self::open_stream(paths, app, own.as_str(), durability, line_limit)
    }

    fn open_stream(
        paths: &Paths,
        app: &str,
        dev: &str,
        durability: Durability,
        line_limit: usize,
    ) -> Result<Self> {
        validate_destination(app, dev)?;
        if line_limit == 0 {
            return Err(invalid("line bound must be positive"));
        }
        let reader = Reader::open(&paths.app_log_dir(app))?;
        let segments: Vec<_> = reader
            .segments()
            .iter()
            .filter(|s| s.dev() == dev)
            .collect();
        let path = segments.last().map_or_else(
            || paths.app_log_dir(app).join(format!("{dev}.jsonl")),
            |segment| segment.path().to_path_buf(),
        );
        let mut head = 0;
        let mut torn = Vec::new();
        let mut offset = 0;
        let mut held = Vec::new();
        for segment in segments.iter().rev() {
            let tail = inspect_tail(segment.path(), line_limit)?;
            if segment.path() == path {
                torn = tail.torn;
                offset = tail.complete;
            } else if !tail.torn.is_empty() {
                return Err(invalid("an earlier segment has an incomplete line"));
            }
            if tail.after_seq < tail.complete {
                held.push((segment.path().to_path_buf(), tail.after_seq, tail.complete));
            }
            if let Some(seq) = tail.seq {
                head = seq;
                break;
            }
        }
        held.reverse();
        Ok(Self {
            path,
            app: app.into(),
            dev: dev.into(),
            head,
            torn,
            offset,
            held,
            durability,
            line_limit,
            poisoned: false,
        })
    }

    /// Highest complete envelope sequence in the origin's stream.
    #[must_use]
    pub fn head(&self) -> u64 {
        self.head
    }

    /// Unfinished bytes at the end of the last segment, never including a newline.
    #[must_use]
    pub fn torn_tail(&self) -> &[u8] {
        &self.torn
    }

    /// The segment a range is written to.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where that segment's whole lines end: a torn tail starts here, and so do the bytes
    /// the next range adds.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset
    }

    /// Validate the entire newline-terminated range, then append and flush it once.
    /// Empty input is a no-op. A rejected range changes neither bytes nor head. An I/O
    /// failure poisons this receiver; reopen it to inspect whatever prefix landed.
    ///
    /// A range starts with the lines without a `seq` that follow the head envelope.
    /// Those this copy already holds, byte for byte, are not written again.
    pub fn append(&mut self, bytes: &[u8]) -> Result<u64> {
        if bytes.is_empty() {
            return Ok(self.head);
        }
        if !self.torn.is_empty() {
            return Err(invalid("complete the foreign line before appending"));
        }
        let checked = self.validate(bytes)?;
        let skip = self.held_prefix(bytes)?;
        if skip < bytes.len() {
            self.commit(&bytes[skip..])?;
            self.advance(checked, skip, bytes.len());
        }
        Ok(self.head)
    }

    /// Complete a torn tail from the origin's full line and any following lines. The
    /// stored bytes must be a strict prefix; only its missing suffix is written. A
    /// mismatch or invalid range leaves the existing prefix untouched.
    ///
    /// The full line is looked for after the lines without a `seq` that this copy
    /// already holds whole, because the origin's range starts with those.
    pub fn complete_torn(&mut self, bytes: &[u8]) -> Result<u64> {
        let skip = self.held_prefix(bytes)?;
        let rest = &bytes[skip..];
        if self.torn.is_empty() || rest.len() <= self.torn.len() || !rest.starts_with(&self.torn) {
            return Err(Error::ForeignDiverged {
                path: self.path.clone(),
                offset: self.offset,
            });
        }
        let checked = self.validate(bytes)?;
        self.commit(&rest[self.torn.len()..])?;
        self.advance(checked, skip, bytes.len());
        self.torn.clear();
        Ok(self.head)
    }

    /// How many leading bytes of `bytes` this copy already holds as whole lines after
    /// its head envelope: all of those lines, or none when the range does not start
    /// with exactly them.
    fn held_prefix(&self, bytes: &[u8]) -> Result<usize> {
        let total: u64 = self.held.iter().map(|(_, from, to)| to - from).sum();
        let Ok(total) = usize::try_from(total) else {
            return Ok(0);
        };
        if total > bytes.len() {
            return Ok(0);
        }
        let mut at = 0;
        for (path, from, to) in &self.held {
            let Ok(len) = usize::try_from(to - from) else {
                return Ok(0);
            };
            let mut stored = vec![0; len];
            let mut file = File::open(path).map_err(io_at(path))?;
            file.seek(SeekFrom::Start(*from)).map_err(io_at(path))?;
            file.read_exact(&mut stored).map_err(io_at(path))?;
            if bytes[at..at + len] != stored {
                return Ok(0);
            }
            at += len;
        }
        Ok(total)
    }

    /// Record a written range: `bytes[skip..]` now ends the file, starting where the
    /// complete lines ended before.
    fn advance(&mut self, checked: Checked, skip: usize, len: usize) {
        let start = self.offset;
        let end = start + (len - skip) as u64;
        match checked.after_seq {
            Some(after_seq) => {
                self.held.clear();
                if after_seq < len {
                    let from = start + after_seq.saturating_sub(skip) as u64;
                    self.held.push((self.path.clone(), from, end));
                }
            }
            // No envelope arrived, so every line written joins those after the head.
            None => self.held.push((self.path.clone(), start, end)),
        }
        self.head = checked.head;
        self.offset = end;
    }

    fn validate(&self, bytes: &[u8]) -> Result<Checked> {
        if bytes.last() != Some(&b'\n') {
            return Err(invalid("range ends inside a line"));
        }
        let mut checked = Checked {
            head: self.head,
            after_seq: None,
        };
        let mut at = 0;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if line.len() > self.line_limit {
                return Err(Error::ForeignLineTooLong {
                    limit: self.line_limit,
                });
            }
            at += line.len();
            if let Some(seq) = envelope_seq(line, &self.app, &self.dev)? {
                let expected = checked
                    .head
                    .checked_add(1)
                    .ok_or_else(|| invalid("sequence exhausted"))?;
                if seq != expected {
                    return Err(Error::ForeignSeq {
                        app: self.app.clone(),
                        dev: self.dev.clone(),
                        expected,
                        found: seq,
                    });
                }
                checked.head = seq;
                checked.after_seq = Some(at);
            }
        }
        Ok(checked)
    }

    fn commit(&mut self, bytes: &[u8]) -> Result<()> {
        if self.poisoned {
            return Err(invalid("reopen the receiver after its failed write"));
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing log directory"))?;
        crate::config::create_private_dir_all(parent).map_err(io_at(parent))?;
        let existed = self.path.exists();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(io_at(&self.path))?;
        // A failed flush may leave a prefix; no further write is safe before a fresh scan.
        self.poisoned = true;
        file.write_all(bytes).map_err(io_at(&self.path))?;
        if self.durability == Durability::Sync {
            file.sync_all().map_err(io_at(&self.path))?;
            if !existed {
                crate::durable::sync_dir(parent).map_err(io_at(parent))?;
            }
        }
        self.poisoned = false;
        Ok(())
    }
}

pub(crate) fn validate_destination(app: &str, dev: &str) -> Result<()> {
    if !crate::app::manifest::is_data_folder(app) {
        return Err(invalid("invalid app slug"));
    }
    if !NodeId::is_valid(dev) {
        return Err(invalid("invalid device ID"));
    }
    Ok(())
}

fn invalid(problem: &'static str) -> Error {
    Error::ForeignLine { problem }
}

pub(crate) fn envelope_seq(line: &[u8], app: &str, dev: &str) -> Result<Option<u64>> {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Ok(None);
    };
    let Some(object) = value
        .as_object()
        .filter(|object| object.contains_key("seq"))
    else {
        return Ok(None);
    };
    let seq = object
        .get("seq")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("invalid envelope sequence"))?;
    if value.get("dev").and_then(Value::as_str) != Some(dev) {
        return Err(Error::ForeignEnvelope {
            seq,
            problem: "envelope device differs from destination",
        });
    }
    if value.get("app").and_then(Value::as_str) != Some(app) {
        return Err(Error::ForeignEnvelope {
            seq,
            problem: "envelope app differs from destination",
        });
    }
    if value
        .get("lam")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .is_none()
        || value
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
            .is_none()
        || !["op", "tbl", "id"].iter().all(|key| {
            value
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
        || (value.get("op").and_then(Value::as_str) == Some("put")
            && !value.get("d").is_some_and(Value::is_object))
    {
        return Err(Error::ForeignEnvelope {
            seq,
            problem: "invalid envelope shape",
        });
    }
    Ok(Some(seq))
}

/// What a validated range does to the stream it is written to.
struct Checked {
    /// The head once the range is written.
    head: u64,
    /// The offset in the range just past its last envelope line, when it has one.
    after_seq: Option<usize>,
}

pub(crate) struct Tail {
    pub(crate) seq: Option<u64>,
    pub(crate) torn: Vec<u8>,
    pub(crate) complete: u64,
    /// Where the whole lines after the last envelope start: `complete` when there are
    /// none, and 0 when the file holds no envelope.
    pub(crate) after_seq: u64,
}

// Backwards block reads keep head discovery proportional to the last envelope, even
// when the file is larger than memory. Malformed and blank lines retain their bytes.
//
// `limit` bounds the unfinished last line alone, because those bytes are kept to be
// completed and a longer line could never arrive. A whole line is read at any length,
// as replay reads it: the head is a fact about the file, and a log whose head could
// not be told would stop every comparison with a peer (`spec/protocol.md §10.2`).
pub(crate) fn inspect_tail(path: &Path, limit: usize) -> Result<Tail> {
    let mut file = File::open(path).map_err(io_at(path))?;
    let mut pos = file.metadata().map_err(io_at(path))?.len();
    let mut complete = pos;
    // Just past the newline that ends the whole line now being gathered.
    let mut line_end = pos;
    let mut reversed = Vec::new();
    let mut torn = None;
    let mut block = [0u8; 4096];
    while pos > 0 {
        let size = usize::try_from(pos.min(block.len() as u64))
            .map_err(|_| invalid("invalid file length"))?;
        pos -= size as u64;
        file.seek(SeekFrom::Start(pos)).map_err(io_at(path))?;
        file.read_exact(&mut block[..size]).map_err(io_at(path))?;
        for (index, byte) in block[..size].iter().enumerate().rev() {
            if *byte == b'\n' {
                reversed.reverse();
                if torn.is_none() {
                    complete = pos + index as u64 + 1;
                    torn = Some(std::mem::take(&mut reversed));
                } else if let Some(seq) = tail_seq(&reversed) {
                    return Ok(Tail {
                        seq: Some(seq),
                        torn: torn.unwrap_or_default(),
                        complete,
                        after_seq: line_end,
                    });
                }
                line_end = pos + index as u64 + 1;
                reversed.clear();
            } else {
                reversed.push(*byte);
                if torn.is_none() && reversed.len() >= limit {
                    return Err(Error::ForeignLineTooLong { limit });
                }
            }
        }
    }
    reversed.reverse();
    match torn {
        Some(torn) => {
            let seq = tail_seq(&reversed);
            Ok(Tail {
                seq,
                torn,
                complete,
                after_seq: if seq.is_some() { line_end } else { 0 },
            })
        }
        // No newline anywhere: the whole file is one unfinished line, so it is the torn
        // tail and no sequence is complete. A head taken from it would be counted twice
        // when the origin sends that line whole.
        None => Ok(Tail {
            seq: None,
            torn: reversed,
            complete: 0,
            after_seq: 0,
        }),
    }
}

fn tail_seq(line: &[u8]) -> Option<u64> {
    let value: Value = serde_json::from_slice(line).ok()?;
    value.get("seq").and_then(Value::as_u64)
}
