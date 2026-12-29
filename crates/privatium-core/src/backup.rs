// This file is part of Privatium
// crates/privatium-core/src/backup.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-04
// Last Modified: 2026-12-28
// Summary: `privatium restore --from <path>` (spec/cli.md §7): bringing a backed-up data/ folder into
//          this node's data root before the three-tier rebuild runs. A plan first, then an
//          apply, so `--dry-run` and the real thing read the same decisions. Log files are the
//          only delicate part — a device's log is one writer's, forever — so a file is copied
//          only when this root lacks it or holds a strict prefix of it, only its whole lines
//          are copied, and a divergence refuses the whole restore before a byte moves.
//          Snapshots are caches and are copied when absent. local/ and cache/ are never read
//          from a backup (spec/protocol.md §3.1). A Backup data zip file is unpacked into a
//          folder first, through the zip reader and its limits, and every folder in a backup
//          must be named after an app.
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

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::config::Paths;
use crate::store::snapshot::{MANIFEST_FILE, SnapshotId};

/// What can go wrong reading a backup or writing it in.
#[derive(Debug, Error)]
pub enum BackupError {
    /// A filesystem operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What the OS said.
        source: std::io::Error,
    },

    /// `--from` names nothing this understands.
    #[error(
        "{path}: not a backup — expected a data/ folder holding <slug>/log/ and <slug>/snap/ \
         (spec/protocol.md §3), or a data root containing data/"
    )]
    NotABackup {
        /// What was given.
        path: PathBuf,
    },

    /// A folder directly inside the backup is not named after an app, so the backup is
    /// not a `data/` folder, or holds something else beside the app folders. Found before
    /// anything was copied.
    #[error(
        "refusing to restore: the backup holds a folder named {name:?}, which is not named \
         after an app. Each folder directly inside a backup must be an app's folder, such as \
         hello. Nothing was copied. Check that --from names the folder that holds only the \
         app folders, or the Backup data zip file itself, and then run the restore again"
    )]
    NotAnApp {
        /// The folder's name.
        name: String,
    },

    /// A zip file given as the backup could not be read, or holds something the zip
    /// reader refuses. Found before anything was copied.
    #[error("{path}: {source}")]
    Zip {
        /// The zip file.
        path: PathBuf,
        /// Why it was refused.
        source: crate::zip::ZipError,
    },

    /// A log in the backup and the one here have gone different ways. Found before
    /// anything was copied.
    #[error(
        "refusing to restore: {} from this node's copy (the first is {first}); nothing was \
         written. A device's log is one writer's — resolve it by hand (spec/protocol.md §3.1)",
        diverging(*.count)
    )]
    Diverged {
        /// How many.
        count: usize,
        /// The first, as `<slug>/log/<file>`.
        first: String,
    },

    /// A log in the backup stopped matching the one here after the plan was made, because
    /// a program was still changing the backup or ignored the root's lock, and the restore
    /// had already copied other files. Each of those holds only whole lines that
    /// continue this node's copy, so nothing is damaged; the rebuild has not run.
    #[error(
        "refusing to restore {what}: this log changed while the restore ran, and the \
         backup's copy no longer matches this node's copy. The restore had already copied \
         {}, each of them whole lines from the backup, and stopped before rebuilding. Make \
         sure no program, such as a file sync program, is still changing the backup folder \
         or the data folder, then run the restore again",
        log_files(*.copied)
    )]
    ChangedDuringRestore {
        /// The log that no longer matches, as `<slug>/log/<file>`.
        what: String,
        /// How many log files were copied before it.
        copied: usize,
    },
}

/// "1 log file" or "3 log files".
fn log_files(count: usize) -> String {
    if count == 1 {
        "1 log file".to_owned()
    } else {
        format!("{count} log files")
    }
}

/// "1 log file diverges" or "3 log files diverge".
fn diverging(count: usize) -> String {
    if count == 1 {
        "1 log file diverges".to_owned()
    } else {
        format!("{count} log files diverge")
    }
}

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> BackupError {
    move |source| BackupError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// How many bytes of a log are compared or copied at a time. Logs only grow, so a
/// restore reads them in pieces of this size rather than whole.
const CHUNK: usize = 64 * 1024;

/// Why a file is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// This root has no such file.
    Absent,
    /// This root's copy is a strict byte prefix of the backup's — the backup is ahead.
    BackupAhead,
}

impl Reason {
    /// One phrase, for the report.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent here",
            Self::BackupAhead => "backup is ahead",
        }
    }
}

/// One file or snapshot directory the plan copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    /// The app.
    pub slug: String,
    /// `log/<file>` or `snap/<id>`.
    pub what: String,
    /// Where it comes from.
    pub from: PathBuf,
    /// Where it goes.
    pub to: PathBuf,
    /// Why.
    pub reason: Reason,
    /// Whether the backup's copy of a log ends in the middle of a line, which is left
    /// out: only whole lines are copied.
    pub unfinished: bool,
}

/// One item the plan leaves alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    /// The app.
    pub slug: String,
    /// `log/<file>` or `snap/<id>`.
    pub what: String,
    /// Why — identical, this node ahead, present.
    pub reason: String,
}

/// One log that cannot be reconciled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The app.
    pub slug: String,
    /// `log/<file>`.
    pub what: String,
}

