// This file is part of Privatium
// crates/privatium-core/src/zip.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-10-08
// Last Modified: 2026-12-28
// Summary: A stored-only zip writer (PKWARE APPNOTE 6.3.x) and a minimal zip reader for
//          the same format. Writer: local file headers, a central directory, and the
//          end-of-central-directory record — method 0, no data descriptors, no zip64,
//          and an error instead of an archive when a size, an offset or the entry count
//          does not fit its field. The archive is planned from each entry's name, length
//          and CRC-32 first, so files on disk are written as a stream of known length.
//          Reader: reads the central directory, accepts stored and deflated files (deflate
//          through flate2), bounds what they unpack to, validates CRC-32, and accepts only
//          names that are plain relative paths and hold no control character.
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

/// One entry's fixed DOS date-time: 2026-01-01 00:00:00. Reproducible output matters
/// more than a real mtime, and the files have none the binary could know.
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;

/// The length of a local file header before its name, and of a central directory entry
/// before its name.
const LOCAL_HEADER_LEN: u64 = 30;
const CENTRAL_ENTRY_LEN: u64 = 46;

/// Why [`stored`] made no archive: a value does not fit the field the zip format has for
/// it. All ones in a size, an offset or the entry count tells a reader to look for a
/// Zip64 record (APPNOTE 4.4.8), and this writer makes none, so that value is refused too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TooLarge {
    /// More than 65,534 entries.
    Entries {
        /// How many entries were given.
        count: usize,
    },
    /// A name longer than 65,535 bytes.
    Name {
        /// The name.
        name: String,
    },
    /// A file of 4 GiB less one byte or more.
    File {
        /// The entry's name.
        name: String,
        /// Its size in bytes.
        size: u64,
    },
    /// The archive would reach 4 GiB less one byte: an entry or the central directory
    /// would start there or later, or the central directory would be that long.
    Archive,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TooLarge::Entries { .. } => f.write_str(
                "the zip file would hold more than 65,534 files, which is the most a zip file \
                 made by Privatium can hold",
            ),
            TooLarge::Name { name } => write!(
                f,
                "the name of the file {name:?} is longer than 65,535 bytes, which is the \
                 longest name a zip file made by Privatium can hold"
            ),
            TooLarge::File { name, .. } => write!(
                f,
                "the file {name:?} is about 4 GB or larger, and a zip file made by Privatium \
                 can only hold smaller files"
            ),
            TooLarge::Archive => f.write_str(
                "the zip file would be about 4 GB or larger, which is more than a zip file \
                 made by Privatium can hold",
            ),
        }
    }
}

impl std::error::Error for TooLarge {}

/// Where one entry goes, in the widths its fields have.
#[derive(Debug)]
struct Placed {
    /// Its name inside the archive.
    name: String,
    /// The CRC-32 of its data.
    crc: u32,
    /// Where its local file header starts.
    offset: u32,
    /// The length of its data.
    size: u32,
    /// The length of its name.
    name_len: u16,
}

/// Where every part of an archive goes, in the widths its fields have, planned from each
/// entry's name, length and CRC-32 before a byte is written. Because the length of the
/// whole archive is known in advance, it can be sent as a stream with that length
/// declared, and an archive cut short on the way is one a reader can tell from a whole
/// one.
#[derive(Debug)]
struct Layout {
    /// One per entry, in order.
    placed: Vec<Placed>,
    central_offset: u32,
    central_size: u32,
    count: u16,
}

/// Plan the archive of `entries`, given as `(name, data length, CRC-32)`. Every value the
/// archive records is checked against its field before a byte is written, so a value
/// that does not fit is an error and never a wrong header.
fn layout(entries: impl ExactSizeIterator<Item = (String, u64, u32)>) -> Result<Layout, TooLarge> {
    let total = entries.len();
    let count = u16::try_from(total)
        .ok()
        .filter(|count| *count != u16::MAX)
        .ok_or(TooLarge::Entries { count: total })?;
    let fits = |value: u64| u32::try_from(value).ok().filter(|value| *value != u32::MAX);

    let mut placed = Vec::with_capacity(total);
    let mut next_offset = 0u64;
    let mut central_size = 0u64;
    for (name, size, crc) in entries {
        let name_len =
            u16::try_from(name.len()).map_err(|_| TooLarge::Name { name: name.clone() })?;
        let size32 = fits(size).ok_or_else(|| TooLarge::File {
            name: name.clone(),
            size,
        })?;
        let offset = fits(next_offset).ok_or(TooLarge::Archive)?;
        placed.push(Placed {
            name,
            crc,
            offset,
            size: size32,
            name_len,
        });
        next_offset = next_offset
            .saturating_add(LOCAL_HEADER_LEN + u64::from(name_len))
            .saturating_add(size);
        central_size = central_size.saturating_add(CENTRAL_ENTRY_LEN + u64::from(name_len));
    }
    Ok(Layout {
        placed,
        central_offset: fits(next_offset).ok_or(TooLarge::Archive)?,
        central_size: fits(central_size).ok_or(TooLarge::Archive)?,
        count,
    })
}

impl Layout {
    /// Plan a stored archive of `entries`, in the order given.
    ///
    /// Returns [`TooLarge`] when the entries do not fit a zip file without Zip64 records:
    /// more than 65,534 entries, a name longer than 65,535 bytes, or a file or the whole
    /// archive of about 4 GiB or more.
    fn plan(entries: Vec<Planned>) -> Result<Self, TooLarge> {
        layout(
            entries
                .into_iter()
                .map(|entry| (entry.name, entry.size, entry.crc)),
        )
    }

    /// The length of the whole archive in bytes.
    #[must_use]
    fn len(&self) -> u64 {
        u64::from(self.central_offset) + u64::from(self.central_size) + END_LEN as u64
    }

    /// Whether the archive holds no entry.
    #[must_use]
    fn is_empty(&self) -> bool {
        self.placed.is_empty()
    }

    /// For each entry in order: its local file header, then the length and CRC-32 its
    /// data must have. The data follows each header directly.
    fn local_headers(&self) -> impl ExactSizeIterator<Item = (Vec<u8>, u64, u32)> + '_ {
        self.placed.iter().map(|placed| {
            let mut out = Vec::with_capacity(LOCAL_HEADER_LEN as usize + placed.name.len());
            put32(&mut out, LOCAL_SIGNATURE);
            put16(&mut out, 20); // version needed: 2.0
            put16(&mut out, 0x0800); // flags: UTF-8 names
            put16(&mut out, STORED);
            put16(&mut out, DOS_TIME);
            put16(&mut out, DOS_DATE);
            put32(&mut out, placed.crc);
            put32(&mut out, placed.size);
            put32(&mut out, placed.size);
            put16(&mut out, placed.name_len);
            put16(&mut out, 0); // extra
            out.extend_from_slice(placed.name.as_bytes());
            (out, u64::from(placed.size), placed.crc)
        })
    }

    /// The central directory and the end-of-central-directory record, which follow the
    /// last entry's data.
    #[must_use]
    fn trailer(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.central_size as usize + END_LEN);
        for placed in &self.placed {
            put32(&mut out, CENTRAL_SIGNATURE);
            put16(&mut out, 20); // version made by
            put16(&mut out, 20); // version needed
            put16(&mut out, 0x0800);
            put16(&mut out, STORED);
            put16(&mut out, DOS_TIME);
            put16(&mut out, DOS_DATE);
            put32(&mut out, placed.crc);
            put32(&mut out, placed.size);
            put32(&mut out, placed.size);
            put16(&mut out, placed.name_len);
            put16(&mut out, 0); // extra
            put16(&mut out, 0); // comment
            put16(&mut out, 0); // disk
            put16(&mut out, 0); // internal attributes
            put32(&mut out, 0); // external attributes
            put32(&mut out, placed.offset);
            out.extend_from_slice(placed.name.as_bytes());
        }
        put32(&mut out, END_SIGNATURE);
        put16(&mut out, 0); // this disk
        put16(&mut out, 0); // central directory disk
        put16(&mut out, self.count);
        put16(&mut out, self.count);
        put32(&mut out, self.central_size);
        put32(&mut out, self.central_offset);
        put16(&mut out, 0); // comment
        out
    }
}

