// This file is part of Privatium
// crates/privatium-core/src/sync/source.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Length-frozen log reads, sequence heads, and raw bounded pull pages for spec/protocol.md
//          §10.1 and §10.2.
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
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;

use crate::log::foreign::{envelope_seq, inspect_tail, validate_destination};
use crate::{Error, NodeId, Paths, Result, io_at, log::Reader};

pub(crate) type Heads = BTreeMap<String, BTreeMap<String, u64>>;

/// How far one app's logs go, by device.
#[derive(Default)]
pub(crate) struct AppHeads {
    /// The highest complete sequence of each device's log that could be read.
    pub(crate) heads: BTreeMap<String, u64>,
    /// Devices whose log could not be read to its head. They have no entry in `heads`.
    pub(crate) unreadable: BTreeSet<String>,
}

/// Every valid slug under `data/` with the heads of its logs, as a peer is told them.
///
/// A log whose head cannot be read is left out, and an app whose log folder cannot be
/// read is listed with no logs, so one bad file does not hide the others from a peer
/// (`spec/protocol.md §10.1`, `§10.2`). This node's own pass reports those logs, because
/// it reads each app again with [`app_heads`].
pub(crate) fn heads(paths: &Paths, limit: usize) -> Result<Heads> {
    let mut heads = Heads::new();
    for entry in fs::read_dir(paths.data_dir()).map_err(io_at(&paths.data_dir()))? {
        let entry = entry.map_err(io_at(&paths.data_dir()))?;
        let slug = entry.file_name().to_string_lossy().into_owned();
        if validate_destination(&slug, "00000000").is_err()
            || !entry.file_type().map_err(io_at(&entry.path()))?.is_dir()
        {
            continue;
        }
        let app = app_heads(paths, &slug, limit).unwrap_or_default();
        heads.insert(slug, app.heads);
    }
    Ok(heads)
}

/// The heads of one app's logs. Fails only when the app's name is not valid or its log
/// folder cannot be listed; one log that cannot be read is named in `unreadable`.
pub(crate) fn app_heads(paths: &Paths, app: &str, limit: usize) -> Result<AppHeads> {
    validate_destination(app, "00000000")?;
    let mut found = AppHeads::default();
    for segment in Reader::open(&paths.app_log_dir(app))?.segments() {
        if !NodeId::is_valid(segment.dev()) {
            continue;
        }
        match inspect_tail(segment.path(), limit) {
            Ok(tail) => {
                let head = found.heads.entry(segment.dev().into()).or_insert(0u64);
                *head = (*head).max(tail.seq.unwrap_or(0));
            }
            Err(_) => {
                found.unreadable.insert(segment.dev().into());
            }
        }
    }
    // A device with one unreadable segment has no head to offer, whatever its other
    // segments hold: a lower head would ask a peer for lines this node may already have.
    for dev in &found.unreadable {
        found.heads.remove(dev);
    }
    Ok(found)
}

/// A source snapshot holds lengths, never an app lock or a writer.
pub(crate) struct Source {
    segments: Vec<(PathBuf, u64)>,
    app: String,
    dev: String,
    head: u64,
    limit: usize,
    /// Where the last page ended, for the page that follows it.
    resume: Option<Resume>,
}

pub(crate) struct Page {
    pub(crate) lines: Vec<Vec<u8>>,
    pub(crate) next: u64,
    pub(crate) head: u64,
    /// The segment index and the offset just past the last line the page carries.
    end: Option<(usize, u64)>,
}

/// Where a page ended: just past its last line, the envelope whose `seq` the next page
/// asks to follow. Starting the next page here reads each page's own bytes, where a scan
/// from the first byte would read the whole log up to it for every page of a catch-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resume {
    /// The `seq` of the envelope the page ended with.
    pub(crate) after: u64,
    path: PathBuf,
    offset: u64,
}

impl Source {
    pub(crate) fn open(paths: &Paths, app: &str, dev: &str, limit: usize) -> Result<Self> {
        validate_destination(app, dev)?;
        let mut segments = Vec::new();
        let mut head = 0;
        for segment in Reader::open(&paths.app_log_dir(app))?.segments_for(dev) {
            let tail = inspect_tail(segment.path(), limit)?;
            head = head.max(tail.seq.unwrap_or(0));
            segments.push((segment.path().to_path_buf(), tail.complete));
        }
        Ok(Self {
            segments,
            app: app.into(),
            dev: dev.into(),
            head,
            limit,
            resume: None,
        })
    }

    /// Start the next page where an earlier source's page ended, when it asks for the
    /// lines after that page and the log still holds that page's last line there.
    pub(crate) fn resume_from(&mut self, resume: Resume) {
        self.resume = Some(resume);
    }

    /// Where the last page ended, for the page that follows it.
    pub(crate) fn resume(&self) -> Option<&Resume> {
        self.resume.as_ref()
    }

