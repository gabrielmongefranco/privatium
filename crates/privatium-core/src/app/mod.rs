// This file is part of Privatium
// crates/privatium-core/src/app/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-02
// Last Modified: 2026-12-28
// Summary: The app loader — the lifecycle of spec/app-contract.md §8 up to and including mount.
//          Discovers app folders, refuses per app and loudly (§3.1), keeps sys_app as events
//          (§3.4), and owns each app's log, store and — for Tier 1 — its Lua host. The node's
//          one public write path, `Node::append_batch`, is here too, beside `append`,
//          load_seed, `open_app` (an embedder's app with no folder, §2.3) and `subscribe`, so
//          nothing above this module ever holds an app's log.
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
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Bytes;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::config::{Mode, Paths};
use crate::log::{self, AppLog, Durability};
use crate::lua::Host;
use crate::store::{self, Restored, Schema, Store, StoreError};
use crate::{
    Error, Node, Result, audit_recovery, audit_replaced, audit_restore, audit_unfinished, boxed,
    io_at, new_ulid, note_health, sys, unless_sys_closed,
};

pub mod csp;
pub mod examples;
pub(crate) mod folder;
pub mod manifest;
pub mod scaffold;
pub mod seed;

pub use csp::Csp;
pub use manifest::{
    Chrome, MANIFEST_FILE, MAX_ADVERTISED_SLUG, Manifest, ManifestError, MenuItem, Navigation,
    Permissions, RESERVED_SLUGS, SUPPORTED_API, Tier, Ui, Widening,
};
pub use seed::{SEED_PATH, SeedError, SeedEvent};

/// The optional typed-table declaration (`spec/app-contract.md §4.5`).
const SCHEMA_FILE: &str = "schema.sql";

/// Where an app folder came from — `sys_app.source` (`spec/data-dictionary.md §3.4`).
///
/// `bundled` is a folder shipped with the framework: the repository's `apps/` in a
/// development checkout, the package's at install (`apps/README.md`). `local` is the
/// owner's `<data-root>/apps/`. `url:<origin>` is reserved; there is no registry in `pv/1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// `<data-root>/apps/<slug>/`, writable, survives upgrades.
    Local,
    /// Ships with the framework, read-only at runtime.
    Bundled,
}

impl Source {
    /// The `sys_app.source` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Bundled => "bundled",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A directory holding app folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRoot {
    /// The directory. Absent is the same as empty.
    pub dir: PathBuf,
    /// What every folder inside it is recorded as.
    pub source: Source,
}

impl AppRoot {
    /// The owner's `<data-root>/apps/`.
    #[must_use]
    pub fn local(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            source: Source::Local,
        }
    }

    /// The framework's own `apps/`.
    #[must_use]
    pub fn bundled(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            source: Source::Bundled,
        }
    }
}

/// Where in `spec/app-contract.md §8`'s lifecycle an app was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// `app.toml` could not be read or is not the manifest `§3` describes.
    Parse,
    /// `§3.1`: slug, folder, `api`, and the rest of `§3`'s constraints.
    Validate,
    /// `§8`'s tier step: `app.lua` or `web/index.html` present, and for Tier 1 `app.lua`
    /// loaded into the VM pool with its routes registered identically in every VM.
    Tier,
    /// `schema.sql` does not declare tables the engine will accept.
    Schema,
    /// Another folder already owns the slug (`§3.1`).
    Collision,
    /// Opening the log or building the cache failed.
    Materialize,
}

impl Stage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Parse => "parse",
            Self::Validate => "validate",
            Self::Tier => "tier",
            Self::Schema => "schema",
            Self::Collision => "collision",
            Self::Materialize => "materialize",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One folder that was not loaded, and why. The node started anyway (`§3.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadFailure {
    /// The folder name — the would-be slug.
    pub folder: String,
    /// Which root it was found under.
    pub source: Source,
    /// Where it stopped.
    pub stage: Stage,
    /// The reason, as `sys_app.last_error` carries it.
    pub reason: String,
}

impl fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}, {}): {}",
            self.folder, self.source, self.stage, self.reason
        )
    }
}

/// Something the owner should hear about an app that did load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// A non-default permission (`spec/app-contract.md §5.4`).
    Permission {
        /// The app.
        slug: String,
        /// What it asked for.
        widening: Widening,
    },
    /// `nav.advertise = true` on a slug longer than a DNS label allows
    /// (`spec/protocol.md §6.1`: MUST be surfaced at load). Owed whether or not discovery
    /// is running, because the owner finds out at load or not at all.
    SlugTooLongToAdvertise {
        /// The app.
        slug: String,
    },
    /// `[node] mode = "solo"` names an app that did not load, so nothing is mounted at `/`.
    SoloAppNotLoaded {
        /// The app.
        slug: String,
    },
    /// A route of the solo app matches a framework prefix and is shadowed by it
    /// (`spec/protocol.md §9.1`: MUST warn at load, naming the route and the prefix). For a
    /// Tier 2 app the routes are the paths under `web/`, so this is a top-level entry there;
    /// for a Tier 1 app it is a pattern `app.lua` registered.
    RouteShadowed {
        /// The app.
        slug: String,
        /// The app's route.
        route: String,
        /// The framework prefix that wins.
        prefix: &'static str,
    },
    /// `[app] icon` names an icon the vendored set lacks (`docs/icons.md`): the launcher
    /// shows `question-circle` in its place, and the app loads.
    UnknownIcon {
        /// The app.
        slug: String,
        /// The name that was asked for.
        icon: String,
    },
    /// An HTML document under `web/` lacks one of the three anchors the standard chrome
    /// is inserted at (`spec/app-contract.md §5`), so it is served as written, without
    /// the bar and footer. Named at load rather than discovered by a missing bar.
    ChromeAnchorMissing {
        /// The app.
        slug: String,
        /// The file beneath the app folder, as `web/index.html`.
        file: String,
        /// The tag that was not found: `</head>`, `<body>` or `</body>`.
        anchor: &'static str,
    },
    /// A link in the app folder whose real target lies outside it (`docs/security.md §7`).
    /// The node neither reads nor serves the file, so a request for it is a 404 and a
    /// template, module or seed behind it is not loaded.
    LinkOutsideApp {
        /// The app.
        slug: String,
        /// The link beneath the app folder, as `static/logo.png`.
        file: String,
    },
}

impl Warning {
    /// The app the warning is about.
    #[must_use]
    pub fn slug(&self) -> &str {
        match self {
            Self::Permission { slug, .. }
            | Self::SlugTooLongToAdvertise { slug }
            | Self::SoloAppNotLoaded { slug }
            | Self::RouteShadowed { slug, .. }
            | Self::UnknownIcon { slug, .. }
            | Self::ChromeAnchorMissing { slug, .. }
            | Self::LinkOutsideApp { slug, .. } => slug,
        }
    }

    /// The heading the owner reads the warning under, in sentence case. A permission
    /// widening is a privacy warning, because it says what the app can reach or run
    /// (`spec/app-contract.md §5.4`); everything else is a load warning about the app's
    /// own shape.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Permission { .. } => "Privacy warning",
            _ => "Load warning",
        }
    }

    /// The text without the app's slug, for a surface that already names the app.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Permission { widening, .. } => widening.to_string(),
            other => {
                let text = other.to_string();
                match text.strip_prefix(&format!("{}: ", other.slug())) {
                    Some(rest) => rest.to_owned(),
                    None => text,
                }
            }
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permission { slug, widening } => write!(f, "{slug}: {widening}"),
            Self::SlugTooLongToAdvertise { slug } => write!(
                f,
                "{slug}: longer than {MAX_ADVERTISED_SLUG} characters, so it cannot be \
                 advertised as a DNS-SD subtype (spec/protocol.md §6.1)"
            ),
            Self::SoloAppNotLoaded { slug } => write!(
                f,
                "{slug}: named by [node] app in solo mode but not loaded; nothing is mounted at /"
            ),
            Self::RouteShadowed {
                slug,
                route,
                prefix,
            } => write!(
                f,
                "{slug}: route {route} is shadowed by the framework prefix {prefix} in solo mode \n                 (spec/protocol.md §9.1)"
            ),
            Self::UnknownIcon { slug, icon } => write!(
                f,
                "{slug}: icon {icon:?} is not in the vendored Bootstrap Icons set; question-circle \n                 is shown instead (docs/icons.md)"
            ),
            Self::ChromeAnchorMissing { slug, file, anchor } => write!(
                f,
                "{slug}: {file} has no {anchor}, so the standard chrome is not inserted and the \
                 document is served as written; add the tag, or set [ui] chrome = \"none\" \
                 (spec/app-contract.md §5)"
            ),
            Self::LinkOutsideApp { slug, file } => write!(
                f,
                "{slug}: {file} is a link that points outside the app folder, so the node does \
                 not read or serve what it points to; replace the link with a copy of the file \
                 or folder (docs/security.md §7)"
            ),
        }
    }
}

/// What one [`Node::load_apps`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// Loaded, in discovery order.
    pub loaded: Vec<String>,
    /// Valid, indexed, and `enabled = false`: data kept, nothing materialized or mounted.
    pub disabled: Vec<String>,
    /// Refused, in discovery order. Each also has an `app.load_failed` audit row, once.
    pub failed: Vec<LoadFailure>,
    /// Indexed apps whose folder was not found under any root, now marked
    /// `last_error = "folder missing"`.
    pub missing: Vec<String>,
    /// Everything surfaced to the owner.
    pub warnings: Vec<Warning>,
}

/// What [`Node::clear_app`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    /// The app.
    pub slug: String,
    /// Records deleted, one tombstone each.
    pub records: usize,
    /// The batches written, in order, for `pv.on('append')` handlers. Empty when the
    /// app held no record.
    pub appended: Vec<Appended>,
}

/// What an app holds now, as the page that confirms **Clear data** shows it
/// ([`Node::record_summary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSummary {
    /// Records the app holds, in every table.
    pub records: usize,
    /// The `ts` of the newest event in the app's log from any device, RFC 3339 in UTC.
    /// `None` when the log holds no event.
    pub last_changed: Option<String>,
}

/// An upper estimate of one tombstone line without its `app`, `tbl` and `id` values:
/// the fixed keys, `seq` and `lam` at their widest, `ts`, `dev` and the batch marker.
/// [`Node::clear_app`] sizes its batches with it.
const TOMBSTONE_ENVELOPE_BYTES: usize = 256;

/// [`AppLog::rescan`] of the loaded app `slug`, taking this node's own file that ends in
/// the middle of a line as a scan with nothing new to audit. The store reads the whole
/// lines before that line, so the tables are rebuilt from them and the app stays readable;
/// the log takes no append until the owner sets the line aside (`spec/protocol.md §4.1`),
/// and the owner hears about it once, with a `log.unfinished` alert in `sys_log`.
pub(crate) fn rescan_over_unfinished(
    sys_log: &mut AppLog,
    slug: &str,
    app_log: &mut AppLog,
) -> Result<log::Recovered> {
    match app_log.rescan() {
        Err(Error::PartialLine { path, offset }) if app_log.replaced().is_none() => {
            if app_log.newly_unfinished().is_some() {
                audit_unfinished(sys_log, slug, &path, offset)?;
            }
            Ok(log::Recovered::default())
        }
        other => other,
    }
}

/// The bytes `text` takes as a JSON string in a log line, quotes and escapes included.
/// A quote or a backslash takes two bytes and a control character six, so the length of
/// the text itself is not an upper bound.
fn json_string_bytes(text: &str) -> usize {
    // Six bytes for each byte is the widest escape JSON has, used if encoding fails.
    serde_json::to_string(text).map_or(text.len().saturating_mul(6).saturating_add(2), |s| s.len())
}

/// What [`Node::load_seed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seeded {
    /// The app.
    pub slug: String,
    /// Events appended, as this node's, in one batch.
    pub events: usize,
    /// The batch as written, for whatever reacts to an append — `pv.on('append')` in a
    /// Tier 1 app. `None` when the seed was empty.
    pub appended: Option<Appended>,
}

