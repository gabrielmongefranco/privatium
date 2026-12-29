// This file is part of Privatium
// crates/privatium-core/src/log/writer.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: The single writer of one data/<slug>/log/<dev>.jsonl (AGENTS.md 2). Appends puts,
//          tombstones, and all-or-nothing batches, with `seq` gapless per spec/protocol.md
//          §4.1 and the clock read here rather than taken from a caller.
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

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::identity::NodeId;
use crate::log::envelope::{Envelope, Op};
use crate::log::{Lamport, now};
use crate::{Error, Result, io_at};

/// How hard an append tries to be on disk before it returns.
///
/// **Not a `config.toml` key.** `spec/` defines `[node]` and `[lua]`, and
/// `docs/plans/phase-1.md §1` makes inventing a config key a signal that the spec is wrong
/// rather than licence to add one. The fsync policy has to be configurable and to default
/// to sync-on-append; a constructor argument is both, and it does not widen an owner-facing
/// surface nobody has measurements for. Those would have to come first, then a spec key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Durability {
    /// `fsync` after every append. Correctness over throughput, and the default.
    #[default]
    Sync,
    /// Leave it to the OS. For tests and for benchmarks that would otherwise measure the
    /// disk; a power cut can lose the tail.
    Os,
}

/// The single writer of one `data/<slug>/log/<dev>.jsonl`.
///
/// `AGENTS.md` 2: a device appends only to its own log, forever. That is enforced here
/// rather than trusted — both constructors check the path against `(app, dev)` and refuse a
/// file that is not this node's own, which is what makes
/// `test_spec_3_1_never_writes_other_device_log` a refusal rather than a convention.
///
/// The writer owns `seq` and not `lam`: `§4.3`'s counter is per **app**, and a sync
/// receiver folds another device's events into it without ever touching this writer.
/// So [`Lamport`] arrives as an argument, from [`AppLog`](super::AppLog), which owns it.
///
/// **A failed append closes the writer** (`§4.1`). When a write or a flush fails, some of
/// the bytes may have reached the file and some not, and `seq` was not advanced; a
/// writer that carried on could mint that `seq` a second time or append after a torn
/// line. So the writer refuses every append until [`AppLog`](super::AppLog) has re-read
/// the file and told it where the file now ends ([`reconcile`](Self::reconcile)) — which
/// happens on the next append, and succeeds whenever the file ends on a line boundary.
///
/// **A file another program replaced closes the writer for good** (`§3.1`). A file
/// syncer can rename a file over this node's own — a second computer running a copy of
/// this node's data folder writes under the same ID. Before each append, and whenever the
/// log is re-read, the writer checks that the file still holds what it last saw there
/// ([`Known`]); a file that is shorter, gone, or different at that place is not this
/// node's history, and the writer appends nothing to it again while the node runs.
#[derive(Debug)]
pub struct Writer {
    sink: Box<dyn Sink>,
    path: PathBuf,
    app: String,
    dev: String,
    seq: u64,
    durability: Durability,
    /// Why no append is taken until the file has been re-read: the last append failed,
    /// or the file was found to end in the middle of a line. `None` once a scan has
    /// reached the end of the file.
    poisoned: Option<String>,
    /// What the file held when this writer last looked; `None` for a test's sink, which
    /// has no file to look at.
    known: Option<Known>,
    /// Why the file is no longer this writer's, once found. Never cleared.
    replaced: Option<String>,
    /// Whether the file holds a line that this writer did not write and that no scan has
    /// read since: an append of this writer's landed after bytes another program had
    /// added. The log's counters do not account for that line until the next scan.
    unread: bool,
    /// The most one append may write, so sync can carry it whole (`spec/protocol.md §10.2`).
    append_bound: usize,
}

/// Where this writer knows the file's last whole write starts and ends, and a SHA-256 of
/// those bytes: the last append this writer made, or the last line when it re-read the
/// file. A whole line from its first byte holds its `seq`, `lam`, `ts` and `id`, so
/// another writer's line at the same place differs here even when its value is the same.
#[derive(Debug, Clone)]
struct Known {
    start: u64,
    len: u64,
    digest: [u8; 32],
}

impl Default for Known {
    /// An empty file.
    fn default() -> Self {
        let mut empty = Self {
            start: 0,
            len: 0,
            digest: [0; 32],
        };
        empty.appended(0, &[]);
        empty
    }
}