/// What a restore would copy, decided without writing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The `data/` folder read.
    pub from: PathBuf,
    /// In order: logs first, then snapshots, by slug.
    pub copies: Vec<Copy>,
    /// Left alone.
    pub skipped: Vec<Skip>,
    /// Diverged logs. A plan with any of these refuses to apply.
    pub conflicts: Vec<Conflict>,
}

impl Plan {
    /// Read the backup at `from` against `paths`, for one app or every app it holds.
    ///
    /// `from` may be the `data/` folder itself or a data root containing one
    /// (`docs/backup-and-restore.md §1`).
    pub fn build(from: &Path, paths: &Paths, app: Option<&str>) -> Result<Self, BackupError> {
        let data = resolve_data_dir(from)?;
        let mut plan = Self {
            from: data.clone(),
            copies: Vec::new(),
            skipped: Vec::new(),
            conflicts: Vec::new(),
        };

        let mut slugs = app_folders(&data)?;
        if let Some(wanted) = app {
            slugs.retain(|name| name == wanted);
        }

        for slug in &slugs {
            plan.plan_logs(slug, &data.join(slug).join("log"), &paths.app_log_dir(slug))?;
        }
        for slug in &slugs {
            plan.plan_snapshots(
                slug,
                &data.join(slug).join("snap"),
                &paths.app_snap_dir(slug),
            )?;
        }
        Ok(plan)
    }

    /// Every app the backup holds, in the plan's order.
    #[must_use]
    pub fn slugs(&self) -> BTreeSet<String> {
        self.copies
            .iter()
            .map(|c| c.slug.clone())
            .chain(self.skipped.iter().map(|s| s.slug.clone()))
            .chain(self.conflicts.iter().map(|c| c.slug.clone()))
            .collect()
    }

    /// Whether anything stops this plan from applying.
    #[must_use]
    pub fn is_applicable(&self) -> bool {
        self.conflicts.is_empty()
    }