/// The owner's answer to the first-start question (`spec/app-contract.md §9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Welcome {
    /// This is the owner's first computer running Privatium: every loaded app that ships
    /// `sample/seed.jsonl` and holds no record takes its seed.
    FirstComputer,
    /// The owner already uses Privatium on another computer and is adding this one:
    /// nothing is loaded, because the owner's records arrive once this node joins.
    AddingComputer,
}

/// An app whose seed [`Node::answer_welcome`] could not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFailure {
    /// The app.
    pub slug: String,
    /// Why, as the error describes it.
    pub reason: String,
}

/// What [`Node::answer_welcome`] did.
#[derive(Debug, Default)]
pub struct Welcomed {
    /// Whether the launcher was asking the question ([`Node::welcome_asked`]). An answer
    /// to a question that was not being asked loads nothing, so a form sent twice loads
    /// no seed the second time.
    pub answered: bool,
    /// Each seed loaded, in slug order.
    pub seeded: Vec<Seeded>,
    /// Each seed that could not be loaded. The other apps' seeds load regardless.
    pub failed: Vec<SeedFailure>,
}

/// One event to append (`spec/app-contract.md §2.3`, `§6`): a `put` with `d`, or a
/// tombstone without (`spec/protocol.md §4.1`). The id is the caller's — minted by it
/// ([`new_ulid`](crate::new_ulid)), or a key it chose (`§4.1`, `§4.6`). `seq`, `lam`,
/// `ts`, `dev` and `app` are the node's to stamp, never the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The table.
    pub tbl: String,
    /// The row key.
    pub id: String,
    /// The column values, or `None` for a `del`.
    pub d: Option<serde_json::Value>,
}

impl Event {
    /// A `put`: row `id` of `tbl` becomes `d`, a JSON object of column values
    /// (`spec/protocol.md §4.1`, `§4.5`). A value naming a declared column is typed on
    /// the way in ([`Node::append_batch`]).
    pub fn put(tbl: impl Into<String>, id: impl Into<String>, d: serde_json::Value) -> Self {
        Self {
            tbl: tbl.into(),
            id: id.into(),
            d: Some(d),
        }
    }

    /// A `del`: a tombstone for row `id` of `tbl` (`spec/protocol.md §4.6`).
    pub fn del(tbl: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            tbl: tbl.into(),
            id: id.into(),
            d: None,
        }
    }
}

/// What one [`Node::append`] wrote: one batch, one `ts`, contiguous `seq` and `lam` from
/// the first event's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Appended {
    /// The batch's `ts`.
    pub ts: String,
    /// The first event's `seq`; each later one is one higher.
    pub seq: u64,
    /// The first event's `lam`; each later one is one higher.
    pub lam: u64,
    /// This node's ID.
    pub dev: String,
    /// The app.
    pub app: String,
    /// The events, in order.
    pub events: Vec<Event>,
    /// The log lines as written, one per change and without the newline — the bytes on
    /// disk, never a re-serialization (`spec/protocol.md §4.2`).
    pub lines: Vec<Vec<u8>>,
}

/// What an app's live stream carries (`spec/data-api.md §3`): every event this node
/// appends to the app, and a notice that its cache was rebuilt underneath a reader.
///
/// Sent from [`Node::append`] and [`Node::refresh_app`] on the app's broadcast channel
/// ([`App::stream`]); the data API's `/api/stream` is one subscriber, and there may be
/// none, which is not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// One event, as its log line.
    Append {
        /// The event's `lam`, so a subscriber resuming from `after=` can filter.
        lam: u64,
        /// The line, byte for byte, without the newline.
        line: Bytes,
    },
    /// The cache was rematerialized: a changed `schema.sql`, a restore, a log that grew
    /// behind the tables. A reader re-queries.
    Resync {
        /// Why — `rematerialized`.
        reason: &'static str,
        /// The app's Lamport high-water mark now.
        lam: u64,
    },
}

/// How many events a slow stream subscriber may fall behind before it is told to
/// resync rather than handed the backlog.
pub const STREAM_CAPACITY: usize = 1024;

/// A loaded app: its manifest, its folder, its log, its cache, and for Tier 1 its VMs.
#[derive(Debug)]
pub struct App {
    manifest: Manifest,
    manifest_hash: String,
    /// The folder — `None` for an app an embedder opened with no folder
    /// ([`Node::open_app`]).
    dir: Option<PathBuf>,
    source: Source,
    mount: Option<String>,
    csp: Csp,
    warnings: Vec<Warning>,
    pub(crate) log: AppLog,
    pub(crate) store: Store,
    /// The VM pool, for a Tier 1 app. Shared with a request in flight, which runs its
    /// handler outside the node lock.
    lua: Option<Arc<Host>>,
    /// The code files as last loaded, so the read path notices an edit (`spec/cli.md §3`).
    fingerprint: Fingerprint,
    /// Why the last reload failed, while it stands: the app as last loaded is kept but
    /// not served until the next edit succeeds.
    reload_error: Option<ReloadError>,
    /// The live stream (`spec/data-api.md §3`): every append and every resync, to
    /// whoever is subscribed. Survives a reload; only the load creates one.
    pub(crate) stream: broadcast::Sender<StreamEvent>,
    /// Durable received batches awaiting Lua callbacks outside the node lock.
    pub(crate) unfired: Vec<(Appended, String)>,
}

/// `(mtime, len)` of every file whose change reloads the app in place: `app.toml`,
/// `app.lua`, `schema.sql` and `lib/**/*.lua`. Templates are the Lua host's own stat.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Fingerprint(BTreeMap<PathBuf, (Option<SystemTime>, u64)>);

impl Fingerprint {
    /// Stat the files now. A file that cannot be read is simply absent, and an app with
    /// no folder has nothing to stat, so nothing ever changes.
    fn take(dir: Option<&Path>) -> Self {
        let Some(dir) = dir else {
            return Self::default();
        };
        let mut files = BTreeMap::new();
        for name in [MANIFEST_FILE, "app.lua", SCHEMA_FILE] {
            let path = dir.join(name);
            if let Ok(meta) = fs::metadata(&path)
                && meta.is_file()
            {
                files.insert(path, (meta.modified().ok(), meta.len()));
            }
        }
        Self::walk_lua(&dir.join("lib"), &mut files);
        Self(files)
    }

    fn walk_lua(dir: &Path, into: &mut BTreeMap<PathBuf, (Option<SystemTime>, u64)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                Self::walk_lua(&path, into);
            } else if path.extension().is_some_and(|ext| ext == "lua") {
                into.insert(path, (meta.modified().ok(), meta.len()));
            }
        }
    }
}

/// What a failed reload was about, so a fix to the right file clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReloadError {
    /// `app.toml`, `app.lua`, `lib/` or `schema.sql`: cleared by the next code edit
    /// that loads.
    Code(String),
    /// A template: cleared by the next `views/` edit that compiles.
    Views(String),
}

impl ReloadError {
    fn reason(&self) -> &str {
        match self {
            Self::Code(reason) | Self::Views(reason) => reason,
        }
    }
}

impl App {
    /// The slug.
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.manifest.app.slug
    }

    /// `app.toml`'s title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.manifest.app.title
    }

    /// Why the app is not being served since its last edit, if a reload failed.
    #[must_use]
    pub fn reload_error(&self) -> Option<&str> {
        self.reload_error.as_ref().map(ReloadError::reason)
    }

    /// `app.toml`, parsed.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// SHA-256 of `app.toml` — `sys_app.manifest_hash`.
    #[must_use]
    pub fn manifest_hash(&self) -> &str {
        &self.manifest_hash
    }

    /// The folder — `None` for an app an embedder opened with none ([`Node::open_app`]).
    #[must_use]
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Where the folder came from.
    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// The mount path — `/a/<slug>/` in host mode, `/` for the solo app — or `None` for
    /// an app that exists without being served: a tier 3 index entry, or any other app in
    /// solo mode. This is where `§8`'s "mount" lands, and what the router reads.
    #[must_use]
    pub fn mount(&self) -> Option<&str> {
        self.mount.as_deref()
    }

    /// The app's Content-Security-Policy, computed at load.
    #[must_use]
    pub fn csp(&self) -> &Csp {
        &self.csp
    }

    /// What the owner was told at load.
    #[must_use]
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// The app's log. This node's writer, and the Lamport counter.
    #[must_use]
    pub fn log(&self) -> &AppLog {
        &self.log
    }

    /// The app's cache. [`Store::app_conn`] is the sandboxed read-only connection app SQL
    /// runs on; the framework's own is [`Store::conn`].
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The store, for the node-level maintenance.
    pub(crate) fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// The Lua host, for a Tier 1 app (`spec/lua-api.md`).
    #[must_use]
    pub fn lua_host(&self) -> Option<&Arc<Host>> {
        self.lua.as_ref()
    }

    /// `sample/seed.jsonl`, if the folder ships one (`spec/app-contract.md §9`).
    #[must_use]
    pub fn seed_path(&self) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let path = dir.join(SEED_PATH);
        folder::is_file_within(dir, &path).then_some(path)
    }

    /// The app's live stream, to subscribe to (`spec/data-api.md §3`). Subscribe under
    /// the node lock and read the log under the same lock, and nothing appended in
    /// between can be missed: appends take the lock too.
    #[must_use]
    pub fn stream(&self) -> &broadcast::Sender<StreamEvent> {
        &self.stream
    }
}