/// One entry for [`Layout::plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Planned {
    /// Its name inside the archive.
    name: String,
    /// The length of its data.
    size: u64,
    /// The CRC-32 of its data.
    crc: u32,
}

/// Write `entries` as `(name, bytes)`, in the order given.
///
/// Returns [`TooLarge`], and writes nothing, when the entries do not fit a zip file
/// without Zip64 records: more than 65,534 entries, a name longer than 65,535 bytes, or
/// a file or the whole archive of about 4 GiB or more.
pub fn stored(entries: &[(String, &[u8])]) -> Result<Vec<u8>, TooLarge> {
    let layout = layout(entries.iter().map(|(name, data)| {
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        (name.clone(), size, crc32(data))
    }))?;
    let mut out = Vec::with_capacity(usize::try_from(layout.len()).unwrap_or(0));
    for ((header, _, _), (_, data)) in layout.local_headers().zip(entries) {
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
    }
    out.extend_from_slice(&layout.trailer());
    Ok(out)
}

/// One file on disk for [`FileArchive::plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Its name inside the archive.
    pub name: String,
    /// Where it is.
    pub path: std::path::PathBuf,
    /// How many of its bytes go into the archive: its length when it was listed.
    pub size: u64,
}

/// Why [`FileArchive::plan`] made no archive.
#[derive(Debug)]
pub enum FileArchiveError {
    /// The files do not fit a zip file without Zip64 records.
    TooLarge(TooLarge),
    /// A file could not be read, or held fewer bytes than its listed size.
    Unreadable {
        /// The file.
        path: std::path::PathBuf,
        /// What the OS said.
        source: std::io::Error,
    },
}

/// A stored archive of files on disk, planned from each file's listed size and CRC-32
/// and written as a stream by [`FileArchive::write_to`]. No file is held in memory: each
/// is read once to plan the archive and once to write it.
///
/// A file only grows or stays as it is between the two reads (a log is append-only, and
/// a snapshot is never changed once written), and only its first `size` bytes are read
/// each time. A file that changed in those bytes, or became shorter, ends the stream with
/// an error rather than send an entry whose CRC-32 or length is wrong.
#[derive(Debug)]
pub struct FileArchive {
    layout: Layout,
    paths: Vec<std::path::PathBuf>,
}

impl FileArchive {
    /// Read the first `size` bytes of each file for its CRC-32 and plan the archive.
    pub fn plan(files: Vec<FileEntry>) -> Result<Self, FileArchiveError> {
        let mut planned = Vec::with_capacity(files.len());
        let mut paths = Vec::with_capacity(files.len());
        for file in files {
            let crc = file_crc(&file.path, file.size, &mut std::io::sink()).map_err(|source| {
                FileArchiveError::Unreadable {
                    path: file.path.clone(),
                    source,
                }
            })?;
            planned.push(Planned {
                name: file.name,
                size: file.size,
                crc,
            });
            paths.push(file.path);
        }
        let layout = Layout::plan(planned).map_err(FileArchiveError::TooLarge)?;
        Ok(Self { layout, paths })
    }

    /// The length of the whole archive in bytes, which [`FileArchive::write_to`] writes
    /// exactly when it succeeds.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.layout.len()
    }

    /// Whether the archive holds no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layout.is_empty()
    }

    /// Write the archive to `out`, reading each file again in pieces. A file that no
    /// longer holds the bytes it was planned from is an error naming it, returned after
    /// the bytes already written.
    pub fn write_to(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        for ((header, size, crc), path) in self.layout.local_headers().zip(&self.paths) {
            out.write_all(&header)?;
            let sent = file_crc(path, size, out).map_err(|error| {
                std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
            })?;
            if sent != crc {
                return Err(std::io::Error::other(format!(
                    "{}: the file changed while the zip file was being made",
                    path.display()
                )));
            }
        }
        out.write_all(&self.layout.trailer())
    }
}

/// Copy the first `size` bytes of the file at `path` to `out` and return their CRC-32.
/// A file with fewer bytes is an error.
fn file_crc(
    path: &std::path::Path,
    size: u64,
    out: &mut impl std::io::Write,
) -> std::io::Result<u32> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?.take(size);
    let mut buffer = vec![0u8; CHUNK];
    let mut crc = flate2::Crc::new();
    let mut copied = 0u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        crc.update(&buffer[..read]);
        out.write_all(&buffer[..read])?;
        copied += read as u64;
    }
    if copied != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the file became shorter while the zip file was being made",
        ));
    }
    Ok(crc.sum())
}

/// CRC-32 (IEEE 802.3, reflected, polynomial `0xEDB88320`), as zip requires. The same
/// implementation the reader checks unpacked files with.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

// ── Reader ─────────────────────────────────────────────────────────────────────

const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const END_SIGNATURE: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;

/// The length of the end-of-central-directory record before its comment, and of the
/// Zip64 locator that comes just before that record when a zip file has one.
const END_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: usize = 20;

/// Compression methods (APPNOTE 4.4.5): stored as they are, and deflate.
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// General purpose flags (APPNOTE 4.4.4): bit 0 marks an encrypted file and bit 6 strong
/// encryption. Bit 3, sizes and CRC-32 after the data, needs nothing here, because the
/// reader takes both from the central directory.
const ENCRYPTED: u16 = 1 << 0;
const STRONG_ENCRYPTION: u16 = 1 << 6;

/// The longest central directory the reader holds in memory. It lists every file once,
/// so a backup of 65,534 files with names of a few dozen bytes uses a few megabytes.
const MAX_DIRECTORY: u64 = 64 << 20;

/// How many bytes are unpacked at a time.
const CHUNK: usize = 64 * 1024;

/// The largest size a zip file without Zip64 records can give, since all ones tells a
/// reader to look for one (APPNOTE 4.4.8).
const LARGEST: u64 = 0xFFFF_FFFE;

/// How much the files in one zip file may unpack to, checked against the sizes the
/// central directory gives before anything is unpacked. Unpacking stops at a file that
/// grows past the size given for it, so a small zip file that would unpack to far more,
/// a zip bomb, never fills memory or a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most one file may unpack to, in bytes.
    pub file: u64,
    /// The most all the files together may unpack to, in bytes.
    pub total: u64,
}

impl Limits {
    /// An app's zip file. `privatium install` holds every file in memory while the owner
    /// reads what it will write, so this stays well below a computer's memory.
    pub const APP: Self = Self {
        file: 512 << 20,
        total: 512 << 20,
    };
    /// A backup: what one zip file without Zip64 records can hold, which is the most a
    /// Backup data file holds.
    pub const BACKUP: Self = Self {
        file: LARGEST,
        total: LARGEST,
    };
}