    /// The lines after envelope `after`, bounded as `spec/protocol.md §10.2` says. A page
    /// that follows the last one starts where that one ended.
    pub(crate) fn page(&mut self, after: u64) -> Result<Page> {
        let start = self
            .resume
            .take()
            .filter(|resume| resume.after == after)
            .and_then(|resume| self.locate(&resume));
        let page = self.collect(after, start)?;
        self.resume = page.end.and_then(|(index, offset)| {
            self.segments.get(index).map(|(path, _)| Resume {
                after: page.next,
                path: path.clone(),
                offset,
            })
        });
        Ok(page)
    }

    /// Where `resume` falls in this source's segments, or `None` when it no longer
    /// matches them: its segment is gone or shorter, or the line that ends there is not
    /// the envelope it names, as after the file was replaced.
    fn locate(&self, resume: &Resume) -> Option<(usize, u64)> {
        let index = self
            .segments
            .iter()
            .position(|(path, len)| *path == resume.path && resume.offset <= *len)?;
        let from = resume
            .offset
            .saturating_sub(self.limit.saturating_add(1) as u64);
        let mut file = fs::File::open(&resume.path).ok()?;
        file.seek(SeekFrom::Start(from)).ok()?;
        let mut window = Vec::new();
        file.take(resume.offset - from)
            .read_to_end(&mut window)
            .ok()?;
        let (last, earlier) = window.split_last()?;
        if *last != b'\n' {
            return None;
        }
        let line = match earlier.iter().rposition(|byte| *byte == b'\n') {
            Some(newline) => &earlier[newline + 1..],
            None if from == 0 => earlier,
            None => return None,
        };
        let seq = envelope_seq(line, &self.app, &self.dev).ok()??;
        (seq == resume.after).then_some((index, resume.offset))
    }

    /// The page after `after`, scanning from `start` (a segment index and an offset just
    /// past envelope `after`) or from the first byte.
    fn collect(&self, after: u64, start: Option<(usize, u64)>) -> Result<Page> {
        let mut page = Page {
            lines: Vec::new(),
            next: after.min(self.head),
            head: self.head,
            end: None,
        };
        // Lines are added a group at a time so a page carries a batch whole or not at
        // all: a reader that met one split across two pages would take it for a batch a
        // crash left short and skip it (`spec/protocol.md §4.1`, `§10.2`).
        let mut pending = Vec::new();
        let mut group = Group::default();
        let mut batch: Option<(String, u64, u64)> = None;
        let (first, from) = start.unwrap_or((0, 0));
        // Everything before `start` is envelope `after` or comes before it.
        let mut seen = if start.is_some() { after } else { 0 };
        let bound = self.limit.checked_mul(2).ok_or(Error::ForeignLine {
            problem: "page bound overflow",
        })?;
        for (index, (path, len)) in self.segments.iter().enumerate().skip(first) {
            let offset = if index == first { from } else { 0 };
            let mut file = fs::File::open(path).map_err(io_at(path))?;
            file.seek(SeekFrom::Start(offset)).map_err(io_at(path))?;
            let mut reader = BufReader::new(file.take(len.saturating_sub(offset)));
            let mut position = offset;
            loop {
                let mut line = Vec::new();
                let read = (&mut reader)
                    .take(self.limit.saturating_add(1) as u64)
                    .read_until(b'\n', &mut line)
                    .map_err(io_at(path))?;
                if read == 0 {
                    break;
                }
                position += read as u64;
                if read > self.limit {
                    return Err(Error::ForeignLineTooLong { limit: self.limit });
                }
                if line.last() != Some(&b'\n') {
                    break;
                }
                let seq = envelope_seq(&line, &self.app, &self.dev)?;
                if let Some(seq) = seq {
                    seen = seq;
                }
                if seen < after || seq.is_some_and(|seq| seq <= after) {
                    continue;
                }
                let pending_bytes: usize = pending.iter().map(Vec::len).sum();
                if pending_bytes
                    .saturating_add(group.size)
                    .saturating_add(line.len())
                    > bound
                {
                    return Err(Error::ForeignLine {
                        problem: "filler and its next envelope exceed the bounded pull page",
                    });
                }
                let Some(seq) = seq else {
                    pending.push(line);
                    continue;
                };
                let meta: serde_json::Value =
                    serde_json::from_slice(&line).map_err(|_| Error::ForeignLine {
                        problem: "invalid envelope",
                    })?;
                let ts = meta
                    .get("ts")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let count = meta
                    .get("batch")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|n| *n >= 2);
                let continuation = batch.as_ref().is_some_and(|(at, expected, _)| {
                    at == ts && *expected == seq && count.is_none()
                });
                if !continuation && !group.lines.is_empty() {
                    if !page.add(std::mem::take(&mut group), self.limit) {
                        return Ok(page);
                    }
                    batch = None;
                }
                pending.push(line);
                group.size += pending.iter().map(Vec::len).sum::<usize>();
                group.lines.append(&mut pending);
                group.next = seq;
                group.end = Some((index, position));
                if continuation {
                    if let Some((_, expected, remaining)) = &mut batch {
                        *expected = expected.saturating_add(1);
                        *remaining -= 1;
                        if *remaining == 0 {
                            batch = None;
                        }
                    }
                } else {
                    batch = count.map(|n| (ts.to_owned(), seq.saturating_add(1), n - 1));
                }
                if batch.is_none() {
                    if !page.add(std::mem::take(&mut group), self.limit) {
                        return Ok(page);
                    }
                    if page.lines.iter().map(Vec::len).sum::<usize>() >= self.limit {
                        return Ok(page);
                    }
                }
            }
            // Rotation does not join a batch across segments; every replay reader applies
            // the batch rule per segment (spec/protocol.md §3.2 and §4.1).
            if !group.lines.is_empty() && !page.add(std::mem::take(&mut group), self.limit) {
                return Ok(page);
            }
            batch = None;
        }
        // Trailing lines without a seq travel only with the next envelope (§10.2).
        Ok(page)
    }
}