impl Known {
    /// What `path` holds now, its last line taken as the last write. `None` when there is
    /// no file.
    fn read(path: &Path) -> Result<Option<Self>> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(path)(error)),
        };
        let len = file.metadata().map_err(io_at(path))?.len();
        let start = last_line_start(&mut file, len).map_err(io_at(path))?;
        let digest = digest_of(&mut file, start, len).map_err(io_at(path))?;
        Ok(Some(Self { start, len, digest }))
    }

    /// Why the file at `path` no longer holds what this describes, or `None` when it does.
    /// Bytes past [`len`](Self::len) are allowed: a line appended by hand is the owner's.
    fn changed(&self, path: &Path) -> Result<Option<String>> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some("the file is gone".to_owned()));
            }
            Err(error) => return Err(io_at(path)(error)),
        };
        let len = file.metadata().map_err(io_at(path))?.len();
        if len < self.len {
            return Ok(Some(format!(
                "the file holds {len} bytes, fewer than the {} this node wrote",
                self.len
            )));
        }
        if digest_of(&mut file, self.start, self.len).map_err(io_at(path))? != self.digest {
            return Ok(Some(format!(
                "the bytes from offset {} to {} are not the ones this node wrote",
                self.start, self.len
            )));
        }
        Ok(None)
    }

    /// Advance past `bytes`, just appended after `start` bytes.
    fn appended(&mut self, start: u64, bytes: &[u8]) {
        use sha2::Digest as _;
        self.start = start;
        self.len = start + bytes.len() as u64;
        self.digest = sha2::Sha256::digest(bytes).into();
    }
}

/// SHA-256 of `file`'s bytes from `start` to `end`, read in pieces.
fn digest_of(file: &mut fs::File, start: u64, end: u64) -> std::io::Result<[u8; 32]> {
    use sha2::Digest as _;
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = sha2::Sha256::new();
    let mut left = end - start;
    let mut buffer = [0_u8; 8192];
    while left > 0 {
        let want = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        file.read_exact(&mut buffer[..want])?;
        hasher.update(&buffer[..want]);
        left -= want as u64;
    }
    Ok(hasher.finalize().into())
}