/// Errors from [`Archive`] and [`entries`].
#[derive(Debug)]
pub enum ZipError {
    /// No end-of-central-directory record: not a zip file, or one cut short.
    NotAZip,
    /// A header does not start with its signature at `offset`.
    BadSignature {
        /// Where, in bytes from the start of the zip file.
        offset: u64,
    },
    /// A record or a file's data reaches past where it may end.
    Truncated,
    /// The CRC-32 of a file's unpacked data does not match the one stored for it.
    Crc {
        /// The file.
        name: String,
    },
    /// A file's data does not unpack to the size stored for it, its deflate stream is
    /// damaged, or its local header names another file or another method than the
    /// central directory does.
    Damaged {
        /// The file.
        name: String,
    },
    /// A file is compressed with a method other than stored (0) or deflate (8).
    Unsupported {
        /// The file.
        name: String,
        /// The method number.
        method: u16,
    },
    /// A file is encrypted.
    Encrypted {
        /// The file.
        name: String,
    },
    /// The zip file has Zip64 records, which this reader does not read.
    Zip64,
    /// The zip file is split across several parts.
    Split,
    /// A file would unpack to more than [`Limits::file`].
    FileTooLarge {
        /// The file.
        name: String,
        /// The limit, in bytes.
        limit: u64,
    },
    /// The files together would unpack to more than [`Limits::total`].
    TotalTooLarge {
        /// The limit, in bytes.
        limit: u64,
    },
    /// The central directory is longer than [`MAX_DIRECTORY`].
    DirectoryTooLarge,
    /// The zip file could not be read.
    Read {
        /// What the OS said.
        source: std::io::Error,
    },
    /// An unpacked file could not be written where the caller asked.
    Write {
        /// What the OS said.
        source: std::io::Error,
    },
    /// An entry name is not valid UTF-8.
    BadName,
    /// An entry name is not a plain relative path (see `is_plain_path`): joined onto a
    /// target folder it could be written outside that folder or over another entry's
    /// file. Refused before any file is written.
    PathTraversal {
        /// The name.
        name: String,
    },
    /// An entry name holds a control character (U+0000 to U+001F, or U+007F to U+009F).
    /// A terminal obeys some of these, so a name printed for the owner could move the
    /// cursor or erase a line of what the owner is asked to approve.
    ControlCharacter {
        /// The name.
        name: String,
    },
    /// A part of an entry name is one Windows reads as a device, such as `CON` or
    /// `nul.txt`. Windows would open the device instead of writing a file in the app's
    /// folder, so the name is refused on every platform.
    DeviceName {
        /// The name.
        name: String,
    },
}

/// What a person can do about a [`ZipError`]. Each command says it in its own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    /// The zip file is damaged or cut short, so a new copy of it may work.
    GetAgain,
    /// The zip file uses something this reader does not read, or holds more than it
    /// unpacks, so the computer's own zip tool may open it.
    UnzipElsewhere,
    /// A name in the zip file is refused, so only whoever made it can correct it.
    AskForAnother,
    /// The zip file could not be read from the disk.
    CheckFile,
}

impl ZipError {
    /// What a person can do about this error.
    #[must_use]
    pub fn remedy(&self) -> Remedy {
        match self {
            ZipError::NotAZip
            | ZipError::BadSignature { .. }
            | ZipError::Truncated
            | ZipError::Crc { .. }
            | ZipError::Damaged { .. } => Remedy::GetAgain,
            ZipError::Unsupported { .. }
            | ZipError::Encrypted { .. }
            | ZipError::Zip64
            | ZipError::Split
            | ZipError::FileTooLarge { .. }
            | ZipError::TotalTooLarge { .. }
            | ZipError::DirectoryTooLarge => Remedy::UnzipElsewhere,
            ZipError::BadName
            | ZipError::PathTraversal { .. }
            | ZipError::ControlCharacter { .. }
            | ZipError::DeviceName { .. } => Remedy::AskForAnother,
            ZipError::Read { .. } | ZipError::Write { .. } => Remedy::CheckFile,
        }
    }
}

/// A size limit as a person reads it: "512 MB" or "about 4 GB".
fn size_in_words(bytes: u64) -> String {
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    if bytes >= GB {
        format!("about {} GB", bytes.saturating_add(GB / 2) / GB)
    } else {
        format!("{} MB", bytes / MB)
    }
}

impl std::fmt::Display for ZipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NOTHING: &str = "Nothing was written.";
        match self {
            ZipError::NotAZip => write!(
                f,
                "this is not a zip file, or the end of the zip file is missing. {NOTHING}"
            ),
            ZipError::BadSignature { offset } => write!(
                f,
                "the zip file is damaged: the data at byte {offset} is not what its list of \
                 files says. {NOTHING}"
            ),
            ZipError::Truncated => write!(f, "the zip file is damaged or cut short. {NOTHING}"),
            ZipError::Crc { name } => write!(
                f,
                "the file {name:?} in the zip file is damaged: its contents do not match the \
                 check value stored with them. {NOTHING}"
            ),
            ZipError::Damaged { name } => write!(
                f,
                "the file {name:?} in the zip file is damaged and cannot be unpacked. {NOTHING}"
            ),
            ZipError::Unsupported { name, .. } => write!(
                f,
                "the file {name:?} in the zip file is compressed in a way Privatium cannot \
                 unpack. Privatium reads files that are stored as they are or compressed the \
                 usual way, called deflate. {NOTHING}"
            ),
            ZipError::Encrypted { name } => write!(
                f,
                "the file {name:?} in the zip file is protected with a password, and \
                 Privatium cannot read it. {NOTHING}"
            ),
            ZipError::Zip64 => write!(
                f,
                "the zip file uses the format for zip files of about 4 GB or more, which \
                 Privatium cannot read. {NOTHING}"
            ),
            ZipError::Split => write!(
                f,
                "the zip file is split into parts, and Privatium can read only a zip file in \
                 one part. {NOTHING}"
            ),
            ZipError::FileTooLarge { name, limit } => write!(
                f,
                "the file {name:?} in the zip file would unpack to more than {}, which is \
                 the most Privatium unpacks for one file here. {NOTHING}",
                size_in_words(*limit)
            ),
            ZipError::TotalTooLarge { limit } => write!(
                f,
                "the files in the zip file would unpack to more than {} in all, which is the \
                 most Privatium unpacks here. {NOTHING}",
                size_in_words(*limit)
            ),
            ZipError::DirectoryTooLarge => write!(
                f,
                "the list of files in the zip file is longer than {}, which is the most \
                 Privatium reads. {NOTHING}",
                size_in_words(MAX_DIRECTORY)
            ),
            ZipError::Read { source } => {
                write!(f, "the zip file could not be read ({source}). {NOTHING}")
            }
            ZipError::Write { source } => write!(f, "a file could not be written ({source})."),
            ZipError::BadName => write!(
                f,
                "a file name in the zip file is not valid UTF-8 text. {NOTHING}"
            ),
            ZipError::PathTraversal { name } => write!(
                f,
                "the file name {name:?} in this zip file is not allowed, because it could be \
                 written outside the folder it is unpacked into or over another file. \
                 {NOTHING}"
            ),
            ZipError::ControlCharacter { name } => write!(
                f,
                "the file name {name:?} in this zip file is not allowed, because it holds a \
                 control character, which can hide text on the screen. {NOTHING}"
            ),
            ZipError::DeviceName { name } => write!(
                f,
                "zip: the file name {name:?} in this zip file is not allowed, because Windows \
                 uses part of it as the name of a device, such as CON or NUL, and cannot save \
                 a file under it. Nothing was written. Ask the app's author for a corrected \
                 zip file."
            ),
        }
    }
}

impl std::error::Error for ZipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ZipError::Read { source } | ZipError::Write { source } => Some(source),
            _ => None,
        }
    }
}

/// One file in a zip file, as its central directory entry gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its path inside the zip file: a plain relative path with no control character.
    pub name: String,
    /// How many bytes it unpacks to.
    pub size: u64,
    crc: u32,
    method: u16,
    compressed: u64,
    offset: u64,
}