/// A folder found under a root, before anything was read from it.
struct Candidate {
    folder: String,
    dir: PathBuf,
    source: Source,
}

/// Every app folder under `root`, by name.
///
/// A folder whose name starts with `_` is not an app: `_sys` (`docs/plans/phase-1.md
/// §2.6`) and the lint corpus `_lint` alike. Files are not apps either. Everything else is,
/// and a folder with no `app.toml` is refused loudly rather than skipped, because
/// `spec/app-contract.md` defines an app as a folder containing one.
fn discover(root: &AppRoot) -> Result<Vec<Candidate>> {
    let entries = match fs::read_dir(&root.dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at(&root.dir)(error)),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_at(&root.dir))?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        if folder.starts_with('_') {
            continue;
        }
        candidates.push(Candidate {
            folder,
            dir,
            source: root.source,
        });
    }
    candidates.sort_by(|a, b| a.folder.cmp(&b.folder));
    Ok(candidates)
}

/// An app folder's `schema.sql`: absent or blank is the empty schema, since a schema is
/// optional (`spec/app-contract.md §4.5`). The error is the reason the folder is refused.
fn read_schema(dir: &Path) -> std::result::Result<Schema, String> {
    match folder::read_to_string(dir, &dir.join(SCHEMA_FILE)) {
        Ok(sql) if sql.trim().is_empty() => Ok(Schema::empty()),
        Ok(sql) => Schema::parse(&sql).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Schema::empty()),
        Err(error) => Err(format!("{SCHEMA_FILE}: {error}")),
    }
}

/// The files of one app's folder in `data/`, listed by [`Node::backup_app_files`] for a
/// **Backup data** zip file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFiles {
    /// The app's folder in `data/`.
    folder: PathBuf,
    /// Every file under it, with its name in the zip file and its listed length.
    files: Vec<crate::zip::FileEntry>,
}

impl BackupFiles {
    /// Read each file once for its CRC-32 and plan the zip file, which
    /// [`crate::zip::FileArchive::write_to`] then writes as a stream of known length.
    ///
    /// Takes no node lock. A log only grows, a snapshot is never changed once written, and
    /// only the length listed for each file is read. A file that cannot be read now, such
    /// as a snapshot removed since it was listed, is [`Error::BackupUnreadable`]. A folder
    /// with more files or more bytes than a zip file without Zip64 records holds is
    /// [`Error::BackupTooLarge`], so no zip file with wrong sizes in it is ever made.
    pub fn into_zip(self) -> Result<crate::zip::FileArchive> {
        crate::zip::FileArchive::plan(self.files).map_err(|error| match error {
            crate::zip::FileArchiveError::TooLarge(source) => Error::BackupTooLarge {
                path: self.folder,
                source,
            },
            crate::zip::FileArchiveError::Unreadable { path, source } => {
                Error::BackupUnreadable { path, source }
            }
        })
    }
}

/// What a restore would do for one app as the data root stands, read with no node open
/// (`spec/cli.md §7`, `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prediction {
    /// The tier the rebuild would use.
    Tier(Restored),
    /// No root holds a folder for the app, so its data would stay in place unbuilt.
    NoFolder,
    /// The app's folder would be refused as it loads, for this reason.
    Refused(String),
}

/// [`Prediction`] for `slug`, from the first of `roots` with a folder of that name, which
/// is the folder [`Node::load_apps`] would load.
///
/// Nothing is opened for writing. Only the folder's `app.toml` is looked for and its
/// `schema.sql` read, so an app that a later load step would refuse is still predicted.
pub fn predict_restore(paths: &Paths, roots: &[AppRoot], slug: &str) -> Result<Prediction> {
    let schema = if slug == sys::SLUG {
        Schema::parse(store::SYS_DDL).map_err(boxed)?
    } else {
        // A folder whose name starts with `_` is never an app (`discover`).
        let folder = roots
            .iter()
            .map(|root| root.dir.join(slug))
            .find(|dir| dir.is_dir())
            .filter(|_| !slug.starts_with('_'));
        let Some(dir) = folder else {
            return Ok(Prediction::NoFolder);
        };
        if !dir.join(MANIFEST_FILE).is_file() {
            return Ok(Prediction::Refused(format!("{MANIFEST_FILE}: not found")));
        }
        match read_schema(&dir) {
            Ok(schema) => schema,
            Err(reason) => return Ok(Prediction::Refused(reason)),
        }
    };
    store::predict_restore(paths, slug, schema)
        .map(Prediction::Tier)
        .map_err(boxed)
}

/// Everything `§8` learns about an app before it touches the log.
struct Prepared {
    manifest: Manifest,
    manifest_hash: String,
    schema: Schema,
    mount: Option<String>,
    csp: Csp,
    warnings: Vec<Warning>,
    lua: Option<Arc<Host>>,
}

/// Where `prepare` stopped, with whatever it had learned by then — the row still gets
/// written with it (`spec/data-dictionary.md §3.4`).
struct Refused {
    stage: Stage,
    reason: String,
    manifest: Option<Manifest>,
    manifest_hash: Option<String>,
}

enum Outcome {
    Loaded(Box<App>),
    Disabled,
    Refused(LoadFailure),
}

impl Node {
    /// Step 5 of `docs/plans/phase-1.md §2.6`: load every app folder under `roots`, in
    /// root order and by name within a root, through `spec/app-contract.md §8` up to and
    /// including mount.
    ///
    /// Refusal is per app and loud (`§3.1`): a folder that fails is in the report and in
    /// `sys_audit` as `app.load_failed`, its `sys_app` row carries `last_error`, and the
    /// node goes on. This never returns `Err` for anything one app did; an `Err` is the
    /// node's own trouble — a root that cannot be read, a `_sys` log that cannot be
    /// written.
    ///
    /// A slug already loaded from the same folder is reloaded in place; from a different
    /// folder it is a collision and the newcomer is refused. Indexed apps found under no
    /// root are marked `last_error = "folder missing"` (`§3.4`) — so pass every root at
    /// once rather than one call per root.
    ///
    /// Nothing here loads `sample/seed.jsonl`. That is [`load_seed`](Self::load_seed), on
    /// the owner's say-so (`§9`).
    pub fn load_apps(&mut self, roots: &[AppRoot]) -> Result<LoadReport> {
        let cutoff = store::cutoff_now();
        // `sys.sys_app` and `sys.sys_audit` have to be current: the upsert compares
        // against the row, and the audit is bounded by the last one.
        self.refresh_sys(&cutoff)?;

        let mut report = LoadReport::default();
        let mut claimed: BTreeMap<String, PathBuf> = BTreeMap::new();
        for root in roots {
            for candidate in discover(root)? {
                let elsewhere = claimed.contains_key(&candidate.folder)
                    || self
                        .apps
                        .get(&candidate.folder)
                        .is_some_and(|app| app.dir.as_deref() != Some(candidate.dir.as_path()));
                if elsewhere {
                    let failure = LoadFailure {
                        folder: candidate.folder.clone(),
                        source: candidate.source,
                        stage: Stage::Collision,
                        reason: "collides with an app of the same slug that was installed first \
                                 (spec/app-contract.md §3.1)"
                            .to_owned(),
                    };
                    self.audit_load_failed(&failure, None)?;
                    report.failed.push(failure);
                    continue;
                }
                claimed.insert(candidate.folder.clone(), candidate.dir.clone());
                // A reload: the old store is dropped and a fresh one opened.
                self.apps.remove(&candidate.folder);

                match self.load_one(&candidate, &cutoff)? {
                    Outcome::Loaded(app) => {
                        report.warnings.extend(app.warnings.iter().cloned());
                        report.loaded.push(candidate.folder.clone());
                        self.apps.insert(candidate.folder, *app);
                    }
                    Outcome::Disabled => report.disabled.push(candidate.folder),
                    Outcome::Refused(failure) => report.failed.push(failure),
                }
            }
        }

        // `§3.4`: removing a folder MUST NOT delete the index row or the data.
        for slug in self.indexed_slugs()? {
            if claimed.contains_key(&slug) || self.apps.contains_key(&slug) {
                continue;
            }
            if self.mark_folder_missing(&slug)? {
                report.missing.push(slug);
            }
        }

        if let (Mode::Solo, Some(solo)) = (self.config.node.mode, self.config.node.app.as_deref())
            && !self.apps.contains_key(solo)
        {
            report.warnings.push(Warning::SoloAppNotLoaded {
                slug: solo.to_owned(),
            });
        }

        self.refresh_sys(&cutoff)?;
        // The `apps` key of the TXT record follows what is mounted (`spec/protocol.md §6.1`).
        self.publish_facts()?;
        self.flush()?;
        Ok(report)
    }

    /// Every loaded app, by slug.
    pub fn apps(&self) -> impl Iterator<Item = &App> {
        self.apps.values()
    }

    /// One loaded app.
    #[must_use]
    pub fn app(&self, slug: &str) -> Option<&App> {
        self.apps.get(slug)
    }

    /// The mount table: `(path, app)` for every app that is served, which is what the
    /// router is built from.
    pub fn mounts(&self) -> impl Iterator<Item = (&str, &App)> {
        self.apps
            .values()
            .filter_map(|app| app.mount.as_deref().map(|mount| (mount, app)))
    }

    /// `sample/seed.jsonl` for a loaded app, if it ships one — the offer
    /// `spec/app-contract.md §9` describes, for whichever surface makes it.
    #[must_use]
    pub fn seed_available(&self, slug: &str) -> Option<PathBuf> {
        self.apps.get(slug).and_then(App::seed_path)
    }