    /// Copy everything the plan names. Refuses outright while a conflict stands, so a
    /// diverged log is never half-restored.
    ///
    /// Nothing here overwrites a log. Each file is decided again against the disk as it
    /// stands at this moment — not as the plan saw it — and is either written beside its
    /// destination and renamed into place, grown by the backup's suffix, left alone, or
    /// refused (`copy_log`). The caller holds the root's lock (`spec/protocol.md §3.1`)
    /// from before the plan until the rebuild is done, so "this moment" is also the
    /// only moment anything else could have moved this node's file. Only the backup
    /// folder can still change, and a log refused for that after others were copied is
    /// [`BackupError::ChangedDuringRestore`], which says so.
    pub fn apply(&self) -> Result<(), BackupError> {
        if let Some(first) = self.conflicts.first() {
            return Err(BackupError::Diverged {
                count: self.conflicts.len(),
                first: format!("{}/{}", first.slug, first.what),
            });
        }
        let mut copied = 0usize;
        for copy in &self.copies {
            if copy.from.is_dir() {
                copy_dir(&copy.from, &copy.to)?;
                continue;
            }
            match copy_log(&copy.from, &copy.to, &copy.slug, &copy.what) {
                Ok(wrote) => copied += usize::from(wrote),
                Err(BackupError::Diverged { first, .. }) if copied > 0 => {
                    return Err(BackupError::ChangedDuringRestore {
                        what: first,
                        copied,
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn plan_logs(&mut self, slug: &str, from: &Path, to: &Path) -> Result<(), BackupError> {
        let mut files = list_files(from, |name| name.ends_with(".jsonl"))?;
        files.sort();
        for name in files {
            let source = from.join(&name);
            let target = to.join(&name);
            let what = format!("log/{name}");
            let mut file = fs::File::open(&source).map_err(io_at(&source))?;
            let compared = compare(&mut file, &source, &target)?;
            let copy = |reason| Copy {
                slug: slug.to_owned(),
                what: what.clone(),
                from: source.clone(),
                to: target.clone(),
                reason,
                unfinished: compared.whole < compared.theirs,
            };
            let skip = |reason: &str| Skip {
                slug: slug.to_owned(),
                what: what.clone(),
                reason: reason.to_owned(),
            };
            match compared.standing {
                Standing::Absent => self.copies.push(copy(Reason::Absent)),
                Standing::BackupAhead => self.copies.push(copy(Reason::BackupAhead)),
                Standing::Identical => self.skipped.push(skip("identical")),
                Standing::OursAhead => self.skipped.push(skip("this node is ahead")),
                Standing::OnlyUnfinished => self.skipped.push(skip(
                    "nothing to copy: the backup's last line is unfinished",
                )),
                Standing::Diverged => self.conflicts.push(Conflict {
                    slug: slug.to_owned(),
                    what,
                }),
            }
        }
        Ok(())
    }

    fn plan_snapshots(&mut self, slug: &str, from: &Path, to: &Path) -> Result<(), BackupError> {
        let entries = match fs::read_dir(from) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io_at(from)(error)),
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_at(from))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.is_dir()
                && name.parse::<SnapshotId>().is_ok()
                && path.join(MANIFEST_FILE).is_file()
            {
                ids.push(name);
            }
        }
        ids.sort();
        for id in ids {
            let what = format!("snap/{id}");
            let target = to.join(&id);
            if target.exists() {
                self.skipped.push(Skip {
                    slug: slug.to_owned(),
                    what,
                    reason: "present".to_owned(),
                });
            } else {
                self.copies.push(Copy {
                    slug: slug.to_owned(),
                    what,
                    from: from.join(&id),
                    to: target,
                    reason: Reason::Absent,
                    unfinished: false,
                });
            }
        }
        Ok(())
    }
}

/// Every app folder the backup at `from` holds, by name — `_sys` among them — read the
/// way [`Plan::build`] reads them, so a caller can check an `--app` name before it
/// creates or locks anything.
pub fn apps_in(from: &Path) -> Result<Vec<String>, BackupError> {
    app_folders(&resolve_data_dir(from)?)
}

/// The names of the folders directly inside a backup's `data/`, sorted. Each must be
/// named after an app ([`is_data_folder`](crate::app::manifest::is_data_folder)), or the
/// backup is refused naming it, so a folder that holds other things beside the app
/// folders, such as Downloads, is never read as one. A hidden folder is left out: it is
/// a file sync program's own, such as Syncthing's `.stfolder`, and never an app's.
fn app_folders(data: &Path) -> Result<Vec<String>, BackupError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(data).map_err(io_at(data))? {
        let entry = entry.map_err(io_at(data))?;
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = app_folder(&name)? {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// `name`, the name of a folder directly inside a backup, when it is an app's folder;
/// `None` when it is hidden; [`BackupError::NotAnApp`] otherwise.
fn app_folder(name: &str) -> Result<Option<&str>, BackupError> {
    if name.starts_with('.') {
        Ok(None)
    } else if crate::app::manifest::is_data_folder(name) {
        Ok(Some(name))
    } else {
        Err(BackupError::NotAnApp {
            name: name.to_owned(),
        })
    }
}

/// Unpack the zip file at `zip`, such as a **Backup data** file, into the empty folder
/// `into`, which then holds `<slug>/log/...` as a backup folder does.
///
/// The zip file is read with [`crate::zip::Archive`] and [`crate::zip::Limits::BACKUP`],
/// so every name is checked and what the files unpack to is bounded before anything is
/// written. Every folder at the top of the zip file must be named after an app, as
/// [`app_folders`] requires of a folder, and a name refused for either reason writes
/// nothing. A file whose data is damaged stops the unpacking, so the caller removes
/// `into` on any error. A file at the top, outside any app folder, and a hidden folder are
/// left out.
pub fn unpack(zip: &Path, into: &Path) -> Result<(), BackupError> {
    use std::io::Write as _;

    let refused = |source| BackupError::Zip {
        path: zip.to_path_buf(),
        source,
    };
    let file = fs::File::open(zip).map_err(io_at(zip))?;
    let mut archive =
        crate::zip::Archive::open(std::io::BufReader::new(file), crate::zip::Limits::BACKUP)
            .map_err(refused)?;
    let mut wanted = Vec::new();
    for entry in archive.files() {
        let Some((top, _)) = entry.name.split_once('/') else {
            continue;
        };
        if app_folder(top)?.is_some() {
            wanted.push(entry.clone());
        }
    }
    for entry in wanted {
        let target = crate::zip::destination(into, &entry.name).map_err(refused)?;
        if let Some(dir) = target.parent() {
            crate::config::create_private_dir_all(dir).map_err(io_at(dir))?;
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(io_at(&target))?;
        let mut out = std::io::BufWriter::new(file);
        archive.extract(&entry, &mut out).map_err(refused)?;
        out.flush().map_err(io_at(&target))?;
    }
    Ok(())
}

/// `from` itself when it holds `<slug>/log/` directories, else `from/data` when that does.
fn resolve_data_dir(from: &Path) -> Result<PathBuf, BackupError> {
    if holds_app_dirs(from)? {
        return Ok(from.to_path_buf());
    }
    let nested = from.join("data");
    if nested.is_dir() && holds_app_dirs(&nested)? {
        return Ok(nested);
    }
    Err(BackupError::NotABackup {
        path: from.to_path_buf(),
    })
}

/// Whether any child of `dir` looks like `data/<slug>/` — has a `log/` or `snap/`.
fn holds_app_dirs(dir: &Path) -> Result<bool, BackupError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_at(dir)(error)),
    };
    for entry in entries {
        let path = entry.map_err(io_at(dir))?.path();
        if path.is_dir() && (path.join("log").is_dir() || path.join("snap").is_dir()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn list_files(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<String>, BackupError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at(dir)(error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_at(dir))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_file() && keep(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// How a log in the backup stands against this node's copy of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// This node has no file of that name; the backup's whole lines are copied.
    Absent,
    /// Both hold the same bytes.
    Identical,
    /// This node's copy is a strict byte prefix of the backup's whole lines; the rest of
    /// them is appended.
    BackupAhead,
    /// The backup's copy is a strict byte prefix of this node's.
    OursAhead,
    /// The backup holds more than this node only after its last newline: a line that
    /// was still being written when the backup was taken, so nothing is copied.
    OnlyUnfinished,
    /// Neither is a prefix of the other.
    Diverged,
}

/// What [`compare`] found, with the lengths it was judged on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Compared {
    standing: Standing,
    /// The backup's copy, in bytes.
    theirs: u64,
    /// The backup's whole lines, in bytes: up to and including its last newline.
    whole: u64,
    /// This node's copy, in bytes; 0 when it is absent.
    ours: u64,
}

/// Compare the backup's copy of a log, open as `source`, with the file at `target`,
/// reading [`CHUNK`] bytes of each at a time.
///
/// A difference anywhere in the bytes both copies hold is a divergence. Only the
/// backup's whole lines are ever copied, as every reader reads only whole lines
/// (`spec/protocol.md §4.1`); a log copied from it then never ends in a line that no
/// one is still writing, which this node would refuse to open when the log is its own.
fn compare(
    source: &mut fs::File,
    source_path: &Path,
    target: &Path,
) -> Result<Compared, BackupError> {
    let theirs = source.metadata().map_err(io_at(source_path))?.len();
    let whole = whole_lines_len(source, source_path, theirs)?;
    let mut ours_file = match fs::File::open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let standing = if whole == 0 && theirs > 0 {
                Standing::OnlyUnfinished
            } else {
                Standing::Absent
            };
            return Ok(Compared {
                standing,
                theirs,
                whole,
                ours: 0,
            });
        }
        Err(error) => return Err(io_at(target)(error)),
    };
    let ours = ours_file.metadata().map_err(io_at(target))?.len();
    let common = theirs.min(ours);
    let same = common_prefix(source, source_path, &mut ours_file, target, common)?;
    let standing = if same < common {
        Standing::Diverged
    } else if theirs == ours {
        Standing::Identical
    } else if theirs < ours {
        Standing::OursAhead
    } else if ours < whole {
        Standing::BackupAhead
    } else {
        Standing::OnlyUnfinished
    };
    Ok(Compared {
        standing,
        theirs,
        whole,
        ours,
    })
}

/// The length of the whole lines among the first `len` bytes of `file`: up to and
/// including the last newline, or 0 when there is none. Read backwards from `len`,
/// [`CHUNK`] bytes at a time.
fn whole_lines_len(file: &mut fs::File, path: &Path, len: u64) -> Result<u64, BackupError> {
    let mut buffer = vec![0u8; CHUNK];
    let mut end = len;
    while end > 0 {
        let size = usize::try_from(end).map_or(CHUNK, |rest| rest.min(CHUNK));
        let start = end - size as u64;
        file.seek(SeekFrom::Start(start)).map_err(io_at(path))?;
        file.read_exact(&mut buffer[..size]).map_err(io_at(path))?;
        if let Some(newline) = buffer[..size].iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// How many of the first `len` bytes of `a` and `b` agree before the first that differs,
/// read from the start of each, [`CHUNK`] bytes at a time.
fn common_prefix(
    a: &mut fs::File,
    a_path: &Path,
    b: &mut fs::File,
    b_path: &Path,
    len: u64,
) -> Result<u64, BackupError> {
    a.seek(SeekFrom::Start(0)).map_err(io_at(a_path))?;
    b.seek(SeekFrom::Start(0)).map_err(io_at(b_path))?;
    let mut left = vec![0u8; CHUNK];
    let mut right = vec![0u8; CHUNK];
    let mut done = 0u64;
    while done < len {
        let size = usize::try_from(len - done).map_or(CHUNK, |rest| rest.min(CHUNK));
        a.read_exact(&mut left[..size]).map_err(io_at(a_path))?;
        b.read_exact(&mut right[..size]).map_err(io_at(b_path))?;
        if let Some(at) = left[..size]
            .iter()
            .zip(&right[..size])
            .position(|(x, y)| x != y)
        {
            return Ok(done + at as u64);
        }
        done += size as u64;
    }
    Ok(done)
}

/// Copy bytes `start..end` of `source` to the end of `target`.
fn copy_range(
    source: &mut fs::File,
    source_path: &Path,
    start: u64,
    end: u64,
    target: &mut fs::File,
    target_path: &Path,
) -> Result<(), BackupError> {
    source
        .seek(SeekFrom::Start(start))
        .map_err(io_at(source_path))?;
    let wanted = end.saturating_sub(start);
    let copied = std::io::copy(&mut source.take(wanted), target).map_err(io_at(target_path))?;
    if copied != wanted {
        return Err(io_at(source_path)(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the file became shorter while it was being copied",
        )));
    }
    Ok(())
}

/// Bring one log file in, against the disk as it stands now.
///
/// A device's log is one writer's and only ever grows (`spec/protocol.md §3.1`), so
/// there are exactly four cases and none of them is "replace": absent here, so the
/// backup's whole lines are written to `<name>.jsonl.part` — a name no reader lists —
/// synced, and renamed into place; a strict prefix of the backup's whole lines, so the
/// rest of them is appended and synced, and a crash mid-way leaves at worst a partial
/// last line the next start reports; identical, this node ahead, or behind only by the
/// backup's unfinished last line, so nothing; anything else, refused. A file that moved
/// since the plan therefore gets the same answer the plan would have given it.
/// The backup's file is read through one handle, so the bytes compared are the bytes
/// copied even if a file syncer renames a new version into the backup meanwhile.
/// Returns whether anything was written.
fn copy_log(from: &Path, to: &Path, slug: &str, what: &str) -> Result<bool, BackupError> {
    let mut source = fs::File::open(from).map_err(io_at(from))?;
    let dir = to.parent().unwrap_or(to);
    crate::config::create_private_dir_all(dir).map_err(io_at(dir))?;
    let compared = compare(&mut source, from, to)?;
    match compared.standing {
        Standing::Absent => {
            let part = to.with_extension("jsonl.part");
            let mut file = fs::File::create(&part).map_err(io_at(&part))?;
            copy_range(&mut source, from, 0, compared.whole, &mut file, &part)?;
            file.sync_all().map_err(io_at(&part))?;
            drop(file);
            fs::rename(&part, to).map_err(io_at(to))?;
            crate::durable::sync_dir(dir).map_err(io_at(dir))?;
        }
        Standing::Identical | Standing::OursAhead | Standing::OnlyUnfinished => {
            return Ok(false);
        }
        Standing::BackupAhead => {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(to)
                .map_err(io_at(to))?;
            copy_range(
                &mut source,
                from,
                compared.ours,
                compared.whole,
                &mut file,
                to,
            )?;
            file.sync_all().map_err(io_at(to))?;
        }
        Standing::Diverged => {
            return Err(BackupError::Diverged {
                count: 1,
                first: format!("{slug}/{what}"),
            });
        }
    }
    Ok(true)
}

/// Copy a snapshot directory: its files, one level, which is all `§5.1` has, each copied
/// in pieces — into a `.part` beside the destination, every file synced, then one
/// rename, so a crash leaves a directory `snapshot::list` ignores rather than a snapshot
/// with files missing. A destination that appeared since the plan is left as it is.
fn copy_dir(from: &Path, to: &Path) -> Result<(), BackupError> {
    if to.exists() {
        return Ok(());
    }
    let part = to.with_extension("part");
    if part.exists() {
        fs::remove_dir_all(&part).map_err(io_at(&part))?;
    }
    crate::config::create_private_dir_all(&part).map_err(io_at(&part))?;
    for entry in fs::read_dir(from).map_err(io_at(from))? {
        let entry = entry.map_err(io_at(from))?;
        let path = entry.path();
        if path.is_file() {
            let mut source = fs::File::open(&path).map_err(io_at(&path))?;
            let target = part.join(entry.file_name());
            let mut file = fs::File::create(&target).map_err(io_at(&target))?;
            std::io::copy(&mut source, &mut file).map_err(io_at(&target))?;
            file.sync_all().map_err(io_at(&target))?;
        }
    }
    crate::durable::sync_dir(&part).map_err(io_at(&part))?;
    fs::rename(&part, to).map_err(io_at(to))?;
    if let Some(parent) = to.parent() {
        crate::durable::sync_dir(parent).map_err(io_at(parent))?;
    }
    Ok(())
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn logs_are_copied_when_absent_or_ahead_and_refused_when_diverged() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let data = backup.path().join("data");
        write(&data.join("hello/log/aaa.jsonl"), "1\n2\n3\n");
        write(&data.join("hello/log/bbb.jsonl"), "1\n");
        write(&data.join("hello/log/ccc.jsonl"), "1\n2\n");
        write(&data.join("hello/log/ddd.jsonl"), "1\nX\n");
        write(&data.join("hello/snap/2026-W35-aaa-3/MANIFEST.json"), "{}");
        write(&data.join("hello/snap/junk/MANIFEST.json"), "{}");
        // Ours: absent aaa, identical bbb, ahead ccc's prefix, diverged ddd.
        write(&paths.app_log_dir("hello").join("bbb.jsonl"), "1\n");
        write(&paths.app_log_dir("hello").join("ccc.jsonl"), "1\n2\n3\n");
        write(&paths.app_log_dir("hello").join("ddd.jsonl"), "1\n2\n");

        let plan = Plan::build(backup.path(), &paths, None).unwrap();
        assert_eq!(plan.from, data);
        let copies: Vec<(&str, Reason)> = plan
            .copies
            .iter()
            .map(|c| (c.what.as_str(), c.reason))
            .collect();
        assert_eq!(
            copies,
            [
                ("log/aaa.jsonl", Reason::Absent),
                ("snap/2026-W35-aaa-3", Reason::Absent)
            ]
        );
        let skipped: Vec<(&str, &str)> = plan
            .skipped
            .iter()
            .map(|s| (s.what.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("log/bbb.jsonl", "identical"),
                ("log/ccc.jsonl", "this node is ahead")
            ]
        );
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].what, "log/ddd.jsonl");
        assert!(!plan.is_applicable());
        let error = plan.apply().unwrap_err();
        assert!(
            matches!(error, BackupError::Diverged { count: 1, .. }),
            "{error}"
        );
        assert!(!paths.app_log_dir("hello").join("aaa.jsonl").exists());

        // Without the diverged file the plan applies, and the backup-ahead case copies.
        fs::remove_file(data.join("hello/log/ddd.jsonl")).unwrap();
        fs::write(data.join("hello/log/ccc.jsonl"), "1\n2\n3\n4\n").unwrap();
        let plan = Plan::build(&data, &paths, Some("hello")).unwrap();
        assert!(plan.is_applicable());
        plan.apply().unwrap();
        assert_eq!(
            fs::read_to_string(paths.app_log_dir("hello").join("ccc.jsonl")).unwrap(),
            "1\n2\n3\n4\n"
        );
        assert!(paths.app_log_dir("hello").join("aaa.jsonl").exists());
        assert!(
            paths
                .app_snap_dir("hello")
                .join("2026-W35-aaa-3")
                .join(MANIFEST_FILE)
                .exists()
        );
        assert!(!paths.app_snap_dir("hello").join("junk").exists());
    }

    /// `spec/cli.md §7`: a log this node holds a prefix of grows by the suffix — the file
    /// is never rewritten — and a log that moved after the plan was built gets the answer
    /// the plan would have given it: ahead is kept, diverged is refused, absent is written
    /// beside its destination and renamed in with no `.part` left behind.
    #[test]
    fn a_log_grows_by_its_suffix_and_a_moved_log_is_decided_again() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let data = backup.path().join("data");
        write(&data.join("hello/log/aaa.jsonl"), "1\n2\n3\n");
        write(&data.join("hello/log/bbb.jsonl"), "1\n2\n3\n");
        write(&data.join("hello/log/ccc.jsonl"), "1\n2\n");
        let ours = paths.app_log_dir("hello");
        write(&ours.join("aaa.jsonl"), "1\n");
        write(&ours.join("bbb.jsonl"), "1\n");

        let plan = Plan::build(&data, &paths, None).unwrap();
        assert!(plan.is_applicable());
        // Between the plan and the apply: bbb ran ahead of the backup, ccc appeared.
        write(&ours.join("bbb.jsonl"), "1\n2\n3\n4\n");
        write(&ours.join("ccc.jsonl"), "1\n2\n");
        plan.apply().unwrap();
        assert_eq!(
            fs::read_to_string(ours.join("aaa.jsonl")).unwrap(),
            "1\n2\n3\n"
        );
        assert_eq!(
            fs::read_to_string(ours.join("bbb.jsonl")).unwrap(),
            "1\n2\n3\n4\n",
            "a node that ran ahead keeps its lines"
        );
        assert_eq!(
            fs::read_to_string(ours.join("ccc.jsonl")).unwrap(),
            "1\n2\n"
        );
        assert!(!ours.join("ccc.jsonl.part").exists());

        // Diverged since the plan: refused at the file, nothing else touched.
        let plan = {
            write(&data.join("hello/log/ddd.jsonl"), "1\n2\n3\n");
            write(&ours.join("ddd.jsonl"), "1\n");
            Plan::build(&data, &paths, None).unwrap()
        };
        write(&ours.join("ddd.jsonl"), "1\nX\n");
        let error = plan.apply().unwrap_err();
        assert!(
            matches!(error, BackupError::Diverged { count: 1, .. }),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(ours.join("ddd.jsonl")).unwrap(),
            "1\nX\n"
        );
    }

    /// Logs longer than one read are compared and grown correctly across the reads: a
    /// difference past the first piece is a divergence, and a suffix that spans several
    /// pieces is appended whole.
    #[test]
    fn logs_longer_than_one_read_are_compared_and_grown_across_reads() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let data = backup.path().join("data");
        let line = |n: usize| format!("{{\"seq\":{n},\"pad\":\"{}\"}}\n", "x".repeat(97));
        let full: String = (1..=4000).map(line).collect();
        assert!(full.len() > 5 * CHUNK);
        let cut = |bytes: usize| full[..bytes].to_owned();
        write(&data.join("hello/log/aaa.jsonl"), &full);
        write(&data.join("hello/log/bbb.jsonl"), &full);
        write(&data.join("hello/log/ccc.jsonl"), &cut(2 * CHUNK + 17));
        write(&data.join("hello/log/ddd.jsonl"), &full);
        let ours = paths.app_log_dir("hello");
        // aaa: this node holds a prefix that ends inside the second piece.
        write(&ours.join("aaa.jsonl"), &cut(CHUNK + 5));
        // bbb: identical. ccc: this node is ahead.
        write(&ours.join("bbb.jsonl"), &full);
        write(&ours.join("ccc.jsonl"), &full);
        // ddd: one byte differs in the fourth piece.
        let mut changed = full.clone().into_bytes();
        changed[3 * CHUNK + 9] = b'y';
        fs::write(ours.join("ddd.jsonl"), &changed).unwrap();

        let plan = Plan::build(&data, &paths, None).unwrap();
        let copies: Vec<(&str, Reason)> = plan
            .copies
            .iter()
            .map(|c| (c.what.as_str(), c.reason))
            .collect();
        assert_eq!(copies, [("log/aaa.jsonl", Reason::BackupAhead)]);
        let skipped: Vec<(&str, &str)> = plan
            .skipped
            .iter()
            .map(|s| (s.what.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("log/bbb.jsonl", "identical"),
                ("log/ccc.jsonl", "this node is ahead")
            ]
        );
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].what, "log/ddd.jsonl");

        fs::remove_file(data.join("hello/log/ddd.jsonl")).unwrap();
        let plan = Plan::build(&data, &paths, None).unwrap();
        plan.apply().unwrap();
        assert_eq!(fs::read_to_string(ours.join("aaa.jsonl")).unwrap(), full);
        assert_eq!(fs::read_to_string(ours.join("ccc.jsonl")).unwrap(), full);

        // A log this node lacks is copied whole.
        write(&data.join("hello/log/eee.jsonl"), &full);
        Plan::build(&data, &paths, None).unwrap().apply().unwrap();
        assert_eq!(fs::read_to_string(ours.join("eee.jsonl")).unwrap(), full);
    }

    /// `spec/cli.md §7`: a backup copied while a log was being written ends in the middle
    /// of a line. Only its whole lines are copied, as every reader reads only whole lines
    /// (`spec/protocol.md §4.1`), so the copy here never ends in a line no one finished.
    /// A difference inside the bytes both copies hold is still a divergence.
    #[test]
    fn only_the_whole_lines_of_a_backup_log_are_copied() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let data = backup.path().join("data");
        let ours = paths.app_log_dir("hello");
        // aaa: absent here. bbb: this node holds a prefix that ends inside a line.
        write(&data.join("hello/log/aaa.jsonl"), "1\n2\n3");
        write(&data.join("hello/log/bbb.jsonl"), "1\n22\n3");
        write(&ours.join("bbb.jsonl"), "1\n2");
        // ccc: this node holds every whole line already. ddd: so does this node, and
        // the same unfinished line too.
        write(&data.join("hello/log/ccc.jsonl"), "1\n2\n3");
        write(&ours.join("ccc.jsonl"), "1\n2\n");
        write(&data.join("hello/log/ddd.jsonl"), "1\n2\n3");
        write(&ours.join("ddd.jsonl"), "1\n2\n3");
        // eee: the backup holds no whole line. fff: an empty log is still copied.
        write(&data.join("hello/log/eee.jsonl"), "1");
        write(&data.join("hello/log/fff.jsonl"), "");
        // ggg: the unfinished line differs from this node's whole one.
        write(&data.join("hello/log/ggg.jsonl"), "1\n2\n3");
        write(&ours.join("ggg.jsonl"), "1\n2\nX\n");

        let plan = Plan::build(&data, &paths, None).unwrap();
        let copies: Vec<(&str, Reason, bool)> = plan
            .copies
            .iter()
            .map(|c| (c.what.as_str(), c.reason, c.unfinished))
            .collect();
        assert_eq!(
            copies,
            [
                ("log/aaa.jsonl", Reason::Absent, true),
                ("log/bbb.jsonl", Reason::BackupAhead, true),
                ("log/fff.jsonl", Reason::Absent, false),
            ]
        );
        let skipped: Vec<(&str, &str)> = plan
            .skipped
            .iter()
            .map(|s| (s.what.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                (
                    "log/ccc.jsonl",
                    "nothing to copy: the backup's last line is unfinished"
                ),
                ("log/ddd.jsonl", "identical"),
                (
                    "log/eee.jsonl",
                    "nothing to copy: the backup's last line is unfinished"
                ),
            ]
        );
        let conflicts: Vec<&str> = plan.conflicts.iter().map(|c| c.what.as_str()).collect();
        assert_eq!(conflicts, ["log/ggg.jsonl"]);

        fs::remove_file(data.join("hello/log/ggg.jsonl")).unwrap();
        let plan = Plan::build(&data, &paths, None).unwrap();
        plan.apply().unwrap();
        assert_eq!(
            fs::read_to_string(ours.join("aaa.jsonl")).unwrap(),
            "1\n2\n"
        );
        assert_eq!(
            fs::read_to_string(ours.join("bbb.jsonl")).unwrap(),
            "1\n22\n"
        );
        assert_eq!(
            fs::read_to_string(ours.join("ccc.jsonl")).unwrap(),
            "1\n2\n"
        );
        assert_eq!(
            fs::read_to_string(ours.join("ddd.jsonl")).unwrap(),
            "1\n2\n3"
        );
        assert!(!ours.join("eee.jsonl").exists());
        assert_eq!(fs::read_to_string(ours.join("fff.jsonl")).unwrap(), "");
    }

    /// A log that diverges only after earlier files were copied is refused with a message
    /// that says how many were copied and what to do, since "nothing was written" would
    /// no longer be true. A refusal before any copy still says nothing was written.
    #[test]
    fn a_divergence_found_after_a_copy_says_what_was_already_copied() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let data = backup.path().join("data");
        let ours = paths.app_log_dir("hello");
        write(&data.join("hello/log/aaa.jsonl"), "1\n2\n");
        write(&data.join("hello/log/bbb.jsonl"), "1\n2\n");
        write(&ours.join("bbb.jsonl"), "1\n");
        let plan = Plan::build(&data, &paths, None).unwrap();
        assert_eq!(plan.copies.len(), 2);

        // A file syncer rewrites the backup's copy between the plan and the copy.
        write(&data.join("hello/log/bbb.jsonl"), "X\n2\n");
        let error = plan.apply().unwrap_err();
        let message = error.to_string();

        assert!(
            matches!(error, BackupError::ChangedDuringRestore { copied: 1, .. }),
            "{message}"
        );
        assert!(message.contains("hello/log/bbb.jsonl"), "{message}");
        assert!(message.contains("already copied 1 log file,"), "{message}");
        assert!(message.contains("run the restore again"), "{message}");
        assert!(!message.contains("nothing was written"), "{message}");
        assert_eq!(
            fs::read_to_string(ours.join("aaa.jsonl")).unwrap(),
            "1\n2\n"
        );
        assert_eq!(fs::read_to_string(ours.join("bbb.jsonl")).unwrap(), "1\n");

        // Planned again, the same refusal comes before anything is copied.
        let error = Plan::build(&data, &paths, None)
            .unwrap()
            .apply()
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("1 log file diverges from this node's copy"),
            "{message}"
        );
        assert!(message.contains("nothing was written"), "{message}");
    }

    #[test]
    fn something_that_is_not_a_backup_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path().join("root"));
        let error = Plan::build(dir.path(), &paths, None).unwrap_err();
        assert!(matches!(error, BackupError::NotABackup { .. }), "{error}");
    }

    /// A folder directly inside a backup that is not named after an app is refused by
    /// name, and a hidden folder, such as the one a file sync program keeps, is left out.
    #[test]
    fn a_backup_folder_that_is_not_an_app_is_refused_by_name() {
        let backup = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        write(&backup.path().join("hello/log/aaa.jsonl"), "1\n");
        write(&backup.path().join("_sys/log/aaa.jsonl"), "1\n");
        write(&backup.path().join(".stfolder/log/aaa.jsonl"), "1\n");
        assert_eq!(apps_in(backup.path()).unwrap(), ["_sys", "hello"]);

        for name in ["hello-backup.zip unzipped", "API", "api", "x"] {
            let other = tempfile::tempdir().unwrap();
            write(&other.path().join("hello/log/aaa.jsonl"), "1\n");
            write(&other.path().join(name).join("log/aaa.jsonl"), "1\n");
            let error = Plan::build(other.path(), &paths, None).unwrap_err();
            assert!(
                matches!(&error, BackupError::NotAnApp { name: found } if found == name),
                "{name}: {error}"
            );
            assert!(error.to_string().contains(&format!("{name:?}")), "{error}");
            assert!(apps_in(other.path()).is_err(), "{name}");
        }
    }

    /// A zip file is unpacked as the folder it holds, deflated or stored, and what it
    /// unpacks to is then planned like any other backup.
    #[test]
    fn a_zip_file_unpacks_into_the_folder_a_restore_reads() {
        let zips = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        let zip = zips.path().join("hello-backup.zip");
        fs::write(
            &zip,
            crate::zip::stored(&[
                ("hello/log/aaa.jsonl".to_owned(), b"1\n2\n".as_slice()),
                ("hello/snap/2026-W35-aaa-3/MANIFEST.json".to_owned(), b"{}"),
                (".stfolder/x".to_owned(), b"x"),
                ("README.txt".to_owned(), b"read me"),
            ])
            .unwrap(),
        )
        .unwrap();
        unpack(&zip, into.path()).unwrap();
        assert_eq!(
            fs::read(into.path().join("hello/log/aaa.jsonl")).unwrap(),
            b"1\n2\n"
        );
        assert!(!into.path().join(".stfolder").exists());
        assert!(!into.path().join("README.txt").exists());
        let plan = Plan::build(into.path(), &paths, None).unwrap();
        let copied: Vec<&str> = plan.copies.iter().map(|copy| copy.what.as_str()).collect();
        assert_eq!(copied, ["log/aaa.jsonl", "snap/2026-W35-aaa-3"]);

        let deflated = zips.path().join("deflated.zip");
        fs::write(
            &deflated,
            crate::zip::tests::deflated(&[("hello/log/bbb.jsonl", b"1\n")], true),
        )
        .unwrap();
        let into = tempfile::tempdir().unwrap();
        unpack(&deflated, into.path()).unwrap();
        assert_eq!(
            fs::read(into.path().join("hello/log/bbb.jsonl")).unwrap(),
            b"1\n"
        );
    }

    /// A zip file with a folder that is not named after an app, or with a name that would
    /// leave the folder it is unpacked into, is refused before any file is written.
    #[test]
    fn a_zip_file_with_a_folder_that_is_not_an_app_writes_nothing() {
        let zips = tempfile::tempdir().unwrap();
        for (names, refused) in [
            (
                ["hello/log/aaa.jsonl", "My Notes/log/aaa.jsonl"],
                "My Notes",
            ),
            (
                ["hello/log/aaa.jsonl", "hello/../../aaa.jsonl"],
                "hello/../../aaa.jsonl",
            ),
        ] {
            let zip = zips.path().join("refused.zip");
            let entries: Vec<(String, &[u8])> = names
                .iter()
                .map(|name| ((*name).to_owned(), b"1\n".as_slice()))
                .collect();
            fs::write(&zip, crate::zip::stored(&entries).unwrap()).unwrap();
            let into = tempfile::tempdir().unwrap();
            let error = unpack(&zip, into.path()).unwrap_err();
            assert!(error.to_string().contains(refused), "{error}");
            assert!(error.to_string().contains("Nothing was"), "{error}");
            assert_eq!(fs::read_dir(into.path()).unwrap().count(), 0, "{error}");
        }
    }

    /// A file given as a backup that is not a zip file is named as such.
    #[test]
    fn a_file_that_is_not_a_zip_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, b"not a zip file").unwrap();
        let into = tempfile::tempdir().unwrap();
        let error = unpack(&file, into.path()).unwrap_err();
        assert!(
            matches!(
                error,
                BackupError::Zip {
                    source: crate::zip::ZipError::NotAZip,
                    ..
                }
            ),
            "{error}"
        );
    }
}