/// A zip file opened for reading: its central directory read and checked, and each file
/// unpacked on request.
///
/// Opening checks every entry before any file is unpacked: its name (`is_plain_path`,
/// no control character), its method (stored or deflate), that it is not encrypted, and
/// its size against the [`Limits`]. Sizes, CRC-32 values and methods come from the
/// central directory, so a file written with a data descriptor (flag bit 3), whose local
/// header holds zeros, is read like any other. Folder entries are left out, and Zip64
/// records and zip files split into parts are refused.
#[derive(Debug)]
pub struct Archive<R> {
    reader: R,
    files: Vec<Entry>,
    /// Where the central directory starts. Every file's data ends before it.
    directory_at: u64,
}

impl<R: std::io::Read + std::io::Seek> Archive<R> {
    /// Read and check the central directory of the zip file in `reader`.
    pub fn open(mut reader: R, limits: Limits) -> Result<Self, ZipError> {
        use std::io::SeekFrom;

        // The end record sits in the last 22 bytes plus at most a 65,535-byte comment.
        let len = reader
            .seek(SeekFrom::End(0))
            .map_err(|source| ZipError::Read { source })?;
        let tail_len = len.min((END_LEN + usize::from(u16::MAX)) as u64);
        let tail_at = len - tail_len;
        let tail = read_at(&mut reader, tail_at, tail_len)?;
        let end = find_end(&tail).ok_or(ZipError::NotAZip)?;
        if end >= ZIP64_LOCATOR_LEN
            && le32(&tail[end - ZIP64_LOCATOR_LEN..]) == ZIP64_LOCATOR_SIGNATURE
        {
            return Err(ZipError::Zip64);
        }
        let record = &tail[end..end + END_LEN];
        let (disk, directory_disk) = (le16(&record[4..]), le16(&record[6..]));
        let (here, count) = (le16(&record[8..]), le16(&record[10..]));
        let (directory_len, directory_at) = (le32(&record[12..]), le32(&record[16..]));
        if count == u16::MAX || directory_len == u32::MAX || directory_at == u32::MAX {
            return Err(ZipError::Zip64);
        }
        if disk != 0 || directory_disk != 0 || here != count {
            return Err(ZipError::Split);
        }
        let (directory_len, directory_at) = (u64::from(directory_len), u64::from(directory_at));
        if directory_len > MAX_DIRECTORY {
            return Err(ZipError::DirectoryTooLarge);
        }
        if directory_at + directory_len > tail_at + end as u64 {
            return Err(ZipError::Truncated);
        }
        let directory = read_at(&mut reader, directory_at, directory_len)?;

        let mut files = Vec::new();
        let mut total = 0u64;
        let mut at = 0usize;
        for _ in 0..count {
            let fixed = directory
                .get(at..at + CENTRAL_ENTRY_LEN as usize)
                .ok_or(ZipError::Truncated)?;
            if le32(fixed) != CENTRAL_SIGNATURE {
                return Err(ZipError::BadSignature {
                    offset: directory_at + at as u64,
                });
            }
            let flags = le16(&fixed[8..]);
            let method = le16(&fixed[10..]);
            let crc = le32(&fixed[16..]);
            let compressed = le32(&fixed[20..]);
            let size = le32(&fixed[24..]);
            let name_len = usize::from(le16(&fixed[28..]));
            let extra_len = usize::from(le16(&fixed[30..]));
            let comment_len = usize::from(le16(&fixed[32..]));
            let offset = le32(&fixed[42..]);
            let name_at = at + CENTRAL_ENTRY_LEN as usize;
            let name = directory
                .get(name_at..name_at + name_len)
                .ok_or(ZipError::Truncated)?;
            at = name_at + name_len + extra_len + comment_len;
            if at > directory.len() {
                return Err(ZipError::Truncated);
            }

            let name = std::str::from_utf8(name)
                .map_err(|_| ZipError::BadName)?
                .to_owned();
            if name.chars().any(char::is_control) {
                return Err(ZipError::ControlCharacter { name });
            }
            if compressed == u32::MAX || size == u32::MAX || offset == u32::MAX {
                return Err(ZipError::Zip64);
            }
            // A folder entry has no data; the folders a file needs are made for it.
            if name.ends_with('/') {
                continue;
            }
            if !is_plain_path(&name) {
                return Err(ZipError::PathTraversal { name });
            }
            if name.split('/').any(crate::device_name::is_device_name) {
                return Err(ZipError::DeviceName { name });
            }
            if flags & (ENCRYPTED | STRONG_ENCRYPTION) != 0 {
                return Err(ZipError::Encrypted { name });
            }
            if method != STORED && method != DEFLATED {
                return Err(ZipError::Unsupported { name, method });
            }
            if method == STORED && compressed != size {
                return Err(ZipError::Damaged { name });
            }
            let size = u64::from(size);
            if size > limits.file {
                return Err(ZipError::FileTooLarge {
                    name,
                    limit: limits.file,
                });
            }
            total += size;
            if total > limits.total {
                return Err(ZipError::TotalTooLarge {
                    limit: limits.total,
                });
            }
            files.push(Entry {
                name,
                size,
                crc,
                method,
                compressed: u64::from(compressed),
                offset: u64::from(offset),
            });
        }
        Ok(Self {
            reader,
            files,
            directory_at,
        })
    }

    /// Every file in the zip file, in the order of its central directory.
    #[must_use]
    pub fn files(&self) -> &[Entry] {
        &self.files
    }

    /// Unpack `entry`, one of [`Archive::files`], into `out`.
    ///
    /// The local header must name the same file and method as the central directory.
    /// The data must unpack to exactly the size given for it, and unpacking stops as soon
    /// as it would grow past that size. The CRC-32 is checked once all of it is written,
    /// so a caller that keeps what it wrote discards it on an error.
    pub fn extract(
        &mut self,
        entry: &Entry,
        out: &mut impl std::io::Write,
    ) -> Result<(), ZipError> {
        use std::io::{Read as _, SeekFrom};

        let local = read_at(&mut self.reader, entry.offset, LOCAL_HEADER_LEN)?;
        if le32(&local) != LOCAL_SIGNATURE {
            return Err(ZipError::BadSignature {
                offset: entry.offset,
            });
        }
        let method = le16(&local[8..]);
        let name_len = u64::from(le16(&local[26..]));
        let extra_len = u64::from(le16(&local[28..]));
        let name = read_at(&mut self.reader, entry.offset + LOCAL_HEADER_LEN, name_len)?;
        if name != entry.name.as_bytes() || method != entry.method {
            return Err(ZipError::Damaged {
                name: entry.name.clone(),
            });
        }
        let data_at = entry.offset + LOCAL_HEADER_LEN + name_len + extra_len;
        if data_at + entry.compressed > self.directory_at {
            return Err(ZipError::Truncated);
        }
        self.reader
            .seek(SeekFrom::Start(data_at))
            .map_err(|source| ZipError::Read { source })?;
        let raw = (&mut self.reader).take(entry.compressed);
        if entry.method == DEFLATED {
            copy_checked(flate2::read::DeflateDecoder::new(raw), entry, out, true)
        } else {
            copy_checked(raw, entry, out, false)
        }
    }
}

/// Copy `source` into `out`, refusing more or fewer bytes than `entry.size` and a CRC-32
/// that differs from `entry.crc`. A read error from a deflate stream means the stream is
/// damaged.
fn copy_checked(
    mut source: impl std::io::Read,
    entry: &Entry,
    out: &mut impl std::io::Write,
    deflated: bool,
) -> Result<(), ZipError> {
    use std::io::ErrorKind;

    let damaged = || ZipError::Damaged {
        name: entry.name.clone(),
    };
    let mut buffer = vec![0u8; CHUNK];
    let mut crc = flate2::Crc::new();
    let mut written = 0u64;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error)
                if deflated
                    && matches!(
                        error.kind(),
                        ErrorKind::InvalidInput | ErrorKind::InvalidData | ErrorKind::UnexpectedEof
                    ) =>
            {
                return Err(damaged());
            }
            Err(source) => return Err(ZipError::Read { source }),
        };
        written += read as u64;
        // Checked before the bytes are written, so a file never grows past its size.
        if written > entry.size {
            return Err(damaged());
        }
        let piece = &buffer[..read];
        crc.update(piece);
        out.write_all(piece)
            .map_err(|source| ZipError::Write { source })?;
    }
    if written != entry.size {
        return Err(if deflated {
            damaged()
        } else {
            ZipError::Truncated
        });
    }
    if crc.sum() != entry.crc {
        return Err(ZipError::Crc {
            name: entry.name.clone(),
        });
    }
    Ok(())
}