    /// The records `slug` holds now: every `(tbl, id)` whose winning event is a put
    /// (`spec/protocol.md §4.5`), in every table, declared in `schema.sql` or not.
    ///
    /// Read from the log, because an app with no `schema.sql` has no table to count. An
    /// app whose log holds no event answers without reading a file.
    pub fn live_records(&self, slug: &str) -> Result<Vec<(String, String)>> {
        let app = self.apps.get(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        if app.log.holds_no_event() {
            return Ok(Vec::new());
        }
        let events = app.store.read_log(&store::cutoff_now()).map_err(boxed)?;
        Ok(store::events::winners(&events)
            .into_values()
            .filter(|event| event.op == store::events::Op::Put)
            .map(|event| (event.tbl.clone(), event.id.clone()))
            .collect())
    }

    /// How many records `slug` holds and when its log last changed, from one read of
    /// the log. The page that confirms **Clear data** shows both.
    pub fn record_summary(&self, slug: &str) -> Result<RecordSummary> {
        let app = self.apps.get(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        if app.log.holds_no_event() {
            return Ok(RecordSummary {
                records: 0,
                last_changed: None,
            });
        }
        let events = app.store.read_log(&store::cutoff_now()).map_err(boxed)?;
        let records = store::events::winners(&events)
            .into_values()
            .filter(|event| event.op == store::events::Op::Put)
            .count();
        // Compared as text, which for RFC 3339 in UTC is time order.
        let last_changed = events.iter().filter_map(|event| event.ts.clone()).max();
        Ok(RecordSummary {
            records,
            last_changed,
        })
    }

    /// Load `sample/seed.jsonl` into `slug`, on the owner's explicit say-so: the offer on
    /// the launcher, or the first-start answer ([`answer_welcome`](Self::answer_welcome)).
    ///
    /// Never called by [`load_apps`](Self::load_apps). Refused when the app holds a
    /// record, so a seed populates an app with no records or nothing. An app the owner
    /// cleared ([`clear_app`](Self::clear_app)) holds none and takes the seed again.
    /// Every line is appended through the app's own log as one batch of **this node's**
    /// events — fresh `seq`, `lam`, `ts` and `dev` — and applied to the cache
    /// incrementally; the seed's own envelope fields are discarded (`seed`).
    pub fn load_seed(&mut self, slug: &str) -> Result<Seeded> {
        let app = self.apps.get(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        let path = app.seed_path().ok_or_else(|| Error::NoSeed {
            slug: slug.to_owned(),
        })?;
        let dir = app.dir.clone().unwrap_or_default();
        let records = self.live_records(slug)?.len();
        if records > 0 {
            return Err(Error::SeedRefused {
                slug: slug.to_owned(),
                records,
            });
        }

        let text = folder::read_to_string(&dir, &path).map_err(io_at(&path))?;
        let events = seed::parse(&text).map_err(|error| Error::Seed {
            path: path.clone(),
            line: error.line,
            problem: error.problem,
        })?;
        if events.is_empty() {
            return Ok(Seeded {
                slug: slug.to_owned(),
                events: 0,
                appended: None,
            });
        }

        let changes: Vec<Event> = events
            .into_iter()
            .map(|event| Event {
                tbl: event.tbl,
                id: event.id,
                d: event.d,
            })
            .collect();
        let appended = self.append_batch(slug, changes)?;
        Ok(Seeded {
            slug: slug.to_owned(),
            events: appended.events.len(),
            appended: Some(appended),
        })
    }

    /// Whether the first-start question of `spec/app-contract.md §9` waits for the
    /// owner's answer. It is set when this node first starts and settled by the answer
    /// ([`answer_welcome`](Self::answer_welcome)), by joining another node's cluster, or
    /// by a restore ([`dismiss_welcome`](Self::dismiss_welcome)).
    #[must_use]
    pub fn welcome_pending(&self) -> bool {
        self.state.welcome_pending()
    }

    /// Whether the launcher asks the first-start question now: it waits for an answer
    /// and no loaded app's log holds an event from any device. A node whose apps already
    /// hold events, such as one whose `data/` folder was copied back from a backup, is
    /// not new, so the launcher offers example records app by app instead. Reads only
    /// what each log keeps in memory.
    #[must_use]
    pub fn welcome_asked(&self) -> bool {
        self.state.welcome_pending() && self.apps.values().all(|app| app.log.holds_no_event())
    }

    /// Record the owner's answer to the first-start question (`spec/app-contract.md §9`).
    ///
    /// [`Welcome::FirstComputer`] loads the seed of every loaded app that ships one,
    /// through [`load_seed`](Self::load_seed); a seed that fails is reported without
    /// stopping the others. [`Welcome::AddingComputer`] loads nothing. Either answer
    /// settles the question. When the launcher was not asking it
    /// ([`welcome_asked`](Self::welcome_asked)), nothing is loaded, the question is
    /// settled if it was waiting, and [`Welcomed::answered`] is false. That is what keeps
    /// a node that has joined another's cluster, or holds a restored backup, from adding
    /// example records to the owner's own.
    pub fn answer_welcome(&mut self, answer: Welcome) -> Result<Welcomed> {
        if !self.welcome_asked() {
            if self.state.welcome_pending() {
                self.dismiss_welcome()?;
            }
            return Ok(Welcomed::default());
        }
        let mut welcomed = Welcomed {
            answered: true,
            ..Welcomed::default()
        };
        if answer == Welcome::FirstComputer {
            let slugs: Vec<String> = self
                .apps
                .values()
                .filter(|app| app.seed_path().is_some())
                .map(|app| app.slug().to_owned())
                .collect();
            for slug in slugs {
                match self.load_seed(&slug) {
                    Ok(seeded) => welcomed.seeded.push(seeded),
                    // An app with rows takes no example, as for the launcher's offer.
                    Err(Error::SeedRefused { .. }) => {}
                    Err(error) => welcomed.failed.push(SeedFailure {
                        slug,
                        reason: error.to_string(),
                    }),
                }
            }
        }
        self.dismiss_welcome()?;
        Ok(welcomed)
    }

    /// Settle the first-start question without loading anything. Joining another node's
    /// cluster and `privatium restore` both do this, because afterwards this node holds
    /// the owner's own records, or will once it syncs (`spec/app-contract.md §9`).
    pub fn dismiss_welcome(&mut self) -> Result<()> {
        self.state.set_welcome_pending(false);
        self.state.flush()
    }

    /// `ui.date_format` as the typed writes read it (`spec/lua-api.md §3.3`): whether a
    /// `3/9` is March or September. What [`append_batch`](Self::append_batch) normalizes
    /// with, and what the data API normalizes with when it compares a replayed event
    /// against the log (`spec/data-api.md §2`).
    pub fn date_order(&self) -> Result<store::normalize::DateOrder> {
        Ok(store::normalize::DateOrder::from_setting(
            self.setting_value("ui.date_format")?
                .and_then(|text| serde_json::from_str::<String>(&text).ok())
                .as_deref()
                .unwrap_or("iso"),
        ))
    }

    /// Append one event to a loaded app (`spec/app-contract.md §6`, `append`): a batch of
    /// one, so everything [`append_batch`](Self::append_batch) says holds here.
    pub fn append(&mut self, slug: &str, event: Event) -> Result<Appended> {
        self.append_batch(slug, vec![event])
    }

    /// Append `changes` to a loaded app as one batch of this node's events, and apply the
    /// batch to the cache incrementally, in one transaction (`docs/plans/phase-1.md
    /// §2.3`; `spec/app-contract.md §6`, `append_batch`). A cache the apply cannot update
    /// is rebuilt from the log before this returns, and the stream hears `resync`.
    ///
    /// The one public write path: [`append`](Self::append), `pv.append`, `pv.delete` and
    /// `pv.batch` reach the log through here (`spec/lua-api.md §3.3`), and so does
    /// [`load_seed`](Self::load_seed). All or nothing — the log writer stages the batch
    /// and writes it once — with one `ts` and contiguous `seq`, as `§3.3` promises. An
    /// empty `changes` writes nothing.
    ///
    /// **Typed writes.** Every value that names a column `schema.sql` declares is checked
    /// and normalized first (`store::normalize`): digits for `BIGINT` and `DECIMAL`, a
    /// boolean for `BOOLEAN`, and the ISO spelling for `DATE`, `TIME` and `TIMESTAMPTZ`
    /// from whatever form was typed, with `ui.date_format` deciding whether `3/9` is
    /// March or September. A value that is not its type refuses the whole batch with
    /// [`Error::Value`] naming the column, before anything is written. Then every put is
    /// held against the schema's `NOT NULL` and `CHECK` constraints (`store::validate`),
    /// and a violation refuses the batch with [`Error::Constraint`] naming the index
    /// (`spec/data-api.md §2`, `spec/lua-api.md §3.3`).
    ///
    /// Once written, each line goes out on the app's stream ([`App::stream`]).
    pub fn append_batch(&mut self, slug: &str, events: Vec<Event>) -> Result<Appended> {
        self.drain()?;
        // A log that moved since the last request is read before this node writes after
        // it, so the new events take the next `seq` in a file that grew, rank after the
        // lines another computer delivered, and are not lost into a file a syncer
        // replaced (`spec/protocol.md §3.1`, `§10.5`).
        if self.catch_up_log(slug)? {
            self.announce_rematerialized(slug)?;
        }
        let mut changes = events;
        let order = self.date_order()?;
        let bound = crate::wire::ApiSettings::read(self).max_body;
        let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        for (index, change) in changes.iter_mut().enumerate() {
            if let (Some(serde_json::Value::Object(d)), Some(table)) =
                (change.d.as_mut(), app.store.schema().table(&change.tbl))
            {
                store::normalize::normalize_row(table, d, order).map_err(|refused| {
                    Error::Value {
                        app: slug.to_owned(),
                        tbl: change.tbl.clone(),
                        index,
                        column: refused.column,
                        problem: refused.problem,
                    }
                })?;
            }
        }
        store::validate(
            app.store.schema(),
            changes
                .iter()
                .map(|change| (change.tbl.as_str(), change.id.as_str(), change.d.as_ref())),
        )
        .map_err(|violation| Error::Constraint {
            app: slug.to_owned(),
            tbl: violation.tbl,
            index: violation.index,
            problem: violation.problem,
        })?;
        let dev = self.identity.id().as_str().to_owned();
        if changes.is_empty() {
            return Ok(Appended {
                ts: log::now(),
                seq: app.log.seq().saturating_add(1),
                lam: app.log.lam().saturating_add(1),
                dev,
                app: slug.to_owned(),
                events: changes,
                lines: Vec::new(),
            });
        }

        let mut ts = String::new();
        app.log.set_append_bound(bound);
        let written = app.log.batch(|batch| {
            ts = batch.ts().to_owned();
            for change in &changes {
                match &change.d {
                    Some(d) => batch.put(&change.tbl, &change.id, d)?,
                    None => batch.del(&change.tbl, &change.id)?,
                }
            }
            Ok(())
        });
        let lines = match written {
            Ok(lines) => lines,
            Err(error) => {
                // The append that found this node's own file replaced is the first to
                // know, when no request re-read the log first (`spec/protocol.md §3.1`).
                if let Some(reason) = app.log.newly_replaced() {
                    audit_replaced(&mut self.sys, slug, &reason)?;
                    self.flush()?;
                }
                return Err(error);
            }
        };
        let count = changes.len() as u64;
        let seq = app.log.seq().saturating_add(1).saturating_sub(count);
        let lam = app.log.lam().saturating_add(1).saturating_sub(count);
        // The batch is durable; now the cache, in one transaction. This is the mutation of
        // a derived table that `docs/plans/phase-1.md §2.3` describes, not a write to a
        // log — no code here touches one.
        let first = store::Rank {
            lam,
            ts: Some(ts.clone()),
            dev: dev.clone(),
            seq,
        };
        let applied = app.store.apply_batch(
            &first,
            changes
                .iter()
                .map(|change| (change.tbl.as_str(), change.id.as_str(), change.d.as_ref())),
        );
        let rebuilt = match applied {
            Ok(()) => false,
            Err(apply) => {
                // The log holds the batch and the tables no longer match it. Rebuild from
                // the log now, under the lock the caller already holds, so no read sees
                // the mismatch. A rebuild that fails too leaves the watermark stale for
                // the next read to try again, and is the error the caller gets — the
                // write itself is not in question.
                app.store
                    .restore(&store::cutoff_now())
                    .map_err(|rebuild| store::StoreError::Schema {
                        problem: format!(
                            "the incremental apply failed ({apply}) and the rebuild that \
                             followed failed too: {rebuild}"
                        ),
                    })
                    .map_err(boxed)?;
                true
            }
        };
        app.log.save_to(&mut self.state);
        app.store.save_to(&mut self.state);
        self.state.flush()?;

        // Durable now, so the stream may say so. No subscriber is not an error. A cache
        // that had to be rebuilt says `resync` — the tables changed underneath every
        // reader — rather than handing out lines the rebuild already reflects.
        if rebuilt {
            let _ = app.stream.send(StreamEvent::Resync {
                reason: "rematerialized",
                lam: app.log.lam(),
            });
        } else {
            for (offset, line) in lines.iter().enumerate() {
                let _ = app.stream.send(StreamEvent::Append {
                    lam: lam.saturating_add(offset as u64),
                    line: Bytes::from(line.clone()),
                });
            }
        }
        self.notify_append();
        Ok(Appended {
            ts,
            seq,
            lam,
            dev,
            app: slug.to_owned(),
            events: changes,
            lines,
        })
    }

    /// Open an app this program owns and no folder holds — embedded mode
    /// (`spec/app-contract.md §2.3`, `§6`). `schema` is the text `schema.sql` would carry,
    /// or empty for the log as a document store (`§4.5`). The app gets what a folder's
    /// gets and nothing more: its log under `data/<slug>/`, its cache through the
    /// three-tier restore, and its stream ([`subscribe`](Self::subscribe)); no mount, no
    /// Lua host, and no `sys_app` row, since the index is of folders
    /// (`spec/data-dictionary.md §3.4`). Call it at every start, after
    /// [`open`](Self::open). A second call for the same slug reopens it, as a folder's
    /// reload does, and a changed `schema` rematerializes the cache.
    ///
    /// Refused ([`Error::AppRefused`]) for a slug that is reserved or malformed
    /// (`spec/protocol.md §1.1`) and for one a folder already holds
    /// (`spec/app-contract.md §3.1`).
    pub fn open_app(&mut self, slug: &str, schema: &str) -> Result<()> {
        let refused = |reason: String| Error::AppRefused {
            slug: slug.to_owned(),
            reason,
        };
        if manifest::is_reserved(slug) {
            return Err(refused(
                "a reserved slug (spec/protocol.md §1.1)".to_owned(),
            ));
        }
        if !manifest::is_valid_slug(slug) {
            return Err(refused(
                "not a slug — ^[a-z][a-z0-9-]{1,30}$ (spec/protocol.md §1.1)".to_owned(),
            ));
        }
        if let Some(dir) = self.apps.get(slug).and_then(|app| app.dir.as_deref()) {
            return Err(refused(format!(
                "already loaded from the folder {} (spec/app-contract.md §3.1)",
                dir.display()
            )));
        }
        let schema = Schema::parse(schema).map_err(boxed)?;
        // A Tier 3 app's manifest, as `privatium new --tier rust` would write it, so the
        // `App` an embedder opens answers `manifest()` like any other.
        let text = format!(
            "[app]\nslug = {slug:?}\ntitle = {slug:?}\nversion = \"0.0.0\"\napi = {SUPPORTED_API}\n\
             tier = \"rust\"\n"
        );
        let manifest = Manifest::parse(&text).map_err(|error| refused(error.to_string()))?;
        let manifest_hash = manifest::manifest_hash(&text);

        // A reopen: the old store is dropped and a fresh one opened, as `load_apps` does.
        self.apps.remove(slug);
        let (log, store) = self.materialize(slug, schema, &store::cutoff_now())?;
        self.apps.insert(
            slug.to_owned(),
            App {
                manifest,
                manifest_hash,
                dir: None,
                source: Source::Local,
                mount: None,
                csp: Csp::for_app(None, &Permissions::default()),
                warnings: Vec::new(),
                log,
                store,
                lua: None,
                fingerprint: Fingerprint::default(),
                reload_error: None,
                stream: broadcast::channel(STREAM_CAPACITY).0,
                unfired: Vec::new(),
            },
        );
        self.flush()
    }

    /// The app's live stream (`spec/app-contract.md §6`, `subscribe`): every event this
    /// node appends to `slug` from now on, as its log line with its `lam`, and a notice
    /// when the cache was rebuilt underneath a reader ([`StreamEvent`]). Subscribe
    /// before the query whose rows the events should follow and nothing appended in
    /// between is missed; a receiver more than [`STREAM_CAPACITY`] events behind is told
    /// so by the channel and re-queries. The data API's `/api/stream` is one such
    /// subscriber (`spec/data-api.md §3`).
    pub fn subscribe(&self, slug: &str) -> Result<broadcast::Receiver<StreamEvent>> {
        self.apps
            .get(slug)
            .map(|app| app.stream.subscribe())
            .ok_or_else(|| Error::AppNotLoaded {
                slug: slug.to_owned(),
            })
    }

    /// One `sys_setting` value, as the JSON text `§3.6` stores, if the key is set.
    pub fn setting_value(&self, key: &str) -> Result<Option<String>> {
        match self.store.conn().query_row(
            &format!("SELECT value FROM {} WHERE id = ?", sys::SETTING),
            rusqlite::params![key],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(value) => Ok(value),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(boxed(StoreError::Sql(error))),
        }
    }

    /// `lua.limit_exceeded` (`spec/lua-api.md §5`, `spec/data-dictionary.md §3.10`): a Tier 1
    /// request of `slug` exceeded a `[lua]` limit. `detail` is a JSON object naming the
    /// route, the limit and what was measured.
    pub fn audit_lua_limit(&mut self, slug: &str, detail: &str) -> Result<()> {
        let at = log::now();
        self.sys.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(&at, sys::KIND_LUA_LIMIT_EXCEEDED, Some(slug), detail),
        )?;
        Ok(())
    }

    /// Bring a loaded app up to date with its folder and its log, per request — the
    /// `echo >>` reload of `apps/hello/README.md`, and the edit loop of `spec/cli.md §3`
    /// and `spec/lua-api.md §7`: an edited `app.lua`, `lib/`, `app.toml` or `schema.sql`
    /// reloads the app in place through `§8`'s steps with its routes re-registered and,
    /// for a new schema, the cache rematerialized; an edited template is recompiled; a
    /// log that grew is applied. No restart, ever.
    ///
    /// A stat decides; only a change pays. A reload that fails — a syntax error just
    /// saved — leaves the app as last loaded, records the reason in `sys_app.last_error`,
    /// and is [`Error::AppReloadFailed`] on this and every later request until an edit
    /// loads again: the error is what the author is shown, not the code from before it.
    /// Returns whether the cache was rebuilt.
    pub fn refresh_app(&mut self, slug: &str) -> Result<bool> {
        self.drain()?;
        let code_changed = {
            let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
                slug: slug.to_owned(),
            })?;
            let now = Fingerprint::take(app.dir.as_deref());
            let changed = now != app.fingerprint;
            app.fingerprint = now;
            changed
        };
        let mut rebuilt = false;
        if code_changed {
            match self.reload_app(slug)? {
                Ok(schema_changed) => rebuilt = schema_changed,
                Err(reason) => {
                    if let Some(app) = self.apps.get_mut(slug) {
                        app.reload_error = Some(ReloadError::Code(reason));
                    }
                }
            }
        } else if let Some(outcome) = self
            .apps
            .get(slug)
            .and_then(|app| app.lua.as_ref())
            .filter(|host| host.views_changed())
            .map(|host| host.reload_views())
        {
            match outcome {
                Ok(()) => {
                    let fixed = self.apps.get_mut(slug).is_some_and(|app| {
                        let was_views = matches!(app.reload_error, Some(ReloadError::Views(_)));
                        if was_views {
                            app.reload_error = None;
                        }
                        was_views
                    });
                    if fixed {
                        self.record_reload_ok(slug)?;
                    }
                }
                Err(reason) => {
                    if let Some(app) = self.apps.get_mut(slug) {
                        app.reload_error = Some(ReloadError::Views(reason.clone()));
                    }
                    self.record_reload_failure(slug, reason)?;
                }
            }
        }

        let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        if let Some(error) = &app.reload_error {
            return Err(Error::AppReloadFailed {
                slug: slug.to_owned(),
                reason: error.reason().to_owned(),
            });
        }
        rebuilt |= self.catch_up_log(slug)?;
        if rebuilt {
            self.announce_rematerialized(slug)?;
        }
        Ok(rebuilt)
    }