/// Where the last line of `file`'s first `len` bytes starts: just after the newline
/// before the one that ends it, or 0. Read backwards in pieces, so a long log is not
/// read whole.
fn last_line_start(file: &mut fs::File, len: u64) -> std::io::Result<u64> {
    const PIECE: u64 = 4096;
    // The newline that ends the last line is not the one being looked for.
    let mut end = len.saturating_sub(1);
    while end > 0 {
        let start = end.saturating_sub(PIECE);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; usize::try_from(end - start).unwrap_or(0)];
        file.read_exact(&mut bytes)?;
        if let Some(at) = bytes.iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + at as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// What the writer needs of its file, so a test can hand it one that fails part-way.
pub(crate) trait Sink: std::fmt::Debug + Send + Sync {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn sync_all(&self) -> std::io::Result<()>;
}

/// The log file, opened again for each append.
///
/// A handle kept open would follow the file it was opened on. When a file syncer renames
/// another file over this path, the handle's file is no longer in `log/` — on Linux and
/// macOS it lives on with no name — and every line written through it would be lost
/// without an error. Opening the path each time writes to the file a reader sees.
#[derive(Debug)]
struct PathSink {
    path: PathBuf,
    /// The handle the last append went through, for its flush.
    file: fs::File,
}

impl Sink for PathSink {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.file = fs::OpenOptions::new().append(true).open(&self.path)?;
        std::io::Write::write_all(&mut self.file, bytes)
    }

    fn sync_all(&self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

impl Writer {
    /// Open a **new** log file, failing if one already exists.
    ///
    /// Deliberately incapable of appending to an existing stream, and it stays that way now
    /// that [`open`](Self::open) exists beside it. A caller that means "attach to whatever
    /// is there" should say so; a caller that means "this must be the first line of a new
    /// log" gets a guarantee rather than a hope.
    ///
    /// `seq` starts at zero and is incremented before the first write, so the first event is
    /// `seq: 1` — `§4.1` ("starts at 1") and the worked example in
    /// `spec/data-dictionary.md §6`.
    pub fn create(path: PathBuf, app: &str, dev: &NodeId, durability: Durability) -> Result<Self> {
        check_is_ours(&path, app, dev)?;
        if path.exists() {
            return Err(Error::LogExists { path });
        }

        let file = fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .map_err(io_at(&path))?;
        sync_parent(&path, durability)?;

        let sink = Box::new(PathSink {
            path: path.clone(),
            file,
        });
        let mut writer = Self::assembled(sink, path, app, dev, 0, durability);
        writer.known = Some(Known::default());
        Ok(writer)
    }

    /// Attach to an existing log, resuming from `seq`.
    ///
    /// `seq` comes from [`recover`](super::reader::recover), which read every segment of
    /// this device's stream — not from a count of lines and not from the last line alone. A
    /// log that was appended to by hand (`apps/hello/README.md` blesses `echo >>`) is
    /// exactly the case that distinguishes the three, and the writer has to continue from
    /// what is actually in the file or it will emit a `seq` the file already contains.
    ///
    /// The file is created if it is absent, which is the case after `local/state.jsonl`
    /// survives a `data/` that did not.
    pub fn open(
        path: PathBuf,
        app: &str,
        dev: &NodeId,
        seq: u64,
        durability: Durability,
    ) -> Result<Self> {
        check_is_ours(&path, app, dev)?;

        let existed = path.exists();
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io_at(&path))?;
        if !existed {
            sync_parent(&path, durability)?;
        }

        let known = Known::read(&path)?.unwrap_or_default();
        let sink = Box::new(PathSink {
            path: path.clone(),
            file,
        });
        let mut writer = Self::assembled(sink, path, app, dev, seq, durability);
        writer.known = Some(known);
        Ok(writer)
    }

    fn assembled(
        sink: Box<dyn Sink>,
        path: PathBuf,
        app: &str,
        dev: &NodeId,
        seq: u64,
        durability: Durability,
    ) -> Self {
        Self {
            sink,
            path,
            app: app.to_owned(),
            dev: dev.to_string(),
            seq,
            durability,
            poisoned: None,
            known: None,
            replaced: None,
            unread: false,
            append_bound: crate::wire::ApiSettings::default().max_body,
        }
    }

    /// Lower or raise what one append may write, from the setting the peer reads too.
    /// The default is the setting's own default, so a caller that never calls this still
    /// writes only what a peer will accept.
    pub(crate) fn set_append_bound(&mut self, bound: usize) {
        self.append_bound = bound;
    }

    /// Append one `put`.
    ///
    /// `ts` is read from the clock here rather than taken as an argument. A caller-supplied
    /// timestamp on the local write path is a way to put a lie into a file that is
    /// append-only forever and can only be corrected by another append — and once the writer
    /// owns the clock, `§4.4`'s "more than 24 hours in the future relative to its own clock"
    /// is unreachable from this direction by construction. The check belongs where a `ts`
    /// this node did not stamp enters it, which is the reader.
    ///
    /// A caller that needs several events to share one instant wants [`batch`](Self::batch),
    /// which is also the only way to get them written atomically.
    pub fn put<D: Serialize>(
        &mut self,
        lam: &mut Lamport,
        tbl: &str,
        id: &str,
        d: &D,
    ) -> Result<u64> {
        let ts = now();
        let seq = next_seq(self.seq, &self.path, &self.app)?;
        // The counter is ticked on a copy and taken only once the line is on disk, as a
        // batch does: a line that did not land consumed no `lam`.
        let mut staged = *lam;
        let line = serialize(
            seq,
            staged.tick(),
            &ts,
            &self.dev,
            &self.app,
            Op::Put,
            tbl,
            id,
            None,
            Some(d),
        )?;
        self.commit(&line)?;
        self.seq = seq;
        *lam = staged;
        Ok(seq)
    }

    /// Append one tombstone (`§4.6`).
    ///
    /// Tombstones are permanent, are never garbage collected in `pv/1`, and the `id` is
    /// never reused. There is no hard delete: `§4.6` says the supported way to destroy data
    /// irrecoverably is to destroy `data/`.
    pub fn del(&mut self, lam: &mut Lamport, tbl: &str, id: &str) -> Result<u64> {
        let ts = now();
        let seq = next_seq(self.seq, &self.path, &self.app)?;
        let mut staged = *lam;
        let line = serialize::<()>(
            seq,
            staged.tick(),
            &ts,
            &self.dev,
            &self.app,
            Op::Del,
            tbl,
            id,
            None,
            None,
        )?;
        self.commit(&line)?;
        self.seq = seq;
        *lam = staged;
        Ok(seq)
    }

    /// Append several events atomically, under one `ts` and contiguous `seq`. Returns the
    /// lines exactly as they went to the file, one per event and without the newline —
    /// what the data API's stream forwards, byte for byte (`spec/protocol.md §4.2`).
    ///
    /// The closure builds the batch; nothing reaches the file until it returns `Ok`, and an
    /// `Err` leaves `seq`, the Lamport counter, and the file untouched. This is the shape
    /// `spec/lua-api.md §3.3` gives `pv.batch(function(tx) ... end)`, so the Lua binding is
    /// a wrapper rather than a second implementation.
    ///
    /// **How all-or-nothing is kept on a file that has to stay `echo`-appendable.** One
    /// `write_all` followed by one `fsync` is what reaches the disk, and a crash between
    /// the two can leave a byte prefix. A prefix that ends mid-line is
    /// [`Error::PartialLine`], reported by byte offset and never repaired. A prefix that
    /// ends on a line boundary is the case a plain line-oriented file cannot see, so the
    /// batch says its own length: its first line carries `"batch": n` (`§4.1`), and every
    /// reader — the materializer, the snapshot writer, the data API — skips a batch that
    /// has fewer lines than it announced ([`batch::incomplete`](super::batch::incomplete)).
    /// The lines stay in the file, the writer continues after them, and the audit says so
    /// once. No length prefix, no checksum footer, no temp-file rename: each would break
    /// `AGENTS.md` invariant 1.
    pub fn batch<F>(&mut self, lam: &mut Lamport, build: F) -> Result<Vec<Vec<u8>>>
    where
        F: FnOnce(&mut Batch<'_>) -> Result<()>,
    {
        let (seq, staged, lines) = {
            let mut batch = Batch {
                path: &self.path,
                app: &self.app,
                dev: &self.dev,
                ts: now(),
                seq: self.seq,
                lam: *lam,
                staged: Vec::new(),
            };
            build(&mut batch)?;
            (batch.seq, batch.lam, batch.lines()?)
        };

        if lines.is_empty() {
            return Ok(lines);
        }

        let mut buf = Vec::with_capacity(lines.iter().map(|line| line.len() + 1).sum());
        for line in &lines {
            buf.extend_from_slice(line);
            buf.push(b'\n');
        }
        self.commit(&buf)?;
        self.seq = seq;
        *lam = staged;
        Ok(lines)
    }

    /// One `write_all`, then the durability policy. A failure of either poisons the
    /// writer: the bytes may be on disk in whole or in part, and nothing may be appended
    /// after them until the file has been re-read.
    fn commit(&mut self, bytes: &[u8]) -> Result<()> {
        if let Some(reason) = &self.poisoned {
            return Err(Error::WriterPoisoned {
                path: self.path.clone(),
                reason: reason.clone(),
            });
        }
        self.check_still_ours()?;
        // A batch crosses to a peer whole or not at all, and a line crosses whole
        // (`spec/protocol.md §4.1`, `§10.2`). Bytes a peer's request body cannot hold
        // would sit in this log forever, so they are refused before they are written.
        if bytes.len() > self.append_bound {
            return Err(Error::AppendTooLarge {
                app: self.app.clone(),
                bytes: bytes.len(),
                limit: self.append_bound,
            });
        }
        if let Err(error) = self.sink.write_all(bytes) {
            self.poisoned = Some(format!("write failed: {error}"));
            return Err(io_at(&self.path)(error));
        }
        if self.durability == Durability::Sync {
            // The file's data and metadata. The directory entry was synced once, when
            // the file was created (`sync_parent`); an append changes no entry.
            if let Err(error) = self.sink.sync_all() {
                self.poisoned = Some(format!("flush failed: {error}"));
                return Err(io_at(&self.path)(error));
            }
        }
        // Measured after the write, so a line appended by hand since the last scan is
        // counted too: the bytes just written are the last in the file. If the length
        // cannot be read, what was known still describes the start of the file.
        if let (Some(known), Ok(meta)) = (&mut self.known, fs::metadata(&self.path)) {
            let start = meta.len().saturating_sub(bytes.len() as u64);
            // Bytes between the last write and this one are a line appended by hand that
            // no scan has read.
            self.unread |= start != known.len;
            known.appended(start, bytes);
        }
        Ok(())
    }

    /// Refuse when the file is no longer the one this writer has been appending to
    /// (`§3.1`), recording why the first time.
    fn check_still_ours(&mut self) -> Result<()> {
        if self.replaced.is_none()
            && let Some(known) = &self.known
        {
            self.replaced = known.changed(&self.path)?;
            if let Some(reason) = &self.replaced {
                // Said here, where it is found, so it reaches the owner even for `_sys`,
                // whose audit row cannot be written once its own file is replaced.
                eprintln!(
                    "privatium: {}: this node's own log was changed by another program \
                     ({reason}). The node writes nothing more to it. Stop any other computer \
                     that runs a copy of this data folder, then restore the file from a backup.",
                    self.path.display()
                );
            }
        }
        match &self.replaced {
            Some(reason) => Err(Error::LogReplaced {
                path: self.path.clone(),
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Look at the file now and record, as [`replaced`](Self::replaced), whether another
    /// program replaced it. An error is a failure to read it, never the replacement.
    pub(crate) fn note_if_replaced(&mut self) -> Result<()> {
        match self.check_still_ours() {
            Ok(()) | Err(Error::LogReplaced { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Why the file is no longer this writer's, once that has been found: another
    /// program replaced or shortened it. The writer refuses every append from then on.
    #[must_use]
    pub fn replaced(&self) -> Option<&str> {
        self.replaced.as_deref()
    }

    /// Whether every byte of the file up to `len` is one this writer wrote or one the
    /// last scan read, as far as this writer has looked: the file was not found replaced,
    /// `len` is where the writer's last write or the last scan ended, and no line that
    /// another program appended sits unread before that write. When this is false the
    /// log's `seq` and Lamport counters may be behind the file, and a scan brings them
    /// up to it ([`reconcile`](Self::reconcile)).
    #[must_use]
    pub(crate) fn has_read_to(&self, len: u64) -> bool {
        self.replaced.is_none()
            && !self.unread
            && self.known.as_ref().is_some_and(|known| known.len == len)
    }

    /// The `seq` of the last event written.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Why the writer refuses to append, if it does: the last commit failed, or the file
    /// was found to end in the middle of a line, and the file has not been re-read to
    /// its end since.
    #[must_use]
    pub fn poisoned(&self) -> Option<&str> {
        self.poisoned.as_deref()
    }

    /// Continue from `seq` when the file holds more than this writer wrote — a line
    /// appended by hand while the node ran. Never moves backwards.
    pub(crate) fn resume(&mut self, seq: u64) {
        self.seq = self.seq.max(seq);
    }

    /// The file has been re-read to its end and ends on a line boundary: continue from
    /// the `seq` it holds, and take appends again. What a failed commit left is now
    /// either a whole line the scan counted or nothing.
    ///
    /// A file another program replaced is not reconciled: the writer stays closed and
    /// [`replaced`](Self::replaced) says why. Otherwise what the writer knows of the file
    /// moves to its new end.
    pub(crate) fn reconcile(&mut self, seq: u64) -> Result<()> {
        if self.known.is_some() {
            self.note_if_replaced()?;
            if self.replaced.is_some() {
                // Every append is refused for this reason from now on, so the reason
                // the last one failed no longer matters.
                self.poisoned = None;
                return Ok(());
            }
            self.known = Some(Known::read(&self.path)?.unwrap_or_default());
            self.unread = false;
        }
        self.resume(seq);
        self.poisoned = None;
        Ok(())
    }

    /// Refuse every append until the file has been re-read to its end, as after a failed
    /// append: the file was found to end in the middle of a line, and an append would
    /// land after the tear and be lost with it (`§4.1`).
    pub(crate) fn close_until_reread(&mut self, reason: &str) {
        self.poisoned = Some(reason.to_owned());
    }

    /// Move the bytes after the last newline of this writer's file into a new file beside
    /// it, and shorten the file to that newline: the owner's confirmed action of `§3.1`
    /// and `§4.1`, and the one place the program changes a log file. Returns the new file
    /// and how many bytes it holds, or `None`, changing nothing, when the file ends on a
    /// line boundary or does not exist.
    ///
    /// The new file is written and flushed before the log is shortened, so a crash
    /// between the two leaves the bytes in both places and never in neither. Its name,
    /// `<dev>.jsonl.<UTC time>.incomplete`, is not a segment's (`§3.2`), so no reader
    /// takes it for part of a log. A file another program replaced is refused, because
    /// it is not this node's to change. The writer stays closed until the log is
    /// re-read ([`reconcile`](Self::reconcile)).
    pub(crate) fn set_aside_tail(
        &mut self,
        now: jiff::Timestamp,
    ) -> Result<Option<(PathBuf, u64)>> {
        self.check_still_ours()?;
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(&self.path)(error)),
        };
        let len = file.metadata().map_err(io_at(&self.path))?.len();
        let ends_a_line = len == 0 || {
            let mut last = [0_u8; 1];
            file.seek(SeekFrom::Start(len - 1))
                .and_then(|_| file.read_exact(&mut last))
                .map_err(io_at(&self.path))?;
            last[0] == b'\n'
        };
        if ends_a_line {
            return Ok(None);
        }
        let keep = last_line_start(&mut file, len).map_err(io_at(&self.path))?;
        let bytes = len - keep;
        file.seek(SeekFrom::Start(keep))
            .map_err(io_at(&self.path))?;

        let side = write_side_file(&self.path, &mut (&file).take(bytes), bytes, now)?;
        sync_parent(&side, Durability::Sync)?;
        file.set_len(keep)
            .and_then(|()| file.sync_all())
            .map_err(io_at(&self.path))?;
        drop(file);

        // The file is shorter than what this writer last saw, and that is this writer's
        // own doing, not another program's.
        self.known = Some(Known::read(&self.path)?.unwrap_or_default());
        self.unread = false;
        Ok(Some((side, bytes)))
    }

    /// Poison the writer as a failed commit would, for a test of the recovery path.
    #[cfg(test)]
    pub(crate) fn poison_for_test(&mut self, reason: &str) {
        self.close_until_reread(reason);
    }

    /// A writer over any sink, for the unit tests of the failure path.
    #[cfg(test)]
    pub(crate) fn over(sink: Box<dyn Sink>, path: PathBuf, app: &str, dev: &NodeId) -> Self {
        Self::assembled(sink, path, app, dev, 0, Durability::Sync)
    }

    /// The file being appended to.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A batch under construction. Nothing here has reached the file yet.
///
/// Every event in the batch shares one `ts` — they describe one moment — and takes the next
/// `seq` and `lam`, so a batch is contiguous in both. Each `d` is serialized as it is
/// staged, so the caller's type is gone by the time the lines are built — and the lines
/// are built only once the batch is closed, because the first of them has to say how many
/// there are (`§4.1`).
#[derive(Debug)]
pub struct Batch<'a> {
    path: &'a Path,
    app: &'a str,
    dev: &'a str,
    ts: String,
    seq: u64,
    lam: Lamport,
    staged: Vec<Staged>,
}

/// One event of a batch, everything but the marker decided.
#[derive(Debug)]
struct Staged {
    seq: u64,
    lam: u64,
    op: Op,
    tbl: String,
    id: String,
    /// `d` as JSON text, exactly as the caller's value serializes.
    d: Option<String>,
}

impl Batch<'_> {
    /// Stage one `put`.
    pub fn put<D: Serialize>(&mut self, tbl: &str, id: &str, d: &D) -> Result<()> {
        let d = serde_json::to_string(d)?;
        self.stage(Op::Put, tbl, id, Some(d))
    }

    /// Stage one tombstone.
    pub fn del(&mut self, tbl: &str, id: &str) -> Result<()> {
        self.stage(Op::Del, tbl, id, None)
    }

    fn stage(&mut self, op: Op, tbl: &str, id: &str, d: Option<String>) -> Result<()> {
        self.seq = next_seq(self.seq, self.path, self.app)?;
        self.staged.push(Staged {
            seq: self.seq,
            lam: self.lam.tick(),
            op,
            tbl: tbl.to_owned(),
            id: id.to_owned(),
            d,
        });
        Ok(())
    }

    /// The instant every event in this batch carries.
    #[must_use]
    pub fn ts(&self) -> &str {
        &self.ts
    }

    /// Every staged line without its newline, in order — the first carrying the marker
    /// when there are two or more (`§4.1`).
    fn lines(&self) -> Result<Vec<Vec<u8>>> {
        let count = u64::try_from(self.staged.len()).unwrap_or(u64::MAX);
        let mut lines = Vec::with_capacity(self.staged.len());
        for (index, staged) in self.staged.iter().enumerate() {
            let d = match &staged.d {
                Some(text) => Some(serde_json::value::RawValue::from_string(text.clone())?),
                None => None,
            };
            let batch = (index == 0 && count >= 2).then_some(count);
            let mut line = serialize(
                staged.seq,
                staged.lam,
                &self.ts,
                self.dev,
                self.app,
                staged.op,
                &staged.tbl,
                &staged.id,
                batch,
                d.as_ref(),
            )?;
            line.pop();
            lines.push(line);
        }
        Ok(lines)
    }
}

/// One event, as the bytes that go on the wire and into the file.
#[allow(clippy::too_many_arguments)]
fn serialize<D: Serialize>(
    seq: u64,
    lam: u64,
    ts: &str,
    dev: &str,
    app: &str,
    op: Op,
    tbl: &str,
    id: &str,
    batch: Option<u64>,
    d: Option<&D>,
) -> Result<Vec<u8>> {
    // §4.1: `d` MUST be absent when `op` is `del`, and a `put` is the row's value, so it
    // cannot be absent either. The type cannot say "present if and only if put", so the
    // pairing is asserted at the two places that build one.
    debug_assert_eq!(
        op == Op::Put,
        d.is_some(),
        "§4.1: `d` is present exactly when `op` is `put`"
    );

    let mut line = serde_json::to_vec(&Envelope {
        seq,
        lam,
        ts,
        dev,
        app,
        op,
        tbl,
        id,
        batch,
        d,
    })?;
    // §4.1: `\n` terminated, 0x0A, never \r\n — on Windows too, which is why the file is
    // opened in binary mode (Rust has no text mode) and the byte is written here rather
    // than by `writeln!`.
    line.push(b'\n');
    Ok(line)
}

/// A log file that has just come into existence has to survive a power cut as a name
/// as well as as bytes: its directory entry is flushed where the platform can
/// (`crate::durable`), under the same policy the appends follow.
fn sync_parent(path: &Path, durability: Durability) -> Result<()> {
    if durability == Durability::Sync
        && let Some(dir) = path.parent()
    {
        crate::durable::sync_dir(dir).map_err(io_at(dir))?;
    }
    Ok(())
}

/// Copy `bytes` bytes from `source` to a new file beside `log`, named
/// `<log file name>.<UTC time>.incomplete` with a number after the time when that name is
/// taken, and flush it. Returns its path. Copied in pieces, so a long unfinished line
/// needs no memory of its size, and a copy that comes up short is an error, because the
/// log is shortened only after every byte is in the new file.
fn write_side_file(
    log: &Path,
    source: &mut impl Read,
    bytes: u64,
    now: jiff::Timestamp,
) -> Result<PathBuf> {
    use std::io::Write as _;
    let name = log
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = now.strftime("%Y%m%dT%H%M%SZ").to_string();
    for attempt in 1_u32..=100 {
        let suffix = if attempt == 1 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let side = log.with_file_name(format!("{name}.{stamp}{suffix}.incomplete"));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&side)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_at(&side)(error)),
        };
        let copied = std::io::copy(source, &mut file).map_err(io_at(&side))?;
        if copied != bytes {
            return Err(io_at(&side)(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{copied} of the {bytes} bytes after the last newline were copied"),
            )));
        }
        file.flush()
            .and_then(|()| file.sync_all())
            .map_err(io_at(&side))?;
        return Ok(side);
    }
    let taken = log.with_file_name(format!("{name}.{stamp}.incomplete"));
    Err(io_at(&taken)(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "a file with this name, and the next 99 numbered names, already exist",
    )))
}

/// The `seq` after `seq`, or [`Error::SeqExhausted`] at the highest there is: wrapping to
/// a lower number would issue one a second time (`§4.1`).
fn next_seq(seq: u64, path: &Path, app: &str) -> Result<u64> {
    seq.checked_add(1).ok_or_else(|| Error::SeqExhausted {
        path: path.to_path_buf(),
        app: app.to_owned(),
    })
}

/// `§4.1`: `dev` MUST equal the log filename and `app` MUST equal the containing directory.
///
/// Both are checked against the path rather than assumed, so `AGENTS.md` 2 — one writer per
/// log file, forever — is a refusal a test can trigger rather than a comment. The one legal
/// exception is `§10.2`'s sync receiver, which writes `log/<origin-dev>.jsonl` and will not
/// come through this type.
fn check_is_ours(path: &Path, app: &str, dev: &NodeId) -> Result<()> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let expected = format!("{dev}.jsonl");

    // The rolled segments of §3.2 are `<dev>.<n>.jsonl` and are equally ours. `pv/1` rolls
    // nothing, so this accepts them for the reader's sake and does not create one.
    let stem_is_ours = filename == expected
        || (filename.starts_with(&format!("{dev}."))
            && filename.ends_with(".jsonl")
            && filename.matches('.').count() == 2);

    let dir_is_app = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some(app);

    if stem_is_ours && dir_is_app {
        return Ok(());
    }

    Err(Error::LogNotOurs {
        path: path.to_path_buf(),
        app: app.to_owned(),
        dev: dev.to_string(),
    })
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn an_id() -> NodeId {
        NodeId::derive(&ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]).verifying_key())
    }

    #[test]
    fn our_own_log_and_our_own_rolled_segments_are_accepted() {
        let id = an_id();
        let dir = PathBuf::from("root/data/hello/log");
        assert!(check_is_ours(&dir.join(format!("{id}.jsonl")), "hello", &id).is_ok());
        assert!(check_is_ours(&dir.join(format!("{id}.2.jsonl")), "hello", &id).is_ok());
    }

    /// `AGENTS.md` 2. A writer aimed at another device's log is refused, not trusted.
    #[test]
    fn another_devices_log_is_refused() {
        let id = an_id();
        let path = PathBuf::from("root/data/hello/log/k7m2q9xf.jsonl");
        assert!(check_is_ours(&path, "hello", &id).is_err());
    }

    /// `§4.1`: `app` MUST equal the containing directory.
    #[test]
    fn a_log_under_the_wrong_app_is_refused() {
        let id = an_id();
        let path = PathBuf::from(format!("root/data/animals/log/{id}.jsonl"));
        assert!(check_is_ours(&path, "hello", &id).is_err());
    }

    /// A sink that takes some of each write and then fails, or whose flush fails: what a
    /// full disk or a dying device does to an append.
    #[derive(Debug)]
    struct Failing {
        /// Bytes accepted before the write fails; `None` accepts every write.
        accept: Option<usize>,
        sync_fails: bool,
        landed: Vec<u8>,
    }

    impl Sink for Failing {
        fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            match self.accept {
                Some(n) if n < bytes.len() => {
                    self.landed.extend_from_slice(&bytes[..n]);
                    Err(std::io::Error::other("no space left on device"))
                }
                _ => {
                    self.landed.extend_from_slice(bytes);
                    Ok(())
                }
            }
        }

        fn sync_all(&self) -> std::io::Result<()> {
            if self.sync_fails {
                Err(std::io::Error::other("input/output error"))
            } else {
                Ok(())
            }
        }
    }

    fn writer_over(sink: Failing) -> (Writer, NodeId) {
        let id = an_id();
        let path = PathBuf::from(format!("root/data/hello/log/{id}.jsonl"));
        (Writer::over(Box::new(sink), path, "hello", &id), id)
    }

    /// `§4.1`: a write that lands part of a line poisons the writer — `seq` stays where
    /// it was and every later append is refused, naming the reason — until the file has
    /// been re-read. A batch behaves the same, with the Lamport counter untouched too.
    #[test]
    fn a_write_that_fails_part_way_closes_the_writer() {
        let (mut writer, _) = writer_over(Failing {
            accept: Some(10),
            sync_fails: false,
            landed: Vec::new(),
        });
        let mut lam = Lamport::new(0);
        let error = writer
            .put(&mut lam, "note", "a", &serde_json::json!({}))
            .unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert_eq!(writer.seq(), 0, "seq did not advance over a failed write");
        assert_eq!(lam.get(), 0, "a line that did not land consumed no lam");
        assert!(writer.poisoned().unwrap().contains("write failed"));

        let again = writer
            .put(&mut lam, "note", "b", &serde_json::json!({}))
            .unwrap_err();
        assert!(matches!(again, Error::WriterPoisoned { .. }), "{again}");
        let batch = writer
            .batch(&mut lam, |batch| {
                batch.put("note", "c", &serde_json::json!({}))
            })
            .unwrap_err();
        assert!(matches!(batch, Error::WriterPoisoned { .. }), "{batch}");
        assert_eq!(writer.seq(), 0);

        // Told where the file ends, it takes appends again from there.
        writer.reconcile(0).unwrap();
        assert!(writer.poisoned().is_none());
    }

    /// A flush that fails poisons the writer too: the bytes were handed to the OS and
    /// may or may not be on disk, and the next append must not assume either.
    #[test]
    fn a_flush_that_fails_closes_the_writer() {
        let (mut writer, _) = writer_over(Failing {
            accept: None,
            sync_fails: true,
            landed: Vec::new(),
        });
        let mut lam = Lamport::new(0);
        let error = writer
            .put(&mut lam, "note", "a", &serde_json::json!({}))
            .unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert!(writer.poisoned().unwrap().contains("flush failed"));
        assert_eq!(writer.seq(), 0);
        assert!(matches!(
            writer.del(&mut lam, "note", "a").unwrap_err(),
            Error::WriterPoisoned { .. }
        ));
    }
}