/// Where the end-of-central-directory record starts in `tail`, the last bytes of a zip
/// file: the last signature whose comment fits in the bytes after it.
fn find_end(tail: &[u8]) -> Option<usize> {
    (0..=tail.len().checked_sub(END_LEN)?).rev().find(|&at| {
        le32(&tail[at..]) == END_SIGNATURE
            && at + END_LEN + usize::from(le16(&tail[at + 20..])) <= tail.len()
    })
}

/// `len` bytes of `reader` from `at`. Bytes that end too soon are [`ZipError::Truncated`].
fn read_at(
    reader: &mut (impl std::io::Read + std::io::Seek),
    at: u64,
    len: u64,
) -> Result<Vec<u8>, ZipError> {
    reader
        .seek(std::io::SeekFrom::Start(at))
        .map_err(|source| ZipError::Read { source })?;
    let len = usize::try_from(len).map_err(|_| ZipError::Truncated)?;
    let mut buffer = vec![0u8; len];
    reader.read_exact(&mut buffer).map_err(|source| {
        if source.kind() == std::io::ErrorKind::UnexpectedEof {
            ZipError::Truncated
        } else {
            ZipError::Read { source }
        }
    })?;
    Ok(buffer)
}

/// The little-endian `u16` at the start of `bytes`, which holds at least two.
fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

/// The little-endian `u32` at the start of `bytes`, which holds at least four.
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Every file in the zip file `data`, as `(name, unpacked bytes)`, in the order of its
/// central directory, read through [`Archive`] with `limits`.
///
/// A returned name joined onto a target folder names a file inside that folder on every
/// platform, and can be printed. Folder entries are left out; callers need files.
pub fn entries(data: &[u8], limits: Limits) -> Result<Vec<(String, Vec<u8>)>, ZipError> {
    let mut archive = Archive::open(std::io::Cursor::new(data), limits)?;
    let files = archive.files().to_vec();
    let mut out = Vec::with_capacity(files.len());
    for entry in files {
        let mut bytes = Vec::new();
        archive.extract(&entry, &mut bytes)?;
        out.push((entry.name, bytes));
    }
    Ok(out)
}

/// Where the entry `name`, one [`Archive`] accepted, is written under `target`.
///
/// Each `/`-separated part is added by itself, and only when this platform reads it as
/// one ordinary name. A part the platform reads as a drive, a root, the current folder
/// or the parent folder is refused whatever the reader accepted, because joining it
/// would replace or leave `target`. The result is confirmed to be inside `target`.
pub fn destination(target: &std::path::Path, name: &str) -> Result<std::path::PathBuf, ZipError> {
    use std::path::{Component, Path};

    let refused = || ZipError::PathTraversal {
        name: name.to_owned(),
    };
    let mut on_disk = target.to_path_buf();
    for part in name.split('/') {
        let mut components = Path::new(part).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(plain)), None) if plain == part => on_disk.push(plain),
            _ => return Err(refused()),
        }
    }
    if !on_disk.starts_with(target) {
        return Err(refused());
    }
    Ok(on_disk)
}