    /// Rebuild the cache when the log moved behind the tables — a line appended by hand,
    /// a copy restored, a file another program copied in (`spec/protocol.md §10.5`).
    /// The counters follow the log first (`§4.1`, `§4.3`): the next event this node
    /// writes takes the next `seq` in its own file and a `lam` past everything the file
    /// now holds. Returns whether it rebuilt. A stat when nothing moved.
    fn catch_up_log(&mut self, slug: &str) -> Result<bool> {
        let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        if !app.store.is_stale().map_err(boxed)? {
            return Ok(false);
        }
        let recovered = match rescan_over_unfinished(&mut self.sys, slug, &mut app.log) {
            Ok(recovered) => recovered,
            Err(error) => {
                // A replaced file that cannot be read to its end is still reported.
                if let Some(reason) = app.log.newly_replaced() {
                    audit_replaced(&mut self.sys, slug, &reason)?;
                    self.flush()?;
                }
                return Err(error);
            }
        };
        audit_recovery(&mut self.sys, slug, &recovered)?;
        let previous = app.store.restore_record().cloned();
        app.store.refresh(&store::cutoff_now()).map_err(boxed)?;
        if let Some(restored) = app.store.restored().cloned() {
            audit_restore(&mut self.sys, slug, &restored, previous.as_ref(), false)?;
            note_health(&self.store, &app.store, slug)?;
        }
        self.flush()?;
        Ok(true)
    }