#[derive(Default)]
struct Group {
    lines: Vec<Vec<u8>>,
    size: usize,
    next: u64,
    end: Option<(usize, u64)>,
}

impl Page {
    fn add(&mut self, mut group: Group, limit: usize) -> bool {
        let size: usize = self.lines.iter().map(Vec::len).sum();
        if !self.lines.is_empty() && size.saturating_add(group.size) > limit {
            return false;
        }
        self.lines.append(&mut group.lines);
        self.next = group.next;
        self.end = group.end;
        true
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// One synthetic envelope of device `aaaaaaaa`'s `hello` log.
    fn envelope(seq: u64) -> Vec<u8> {
        format!(
            "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-01-01T00:00:00.000Z\",\"dev\":\"aaaaaaaa\",\"app\":\"hello\",\"op\":\"put\",\"tbl\":\"item\",\"id\":\"row-{seq}\",\"d\":{{\"value\":\"synthetic\"}}}}\n"
        )
        .into_bytes()
    }

    /// Overwrite the line of envelope `seq` in place with one that names another device.
    fn damage(log: &std::path::Path, seq: u64) {
        let line = envelope(seq);
        let mut bytes = fs::read(log).unwrap();
        let at = bytes
            .windows(line.len())
            .position(|window| window == line.as_slice())
            .unwrap();
        let damaged = String::from_utf8(line)
            .unwrap()
            .replace("aaaaaaaa", "zzzzzzzz");
        bytes[at..at + damaged.len()].copy_from_slice(damaged.as_bytes());
        fs::write(log, &bytes).unwrap();
    }

    /// A page that follows another starts where the one before it ended, so serving a
    /// long log page by page reads each page's own bytes rather than the whole log up to
    /// it. Damaging a line an earlier page already sent shows whether it was read again.
    /// A resume point whose line is no longer the envelope it names is not used.
    #[test]
    fn test_a_page_starts_where_the_page_before_it_ended() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let dir = paths.app_log_dir("hello");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("aaaaaaaa.jsonl");
        let filler = b"not an envelope\n".to_vec();
        let lines = [
            envelope(1),
            envelope(2),
            filler.clone(),
            envelope(3),
            envelope(4),
        ];
        fs::write(&log, lines.concat()).unwrap();
        let limit = 2 * envelope(1).len() + 8;
        let mut source = Source::open(&paths, "hello", "aaaaaaaa", limit).unwrap();
        let first = source.page(0).unwrap();
        assert_eq!((first.next, first.head), (2, 4));
        assert_eq!(first.lines, [envelope(1), envelope(2)]);
        let resume = source.resume().cloned().unwrap();

        damage(&log, 1);
        let second = source.page(2).unwrap();
        assert_eq!(second.next, 3);
        assert_eq!(second.lines, [filler.clone(), envelope(3)]);
        let third = source.page(3).unwrap();
        assert_eq!((third.next, third.lines), (4, vec![envelope(4)]));

        // Another source told where the first page ended starts there too.
        let mut again = Source::open(&paths, "hello", "aaaaaaaa", limit).unwrap();
        again.resume_from(resume.clone());
        assert_eq!(again.page(2).unwrap().lines, [filler, envelope(3)]);

        // Once the line the resume point names has changed, the scan starts at the first
        // byte again, and here meets the damaged lines.
        damage(&log, 2);
        let mut replaced = Source::open(&paths, "hello", "aaaaaaaa", limit).unwrap();
        replaced.resume_from(resume);
        assert!(matches!(
            replaced.page(2),
            Err(Error::ForeignEnvelope { .. })
        ));
    }
}