/// Whether `name` is a relative path of plain parts separated by `/`.
///
/// A part is refused when it is empty, `.` or `..`, which covers a leading `/`. A part is
/// also refused when it holds `:` or `\`, which Windows reads as a drive letter, a file
/// stream or a separator, so that joining the name onto a folder can leave that folder.
/// A part that ends with a dot or a space is refused because Windows drops those
/// characters, which makes two names reach one file.
fn is_plain_path(name: &str) -> bool {
    name.split('/')
        .all(|part| !part.is_empty() && !part.contains([':', '\\']) && !part.ends_with(['.', ' ']))
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Round-trip: write with `stored`, read back with `entries`.
    #[test]
    fn round_trip() {
        let hello = b"hello world".as_slice();
        let empty = b"".as_slice();
        let zip = stored(&[("a/b.txt".to_owned(), hello), ("a/c.txt".to_owned(), empty)]).unwrap();
        let got = entries(&zip, Limits::APP).expect("parse");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "a/b.txt");
        assert_eq!(got[0].1, hello);
        assert_eq!(got[1].0, "a/c.txt");
        assert_eq!(got[1].1, empty);
    }

    /// A bad signature at offset 0 is rejected.
    #[test]
    fn bad_signature() {
        let mut zip = stored(&[("x.txt".to_owned(), b"x".as_slice())]).unwrap();
        zip[0] = 0xFF;
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::BadSignature { offset: 0 })
        ));
    }

    /// CRC mismatch in payload is caught.
    #[test]
    fn crc_mismatch() {
        let mut zip = stored(&[("x.txt".to_owned(), b"x".as_slice())]).unwrap();
        // Flip a byte in the payload (past the 30-byte header + 5-char name).
        let payload_pos = 30 + 5;
        zip[payload_pos] ^= 0xFF;
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::Crc { .. })
        ));
    }

    /// A zip file of `files`, each deflated, laid out as most zip tools write one. With
    /// `descriptor`, each local header holds zeros for the CRC-32 and the sizes, flag
    /// bit 3 is set, and a data descriptor follows the data, as a tool that writes to a
    /// stream does.
    pub(crate) fn deflated(files: &[(&str, &[u8])], descriptor: bool) -> Vec<u8> {
        use std::io::Write as _;

        let flags: u16 = 0x0800 | if descriptor { 0x0008 } else { 0 };
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(data).unwrap();
            let packed = encoder.finish().unwrap();
            let crc = crc32(data);
            let (packed_len, len) = (packed.len() as u32, data.len() as u32);
            let offset = out.len() as u32;

            put32(&mut out, LOCAL_SIGNATURE);
            put16(&mut out, 20);
            put16(&mut out, flags);
            put16(&mut out, DEFLATED);
            put16(&mut out, DOS_TIME);
            put16(&mut out, DOS_DATE);
            for value in if descriptor {
                [0, 0, 0]
            } else {
                [crc, packed_len, len]
            } {
                put32(&mut out, value);
            }
            put16(&mut out, name.len() as u16);
            put16(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
            if descriptor {
                for value in [0x0807_4b50, crc, packed_len, len] {
                    put32(&mut out, value);
                }
            }

            put32(&mut central, CENTRAL_SIGNATURE);
            put16(&mut central, 20);
            put16(&mut central, 20);
            put16(&mut central, flags);
            put16(&mut central, DEFLATED);
            put16(&mut central, DOS_TIME);
            put16(&mut central, DOS_DATE);
            put32(&mut central, crc);
            put32(&mut central, packed_len);
            put32(&mut central, len);
            put16(&mut central, name.len() as u16);
            for _ in 0..4 {
                put16(&mut central, 0);
            }
            put32(&mut central, 0);
            put32(&mut central, offset);
            central.extend_from_slice(name.as_bytes());
        }
        let central_at = out.len() as u32;
        out.extend_from_slice(&central);
        put32(&mut out, END_SIGNATURE);
        put16(&mut out, 0);
        put16(&mut out, 0);
        put16(&mut out, files.len() as u16);
        put16(&mut out, files.len() as u16);
        put32(&mut out, central.len() as u32);
        put32(&mut out, central_at);
        put16(&mut out, 0);
        out
    }

    /// Where the first central directory entry starts.
    fn first_central(zip: &[u8]) -> usize {
        zip.windows(4)
            .position(|w| w == CENTRAL_SIGNATURE.to_le_bytes())
            .unwrap()
    }

    /// Text that compresses well and is longer than one piece the reader unpacks at a time.
    fn long_text() -> Vec<u8> {
        b"Synthetic line of a history file.\n".repeat(6_000)
    }

    /// Deflated files, which most zip tools make, unpack to their bytes, with and without
    /// data descriptors.
    #[test]
    fn deflated_files_are_read_with_and_without_data_descriptors() {
        let long = long_text();
        let files: [(&str, &[u8]); 3] = [
            ("app/app.toml", b"[app]\nslug = \"x\"\n"),
            ("app/empty.txt", b""),
            ("app/long.txt", &long),
        ];
        for descriptor in [false, true] {
            let zip = deflated(&files, descriptor);
            assert!(zip.len() < long.len() / 10, "{descriptor}: not compressed");
            let got = entries(&zip, Limits::APP).unwrap();
            let want: Vec<(String, Vec<u8>)> = files
                .iter()
                .map(|(name, data)| ((*name).to_owned(), data.to_vec()))
                .collect();
            assert_eq!(got, want, "descriptor: {descriptor}");
        }
    }

    /// Sizes and the CRC-32 come from the central directory, so a local header that
    /// holds zeros under flag bit 3 is no reason to refuse, and the same zeros without
    /// the flag are not trusted either.
    #[test]
    fn sizes_come_from_the_central_directory() {
        let zip = deflated(&[("a.txt", b"hello hello hello")], true);
        assert_eq!(le32(&zip[14..]), 0, "local CRC-32 left at zero");
        let archive = Archive::open(std::io::Cursor::new(&zip), Limits::APP).unwrap();
        assert_eq!(archive.files()[0].size, 17);
    }

    /// A small zip file that claims a file larger than the limit is refused before
    /// anything is unpacked, by name. So are files that only together pass the limit.
    #[test]
    fn a_zip_bomb_is_refused_from_the_sizes_it_gives() {
        let limits = Limits {
            file: 1 << 20,
            total: 1 << 20,
        };
        let zeros = vec![0u8; 4 << 20];
        let bomb = deflated(&[("big.bin", &zeros)], false);
        assert!(bomb.len() < 64 * 1024, "{}", bomb.len());
        assert!(matches!(
            Archive::open(std::io::Cursor::new(&bomb), limits),
            Err(ZipError::FileTooLarge { ref name, limit }) if name == "big.bin" && limit == 1 << 20
        ));

        let part = vec![0u8; 600 << 10];
        let two = deflated(&[("a.bin", &part), ("b.bin", &part)], false);
        assert!(matches!(
            Archive::open(std::io::Cursor::new(&two), limits),
            Err(ZipError::TotalTooLarge { limit }) if limit == 1 << 20
        ));
        assert!(entries(&two, Limits::APP).is_ok());
    }

    /// A zip file that gives a small size for a file whose data unpacks to far more is
    /// stopped at that size: no more than the size it gave is ever written.
    #[test]
    fn unpacking_stops_at_the_size_the_central_directory_gives() {
        let zeros = vec![0u8; 4 << 20];
        let mut bomb = deflated(&[("big.bin", &zeros)], false);
        let central = first_central(&bomb);
        bomb[central + 24..central + 28].copy_from_slice(&100u32.to_le_bytes());

        let mut archive = Archive::open(std::io::Cursor::new(&bomb), Limits::APP).unwrap();
        let entry = archive.files()[0].clone();
        let mut written = Vec::new();
        let error = archive.extract(&entry, &mut written).unwrap_err();
        assert!(matches!(error, ZipError::Damaged { ref name } if name == "big.bin"));
        assert!(written.len() <= 100, "{}", written.len());
    }

    /// A deflate stream that cannot be decoded is refused as damaged, naming the file,
    /// and so is one whose data decodes to bytes that fail the CRC-32 check.
    #[test]
    fn a_damaged_deflate_stream_is_refused() {
        let mut zip = deflated(&[("note.txt", &long_text())], false);
        let data_at = LOCAL_HEADER_LEN as usize + "note.txt".len();
        // A final block of the reserved type 3, which no decoder accepts.
        zip[data_at] = 0xFF;
        let error = entries(&zip, Limits::APP).unwrap_err();
        assert!(matches!(error, ZipError::Damaged { ref name } if name == "note.txt"));
        assert!(error.to_string().contains("damaged"), "{error}");
        assert_eq!(error.remedy(), Remedy::GetAgain);

        let mut zip = deflated(&[("note.txt", b"some synthetic text")], false);
        let central = first_central(&zip);
        zip[central + 16] ^= 0xFF;
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::Crc { ref name }) if name == "note.txt"
        ));
    }

    /// A method other than stored and deflate is refused in plain words, without a
    /// method number, and so is an encrypted file.
    #[test]
    fn other_methods_and_encryption_are_refused_in_plain_words() {
        let mut zip = stored(&[("x.txt".to_owned(), b"x".as_slice())]).unwrap();
        let central = first_central(&zip);
        // bzip2, in the local header and the central directory.
        zip[8] = 12;
        zip[central + 10] = 12;
        let error = entries(&zip, Limits::APP).unwrap_err();
        assert!(matches!(
            error,
            ZipError::Unsupported { ref name, method: 12 } if name == "x.txt"
        ));
        let text = error.to_string();
        assert!(text.contains("cannot unpack"), "{text}");
        assert!(!text.contains("method"), "{text}");
        assert_eq!(error.remedy(), Remedy::UnzipElsewhere);

        let mut zip = stored(&[("x.txt".to_owned(), b"x".as_slice())]).unwrap();
        let central = first_central(&zip);
        zip[central + 8] |= 1;
        let error = entries(&zip, Limits::APP).unwrap_err();
        assert!(matches!(error, ZipError::Encrypted { ref name } if name == "x.txt"));
        assert!(error.to_string().contains("password"), "{error}");
    }

    /// A local header that names another file than its central directory entry is
    /// refused, so no tool that reads the local headers sees a file this one does not.
    #[test]
    fn a_local_header_that_disagrees_with_the_central_directory_is_refused() {
        let mut zip = stored(&[("a.txt".to_owned(), b"x".as_slice())]).unwrap();
        zip[LOCAL_HEADER_LEN as usize] = b'b';
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::Damaged { ref name }) if name == "a.txt"
        ));
    }

    /// Zip64 records, a zip file in parts and bytes that are not a zip file are refused.
    #[test]
    fn zip64_split_and_non_zip_files_are_refused() {
        let zip = stored(&[("a.txt".to_owned(), b"x".as_slice())]).unwrap();
        let end = zip.len() - END_LEN;

        let mut zip64 = zip.clone();
        zip64[end + 10..end + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(matches!(entries(&zip64, Limits::APP), Err(ZipError::Zip64)));

        let mut zip64 = zip.clone();
        let central = first_central(&zip64);
        zip64[central + 24..central + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(entries(&zip64, Limits::APP), Err(ZipError::Zip64)));

        let mut split = zip.clone();
        split[end + 4] = 1;
        assert!(matches!(entries(&split, Limits::APP), Err(ZipError::Split)));

        for not_a_zip in [&b""[..], b"plain text, not a zip file", &zip[..end]] {
            assert!(matches!(
                entries(not_a_zip, Limits::APP),
                Err(ZipError::NotAZip)
            ));
        }
    }

    /// A limit reads as a person would say it.
    #[test]
    fn limits_are_said_in_megabytes_or_gigabytes() {
        assert_eq!(size_in_words(Limits::APP.total), "512 MB");
        assert_eq!(size_in_words(Limits::BACKUP.total), "about 4 GB");
        assert_eq!(size_in_words(MAX_DIRECTORY), "64 MB");
    }

    /// An ordinary path lands inside the target folder. A part that is not one ordinary
    /// name is refused, so no joined path replaces or leaves the folder.
    #[test]
    fn destination_stays_inside_the_target_folder() {
        let target = std::path::Path::new("apps").join("sample");
        assert_eq!(
            destination(&target, "web/index.html").unwrap(),
            target.join("web").join("index.html")
        );
        for rel in ["..", "web/../../x", "", "web//x", ".", "web/./x", "/x"] {
            assert!(destination(&target, rel).is_err(), "{rel:?} was accepted");
        }
    }

    /// On Windows a drive letter or a network share in a part replaces the folder it is
    /// joined onto, and a backslash separates two names.
    #[cfg(windows)]
    #[test]
    fn destination_refuses_a_drive_a_share_and_a_backslash_on_windows() {
        let target = std::path::Path::new("apps").join("sample");
        for rel in ["C:x", "C:/x", "C:\\x", "\\\\server\\share\\x", "web\\x"] {
            assert!(destination(&target, rel).is_err(), "{rel:?} was accepted");
        }
    }

    /// Path traversal with `..` is refused.
    #[test]
    fn path_traversal_dotdot() {
        let zip = stored(&[("../evil.txt".to_owned(), b"bad".as_slice())]).unwrap();
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::PathTraversal { .. })
        ));
    }

    /// Absolute path is refused.
    #[test]
    fn path_traversal_absolute() {
        let zip = stored(&[("/etc/passwd".to_owned(), b"bad".as_slice())]).unwrap();
        assert!(matches!(
            entries(&zip, Limits::APP),
            Err(ZipError::PathTraversal { .. })
        ));
    }

    /// Windows reads a drive letter, a colon, a backslash and a network share in a name,
    /// and joining such a name onto a folder leaves that folder. Each is refused on
    /// every platform, at the top of the archive and below a folder.
    #[test]
    fn names_that_windows_resolves_outside_the_folder_are_refused() {
        for name in [
            "C:x",
            "C:/x",
            "c:\\x",
            "C:",
            "app/C:x",
            "app/C:/x",
            "\\\\server\\share\\x",
            "//server/share/x",
            "web\\..\\..\\x",
            "web\\index.html",
            "notes.txt:stream",
        ] {
            let zip = stored(&[(name.to_owned(), b"bad".as_slice())]).unwrap();
            assert!(
                matches!(
                    entries(&zip, Limits::APP),
                    Err(ZipError::PathTraversal { .. })
                ),
                "{name:?} was accepted"
            );
        }
    }

    /// A second spelling of a path another entry may hold is refused: an empty part, a
    /// `.` part, and a part that ends with a dot or a space.
    #[test]
    fn names_that_spell_another_path_are_refused() {
        for name in [
            "./app.toml",
            "web/./index.html",
            "web//index.html",
            "app.toml.",
            "app.toml ",
            "web /index.html",
            "web./index.html",
        ] {
            let zip = stored(&[(name.to_owned(), b"bad".as_slice())]).unwrap();
            assert!(
                matches!(
                    entries(&zip, Limits::APP),
                    Err(ZipError::PathTraversal { .. })
                ),
                "{name:?} was accepted"
            );
        }
    }

    /// A part Windows reads as a device, in any letter case and with any extension, is
    /// refused on every platform, as a file and as a folder above one. Windows would
    /// open the device instead of writing a file in the app's folder.
    #[test]
    fn names_windows_reserves_for_devices_are_refused() {
        for name in [
            "CON",
            "con.txt",
            "web/nul",
            "web/NUL.html",
            "Aux/notes.txt",
            "prn.tar.gz",
            "com1",
            "web/COM9.js",
            "lpt1.txt",
            "Lpt9/x.txt",
            "con .txt",
            "COM\u{b9}.txt",
            "lpt\u{b3}",
        ] {
            let zip = stored(&[(name.to_owned(), b"bad".as_slice())]).unwrap();
            let error = match entries(&zip, Limits::APP) {
                Err(error @ ZipError::DeviceName { .. }) => error.to_string(),
                other => panic!("{name:?} gave {other:?}"),
            };
            assert!(error.contains("device"), "{error}");
            assert!(error.contains("Nothing was written"), "{error}");
        }

        let names = [
            "console.txt",
            "web/icon.svg",
            "com10.txt",
            "lpt.txt",
            "connect/x.txt",
            "nul_x",
            "web/.con",
        ];
        let listed: Vec<(String, &[u8])> = names
            .iter()
            .map(|name| ((*name).to_owned(), b"ok".as_slice()))
            .collect();
        let got = entries(&stored(&listed).unwrap(), Limits::APP).unwrap();
        let got: Vec<&str> = got.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(got, names);
    }

    /// A name with a control character is refused, whether it names a file or a folder:
    /// the escape sequences a terminal obeys, a tab, a line break, NUL, DEL and the
    /// second control block. The message shows the character as an escape, never raw.
    #[test]
    fn names_with_control_characters_are_refused() {
        for name in [
            "web/\u{1b}[1A\u{1b}[2Knote.txt",
            "web/\u{1b}[1A\u{1b}[2K/",
            "web/a\tb.txt",
            "web/a\nb.txt",
            "web/a\rb.txt",
            "app.toml\0.txt",
            "web/a\u{7f}b.txt",
            "web/a\u{85}b.txt",
            "web/\u{9b}2Knote.txt",
        ] {
            let zip = stored(&[(name.to_owned(), b"bad".as_slice())]).unwrap();
            let error = match entries(&zip, Limits::APP) {
                Err(error @ ZipError::ControlCharacter { .. }) => error.to_string(),
                other => panic!("{name:?} gave {other:?}"),
            };
            assert!(!error.chars().any(char::is_control), "{error:?}");
            assert!(error.contains('\\'), "{error}");
            assert!(error.contains("Nothing was written"), "{error}");
        }
    }

    /// The end record counts the entries in 16 bits, and a count of 65,535 there tells a
    /// reader to look for a Zip64 record, which this writer does not make. So an archive
    /// holds at most 65,534 entries, and one more is refused instead of written with a
    /// count that is wrong.
    #[test]
    fn stored_refuses_more_entries_than_the_count_field_holds() {
        let names: Vec<String> = (0..65_535).map(|n| format!("f{n}")).collect();
        let listed: Vec<(String, &[u8])> = names
            .iter()
            .map(|name| (name.clone(), b"".as_slice()))
            .collect();
        assert!(matches!(
            stored(&listed),
            Err(TooLarge::Entries { count: 65_535 })
        ));

        let fits = stored(&listed[..65_534]).unwrap();
        let eocd = fits.len() - 22;
        assert_eq!(
            u16::from_le_bytes([fits[eocd + 10], fits[eocd + 11]]),
            65_534
        );
        assert_eq!(entries(&fits, Limits::APP).unwrap().len(), 65_534);
    }

    /// A name's length is a 16-bit field. A longer name is refused instead of written
    /// behind a length that is too short, which would make the reader take the end of the
    /// name as the start of the file.
    #[test]
    fn stored_refuses_a_name_longer_than_its_length_field_holds() {
        let too_long = "a".repeat(65_536);
        assert!(matches!(
            stored(&[(too_long, b"x".as_slice())]),
            Err(TooLarge::Name { ref name }) if name.len() == 65_536
        ));

        let longest = "a".repeat(65_535);
        let zip = stored(&[(longest.clone(), b"x".as_slice())]).unwrap();
        let got = entries(&zip, Limits::APP).unwrap();
        assert_eq!(got, [(longest, b"x".to_vec())]);
    }

    /// Sizes and offsets are 32-bit fields, and `0xFFFF_FFFF` in one tells a reader to
    /// look for a Zip64 record. The layout is planned from names and sizes alone, so no
    /// gigabytes are needed to check that a file of 4 GiB, an entry that would start
    /// past 4 GiB, and a central directory that would start past it are each refused.
    #[test]
    fn layout_refuses_a_size_or_an_offset_that_32_bits_do_not_hold() {
        const LARGEST: u64 = 0xFFFF_FFFE;
        let one = |size: u64| layout([("a".to_owned(), size, 0)].into_iter());

        assert!(matches!(
            one(LARGEST + 1),
            Err(TooLarge::File { ref name, size }) if name == "a" && size == LARGEST + 1
        ));
        // A local header is 30 bytes and the name is 1, so this file ends exactly where
        // the largest offset the central directory may have begins.
        let fits = one(LARGEST - 31).unwrap();
        assert_eq!(u64::from(fits.central_offset), LARGEST);
        assert_eq!(u64::from(fits.placed[0].size), LARGEST - 31);
        assert!(matches!(one(LARGEST - 30), Err(TooLarge::Archive)));
        assert!(matches!(one(LARGEST), Err(TooLarge::Archive)));

        let two_gib = 1u64 << 31;
        let two = layout(
            [
                ("a".to_owned(), two_gib, 0),
                ("b".to_owned(), two_gib - 100, 0),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(u64::from(two.placed[1].offset), two_gib + 31);
        assert!(matches!(
            layout(
                [
                    ("a".to_owned(), two_gib, 0),
                    ("b".to_owned(), two_gib, 0),
                    ("c".to_owned(), 0, 0)
                ]
                .into_iter()
            ),
            Err(TooLarge::Archive)
        ));
    }

    /// The message about a refused archive says why in plain words, with the limit the
    /// owner went past.
    #[test]
    fn too_large_says_which_limit_was_reached() {
        let text = TooLarge::Entries { count: 70_000 }.to_string();
        assert!(text.contains("65,534 files"), "{text}");
        let text = TooLarge::Archive.to_string();
        assert!(text.contains("4 GB"), "{text}");
        let text = TooLarge::File {
            name: "snap/big.db".to_owned(),
            size: 1 << 33,
        }
        .to_string();
        assert!(text.contains("snap/big.db"), "{text}");
        assert!(text.contains("4 GB"), "{text}");
    }

    /// Ordinary names pass, including a dot inside a part and a part that starts with one.
    #[test]
    fn plain_names_are_accepted() {
        let names = [
            "app.toml",
            "web/index.html",
            "web/.well-known/a b.txt",
            "static/v1.2/app.min.js",
            "views/caf\u{e9}.lsp",
        ];
        let listed: Vec<(String, &[u8])> = names
            .iter()
            .map(|name| ((*name).to_owned(), b"ok".as_slice()))
            .collect();
        let got = entries(&stored(&listed).unwrap(), Limits::APP).unwrap();
        let got: Vec<&str> = got.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(got, names);
    }

    /// The planned length is the archive's length: a local header and the data for each
    /// entry, a central directory entry for each, and the end record. Checked with
    /// synthetic sizes, so no gigabytes are written.
    #[test]
    fn the_planned_length_adds_up_for_large_synthetic_sizes() {
        let three_gib = 3u64 << 30;
        let layout = Layout::plan(vec![
            Planned {
                name: "a/big".to_owned(),
                size: three_gib,
                crc: 0,
            },
            Planned {
                name: "a/small".to_owned(),
                size: 1_000,
                crc: 0,
            },
        ])
        .unwrap();
        let locals = (30 + 5) + three_gib + (30 + 7) + 1_000;
        let central = (46 + 5) + (46 + 7);
        assert_eq!(layout.len(), locals + central + 22);
        assert_eq!(u64::from(layout.central_offset), locals);

        let small = stored(&[("x.txt".to_owned(), b"hello".as_slice())]).unwrap();
        let planned = Layout::plan(vec![Planned {
            name: "x.txt".to_owned(),
            size: 5,
            crc: crc32(b"hello"),
        }])
        .unwrap();
        assert_eq!(planned.len(), small.len() as u64);
    }

    /// Files on disk are written as the same bytes `stored` makes of their contents, in
    /// the length planned, and a reader gets every file back.
    #[test]
    fn a_file_archive_writes_what_was_planned() {
        let dir = tempfile::tempdir().unwrap();
        let long = long_text();
        std::fs::write(dir.path().join("a.jsonl"), b"{\"seq\":1}\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), &long).unwrap();
        let archive = FileArchive::plan(vec![
            FileEntry {
                name: "app/log/a.jsonl".to_owned(),
                path: dir.path().join("a.jsonl"),
                size: 10,
            },
            FileEntry {
                name: "app/snap/b.txt".to_owned(),
                path: dir.path().join("b.txt"),
                size: long.len() as u64,
            },
        ])
        .unwrap();
        let mut written = Vec::new();
        archive.write_to(&mut written).unwrap();
        assert_eq!(written.len() as u64, archive.len());
        let expected = stored(&[
            ("app/log/a.jsonl".to_owned(), b"{\"seq\":1}\n".as_slice()),
            ("app/snap/b.txt".to_owned(), long.as_slice()),
        ])
        .unwrap();
        assert_eq!(written, expected);
        assert_eq!(entries(&written, Limits::BACKUP).unwrap().len(), 2);
    }

    /// A log that grew after it was listed is written as the bytes it had then, so the
    /// entry still matches its planned length and CRC-32.
    #[test]
    fn a_file_that_grew_is_written_as_it_was_listed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.jsonl");
        std::fs::write(&log, b"{\"seq\":1}\n").unwrap();
        let archive = FileArchive::plan(vec![FileEntry {
            name: "app/log/a.jsonl".to_owned(),
            path: log.clone(),
            size: 10,
        }])
        .unwrap();
        std::fs::write(&log, b"{\"seq\":1}\n{\"seq\":2}\n").unwrap();
        let mut written = Vec::new();
        archive.write_to(&mut written).unwrap();
        let got = entries(&written, Limits::BACKUP).unwrap();
        assert_eq!(
            got,
            [("app/log/a.jsonl".to_owned(), b"{\"seq\":1}\n".to_vec())]
        );
    }

    /// A file that changed or became shorter after it was planned ends the stream with an
    /// error that names it, and is never sent with a wrong CRC-32 or length.
    #[test]
    fn a_file_that_changed_after_it_was_planned_stops_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snap.txt");
        std::fs::write(&path, b"first contents").unwrap();
        let plan = || {
            FileArchive::plan(vec![FileEntry {
                name: "app/snap.txt".to_owned(),
                path: path.clone(),
                size: 14,
            }])
            .unwrap()
        };

        let archive = plan();
        std::fs::write(&path, b"other contents").unwrap();
        let error = archive.write_to(&mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("snap.txt"), "{error}");
        assert!(error.to_string().contains("changed"), "{error}");

        let archive = plan();
        std::fs::write(&path, b"short").unwrap();
        let error = archive.write_to(&mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("snap.txt"), "{error}");
        assert!(error.to_string().contains("shorter"), "{error}");
    }

    /// A file that cannot be read when the archive is planned is named, and no archive
    /// is planned.
    #[test]
    fn a_missing_file_is_named_when_the_archive_is_planned() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.txt");
        let error = FileArchive::plan(vec![FileEntry {
            name: "app/gone.txt".to_owned(),
            path: missing.clone(),
            size: 3,
        }])
        .unwrap_err();
        assert!(matches!(
            error,
            FileArchiveError::Unreadable { ref path, .. } if *path == missing
        ));
    }
}