    /// The tables changed underneath every reader (`docs/plans/phase-1.md §8`, R5): a
    /// hand-appended line, a restore, a new `schema.sql`. The stream says so.
    fn announce_rematerialized(&self, slug: &str) -> Result<()> {
        let app = self.apps.get(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        let _ = app.stream.send(StreamEvent::Resync {
            reason: "rematerialized",
            lam: app.log.lam(),
        });
        Ok(())
    }

    /// A template edit that did not compile: `sys_app.last_error` says so, and the audit
    /// once (`spec/data-dictionary.md §3.4`), exactly as a load failure would.
    fn record_reload_failure(&mut self, slug: &str, reason: String) -> Result<()> {
        let existing = self.read_app_row(slug)?;
        let source = self.apps.get(slug).map_or(Source::Local, |app| app.source);
        if let Some(row) = &existing {
            let updated = sys::AppRow {
                last_error: Some(reason.clone()),
                updated_at: Some(log::now()),
                ..row.clone()
            };
            self.upsert_app_row(slug, &updated, Some(row))?;
        }
        let failure = LoadFailure {
            folder: slug.to_owned(),
            source,
            stage: Stage::Tier,
            reason,
        };
        self.audit_load_failed(&failure, existing.as_ref())?;
        self.flush()
    }

    /// The template edit that compiled again: the row's `last_error` is cleared.
    fn record_reload_ok(&mut self, slug: &str) -> Result<()> {
        if let Some(row) = self.read_app_row(slug)?
            && row.last_error.is_some()
        {
            let updated = sys::AppRow {
                last_error: None,
                updated_at: Some(log::now()),
                ..row.clone()
            };
            self.upsert_app_row(slug, &updated, Some(&row))?;
            self.flush()?;
        }
        Ok(())
    }

    /// Reload an app whose code files changed: `§8` again from "parse app.toml" through
    /// "compute CSP" — `prepare`, which is also what compiles `views/` and loads
    /// `app.lua` into a fresh pool with its routes — then the swap. The log is never
    /// reopened; the cache is reopened and rematerialized only when `schema.sql`'s hash
    /// moved (`spec/app-contract.md §4.5`). A request in flight holds the old host and
    /// finishes on it (`docs/plans/phase-1.md §8`, R3).
    ///
    /// The outer `Err` is the node's own trouble. The inner `Err` is the app's: nothing
    /// is swapped, the row carries `last_error`, the audit says so once.
    fn reload_app(&mut self, slug: &str) -> Result<std::result::Result<bool, String>> {
        let (dir, source, old_hash) = {
            let app = self.apps.get(slug).ok_or_else(|| Error::AppNotLoaded {
                slug: slug.to_owned(),
            })?;
            let Some(dir) = app.dir.clone() else {
                // An embedder's app has no folder to reload from (`open_app`), and its
                // fingerprint is empty, so this is not reached; said anyway.
                return Ok(Ok(false));
            };
            (dir, app.source, app.store.schema().hash.clone())
        };
        let candidate = Candidate {
            folder: slug.to_owned(),
            dir,
            source,
        };
        let existing = self.read_app_row(slug)?;
        let now = log::now();
        let prepared = match self.prepare(&candidate) {
            Ok(prepared) => prepared,
            Err(refused) => {
                let failure = LoadFailure {
                    folder: slug.to_owned(),
                    source,
                    stage: refused.stage,
                    reason: refused.reason,
                };
                let row = app_row(
                    &candidate,
                    refused.manifest.as_ref(),
                    None,
                    refused.manifest_hash,
                    existing.as_ref(),
                    Some(&failure.reason),
                    &now,
                );
                self.upsert_app_row(slug, &row, existing.as_ref())?;
                self.audit_load_failed(&failure, existing.as_ref())?;
                self.flush()?;
                return Ok(Err(failure.reason));
            }
        };

        let schema_changed = prepared.schema.hash != old_hash;
        let store = if schema_changed {
            Some(self.open_store(slug, prepared.schema.clone(), &store::cutoff_now())?)
        } else {
            None
        };
        let row = app_row(
            &candidate,
            Some(&prepared.manifest),
            Some(&prepared.schema.hash),
            Some(prepared.manifest_hash.clone()),
            existing.as_ref(),
            None,
            &now,
        );
        self.upsert_app_row(slug, &row, existing.as_ref())?;

        let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        app.manifest = prepared.manifest;
        app.manifest_hash = prepared.manifest_hash;
        app.mount = prepared.mount;
        app.csp = prepared.csp;
        app.warnings = prepared.warnings;
        let mut lua = prepared.lua;
        if let (Some(new), Some(old)) = (lua.as_mut().and_then(Arc::get_mut), &app.lua) {
            new.take_turns_with(old);
        }
        app.lua = lua;
        if let Some(store) = store {
            app.store = store;
        }
        app.reload_error = None;
        app.reload_error = None;
        self.flush()?;
        Ok(Ok(schema_changed))
    }

    /// Delete every record `slug` holds, on the owner's explicit say-so
    /// (`spec/protocol.md §4.6`).
    ///
    /// One tombstone per record, appended through this node's own log by
    /// [`append_batch`](Self::append_batch), so the deletion reaches every paired node
    /// and device as any other event does. No file is removed and no line is changed
    /// (`§3.1`): the earlier events stay in the log files until the owner deletes the
    /// data folder. A record on a device that has not synced since is not known here and
    /// is not deleted.
    ///
    /// The tombstones are written in batches small enough for a peer's request body
    /// (`§10.2`). A failure part-way leaves the batches already written in place, and
    /// calling this again deletes the rest.
    pub fn clear_app(&mut self, slug: &str) -> Result<Cleared> {
        let records = self.live_records(slug)?;
        let bound = crate::wire::ApiSettings::read(self).max_body;
        let total = records.len();
        let mut appended = Vec::new();
        let mut chunk: Vec<Event> = Vec::new();
        let mut bytes = 0usize;
        for (tbl, id) in records {
            let line = TOMBSTONE_ENVELOPE_BYTES
                .saturating_add(slug.len())
                .saturating_add(json_string_bytes(&tbl))
                .saturating_add(json_string_bytes(&id));
            if !chunk.is_empty() && bytes.saturating_add(line) > bound {
                appended.push(self.append_batch(slug, std::mem::take(&mut chunk))?);
                bytes = 0;
            }
            bytes = bytes.saturating_add(line);
            chunk.push(Event::del(tbl, id));
        }
        if !chunk.is_empty() {
            appended.push(self.append_batch(slug, chunk)?);
        }
        Ok(Cleared {
            slug: slug.to_owned(),
            records: total,
            appended,
        })
    }

    /// Move the unfinished line at the end of this node's own log file for `slug` into a
    /// file beside it, and take writes again, on the owner's confirmed say-so
    /// (`spec/protocol.md §3.1`, `§4.1`). `slug` is a loaded app, or `_sys` for the
    /// node's own records.
    ///
    /// Only the bytes after the file's last newline move, into a file named
    /// `<device-id>.jsonl.<UTC time>.incomplete` that no reader takes for part of the log
    /// (`§3.2`). Every whole line stays as it was. The log is then read again, what that
    /// scan found is audited as at open, and the tables are brought up to date.
    ///
    /// Returns `None`, changing nothing, when the file ends on a line boundary.
    pub fn set_aside_unfinished_line(&mut self, slug: &str) -> Result<Option<log::SetAside>> {
        let cutoff = store::cutoff_now();
        if slug == sys::SLUG {
            let Some(done) = self.sys.set_aside_unfinished_line()? else {
                return Ok(None);
            };
            // Rows the node kept while `_sys` was held and the line was still there.
            self.sys.write_kept_rows()?;
            audit_recovery(&mut self.sys, slug, &done.recovered)?;
            self.refresh_sys(&cutoff)?;
            return Ok(Some(done));
        }
        let app = self.apps.get_mut(slug).ok_or_else(|| Error::AppNotLoaded {
            slug: slug.to_owned(),
        })?;
        let Some(done) = app.log.set_aside_unfinished_line()? else {
            return Ok(None);
        };
        app.log.write_kept_rows()?;
        audit_recovery(&mut self.sys, slug, &done.recovered)?;
        // The file is shorter than the tables recorded, so they are rebuilt from it.
        if self.catch_up_log(slug)? {
            self.announce_rematerialized(slug)?;
        }
        self.flush()?;
        Ok(Some(done))
    }

    /// Whether [`Node::backup_app_files`] has something to list for `slug`: the app is
    /// loaded, or it is an app's name and `data/<slug>/` exists. The second case is an
    /// app that failed to load, whose files are all still there.
    pub(crate) fn can_back_up(&self, slug: &str) -> bool {
        manifest::is_valid_slug(slug)
            && !manifest::is_reserved(slug)
            && (self.apps.contains_key(slug) || self.paths.data_dir().join(slug).is_dir())
    }

    /// List the files of the app's `data/` folder for a **Backup data** zip file: every
    /// file under it, named `<slug>/<path below that folder>`, so the zip file unzips to a
    /// folder named after the app, the layout `privatium restore` reads
    /// (`spec/cli.md §7`). Each file is listed with its length now, and only that many
    /// bytes go into the zip file, so a log that grows afterwards is still read as it was
    /// here. Nothing is read but the folder listings; [`BackupFiles::into_zip`] reads the
    /// files and needs no lock.
    ///
    /// A folder that cannot be listed is [`Error::BackupUnreadable`], and an entry that is
    /// neither a file nor a folder, such as a symbolic link, is [`Error::BackupNotAFile`];
    /// each names the path. An app that has no folder in `data/` yet has nothing to save,
    /// and its zip file is empty.
    ///
    /// The list is made from the files alone, so it is also made for an app that failed
    /// to load, which is when a copy matters most. [`Error::AppNotLoaded`] is the answer
    /// for a name that is not an app's, and for an app that is not loaded and has no
    /// `data/` folder.
    pub fn backup_app_files(&self, slug: &str) -> Result<BackupFiles> {
        if !self.can_back_up(slug) {
            return Err(Error::AppNotLoaded {
                slug: slug.to_owned(),
            });
        }
        let data_dir = self.paths.data_dir().join(slug);
        let mut files = Vec::new();
        fn collect(
            dir: &std::path::Path,
            prefix: &str,
            files: &mut Vec<crate::zip::FileEntry>,
        ) -> Result<()> {
            let unreadable = |path: &std::path::Path| {
                let path = path.to_path_buf();
                move |source| Error::BackupUnreadable { path, source }
            };
            for entry in std::fs::read_dir(dir).map_err(unreadable(dir))? {
                let entry = entry.map_err(unreadable(dir))?;
                let path = entry.path();
                let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
                // The type is the entry's own, so a link is seen as a link and is never
                // followed out of the app's folder.
                let kind = entry.file_type().map_err(unreadable(&path))?;
                if kind.is_file() {
                    let size = entry.metadata().map_err(unreadable(&path))?.len();
                    files.push(crate::zip::FileEntry { name, path, size });
                } else if kind.is_dir() {
                    collect(&path, &name, files)?;
                } else {
                    return Err(Error::BackupNotAFile { path });
                }
            }
            Ok(())
        }
        match std::fs::symlink_metadata(&data_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => collect(&data_dir, slug, &mut files)?,
        }
        Ok(BackupFiles {
            folder: data_dir,
            files,
        })
    }

    /// One folder through `§8`, writing its row and its audit as it goes.
    fn load_one(&mut self, candidate: &Candidate, cutoff: &str) -> Result<Outcome> {
        // Taken before anything is read, so an edit that lands while the app loads is
        // seen by the next request rather than missed.
        let fingerprint = Fingerprint::take(Some(&candidate.dir));
        // The row is keyed by the folder name (`spec/app-contract.md §3.1`: the slug
        // equals the folder). A folder that could never be a slug has no row to carry
        // `last_error`; it gets the audit alone.
        let keyable =
            manifest::is_valid_slug(&candidate.folder) && !manifest::is_reserved(&candidate.folder);
        let existing = if keyable {
            self.read_app_row(&candidate.folder)?
        } else {
            None
        };
        let now = log::now();

        let prepared = match self.prepare(candidate) {
            Ok(prepared) => prepared,
            Err(refused) => {
                let failure = LoadFailure {
                    folder: candidate.folder.clone(),
                    source: candidate.source,
                    stage: refused.stage,
                    reason: refused.reason,
                };
                if keyable {
                    let row = app_row(
                        candidate,
                        refused.manifest.as_ref(),
                        None,
                        refused.manifest_hash,
                        existing.as_ref(),
                        Some(&failure.reason),
                        &now,
                    );
                    self.upsert_app_row(&candidate.folder, &row, existing.as_ref())?;
                }
                self.audit_load_failed(&failure, existing.as_ref())?;
                return Ok(Outcome::Refused(failure));
            }
        };

        // `§8`: upsert sys_app, then materialize.
        let row = app_row(
            candidate,
            Some(&prepared.manifest),
            Some(&prepared.schema.hash),
            Some(prepared.manifest_hash.clone()),
            existing.as_ref(),
            None,
            &now,
        );
        self.upsert_app_row(&candidate.folder, &row, existing.as_ref())?;
        if !row.enabled {
            return Ok(Outcome::Disabled);
        }

        match self.materialize(&prepared.manifest.app.slug, prepared.schema.clone(), cutoff) {
            Ok((log, store)) => Ok(Outcome::Loaded(Box::new(App {
                manifest: prepared.manifest,
                manifest_hash: prepared.manifest_hash,
                dir: Some(candidate.dir.clone()),
                source: candidate.source,
                mount: prepared.mount,
                csp: prepared.csp,
                warnings: prepared.warnings,
                log,
                store,
                lua: prepared.lua,
                fingerprint,
                reload_error: None,
                stream: broadcast::channel(STREAM_CAPACITY).0,
                unfired: Vec::new(),
            }))),
            Err(error) => {
                let failure = LoadFailure {
                    folder: candidate.folder.clone(),
                    source: candidate.source,
                    stage: Stage::Materialize,
                    reason: error.to_string(),
                };
                let failed = sys::AppRow {
                    last_error: Some(failure.reason.clone()),
                    ..row.clone()
                };
                self.upsert_app_row(&candidate.folder, &failed, Some(&row))?;
                self.audit_load_failed(&failure, existing.as_ref())?;
                Ok(Outcome::Refused(failure))
            }
        }
    }

    /// `§8` from "parse app.toml" through "compute CSP", touching no log and no cache.
    fn prepare(&self, candidate: &Candidate) -> std::result::Result<Prepared, Box<Refused>> {
        let refused = |stage: Stage, reason: String| {
            Box::new(Refused {
                stage,
                reason,
                manifest: None,
                manifest_hash: None,
            })
        };

        let path = candidate.dir.join(MANIFEST_FILE);
        let text = match folder::read_to_string(&candidate.dir, &path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(refused(
                    Stage::Parse,
                    format!(
                        "{MANIFEST_FILE}: not found — an app is a folder containing one \
                         (spec/app-contract.md §3)"
                    ),
                ));
            }
            Err(error) => {
                return Err(refused(Stage::Parse, format!("{MANIFEST_FILE}: {error}")));
            }
        };
        let manifest_hash = manifest::manifest_hash(&text);
        let manifest = Manifest::parse(&text).map_err(|error| {
            Box::new(Refused {
                manifest_hash: Some(manifest_hash.clone()),
                ..*refused(Stage::Parse, error.to_string())
            })
        })?;
        let refused_with = |stage: Stage, reason: String| {
            Box::new(Refused {
                stage,
                reason,
                manifest: Some(manifest.clone()),
                manifest_hash: Some(manifest_hash.clone()),
            })
        };

        manifest
            .validate(&candidate.folder, self.config.node.mode)
            .map_err(|error| refused_with(Stage::Validate, error.to_string()))?;

        // Tier check: the file first; `app.lua` is loaded below, once the schema and the
        // mount it needs are known.
        if let Some(file) = manifest.app.tier.required_file()
            && !candidate.dir.join(file).is_file()
        {
            let error = ManifestError::TierFileMissing {
                tier: manifest.app.tier,
                file,
            };
            return Err(refused_with(Stage::Tier, error.to_string()));
        }
        // `§3`: a script or stylesheet the frame would load on every page must exist, or
        // every page of the app would carry a request that fails. Refused here, loud,
        // rather than discovered as a missing file in the browser.
        manifest
            .ui
            .check_files(&candidate.dir)
            .map_err(|error| refused_with(Stage::Validate, error.to_string()))?;

        let schema =
            read_schema(&candidate.dir).map_err(|reason| refused_with(Stage::Schema, reason))?;

        let slug = &manifest.app.slug;
        let mount = match (manifest.app.tier, self.config.node.mode) {
            (Tier::Rust, _) => None,
            (_, Mode::Host) => Some(format!("/a/{slug}/")),
            (_, Mode::Solo) => {
                (self.config.node.app.as_deref() == Some(slug.as_str())).then(|| "/".to_owned())
            }
        };
        let csp = Csp::for_app(mount.as_deref(), &manifest.permissions);

        let mut warnings: Vec<Warning> = manifest
            .permissions
            .widenings()
            .into_iter()
            .map(|widening| Warning::Permission {
                slug: slug.clone(),
                widening,
            })
            .collect();
        if manifest.nav.advertise && slug.len() > MAX_ADVERTISED_SLUG {
            warnings.push(Warning::SlugTooLongToAdvertise { slug: slug.clone() });
        }
        // Each link out of the folder is named once here; every read and serve path
        // refuses the file on its own as well, since the folder can change after load.
        for file in folder::links_outside(&candidate.dir) {
            warnings.push(Warning::LinkOutsideApp {
                slug: slug.clone(),
                file,
            });
        }
        // An icon the set lacks is drawn as the fallback glyph, so the app loads and the
        // owner is told — for the launcher's icon and for each menu item's alike.
        for icon in std::iter::once(&manifest.app.icon)
            .chain(manifest.ui.menu.iter().map(|item| &item.icon))
            .flatten()
        {
            if !crate::icons::exists(icon) {
                warnings.push(Warning::UnknownIcon {
                    slug: slug.clone(),
                    icon: icon.clone(),
                });
            }
        }
        // `§8`, tier 1: load `app.lua` in a sandboxed VM and register its routes — in
        // every VM of the pool, identically (`docs/plans/phase-1.md §2.4`). A load that
        // fails is refused here, before any log or cache is touched.
        let lua = if manifest.app.tier == Tier::Lua {
            let host = Host::build(
                slug,
                &candidate.dir,
                mount.as_deref(),
                schema.clone(),
                &self.config.lua,
            )
            .map_err(|reason| refused_with(Stage::Tier, reason))?;
            Some(Arc::new(host))
        } else {
            None
        };

        // `§9.1`: the solo app owns `/`, so a route named after a framework prefix is
        // unreachable — a top-level entry of a Tier 2 app's `web/`, or a pattern a Tier 1
        // app registered. Named here, once, rather than discovered by a 404.
        if mount.as_deref() == Some("/") {
            let shadowed: Vec<String> = match &lua {
                Some(host) => host
                    .routes()
                    .iter()
                    .map(|route| route.pattern.clone())
                    .filter(|pattern| crate::wire::router::shadowing_prefix(pattern).is_some())
                    .collect(),
                None => shadowed_web_routes(&candidate.dir.join("web")),
            };
            for route in shadowed {
                let prefix = crate::wire::router::shadowing_prefix(&route).unwrap_or_default();
                warnings.push(Warning::RouteShadowed {
                    slug: slug.clone(),
                    route,
                    prefix,
                });
            }
        }

        // `spec/app-contract.md §5`: a Tier 2 document the chrome would go into needs its
        // three anchors. Checked at load, once per HTML file, so the owner reads why a bar
        // is missing instead of wondering; the serve path serves such a file untouched.
        if manifest.app.tier == Tier::Web && manifest.ui.chrome == manifest::Chrome::Standard {
            for (file, anchor) in documents_without_anchors(&candidate.dir) {
                warnings.push(Warning::ChromeAnchorMissing {
                    slug: slug.clone(),
                    file,
                    anchor,
                });
            }
        }

        Ok(Prepared {
            manifest,
            manifest_hash,
            schema,
            mount,
            csp,
            warnings,
            lua,
        })
    }

    /// `§8`'s "materialize from data/<slug>/": the log, the three-tier restore, the
    /// health row — exactly what `Node::open` does for `_sys`, per app, for a folder's
    /// app and for an embedder's ([`open_app`](Self::open_app)) alike.
    fn materialize(&mut self, slug: &str, schema: Schema, cutoff: &str) -> Result<(AppLog, Store)> {
        for dir in [self.paths.app_log_dir(slug), self.paths.app_snap_dir(slug)] {
            crate::config::create_private_dir_all(&dir).map_err(io_at(&dir))?;
        }

        let recorded = self.state.get(slug).is_some();
        let unconfirmed = self
            .state
            .get(slug)
            .is_some_and(|record| record.unconfirmed);
        let (mut log, recovered) = AppLog::open(
            &self.paths,
            slug,
            self.identity.id(),
            Durability::Sync,
            &self.state,
        )?;
        // A log a peer showed to differ stays closed however often it is loaded, and one
        // whose own head is in doubt waits for a pass (`spec/protocol.md §4.1`, `§10.2`).
        // A diverged log that was waiting for a pass still waits for one at the next start.
        if self.diverged.contains(slug) {
            log.diverge(0);
            if unconfirmed {
                log.hold_until_confirmed();
            }
        } else if self.must_confirm(&recovered, recorded, unconfirmed)? {
            log.hold_until_confirmed();
        }
        crate::log::report_own_head(slug, &recovered, log.hold().is_some());
        audit_recovery(&mut self.sys, slug, &recovered)?;
        log.save_to(&mut self.state);
        let store = self.open_store(slug, schema, cutoff)?;
        Ok((log, store))
    }

    /// Open `cache/<slug>.sqlite` for `schema` and bring it up to date through the
    /// three-tier restore, with its audit and health row — at load, and again when
    /// `schema.sql` changes under a running app.
    fn open_store(&mut self, slug: &str, schema: Schema, cutoff: &str) -> Result<Store> {
        let previous = self
            .state
            .get(slug)
            .and_then(|record| record.materialized.restore.clone());
        let mut store = Store::open_with(&self.paths, slug, schema).map_err(boxed)?;
        store.leave_out_unreadable_except(self.identity.id().as_str());
        if let Some(record) = self.state.get(slug) {
            store.restore_watermark(record.materialized.clone());
        }
        store.refresh(cutoff).map_err(boxed)?;
        if let Some(restored) = store.restored().cloned() {
            audit_restore(&mut self.sys, slug, &restored, previous.as_ref(), false)?;
        }
        note_health(&self.store, &store, slug)?;
        store.save_to(&mut self.state);
        Ok(store)
    }

    /// Append the `sys_app` row if it says anything the current row does not, plus
    /// `app.installed` the first time the app loads cleanly. Returns whether it wrote.
    fn upsert_app_row(
        &mut self,
        slug: &str,
        row: &sys::AppRow,
        existing: Option<&sys::AppRow>,
    ) -> Result<bool> {
        if existing.is_some_and(|current| current.same_facts(row)) {
            return Ok(false);
        }
        let installed = row.installed_at.is_some()
            && existing.is_none_or(|current| current.installed_at.is_none());
        let at = log::now();
        let detail = serde_json::to_string(&serde_json::json!({
            "slug": slug,
            "source": row.source,
            "tier": row.tier,
            "version": row.version,
        }))?;
        let mut rows = vec![crate::log::Kept::put(sys::APP, slug, row)?];
        if installed {
            rows.push(crate::log::Kept::put(
                sys::AUDIT,
                &new_ulid(),
                &sys::AuditRow::info(&at, sys::KIND_APP_INSTALLED, Some(slug), &detail),
            )?);
        }
        let written = self.sys.write_when_open(rows);
        // No row while `_sys` takes no append (`spec/protocol.md §4.1`); the next load
        // after the owner sets the line aside writes it.
        unless_sys_closed(&self.sys, written.map(|()| true))
    }

    /// `app.load_failed`, bounded to transitions like `audit_restore`: written when the
    /// reason differs from the last one recorded — the row's `last_error` where the folder
    /// has a row, the newest audit for that subject where it cannot. A broken folder is
    /// loud once, not once per start.
    fn audit_load_failed(
        &mut self,
        failure: &LoadFailure,
        existing: Option<&sys::AppRow>,
    ) -> Result<bool> {
        let previous = match existing {
            Some(row) => row.last_error.clone(),
            None => self.last_load_failure_reason(&failure.folder)?,
        };
        if previous.as_deref() == Some(failure.reason.as_str()) {
            return Ok(false);
        }
        // The folder name and the root's kind, never a path: `sys_audit` replicates.
        let detail = serde_json::to_string(&serde_json::json!({
            "folder": failure.folder,
            "source": failure.source.as_str(),
            "stage": failure.stage.as_str(),
            "reason": failure.reason,
        }))?;
        let at = log::now();
        let written = self.sys.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(
                &at,
                sys::KIND_APP_LOAD_FAILED,
                Some(&failure.folder),
                &detail,
            ),
        );
        unless_sys_closed(&self.sys, written.map(|_| true))
    }

    /// `§3.4`: a folder that is gone leaves its row, with `last_error = "folder missing"`.
    /// Returns whether the row changed.
    fn mark_folder_missing(&mut self, slug: &str) -> Result<bool> {
        let Some(existing) = self.read_app_row(slug)? else {
            return Ok(false);
        };
        if existing.last_error.as_deref() == Some(sys::FOLDER_MISSING) {
            return Ok(false);
        }
        let row = sys::AppRow {
            last_error: Some(sys::FOLDER_MISSING.to_owned()),
            updated_at: Some(log::now()),
            ..existing.clone()
        };
        self.upsert_app_row(slug, &row, Some(&existing))
    }

    /// The current `sys.sys_app` row, read back in the shape the writer uses so the two
    /// can be compared.
    fn read_app_row(&self, slug: &str) -> Result<Option<sys::AppRow>> {
        let sql = format!(
            "SELECT title, version, api, tier, icon, source, enabled, nav_order,
                    installed_at, updated_at,
                    schema_hash, manifest_hash, advertise, permissions, last_error
             FROM {} WHERE id = ?",
            sys::APP,
        );
        let row = self
            .store
            .conn()
            .query_row(&sql, rusqlite::params![slug], |row| {
                Ok(sys::AppRow {
                    title: row.get(0)?,
                    version: row.get(1)?,
                    api: row.get(2)?,
                    tier: row.get(3)?,
                    icon: row.get(4)?,
                    source: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    enabled: row.get::<_, Option<bool>>(6)?.unwrap_or(true),
                    nav_order: row.get(7)?,
                    installed_at: row.get(8)?,
                    updated_at: row.get(9)?,
                    schema_hash: row.get(10)?,
                    manifest_hash: row.get(11)?,
                    advertise: row.get(12)?,
                    permissions: row.get(13)?,
                    last_error: row.get(14)?,
                })
            });
        match row {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(boxed(StoreError::Sql(error))),
        }
    }

    /// Every slug in `sys.sys_app`.
    fn indexed_slugs(&self) -> Result<Vec<String>> {
        let sql = format!("SELECT id FROM {} ORDER BY id", sys::APP);
        let mut statement = self
            .store
            .conn()
            .prepare(&sql)
            .map_err(|error| boxed(StoreError::Sql(error)))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| boxed(StoreError::Sql(error)))?;
        let mut slugs = Vec::new();
        for row in rows {
            slugs.push(row.map_err(|error| boxed(StoreError::Sql(error)))?);
        }
        Ok(slugs)
    }

    /// The reason in the newest `app.load_failed` audit row about `folder`, if any.
    fn last_load_failure_reason(&self, folder: &str) -> Result<Option<String>> {
        let sql = format!(
            "SELECT detail FROM {} WHERE kind = ? AND subject = ?
             ORDER BY \"at\" DESC, id DESC LIMIT 1",
            sys::AUDIT
        );
        let detail: Option<String> = match self.store.conn().query_row(
            &sql,
            rusqlite::params![sys::KIND_APP_LOAD_FAILED, folder],
            |row| row.get(0),
        ) {
            Ok(detail) => detail,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(error) => return Err(boxed(StoreError::Sql(error))),
        };
        Ok(detail
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value.get("reason")?.as_str().map(str::to_owned)))
    }
}

/// The `sys_app` row for a folder, from whatever was learned about it.
///
/// `installed_at` is when the app first loaded cleanly, carried forward from the existing
/// row; a folder that has never loaded has none. `enabled` is the owner's and is carried
/// forward too (`§3.4`: uninstalling is an explicit owner action).
fn app_row(
    candidate: &Candidate,
    manifest: Option<&Manifest>,
    schema_hash: Option<&str>,
    manifest_hash: Option<String>,
    existing: Option<&sys::AppRow>,
    last_error: Option<&str>,
    now: &str,
) -> sys::AppRow {
    let installed_at = existing
        .and_then(|row| row.installed_at.clone())
        .or_else(|| last_error.is_none().then(|| now.to_owned()));
    sys::AppRow {
        title: manifest.map(|m| m.app.title.clone()),
        version: manifest.map(|m| m.app.version.clone()),
        api: manifest.and_then(|m| i32::try_from(m.app.api).ok()),
        tier: manifest.map(|m| m.app.tier.as_str().to_owned()),
        icon: manifest.and_then(|m| m.app.icon.clone()),
        source: candidate.source.as_str().to_owned(),
        enabled: existing.is_none_or(|row| row.enabled),
        nav_order: manifest.and_then(|m| m.nav.order),
        installed_at,
        updated_at: Some(now.to_owned()),
        schema_hash: schema_hash.map(str::to_owned),
        manifest_hash,
        advertise: manifest.map(|m| m.nav.advertise),
        permissions: manifest.map(|m| m.permissions.non_default_json()),
        last_error: last_error.map(str::to_owned),
    }
}

/// The top-level entries of a Tier 2 app's `web/` — files or directories — that a
/// framework prefix would shadow in solo mode, as routes (`/settings`, `/static`, …).
/// Every `.html` file under `web/`, as `web/<path>`, that lacks a chrome anchor, with the
/// anchor it lacks (`spec/app-contract.md §5`). A file that cannot be read as text is
/// skipped: the serve path serves it as it is, and nothing can be said about its tags. So
/// is a file behind a link out of the app folder, which is never served.
fn documents_without_anchors(app_dir: &Path) -> Vec<(String, &'static str)> {
    let mut files = Vec::new();
    collect_html(&app_dir.join("web"), "web", &mut files);
    files.sort();
    files
        .into_iter()
        .filter_map(|rel| {
            let text = folder::read_to_string(app_dir, &app_dir.join(&rel)).ok()?;
            crate::http::apps::chrome_anchors(&text)
                .err()
                .map(|anchor| (rel, anchor))
        })
        .collect()
}

/// Walk `dir`, pushing every `.html` and `.htm` file as `<rel>/<name>`. A linked folder is
/// not entered, so a link to one of its own parents cannot loop.
fn collect_html(dir: &Path, rel: &str, into: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = format!("{rel}/{name}");
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_html(&path, &child, into);
        } else if path.is_dir() {
            continue;
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
        {
            into.push(child);
        }
    }
}

fn shadowed_web_routes(web: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(web) else {
        return Vec::new();
    };
    let mut routes: Vec<String> = entries
        .flatten()
        .map(|entry| format!("/{}", entry.file_name().to_string_lossy()))
        .filter(|route| crate::wire::router::shadowing_prefix(route).is_some())
        .collect();
    routes.sort();
    routes
}
