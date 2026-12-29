// This file is part of Privatium
// crates/privatium-core/src/lib.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-08-31
// Last Modified: 2026-12-28
// Summary: Crate root. The error type, the engine linkage probe, `Node::open` and the bootstrap order
//          it follows, the sink that turns what a log scan found into sys_audit rows
//          (spec/protocol.md §4.4), and the node-level API of spec/app-contract.md §6 —
//          snapshot, restore, verify, prune and maintenance routed to every loaded app's
//          store, auth_layer, query, close, the discovery and pairing methods, and LAN
//          synchronization through a bounded receive inbox. core::handle itself is
//          wire::Handler; the Lua host behind a Tier 1 mount is `lua`; append, append_batch,
//          open_app and subscribe are `app`'s.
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

//! Privatium core.
//!
//! The contract this crate implements is `spec/protocol.md` and `spec/app-contract.md`.
//! Neither is optional reading, and where this code and those documents disagree, they
//! are right and this is a bug.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};
use thiserror::Error;

pub mod app;
pub mod backup;
pub mod config;
mod device_name;
pub mod discover;
mod durable;
pub mod http;
pub mod icons;
pub mod identity;
pub mod lint;
pub mod local;
pub mod lock;
pub mod log;
pub mod lua;
mod owner_only;
pub mod pair;
pub mod registry;
pub mod session;
pub mod store;
/// LAN synchronization over the encrypted channel, with a durable bounded inbox.
pub mod sync;
pub mod sys;
pub mod wire;
pub mod zip;

pub use app::{
    App, AppRoot, Appended, Cleared, Csp, Event, LoadFailure, LoadReport, Manifest, Permissions,
    RecordSummary, SeedFailure, Seeded, Source, Stage, StreamEvent, Warning, Welcome, Welcomed,
};
pub use config::{Config, LuaConfig, Mode, NodeConfig, PORTABLE_DIR, Paths, RootSource};
pub use discover::Discovered;
pub use http::{AuthLayer, Device, Peer};
pub use identity::{Identity, NodeId};
pub use lock::DataLock;
pub use log::{AppLog, Durability, Op};
pub use pair::{Pairing, PairingSnapshot};
pub use store::{Restored, Schema, Snapshot, SnapshotId, SnapshotJob, Store, StoreError, Tier};
pub use wire::{Body, Handler, Request, Response, url};

use store::{
    Moved, Pruned, RestoreRecord, Retention, SnapshotError, SnapshotPolicy, Verification, snapshot,
};

/// The protocol this build speaks (`spec/protocol.md §12`).
///
/// Not the `--version` string: `spec/cli.md §1` requires a build that does not satisfy
/// every item of `§13` to qualify what it prints. That qualification belongs to the CLI,
/// which knows what this build implements, not here — this constant is the wire format,
/// and the wire format really is `pv/1`.
pub const PROTOCOL: &str = "pv/1";

/// The version of this build as a person reads it and as releases are tagged:
/// `major.minor.patch`, exactly as the workspace manifest has it. That manifest is
/// the only place the number is written, every crate inherits it, and `--version`,
/// `skill export` and the generated skill references all print this, so what they say is
/// the tag the release carries.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Anything that can go wrong opening or running a node.
///
/// One type rather than one per module: the binary, the shells, and eventually `uniffi`
/// all want a single thing to match on.
#[derive(Debug, Error)]
pub enum Error {
    /// Synchronization could not complete an internal operation; no peer input is echoed.
    #[error("synchronization: {problem}; retry after checking peer reachability and node storage")]
    Sync {
        /// Fixed operation diagnostic.
        problem: &'static str,
    },
    /// A foreign range does not continue its origin's sequence (`spec/protocol.md §10.2`).
    #[error(
        "receiving {app}/{dev}: expected seq {expected}, found {found}; pull the missing range"
    )]
    ForeignSeq {
        /// Validated app slug.
        app: String,
        /// Validated origin device ID.
        dev: String,
        /// Next sequence required by the file.
        expected: u64,
        /// First sequence that failed validation.
        found: u64,
    },
    /// A foreign line or destination fails validation without exposing row contents.
    #[error("receiving a log: {problem}; check the origin's log")]
    ForeignLine {
        /// A fixed diagnostic, never text supplied by a peer.
        problem: &'static str,
    },
    /// A sequence-bearing line has an invalid envelope; no part of its range is written.
    #[error("cannot receive envelope {seq}: {problem}")]
    ForeignEnvelope {
        /// Sequence of the first invalid envelope.
        seq: u64,
        /// Fixed diagnostic, without row contents.
        problem: &'static str,
    },
    /// One append would write more than a peer's request body can carry.
    ///
    /// A batch reaches a peer whole or not at all and a line reaches it whole
    /// (`spec/protocol.md §4.1`, `§10.2`), so bytes past `api.max_body` could never
    /// leave this node. Split the batch, or shrink the row.
    #[error(
        "appending to {app}: {bytes} bytes in one append; the most is {limit} (api.max_body) — split the batch or store less in one row"
    )]
    AppendTooLarge {
        /// The app whose log refused the append.
        app: String,
        /// Bytes the append would have written, newlines included.
        bytes: usize,
        /// The bound in force.
        limit: usize,
    },
    /// A line exceeds the caller's configured receive bound.
    #[error("receiving a log: line exceeds {limit} bytes; check the origin's log")]
    ForeignLineTooLong {
        /// Maximum bytes including the newline.
        limit: usize,
    },
    /// A torn foreign line is not a prefix of the line offered by its origin.
    #[error("{path}: foreign log differs at byte {offset}; restore a matching log copy")]
    ForeignDiverged {
        /// Foreign segment, available only to the owner-facing diagnostic.
        path: PathBuf,
        /// Byte offset of the incomplete line.
        offset: u64,
    },
    /// A `_sys` log file of another device could not be opened or read. The scan stops
    /// rather than leave the file out: the tables built from `_sys` decide who may
    /// connect, and a build without a device's lines would forget the devices and nodes
    /// it removed (`spec/protocol.md §10.5`). An app's log leaves such a file out instead.
    #[error(
        "{path}: this log file from another device cannot be read ({source}). It holds Privatium's own records from that device, including which devices and computers were removed from your space, so Privatium does not start without it: a removed device could otherwise connect again. If a file sync program keeps this folder, wait until it has downloaded the file. Otherwise check that your user account may read the file. Then try again"
    )]
    ForeignUnreadable {
        /// The log file.
        path: PathBuf,
        /// What the OS said.
        source: std::io::Error,
    },
    /// A system identity row cannot be safely amended from its log representation.
    #[error("cannot initialize node identity: invalid system row; restore a valid data backup")]
    IdentityRow,
    /// Certificate validation or issuance failed without exposing its input.
    #[error(transparent)]
    Certificate(#[from] identity::CertificateError),
    /// A step of pairing was refused (`spec/protocol.md §7`); the variant carries the
    /// WebSocket close code the channel answers with.
    #[error(transparent)]
    Pair(#[from] pair::PairError),
    /// The platform has no data directory and none was given.
    #[error("no platform data directory is available; pass an explicit data directory")]
    NoDataDir,
    /// Owner-typed text a registry column cannot hold (`spec/data-dictionary.md §3.1`,
    /// `§3.2`); the message names the field and the bound, never the text.
    #[error("{field}: {problem}")]
    InvalidText {
        /// Which field.
        field: &'static str,
        /// What was wrong with it.
        problem: String,
    },
    /// A device ID no `sys_device` row carries (`spec/data-dictionary.md §3.2`).
    #[error("{device}: no such device is paired with this node")]
    DeviceUnknown {
        /// The ID that was asked for.
        device: String,
    },
    /// The owner asked to revoke or relabel this node's own device row.
    #[error("this node's own device row cannot be revoked or relabelled")]
    OwnDevice,

    /// A filesystem operation failed, named by the path it failed on.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// What the OS said.
        source: std::io::Error,
    },

    /// **Backup data** could not read a file or a folder under the app's folder in
    /// `data/`. A zip without it would look whole, so none is made.
    #[error(
        "Privatium could not read {path}, so it did not make a backup file. The system's \
         reason: {source}. Check that the file is on this computer and that no other program \
         has it open, and then choose Backup data again."
    )]
    BackupUnreadable {
        /// The file or folder that could not be read.
        path: PathBuf,
        /// What the OS said.
        source: std::io::Error,
    },

    /// **Backup data** found something under the app's folder in `data/` that is neither
    /// a file nor a folder, such as a symbolic link. It is not followed, because it may
    /// lead outside the folder, and it is not left out, so no zip is made.
    #[error(
        "Privatium found {path}, which is neither a file nor a folder, so it did not make a \
         backup file. It may be a link to another place. Move it out of the app's data \
         folder, and then choose Backup data again."
    )]
    BackupNotAFile {
        /// The entry that was found.
        path: PathBuf,
    },

    /// **Backup data** found more files or more bytes under the app's folder in `data/`
    /// than one zip file made by Privatium can hold. A zip with wrong sizes in it would
    /// download and then fail to open, so none is made.
    #[error(
        "Privatium did not make a backup file, because {source}. To save this app's data, \
         copy the folder {path} to a safe place instead."
    )]
    BackupTooLarge {
        /// The app's folder in `data/`.
        path: PathBuf,
        /// The limit that was reached.
        source: zip::TooLarge,
    },

    /// `config.toml` did not parse.
    #[error("{path}: {source}")]
    Config {
        /// The config file.
        path: PathBuf,
        /// What TOML said, including the offending key.
        ///
        /// Boxed because it is 88 bytes on its own, which made this the widest variant and
        /// put the whole enum at 128 — a cost every `Result` in the crate paid, on the
        /// success path too, for the rarest failure there is.
        source: Box<toml::de::Error>,
    },

    /// `config.toml` parsed but says something inconsistent.
    #[error("{path}: {problem}")]
    ConfigInvalid {
        /// The config file.
        path: PathBuf,
        /// What is wrong with it.
        problem: String,
    },

    /// `identity/node.key` or `identity/cluster.key` is not an Ed25519 private key. The
    /// file is left as it is: a key the node cannot read may still be the only copy.
    #[error(
        "{path}: expected a 32-byte Ed25519 private key, found {found} bytes. Privatium has not \
         changed the file. Copy it back from your backup of the `identity` folder, then start \
         Privatium again"
    )]
    KeyLength {
        /// The key file.
        path: PathBuf,
        /// How long it actually was.
        found: usize,
    },

    /// A log file that was expected to be new already exists.
    #[error("{path}: log file already exists")]
    LogExists {
        /// The log file.
        path: PathBuf,
    },

    /// Another process — or another open in this one — holds the data root
    /// (`spec/protocol.md §3.1`). Two writers on one log would both mint `seq`.
    #[error(
        "{path}: another privatium process has this data directory open; stop it first \
         (spec/protocol.md §3.1)"
    )]
    Locked {
        /// `local/lock`.
        path: PathBuf,
    },

    /// A writer was aimed at a log file that is not this node's own.
    ///
    /// `AGENTS.md` 2 and `spec/protocol.md §3.1`: a device appends only to
    /// `data/<slug>/log/<its-own-node-id>.jsonl`. The one exception is `§10.2`'s sync
    /// receiver, which is [`log::foreign::Receiver`] and never comes through `log::Writer`.
    #[error("{path}: not this node's log — expected app {app} and device {dev}")]
    LogNotOurs {
        /// The file that was refused.
        path: PathBuf,
        /// The app the writer was for.
        app: String,
        /// The device the writer was for.
        dev: String,
    },

    /// The last append to this log failed and the file has not been re-read since
    /// (`spec/protocol.md §4.1`). The failed write may be on disk in whole or in part,
    /// so nothing is appended after it until the next scan says where the file ends —
    /// which the next append attempts itself.
    #[error(
        "{path}: the last append failed ({reason}); the log takes no writes until it is re-read"
    )]
    WriterPoisoned {
        /// The log file.
        path: PathBuf,
        /// What failed.
        reason: String,
    },

    /// This node's own log already holds the highest `seq` there is, so no further event
    /// can take a number that was not issued before (`spec/protocol.md §4.1`). Only a line
    /// with a wrong `seq` gets a log here: counting one event a millisecond would take
    /// longer than any disk lasts.
    #[error(
        "{path}: the log for the app \"{app}\" has used the highest event number there is, so nothing more can be written to it. A line with a wrong `seq` in that file is the usual cause. The node never changes a log file, so it cannot repair this. What the app already holds stays readable"
    )]
    SeqExhausted {
        /// The log file.
        path: PathBuf,
        /// The app the log belongs to.
        app: String,
    },

    /// This node's own log file is no longer the one it has been appending to: another
    /// program renamed a different file over it, shortened it, or removed it
    /// (`spec/protocol.md §3.1`). The usual cause is a second computer running a copy of
    /// this node's data folder under the same ID, with a file syncer between the two. The
    /// node appends nothing more to that file while it runs.
    #[error(
        "{path}: this node's own log was changed by another program ({reason}); nothing more is written to it. Stop any other computer that runs a copy of this data folder, then restore the file from a backup"
    )]
    LogReplaced {
        /// The log file.
        path: PathBuf,
        /// What was found.
        reason: String,
    },

    /// This node writes nothing of its own to this app's log for now
    /// (`spec/protocol.md §4.1`, `§10.2`): it waits to sync with another node of its
    /// cluster, or a peer holds other lines under its numbers. What the app holds stays
    /// readable.
    #[error("{}", held_message(app, *hold))]
    OwnLogHeld {
        /// The app, or `_sys` for the node's own records.
        app: String,
        /// Why.
        hold: log::Hold,
    },

    /// A log file ends in the middle of a line.
    ///
    /// What a crash during an append leaves behind. Never repaired by the program on its
    /// own: `§3.1` forbids truncating a log file, and the one exception is the owner's
    /// confirmed action of `§4.1`, which the message names. The byte offset is what makes
    /// the damage inspectable instead of merely fatal.
    #[error("{}", partial_line_message(path, *offset))]
    PartialLine {
        /// The segment.
        path: PathBuf,
        /// Where the incomplete line starts.
        offset: u64,
    },

    /// An event could not be serialized.
    #[error("serializing an event: {0}")]
    Serialize(#[from] serde_json::Error),

    /// A statically linked engine failed to answer (`AGENTS.md`, Language and stack).
    #[error(transparent)]
    Engine(#[from] EngineError),

    /// Maintaining an app's `cache/<slug>.sqlite` failed (`spec/protocol.md §4.5`).
    ///
    /// Boxed for the same reason `Config` is: `rusqlite::Error` is wide, and every `Result`
    /// in the crate would otherwise pay for the rarest failure there is.
    #[error(transparent)]
    Store(#[from] Box<StoreError>),

    /// The node holds no store for this app.
    ///
    /// `_sys` always has one; any other slug has one only after [`Node::load_apps`]
    /// loaded it. Asking for anything else is answered with this rather than with a
    /// silent success an embedder would build on.
    #[error("{slug}: no store is open for this app")]
    AppNotLoaded {
        /// The app.
        slug: String,
    },

    /// An app's files changed on disk and the reload failed (`spec/cli.md §3`): a
    /// `app.lua` that does not load, a template that does not compile, an `app.toml` that
    /// does not parse. The app as last loaded is kept, unserved, until the next edit; the
    /// reason is what the error page and `sys_app.last_error` show.
    #[error("{slug}: not reloaded — {reason}")]
    AppReloadFailed {
        /// The app.
        slug: String,
        /// The load failure's text, naming the file and line where it can.
        reason: String,
    },

    /// `sample/seed.jsonl` was not loaded because the app already holds records
    /// (`spec/app-contract.md §9`).
    #[error(
        "{slug}: sample/seed.jsonl was not loaded because the app already holds {records} \
         record(s). Sample data loads only into an app with no records \
         (spec/app-contract.md §9)"
    )]
    SeedRefused {
        /// The app.
        slug: String,
        /// Records the app holds, in every table.
        records: usize,
    },

    /// The app ships no `sample/seed.jsonl`.
    #[error("{slug}: no sample/seed.jsonl to load")]
    NoSeed {
        /// The app.
        slug: String,
    },

    /// A seed line is not an event.
    #[error("{path}: line {line}: {problem}")]
    Seed {
        /// The seed file.
        path: PathBuf,
        /// 1-based line.
        line: usize,
        /// What is wrong with it.
        problem: String,
    },

    /// A value written to a typed column is not its type (`spec/data-dictionary.md §2.1`,
    /// `spec/lua-api.md §3.3`). Refused before the append, so the log stays clean.
    #[error("{app}: {tbl}.{column}: {problem}")]
    Value {
        /// The app.
        app: String,
        /// The table.
        tbl: String,
        /// The event's position in the batch, from 0 — what the data API reports as the
        /// offending index (`spec/data-api.md §2`).
        index: usize,
        /// The column whose value was refused.
        column: String,
        /// What was wrong with it.
        problem: String,
    },

    /// A row breaks a `NOT NULL` or `CHECK` constraint of `schema.sql`
    /// (`spec/data-api.md §2`, `spec/lua-api.md §3.3`). Refused before the append.
    #[error("{app}: {tbl}: event {index}: {problem}")]
    Constraint {
        /// The app.
        app: String,
        /// The table.
        tbl: String,
        /// The event's position in the batch, from 0.
        index: usize,
        /// What SQLite said.
        problem: String,
    },

    /// An area of `spec/app-contract.md §6` this build does not implement — discovery
    /// and sync, which `docs/roadmap.md` places in Phases 2 and 3. The method is
    /// present with its signature and answers with this rather than succeeding at
    /// nothing, which an embedder would build on; `privatium --version` says `partial`
    /// for the same reason (`spec/cli.md §1`).
    #[error(
        "{feature}: not in this build — Phase {phase} of docs/roadmap.md; {spec} is its contract"
    )]
    Unimplemented {
        /// The `§6` method.
        feature: &'static str,
        /// The roadmap phase it arrives in.
        phase: &'static str,
        /// The section of `spec/protocol.md` that is its contract.
        spec: &'static str,
    },

    /// A statement [`Node::query`] could not run: SQL the sandbox refuses
    /// (`spec/app-contract.md §7`), a parameter count that does not match the
    /// placeholders, a parameter that is not a scalar, or SQLite's own complaint.
    #[error("{app}: {problem}")]
    Sql {
        /// The app.
        app: String,
        /// What was wrong.
        problem: String,
    },

    /// [`Node::open_app`] refused the slug: reserved or malformed (`spec/protocol.md
    /// §1.1`), or already loaded from a folder (`spec/app-contract.md §3.1`).
    #[error("{slug}: {reason}")]
    AppRefused {
        /// The slug.
        slug: String,
        /// Why.
        reason: String,
    },

    /// A join (`spec/protocol.md §2.3.1`) did not complete: the URL, the socket, or the
    /// other node's refusal by name. Never the code.
    #[error("cannot join the cluster at {url}: {problem}")]
    Join {
        /// The URL that was dialed, as given.
        url: String,
        /// What went wrong, for the owner.
        problem: String,
    },

    /// This node's certificate has expired, so it serves its owner alone until it is
    /// re-admitted or renews its own certificate (`spec/protocol.md §2.3.1`); what was
    /// asked needs a member. The text is for the owner; a peer is told less.
    #[error(
        "this space's certificate has expired, so it serves only you on this computer{}",
        if *.alone {
            "; no other space of its cluster is left, so restart Privatium and it renews the certificate itself (spec/protocol.md §2.3.1)"
        } else {
            " until another space of its cluster re-admits it: run `privatium pair --node` there and `privatium pair --join` here. If the other spaces are gone for good, revoke them on the Devices settings page, and this space renews its certificate at its next daily check or start (spec/protocol.md §2.3.1)"
        }
    )]
    CertificateExpired {
        /// Whether no other member of the cluster is left, so the node renews its own
        /// certificate at its next start or daily check rather than waiting for
        /// re-admission ([`Node::renews_alone`]).
        alone: bool,
    },

    /// This node's ID is in `sys_node_revocation` (`spec/protocol.md §2.3.4`): it syncs
    /// nothing and admits nobody, and the owner re-initializes it.
    #[error(
        "this node has been revoked from its cluster; re-initialize it with a fresh identity (spec/protocol.md §2.3.4, §2.4)"
    )]
    NodeRevoked,

    /// A node named in `sys_node_revocation` asked to be admitted, or to admit
    /// (`spec/protocol.md §2.3.4`).
    #[error("node {node} is revoked from this cluster (spec/protocol.md §2.3.4)")]
    PeerRevoked {
        /// The revoked node's ID.
        node: String,
    },
}

/// The owner's words for [`Error::OwnLogHeld`]: what is not saved, why, and what to do.
fn held_message(app: &str, hold: log::Hold) -> String {
    let what = if app == sys::SLUG {
        "Privatium's own records, such as settings and devices".to_owned()
    } else {
        format!("the app \"{app}\"")
    };
    held_text(&what, hold)
}

/// [`held_message`] about `what`, a phrase such as `this app`.
fn held_text(what: &str, hold: log::Hold) -> String {
    match hold {
        log::Hold::Unconfirmed => format!(
            "This computer cannot save changes to {what} yet. It may be missing records it \
             saved before, so it first syncs with another computer in your cluster and copies \
             them back. You can still read everything. Keep that other computer on and \
             connected, then try again."
        ),
        log::Hold::Diverged => format!(
            "This computer cannot save changes to {what}. Its records here do not match the \
             copy another computer in your cluster holds. You can still read everything. To \
             fix this, restore your newest backup of the data folder, or set this computer up \
             again with a new identity and join it to your cluster. The backup and restore \
             guide explains both."
        ),
    }
}

/// What this node may do for the cluster it belongs to (`spec/protocol.md §2.3.1`,
/// `§2.3.4`). A member does everything; the other two serve the owner alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// A node with a valid certificate that no revocation names.
    Member,
    /// The certificate has expired. The node is re-admitted, or renews its own certificate
    /// when no other member of its cluster exists (`spec/protocol.md §2.3.1`).
    Expired,
    /// `sys_node_revocation` names this node; it is re-initialized, never re-admitted.
    Revoked,
}

/// The crate's result type.
pub type Result<T> = std::result::Result<T, Error>;

/// Attach a path to an [`std::io::Error`].
///
/// `map_err(io_at(&path))` reads better than a match at every call site, and an IO error
/// without the path it happened on is close to useless in a bug report.
pub(crate) fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// What [`Error::PartialLine`] says: where the line is, why it happens, and the settings
/// page that sets it aside, which for `data/_sys/` is the Space page and for an app the
/// Apps page.
fn partial_line_message(path: &Path, offset: u64) -> String {
    let in_sys = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_some_and(|folder| folder == sys::SLUG);
    let (what, page) = if in_sys {
        ("no new settings or records of its own", "Space")
    } else {
        ("no new records in this app", "Apps")
    };
    format!(
        "{}: this log file ends in an incomplete line at byte {offset}. A power cut, a crash \
         or a full disk during a write leaves one behind. Privatium has not changed the file, \
         and it saves {what} until the line is set aside. To set it aside, open Settings, go \
         to the {page} page and choose Set aside the incomplete line",
        path.display()
    )
}

/// What one [`Node::maintain`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Maintenance {
    /// The snapshot written, if one was due.
    pub snapshot: Option<Snapshot>,
    /// What retention removed and kept.
    pub pruned: Pruned,
}

/// One installation of the Privatium server (`spec/protocol.md §1`).
///
/// Opening a node is the bootstrap order of `docs/plans/phase-1.md §2.6`, and the order
/// is not negotiable: the framework's own `sys_device` row has to be written through the
/// same log an app would use, before a materialized `_sys` or an app loader exists to help.
/// `open` performs steps 1 to 4 — the tree and the keypair, the `_sys` log with its
/// recovered `seq` and Lamport counter, this node's two rows in it, and a three-tier
/// restore of `_sys` into `cache/_sys.sqlite`.
/// Step 5, loading `apps/`, is [`load_apps`](Self::load_apps): explicit rather than part
/// of `open`, because embedded mode (`spec/app-contract.md §2.3`) opens a node and has no
/// folders to scan, and because only the caller knows where a development checkout's
/// bundled `apps/` is.
#[derive(Debug)]
pub struct Node {
    paths: Paths,
    config: Config,
    identity: Identity,
    sys: AppLog,
    store: Store,
    state: local::State,
    /// Every loaded app, by slug (`app::App`). Owned here so the node-level snapshot,
    /// restore and maintenance reach every store through one map.
    apps: BTreeMap<String, App>,
    /// The one open pairing window (`spec/data-dictionary.md §3.3`), in memory and never
    /// written; `None` while pairing is closed (`spec/protocol.md §7.1`).
    pairing: Option<Pairing>,
    /// The discovery mechanisms (`spec/protocol.md §6`) while they run; stopped when
    /// the node drops.
    discovery: Option<discover::Discovery>,
    /// Engine-owned sockets and threads; no writer crosses this boundary.
    sync: Option<sync::SyncHandle>,
    /// Bounded received pages waiting for the root-lock owner to land them.
    inbox: Option<sync::Inbox>,
    /// Recursive refreshes during a drain must not overtake its queued pages.
    draining: bool,
    /// Stable wake source across identity adoption and engine restarts in this process.
    sync_wake: Option<tokio::sync::watch::Sender<u64>>,
    sync_seen: std::collections::BTreeSet<String>,
    sync_expired: std::collections::BTreeSet<String>,
    /// How copying with each peer went in this process, by peer ID, for the devices page.
    /// Node-local and in memory, never an event (`spec/protocol.md §10.2`).
    sync_status: BTreeMap<String, sync::PeerStatus>,
    /// Foreign logs, by app and device, whose torn tail differed from what the origin
    /// sent. Each is reported to the owner once until a range for it lands again.
    sync_diverged: std::collections::BTreeSet<(String, String)>,
    /// Where pages served to pulling peers ended, by app, device and the `seq` the next
    /// page follows. Node-local and in memory (`spec/protocol.md §10.2`).
    pull_resume: BTreeMap<(String, String, u64), sync::source::Resume>,
    /// The one pairing operation this node runs at a time, shared with the handler that
    /// serves it (`spec/protocol.md §7.5`).
    pairing_slot: pair::PairingSlot,
    /// Whether this start found no record of `_sys` in `local/state.jsonl` beside a node
    /// key it did not generate, so no head of this node's own can be trusted until a
    /// completed pass confirms it (`spec/protocol.md §4.1`). Cleared by that pass.
    own_heads_unknown: bool,
    /// Apps whose own log a peer showed to differ from this node's while this process
    /// runs, loaded or not (`spec/protocol.md §10.2`).
    diverged: std::collections::BTreeSet<String>,
    /// Whether this start renewed an expired certificate because no other member
    /// of the cluster could re-admit this node (`spec/protocol.md §2.3.1`).
    renewed_alone: bool,
    /// The root's lock (`spec/protocol.md §3.1`). Last, so it is released after every
    /// log and store above it has closed.
    lock: DataLock,
}

impl Node {
    /// Open — or on first run, create — the node rooted at `data_dir`.
    ///
    /// This is the signature `spec/app-contract.md §2.3` gives embedded mode. It takes
    /// the root's lock (`spec/protocol.md §3.1`) and holds it until the node is dropped;
    /// a root another process has open is [`Error::Locked`].
    pub fn open(data_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::open_paths(Paths::rooted(data_dir))
    }

    /// Open using the two global flags of `spec/cli.md §1`, either of which may be absent.
    ///
    /// `--data-dir` defaults to the platform data directory and `--config` to
    /// `config.toml` inside it.
    pub fn open_with(data_dir: Option<&Path>, config: Option<&Path>) -> Result<Self> {
        Self::open_paths(Paths::resolve(data_dir, config)?)
    }

    /// Open a root whose lock the caller already holds — `privatium restore`, which
    /// has to keep other processes out from before it copies a backup in until the
    /// rebuild is done (`spec/cli.md §7`).
    pub fn open_holding(lock: DataLock) -> Result<Self> {
        let paths = lock.paths().clone();
        Self::open_locked(paths, lock)
    }

    fn open_paths(paths: Paths) -> Result<Self> {
        paths.create_tree()?;
        let lock = DataLock::acquire(paths.clone())?;
        Self::open_locked(paths, lock)
    }

    fn open_locked(paths: Paths, lock: DataLock) -> Result<Self> {
        // 1. The tree, the keypair, and the Node ID derived from it.
        paths.create_tree()?;
        let mut identity = Identity::load_or_create(&paths.identity_dir())?;
        let config = Config::load(paths.config_file())?;

        // 2. Node-local state. A cache, and nothing below may depend on it for correctness:
        //    it makes the scan in step 3 cheap and keeps the Lamport counter monotonic if a
        //    log file is ever replaced by an older copy.
        let mut state = local::State::load(&paths.local_state())?;

        // 3. The _sys log. Opening it is what recovers `seq` and `lam` (§4.1, §4.3) and
        //    what applies §4.4 to everything already on disk. A head this node cannot
        //    trust holds the log until a peer confirms it; whether there is a peer to ask
        //    is known once the tables exist, below.
        let own_heads_unknown = !identity.generated() && state.get(sys::SLUG).is_none();
        let recorded = state.get(sys::SLUG).is_some();
        let unconfirmed = state
            .get(sys::SLUG)
            .is_some_and(|record| record.unconfirmed);
        let (mut sys, recovered) =
            AppLog::open(&paths, sys::SLUG, identity.id(), Durability::Sync, &state)?;
        if own_head_in_doubt(
            &recovered,
            recorded,
            unconfirmed,
            own_heads_unknown,
            &identity,
        ) {
            sys.hold_until_confirmed();
        }

        // Reconcile public identity facts from the log, including roots created before
        // cluster identity existed (spec/protocol.md §2.3). Caches carry no authority.
        // A held log is bootstrapped when it opens.
        let first_run = sys.seq() == 0;
        restore_missing_certificate(&sys, &mut identity, &paths.identity_dir())?;
        // A `_sys` file of this node's own that ends in the middle of a line takes no
        // append until the owner sets the line aside (§4.1); the rows are written at the
        // first start after that.
        if sys.hold().is_none() {
            let bootstrapped = bootstrap_sys(&mut sys, &identity);
            unless_sys_closed(&sys, bootstrapped)?;
        }

        // 5. Anything step 3 found that the owner is entitled to hear about. After the
        //    bootstrap, because an audit row cannot be written to a log that has no node
        //    behind it yet — and on a first run there is nothing to report anyway.
        audit_recovery(&mut sys, sys::SLUG, &recovered)?;

        // 6. Step 4 of §2.6: materialize `_sys`, by spec/protocol.md §5.3's three tiers.
        //    Everything above it had to happen first — the rows this replays are the ones
        //    step 4 just wrote — and step 5, loading `apps/`, is `load_apps`, which the
        //    caller runs once this has returned.
        //
        //    Nothing serves app SQL out of `_sys`: its `app_conn()` is never handed out.
        //    App stores hand out read-only sandboxed connections (`store::sandbox`).
        let previous = state
            .get(sys::SLUG)
            .and_then(|record| record.materialized.restore.clone());
        let mut store = Store::open(&paths, sys::SLUG, store::SYS_DDL).map_err(boxed)?;
        if let Some(record) = state.get(sys::SLUG) {
            store.restore_watermark(record.materialized.clone());
        }
        store.refresh(&store::cutoff_now()).map_err(boxed)?;

        // What §5.3 found, if it is worth an audit row — and if it is, the row is an event
        // in the very log the tables were built from, so they are refreshed once more.
        if let Some(restored) = store.restored().cloned()
            && audit_restore(&mut sys, sys::SLUG, &restored, previous.as_ref(), first_run)?
        {
            // The row went through the writer a moment ago, into the file the tables
            // were just built from, so it is this node's own tail and is applied in place.
            store
                .refresh_own(identity.id().as_str(), &store::cutoff_now())
                .map_err(boxed)?;
        }
        note_health(&store, &store, sys::SLUG)?;
        store.reset_peers().map_err(boxed)?;

        // A node starting for the first time asks its owner once whether this is their
        // first computer, and loads no example record until they answer
        // (spec/app-contract.md §9).
        if first_run {
            state.set_welcome_pending(true);
        }

        // 7. Record what we now know.
        sys.save_to(&mut state);
        store.save_to(&mut state);
        state.flush()?;

        let mut node = Self {
            paths,
            config,
            identity,
            sys,
            store,
            state,
            apps: BTreeMap::new(),
            pairing: None,
            discovery: None,
            sync: None,
            inbox: None,
            draining: false,
            sync_wake: None,
            sync_seen: std::collections::BTreeSet::new(),
            sync_expired: std::collections::BTreeSet::new(),
            sync_status: BTreeMap::new(),
            sync_diverged: std::collections::BTreeSet::new(),
            pull_resume: BTreeMap::new(),
            pairing_slot: pair::PairingSlot::default(),
            own_heads_unknown,
            diverged: std::collections::BTreeSet::new(),
            renewed_alone: false,
            lock,
        };
        // A node whose registry holds no other member of its cluster has no peer to learn
        // its own lines from, so it does not wait (spec/protocol.md §4.1).
        if node.sys.hold().is_some() && !node.has_other_member()? {
            node.confirm_sys()?;
        }
        log::report_own_head(sys::SLUG, &recovered, node.sys.hold().is_some());
        // A node with no other member renews its own expired certificate at start,
        // since no member exists that could re-admit it (spec/protocol.md §2.3.1). It reads
        // the tables, so it runs once they exist. A certificate due for renewal is one put
        // back from the node's record; any other unexpired one was renewed with the keys.
        // Both write to `_sys`, so neither runs while it takes no append (§4.1); they run
        // at the first start after the owner sets the unfinished line aside.
        if node.sys.unfinished_line().is_some() {
            return Ok(node);
        }
        let now = jiff::Timestamp::now();
        let expired = node.identity.is_expired(now);
        match node.renew_certificate_if_due(now) {
            Ok(renewed) => node.renewed_alone = expired && renewed,
            Err(Error::Certificate(identity::CertificateError::Expired)) => {}
            Err(error) => return Err(error),
        }
        // An expired or revoked node says so once, in the audit table the owner reads
        // (spec/protocol.md §2.3.1, §2.3.4) — after the tables exist, since the check
        // reads them, and refreshed once more so the row is visible.
        if node.audit_standing(now)? {
            node.refresh()?;
        }
        Ok(node)
    }

    /// Whether this start renewed this node's expired certificate itself, because its
    /// `sys_node` table holds no other member that could re-admit it
    /// (`spec/protocol.md §2.3.1`). A caller tells the owner; nothing else depends on it.
    #[must_use]
    pub fn renewed_alone(&self) -> bool {
        self.renewed_alone
    }

    /// This node's standing in its cluster (`spec/protocol.md §2.3.1`, `§2.3.4`):
    /// revoked when `sys_node_revocation` names it, expired when its certificate is,
    /// otherwise a member.
    pub fn standing(&self, now: jiff::Timestamp) -> Result<Standing> {
        if self.node_revoked(self.identity.id().as_str())? {
            return Ok(Standing::Revoked);
        }
        if self.identity.is_expired(now) {
            return Ok(Standing::Expired);
        }
        Ok(Standing::Member)
    }

    /// Whether `sys_node_revocation` holds `node` (`spec/data-dictionary.md §3.1c`).
    pub fn node_revoked(&self, node: &str) -> Result<bool> {
        let sql = format!("SELECT count(*) FROM {} WHERE id = ?", sys::REVOCATION);
        self.store
            .conn()
            .query_row(&sql, rusqlite::params![node], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)
            .map_err(|error| boxed(StoreError::Sql(error)))
    }

    /// Whether `device`, of any kind, is revoked (`spec/data-dictionary.md §3.2b`):
    /// `sys_device_revocation` or `sys_node_revocation` names it, or its `sys_device` row
    /// carries `revoked_at`. The two tables are read as well as the row because a later
    /// put of the row from a node that had not heard of the revocation wins the row.
    pub(crate) fn device_revoked(&self, device: &str) -> Result<bool> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE id = ?1) \
             OR EXISTS (SELECT 1 FROM {} WHERE id = ?1) \
             OR EXISTS (SELECT 1 FROM {} WHERE id = ?1 AND revoked_at IS NOT NULL)",
            sys::DEVICE_REVOCATION,
            sys::REVOCATION,
            sys::DEVICE
        );
        self.store
            .conn()
            .query_row(&sql, rusqlite::params![device], |row| row.get::<_, bool>(0))
            .map_err(|error| boxed(StoreError::Sql(error)))
    }

    /// Write `cert.expired` or `node.revoked` about this node, once per certificate and
    /// once per revocation rather than once per start: the row is skipped while the
    /// audit table already holds one naming the same expiry. Returns whether a row was
    /// written.
    fn audit_standing(&mut self, now: jiff::Timestamp) -> Result<bool> {
        let id = self.identity.id().as_str().to_owned();
        let (kind, detail, warn) = match self.standing(now)? {
            Standing::Member => return Ok(false),
            Standing::Expired => (
                sys::KIND_CERT_EXPIRED,
                serde_json::json!({ "expires_at": self.identity.certificate().expires_at }),
                true,
            ),
            Standing::Revoked => (
                sys::KIND_NODE_REVOKED,
                serde_json::json!({ "self": true }),
                false,
            ),
        };
        let detail = serde_json::to_string(&detail)?;
        let sql = format!(
            "SELECT count(*) FROM {} WHERE kind = ? AND subject = ? AND detail = ?",
            sys::AUDIT
        );
        let already: i64 = self
            .store
            .conn()
            .query_row(&sql, rusqlite::params![kind, id, detail], |row| row.get(0))
            .map_err(|error| boxed(StoreError::Sql(error)))?;
        if already > 0 {
            return Ok(false);
        }
        let at = log::now();
        let row = if warn {
            sys::AuditRow::warn(&at, kind, Some(&id), &detail)
        } else {
            sys::AuditRow::alert(&at, kind, Some(&id), &detail)
        };
        self.sys.put_when_open(sys::AUDIT, &new_ulid(), &row)?;
        Ok(true)
    }

    /// Open `_sys` when it waits for a pass to confirm this node's own head, writing the
    /// node's own rows and what was kept meanwhile, and bring the tables level with them.
    fn confirm_sys(&mut self) -> Result<()> {
        if self.sys.open_confirmed() {
            // The node's own rows first, as at a start that did not wait, so the audit
            // rows kept meanwhile follow a node row (`spec/protocol.md §2.3`). While the
            // file ends in the middle of a line, both wait for the owner to set it aside
            // (§4.1).
            let bootstrapped = bootstrap_sys(&mut self.sys, &self.identity);
            unless_sys_closed(&self.sys, bootstrapped)?;
            self.sys.write_kept_rows()?;
            self.refresh_sys(&store::cutoff_now())?;
            self.flush()?;
        }
        Ok(())
    }

    /// Open `app`'s log, or `_sys`, if it waits for a pass to confirm this node's own head
    /// there (`spec/protocol.md §4.1`): a pass with an active member of the cluster has
    /// just found or copied back every line of this node's own that member holds there.
    pub(crate) fn confirm_own_log(&mut self, app: &str) -> Result<()> {
        if app == sys::SLUG {
            return self.confirm_sys();
        }
        if let Some(loaded) = self.apps.get_mut(app)
            && loaded.log.confirm()?
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Open every log that waits for a pass to confirm this node's own head
    /// (`spec/protocol.md §4.1`): a pass with an active member of the cluster has just
    /// completed, so any line of this node's own that member held is now on this disk.
    pub(crate) fn confirm_own_logs(&mut self) -> Result<()> {
        self.confirm_sys()?;
        for app in self.apps.values_mut() {
            app.log.confirm()?;
        }
        self.own_heads_unknown = false;
        self.flush()
    }

    /// Why this node writes nothing of its own to `app`'s log for now, if it does not
    /// (`spec/protocol.md §4.1`, `§10.2`). `_sys` names the node's own records.
    #[must_use]
    pub fn own_log_hold(&self, app: &str) -> Option<log::Hold> {
        if app == sys::SLUG {
            return self.sys.hold();
        }
        match self.apps.get(app) {
            Some(loaded) => loaded.log.hold(),
            None => self.diverged.contains(app).then_some(log::Hold::Diverged),
        }
    }

    /// What an app's own page says while this node writes nothing of its own to the
    /// app's log (`spec/protocol.md §4.1`, `§10.2`), or `None` while it writes.
    #[must_use]
    pub fn own_log_notice(&self, app: &str) -> Option<String> {
        self.own_log_hold(app)
            .map(|hold| held_text("this app", hold))
    }

    /// What the launcher says while this node writes nothing of its own to its own
    /// records, `_sys`, or `None` while it writes.
    #[must_use]
    pub fn own_records_notice(&self) -> Option<String> {
        self.sys.hold().map(|hold| held_message(sys::SLUG, hold))
    }

    /// Every log, `_sys` included, that takes no write of this node's for now.
    pub(crate) fn held_logs(&self) -> BTreeMap<String, log::Hold> {
        let mut held: BTreeMap<String, log::Hold> = self
            .diverged
            .iter()
            .map(|app| (app.clone(), log::Hold::Diverged))
            .collect();
        if let Some(hold) = self.sys.hold() {
            held.insert(sys::SLUG.to_owned(), hold);
        }
        for (slug, app) in &self.apps {
            if let Some(hold) = app.log.hold() {
                held.insert(slug.clone(), hold);
            }
        }
        held
    }

    /// Whether this start must hold an app's own log until a pass confirms it, given what
    /// recovery found, whether `local/state.jsonl` holds a record of the log, and whether
    /// that record says the head still waits for a pass: the head is in doubt and another
    /// member exists to ask (`spec/protocol.md §4.1`).
    pub(crate) fn must_confirm(
        &self,
        recovered: &log::Recovered,
        recorded: bool,
        unconfirmed: bool,
    ) -> Result<bool> {
        Ok(own_head_in_doubt(
            recovered,
            recorded,
            unconfirmed,
            self.own_heads_unknown,
            &self.identity,
        ) && self.has_other_member()?)
    }

    /// Write `local/state.jsonl` if anything has changed since it was last written.
    ///
    /// Worth calling after a run of appends and not worth worrying about if it is missed:
    /// the file is a cache, and everything in it is recoverable by reading the logs. A node
    /// that never flushes is a node that does a little more work at its next start.
    pub fn flush(&mut self) -> Result<()> {
        self.sys.save_to(&mut self.state);
        self.store.save_to(&mut self.state);
        for app in self.apps.values() {
            app.log().save_to(&mut self.state);
            app.store().save_to(&mut self.state);
        }
        self.state.flush()
    }

    /// Bring the `_sys` tables up to date if the `_sys` log has moved behind them — the
    /// check the read path makes per request. What this node appended to its own `_sys`
    /// file is applied to the tables as it stands; anything else that moved — another
    /// device's file, a file replaced, a changed schema — rebuilds them. When a line this
    /// node did not write is on disk — in another device's file, or appended by hand to
    /// this node's own — the `_sys` log is scanned again first, so that the next event
    /// this node writes takes the `seq` after every line in its own file and ranks after
    /// every line now on disk (`spec/protocol.md §4.1`, `§4.3`). Returns whether the
    /// tables changed, either way.
    pub fn refresh(&mut self) -> Result<bool> {
        let drained = self.drain()?;
        let refreshed = self.refresh_sys(&store::cutoff_now())?;
        self.publish_peers()?;
        Ok(drained || refreshed)
    }

    /// Bring the `_sys` tables up to date with the `_sys` log, and say whether they
    /// changed. A stat of each segment when nothing moved.
    ///
    /// The lines this node appended to its own file since the tables were last current
    /// are applied to them in place ([`Store::refresh_own`]), with no scan, when the log
    /// has written or read every byte of the file ([`AppLog::own_file_read_to`]). The
    /// store sees only that the file grew, so the log, which knows what it last wrote
    /// there, is asked first. It says no for a longer file that another program put in
    /// place of this node's own, which is not this node's tail (`spec/protocol.md §3.1`),
    /// and for a file that holds a line appended by hand.
    ///
    /// Anything else that moved — a line appended by hand to this node's own file,
    /// another device's segment that a file copy created, grew or replaced (`§10.5`), a
    /// replaced file of this node's own, an event that came inside the `§4.4` horizon —
    /// has the log's counters follow the log first (`§4.1`, `§4.3`): the scan moves the
    /// writer past every `seq` in its own file and folds every line it had not seen into
    /// the Lamport counter, so the next event this node writes ranks after all of them,
    /// and what the scan found is audited before the tables are brought up to date, which
    /// then have those rows. After the scan a tail of this node's own file is applied in
    /// place, and anything else rebuilds the tables.
    ///
    /// A file of this node's own that ends in the middle of a line, and was not replaced,
    /// stops the scan and not the rebuild: the tables are rebuilt from every whole line
    /// on disk, as any torn tail is read (`§10.5`), and the log takes no append until the
    /// line is whole (`§4.1`). When the scan fails for any other reason, a replaced file
    /// is still reported before the error is returned.
    fn refresh_sys(&mut self, cutoff: &str) -> Result<bool> {
        let own = self.sys.dev().as_str().to_owned();
        match self.store.moved(&own).map_err(boxed)? {
            Moved::Nothing => return Ok(false),
            Moved::OwnTail { from, to } if self.sys.own_file_read_to(to)? => {
                self.store
                    .apply_own_range(&own, from, to, cutoff)
                    .map_err(boxed)?;
                return Ok(true);
            }
            Moved::OwnTail { .. } | Moved::Other => {}
        }
        match self.sys.rescan() {
            Ok(recovered) => audit_recovery(&mut self.sys, sys::SLUG, &recovered)?,
            // The store's reader stops at the unfinished line too, so the rebuild below
            // has every whole line. The counters could not follow the file, so nothing
            // is written until a scan reaches its end.
            // The owner hears about it once, here and on the Space settings page, since
            // `_sys` cannot take the audit row (`§4.1`).
            Err(error @ Error::PartialLine { .. }) if self.sys.replaced().is_none() => {
                self.sys.close_over_unfinished_line();
                if self.sys.newly_unfinished().is_some() {
                    eprintln!("privatium: {}: {error}", sys::SLUG);
                }
            }
            Err(error) => {
                // A replaced file that cannot be read to its end is still reported.
                if let Some(reason) = self.sys.newly_replaced() {
                    audit_replaced(&mut self.sys, sys::SLUG, &reason)?;
                    self.flush()?;
                }
                return Err(error);
            }
        }
        // Asked again because the audit rows above are now at the end of this node's own
        // file. A line appended by hand that the scan has read is applied with them.
        match self.store.moved(&own).map_err(boxed)? {
            Moved::OwnTail { from, to } if self.sys.own_file_read_to(to)? => {
                self.store
                    .apply_own_range(&own, from, to, cutoff)
                    .map_err(boxed)?;
            }
            Moved::Nothing | Moved::OwnTail { .. } | Moved::Other => {
                self.store.restore(cutoff).map_err(boxed)?;
            }
        }
        // The heads the scan reached are what keeps a rejected line from being audited
        // again by the next process (`local/state.jsonl`).
        self.flush()?;
        Ok(true)
    }

    // -----------------------------------------------------------------------------------
    // spec/app-contract.md §6 — `snapshot`, `restore`, `restore_tier`
    // -----------------------------------------------------------------------------------

    /// Write a snapshot of `app` now (`spec/protocol.md §5`), and record it as a
    /// `sys_snapshot` event.
    pub fn snapshot(&mut self, app: &str) -> Result<Snapshot> {
        self.snapshot_at(app, jiff::Timestamp::now())
    }

    /// [`snapshot`](Self::snapshot) at a given instant, which is what names the snapshot.
    ///
    /// The store writes it from the log while the app's read-only connections, if any,
    /// go on reading — no window to open, nothing to reseal. Read, written and recorded
    /// in one call; a caller others are waiting on takes the three steps apart
    /// ([`snapshot_job`](Self::snapshot_job), [`SnapshotJob::write`],
    /// [`record_snapshot`](Self::record_snapshot)) and holds its lock for the first and
    /// the last only.
    pub fn snapshot_at(&mut self, app: &str, now: jiff::Timestamp) -> Result<Snapshot> {
        let snapshot = self.snapshot_job(app, now)?.write().map_err(boxed)?;
        self.record_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    /// Read what a snapshot of `app` at `now` will hold, and hand it back as a job that
    /// writes the files without the node (`Store::snapshot_job`). The reading is a pass
    /// over the log and belongs under the node's lock, which is what keeps the log
    /// still; the writing is the slow part and needs no lock at all.
    pub fn snapshot_job(&self, app: &str, now: jiff::Timestamp) -> Result<SnapshotJob> {
        let dev = self.identity.id().clone();
        self.store_for(app)?.snapshot_job(&dev, now).map_err(boxed)
    }

    /// The snapshot [`maintain`](Self::maintain) would write now under the policy of
    /// `spec/data-dictionary.md §3.6`, if one is due — as a job, for the same reason as
    /// [`snapshot_job`](Self::snapshot_job).
    pub fn snapshot_due(&self, app: &str, now: jiff::Timestamp) -> Result<Option<SnapshotJob>> {
        let policy = self.snapshot_policy()?;
        let snap_dir = self.paths.app_snap_dir(app);
        let newest = snapshot::newest(&snap_dir)
            .map_err(snap_err)?
            .and_then(|id| snapshot::read_manifest(&snap_dir.join(id.to_string())).ok());
        let heads = self.heads_for(app)?;
        if snapshot::due(newest.as_ref(), &heads, now, &policy).map_err(snap_err)? {
            Ok(Some(self.snapshot_job(app, now)?))
        } else {
            Ok(None)
        }
    }

    /// Append the `sys_snapshot` row (`spec/data-dictionary.md §3.9`) and the
    /// `snapshot.created` audit row for a snapshot written through any store — this
    /// node's `_sys`, or an app store the loader holds.
    ///
    /// One batch: the index row and the audit row describe one act.
    pub fn record_snapshot(&mut self, snapshot: &Snapshot) -> Result<()> {
        let id = snapshot.id.to_string();
        let counts = snapshot.manifest.row_counts_json();
        let created_by = self.identity.id().as_str().to_owned();
        let detail = serde_json::to_string(&serde_json::json!({
            "app": snapshot.manifest.app,
            "hi_lam": snapshot.manifest.hi_lam,
            "tables": snapshot.manifest.tables.len(),
            "bytes": snapshot.bytes,
        }))?;
        let at = log::now();
        self.sys.write_when_open(vec![
            log::Kept::put(
                sys::SNAPSHOT,
                &id,
                &sys::SnapshotRow::new(snapshot, &counts, &created_by, None),
            )?,
            log::Kept::put(
                sys::AUDIT,
                &new_ulid(),
                &sys::AuditRow::info(&at, sys::KIND_SNAPSHOT_CREATED, Some(&id), &detail),
            )?,
        ])
    }

    /// Rebuild `app`'s cache by `spec/protocol.md §5.3`'s three tiers, reporting which one
    /// succeeded, and audit a fall-through (`spec/data-dictionary.md §3.10`).
    pub fn restore(&mut self, app: &str) -> Result<Restored> {
        let previous = self.restore_record(app);
        let is_app = app != sys::SLUG;
        let restored = self
            .store_for_mut(app)?
            .restore(&store::cutoff_now())
            .map_err(boxed)?;
        if audit_restore(&mut self.sys, app, &restored, previous.as_ref(), false)? && !is_app {
            self.refresh_sys(&store::cutoff_now())?;
        }
        note_health(&self.store, self.store_for(app)?, app)?;
        self.flush()?;
        Ok(restored)
    }

    /// Which tier [`restore`](Self::restore) would use for `app`, without writing a table
    /// (`spec/cli.md §7`, `--dry-run`). A prediction, as [`Store::restore_dry_run`] says.
    pub fn restore_dry_run(&self, app: &str) -> Result<Restored> {
        self.store_for(app)?
            .restore_dry_run(&store::cutoff_now())
            .map_err(boxed)
    }

    /// Which tier built `app`'s cache — what `pv.node()` and `/api/node` report.
    ///
    /// `None` for an app this node has never materialized.
    #[must_use]
    pub fn restore_tier(&self, app: &str) -> Option<Tier> {
        self.restore_record(app).map(|record| record.tier)
    }

    /// Recompute a snapshot's checksums (`spec/cli.md §7`, `--verify`), and if every file
    /// matches, re-assert its `sys_snapshot` row with `verified_at` set.
    pub fn verify_snapshot(&mut self, app: &str, id: &SnapshotId) -> Result<Verification> {
        let dir = self.paths.app_snap_dir(app).join(id.to_string());
        let verification = snapshot::verify(&dir).map_err(snap_err)?;
        if verification.ok() {
            let snapshot = Snapshot::read(&dir).map_err(snap_err)?;
            let counts = snapshot.manifest.row_counts_json();
            let created_by = self.identity.id().as_str().to_owned();
            let now = log::now();
            self.sys.put_when_open(
                sys::SNAPSHOT,
                &id.to_string(),
                &sys::SnapshotRow::new(&snapshot, &counts, &created_by, Some(&now)),
            )?;
        }
        Ok(verification)
    }

    /// Apply `spec/protocol.md §5.4` to `app`'s snapshots at `now`, tombstoning each
    /// removed `sys_snapshot` row and auditing `snapshot.pruned`.
    ///
    /// Works from the directory alone, so it does not need the app's store to be open.
    /// The deleting is `store::snapshot::prune`, which needs nothing of the node; a
    /// caller others are waiting on runs it with no lock held, between
    /// [`snapshot_retention`](Self::snapshot_retention) and
    /// [`record_pruned`](Self::record_pruned).
    pub fn prune_snapshots(&mut self, app: &str, now: jiff::Timestamp) -> Result<Pruned> {
        let retention = self.snapshot_retention()?;
        let pruned =
            snapshot::prune(&self.paths.app_snap_dir(app), now, &retention).map_err(snap_err)?;
        self.record_pruned(app, &pruned, &retention)?;
        Ok(pruned)
    }

    /// `§5.4`'s retention as the settings stand, for `store::snapshot::prune`.
    pub fn snapshot_retention(&self) -> Result<Retention> {
        Ok(self.snapshot_policy()?.retention())
    }

    /// Record what a prune removed: a tombstone for each `sys_snapshot` row and a
    /// `snapshot.pruned` audit row beside it, one batch per snapshot.
    pub fn record_pruned(
        &mut self,
        app: &str,
        pruned: &Pruned,
        retention: &Retention,
    ) -> Result<()> {
        for id in &pruned.removed {
            let id = id.to_string();
            let detail = serde_json::to_string(&serde_json::json!({
                "app": app,
                "retention_days": retention.snapshot_days,
            }))?;
            let at = log::now();
            self.sys.write_when_open(vec![
                log::Kept::del(sys::SNAPSHOT, &id),
                log::Kept::put(
                    sys::AUDIT,
                    &new_ulid(),
                    &sys::AuditRow::info(&at, sys::KIND_SNAPSHOT_PRUNED, Some(&id), &detail),
                )?,
            ])?;
        }
        Ok(())
    }

    /// The `snapshot.*` settings of `spec/data-dictionary.md §3.6`, from `sys_setting`,
    /// with the dictionary's defaults for anything unset.
    pub fn snapshot_policy(&self) -> Result<SnapshotPolicy> {
        let mut policy = SnapshotPolicy::default();
        if let Some(days) = self.setting_u64("snapshot.retention_days")? {
            policy.retention_days = u32::try_from(days).unwrap_or(u32::MAX);
        }
        if let Some(days) = self.setting_u64("snapshot.interval_days")? {
            policy.interval_days = u32::try_from(days).unwrap_or(u32::MAX);
        }
        if let Some(events) = self.setting_u64("snapshot.min_events")? {
            policy.min_events = events;
        }
        Ok(policy)
    }

    /// The scheduled maintenance of `spec/protocol.md §5`: a snapshot if one is due under
    /// the policy, then retention. The caller owns the timer — the run loop daily,
    /// `privatium snapshot` on demand — and a caller that holds the node's lock while
    /// requests wait takes the same steps apart ([`snapshot_due`](Self::snapshot_due),
    /// [`SnapshotJob::write`], [`record_snapshot`](Self::record_snapshot),
    /// `store::snapshot::prune`, [`record_pruned`](Self::record_pruned)) so that the
    /// files are written with the lock released.
    pub fn maintain(&mut self, app: &str, now: jiff::Timestamp) -> Result<Maintenance> {
        let snapshot = match self.snapshot_due(app, now)? {
            Some(job) => {
                let snapshot = job.write().map_err(boxed)?;
                self.record_snapshot(&snapshot)?;
                Some(snapshot)
            }
            None => None,
        };
        let pruned = self.prune_snapshots(app, now)?;
        Ok(Maintenance { snapshot, pruned })
    }

    /// `auth_layer` (`spec/app-contract.md §6`): the tower middleware that decides who a
    /// request is from: a loopback caller is this node's own device row, anything
    /// else is 403 (`docs/plans/phase-1.md §2.2`). [`Handler::handle`] applies its own
    /// copy itself, so every adapter gets it; this one is for an embedder to wrap their
    /// own router with (`§2.3`), and it refuses a request whose peer it cannot see — serve
    /// the router with `into_make_service_with_connect_info`, or insert [`Peer`] for a
    /// call made in-process.
    #[must_use]
    pub fn auth_layer(&self) -> AuthLayer {
        AuthLayer::new(self.identity.id().clone())
    }

    /// Run a read-only statement on `app`'s sandboxed connection (`spec/app-contract.md
    /// §6`, `query`; `§7`), and hand back the rows as JSON objects typed as the data API
    /// types them (`spec/data-api.md §1`): a declared `DECIMAL` or `BIGINT` is a string,
    /// a `BOOLEAN` a boolean, a `JSON` column its value, NULL is `null`, and a computed
    /// column arrives by its storage class. `params` bind the statement's positional
    /// `?` placeholders — a string as text, an integer as an integer, another number as
    /// a real, a boolean as 1/0, `null` as NULL — and are never interpolated; a count
    /// that does not match the placeholders is refused, and so is an array or an object
    /// among them. The connection is read-only at the file, `query_only`, behind the
    /// authorizer that refuses every write, `PRAGMA`, `ATTACH` and extension load, has
    /// `sys` attached read-only (`spec/data-dictionary.md §4`), and runs the statement
    /// under `lua.max_seconds`. A result of more than `api.max_rows` rows, or one whose
    /// rows come to more than `api.max_body` bytes as JSON, is refused whole with
    /// [`Error::Sql`] naming the setting (`spec/data-api.md §7`); add a `LIMIT`. Opened per
    /// call; a program that queries per request does what the framework's own routes do.
    ///
    /// The app is brought up to date first, as a request is ([`refresh_app`](Self::refresh_app)):
    /// ranges sync received are applied, and a log another program copied into `data/`
    /// since the last call is read (`spec/protocol.md §10.5`). So `query` fails as a
    /// request does while an edited app does not load.
    pub fn query(
        &mut self,
        app: &str,
        sql: &str,
        params: &[Value],
    ) -> Result<Vec<Map<String, Value>>> {
        self.refresh_app(app)?;
        let loaded = self.apps.get(app).ok_or_else(|| Error::AppNotLoaded {
            slug: app.to_owned(),
        })?;
        let refused = |problem: String| Error::Sql {
            app: app.to_owned(),
            problem,
        };
        let bound = params
            .iter()
            .enumerate()
            .map(|(index, value)| store::query::bind(index, value))
            .collect::<std::result::Result<Vec<_>, String>>()
            .map_err(refused)?;
        let mut conn = loaded.store().app_conn().map_err(boxed)?;
        let deadline = Duration::from_secs(self.config.lua.max_seconds.max(1));
        let settings = crate::wire::ApiSettings::read(self);
        let limits = store::query::Limits {
            rows: settings.max_rows,
            bytes: settings.max_body,
        };
        let rows = store::query::run(
            &mut conn,
            loaded.store().schema(),
            deadline,
            limits,
            sql,
            bound,
        )
        .map_err(refused)?;
        Ok(rows.rows)
    }

    /// Close the node (`spec/app-contract.md §6`): write `local/state.jsonl` and release
    /// the root's lock. Dropping the node releases the lock too; what `close` adds is
    /// the flush and its result, which a drop cannot report.
    pub fn close(mut self) -> Result<()> {
        self.sync.take();
        self.drain()?;
        self.flush()
    }

    // -----------------------------------------------------------------------------------
    // spec/app-contract.md §6 — the areas later phases fill. Present, never Ok.
    // -----------------------------------------------------------------------------------

    /// Start LAN discovery (`spec/protocol.md §6`, `spec/app-contract.md §6`): mDNS
    /// advertisement and browsing (`§6.1`) and the UDP responder on port 52525 (`§6.4`),
    /// each as `discovery.mdns` and `discovery.udp` in `sys_setting` allow, started at
    /// once and never in sequence (`§6.5`). A mechanism the platform refuses — no
    /// multicast interface, the port taken — is reported in
    /// [`discovery_status`](Self::discovery_status) and does not stop the other; a
    /// setting that is neither `true` nor `false` keeps its mechanism off. Writes one
    /// `discovery.method` audit row naming what started. Both stop when the node drops.
    /// Calling this on a node whose discovery is already running is a no-op.
    ///
    /// Fails only for the node's own trouble: a `sys_setting` that cannot be read, an
    /// audit row that cannot be written.
    pub fn serve_discovery(&mut self) -> Result<()> {
        if self.discovery.is_some() {
            return Ok(());
        }
        let facts = self.discovery_facts()?;
        let discovery = discover::Discovery::start(
            facts,
            discover::Options {
                mdns: self.setting_flag("discovery.mdns")?,
                udp: self.setting_flag("discovery.udp")?,
                udp_port: discover::udp::PORT,
            },
        );
        let detail = serde_json::to_string(&serde_json::json!({
            "mdns": discovery.status().mdns.to_string(),
            "udp": discovery.status().udp.to_string(),
            "port": self.config.node.port,
        }))?;
        let at = log::now();
        self.sys.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::info(&at, sys::KIND_DISCOVERY_METHOD, None, &detail),
        )?;
        self.discovery = Some(discovery);
        Ok(())
    }

    /// What [`serve_discovery`](Self::serve_discovery) started, or `None` before it ran.
    #[must_use]
    pub fn discovery_status(&self) -> Option<&discover::Status> {
        self.discovery.as_ref().map(discover::Discovery::status)
    }

    /// Every node seen on the network so far, keyed by ID (`spec/protocol.md §6.1`);
    /// empty while discovery is not running.
    #[must_use]
    pub fn discovered(&self) -> Vec<discover::Discovered> {
        self.discovery
            .as_ref()
            .map(discover::Discovery::discovered)
            .unwrap_or_default()
    }

    /// Record a node learned by any means — a record another mechanism or an embedder
    /// obtained — under its ID, as discovery's own records are (`spec/protocol.md §6.1`).
    /// Returns `false` while discovery is not running, since there is no table to hold
    /// it.
    pub fn absorb_discovered(&self, seen: discover::Discovered) -> bool {
        match &self.discovery {
            Some(discovery) => {
                discovery.absorb(seen);
                true
            }
            None => false,
        }
    }

    /// The cluster's other nodes discovery has seen (`spec/protocol.md §6.1`): every
    /// record whose `cl` is this node's cluster and whose `id` is not its own, by ID.
    /// The only nodes a sync pass is ever offered to.
    #[must_use]
    pub fn peers(&self) -> Vec<discover::Discovered> {
        let cluster = self.identity.cluster_id().as_str();
        let own = self.identity.id().as_str();
        let mut peers: Vec<_> = self
            .discovered()
            .into_iter()
            .filter(|seen| seen.cluster == cluster && seen.id != own)
            .collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        peers
    }

    /// The nodes discovery has seen that are not this cluster's (`spec/protocol.md
    /// §6.1`), by ID: shown to the owner, never contacted.
    #[must_use]
    pub fn strangers(&self) -> Vec<discover::Discovered> {
        let cluster = self.identity.cluster_id().as_str();
        let own = self.identity.id().as_str();
        let mut strangers: Vec<_> = self
            .discovered()
            .into_iter()
            .filter(|seen| seen.cluster != cluster && seen.id != own)
            .collect();
        strangers.sort_by(|a, b| a.id.cmp(&b.id));
        strangers
    }

    /// The facts this node advertises (`spec/protocol.md §6.1`) as they stand: the IDs,
    /// `sys_node.display_name` or the Node ID, the mounted slugs and the ones eligible
    /// for a subtype, the build, the open pairing window's expiry, the port. The TXT
    /// record, the UDP answer and the manifest's `pair` flag are all read from here.
    pub fn discovery_facts(&self) -> Result<discover::Facts> {
        let (display_name, build) = self.node_row_public_facts()?;
        let mut apps: Vec<String> = self
            .mounts()
            .map(|(_, app)| app.slug().to_owned())
            .collect();
        apps.sort();
        let mut advertised: Vec<String> = self
            .mounts()
            .filter(|(_, app)| {
                app.manifest().nav.advertise && app.slug().len() <= app::MAX_ADVERTISED_SLUG
            })
            .map(|(_, app)| app.slug().to_owned())
            .collect();
        advertised.sort();
        // An expired or revoked node advertises `pair = 0` whatever window it holds
        // (spec/protocol.md §2.3.1): the node re-admitting it dials it by URL.
        let member = self.standing(jiff::Timestamp::now())? == Standing::Member;
        let pair_until = self
            .pairing
            .as_ref()
            .filter(|window| member && window.consumed_by().is_none() && !window.spent())
            .map(Pairing::expires_at);
        Ok(discover::Facts {
            id: self.identity.id().as_str().to_owned(),
            cluster: self.identity.cluster_id().as_str().to_owned(),
            name: display_name.unwrap_or_else(|| self.identity.id().as_str().to_owned()),
            apps,
            advertised,
            build,
            pair_until,
            port: self.config.node.port,
        })
    }

    /// Hand the current facts to the running mechanisms — after apps load, when a
    /// pairing window opens or closes, when the port is settled. A no-op while
    /// discovery is not running.
    pub fn publish_facts(&self) -> Result<()> {
        if let Some(discovery) = &self.discovery {
            discovery.update(self.discovery_facts()?);
        }
        Ok(())
    }

    /// This installation's `display_name` (empty is unset) and `build` from `sys_node`.
    pub(crate) fn node_row_public_facts(&self) -> Result<(Option<String>, String)> {
        let sql = format!("SELECT display_name, build FROM {} WHERE id = ?", sys::NODE);
        match self.store.conn().query_row(
            &sql,
            rusqlite::params![self.identity.id().as_str()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        ) {
            Ok((name, build)) => Ok((
                name.filter(|n| !n.trim().is_empty()),
                build.unwrap_or_else(|| "custom".to_owned()),
            )),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok((None, "custom".to_owned())),
            Err(error) => Err(boxed(StoreError::Sql(error))),
        }
    }

    /// A boolean `sys_setting` (`spec/data-dictionary.md §3.6`): on when absent or
    /// `true`, off when `false`, and refused with the reason when it is anything else.
    fn setting_flag(&self, key: &str) -> Result<discover::Switch> {
        let Some(value) = self.setting_value(key)? else {
            return Ok(discover::Switch::On);
        };
        let flag = serde_json::from_str::<serde_json::Value>(&value)
            .ok()
            .and_then(|parsed| {
                parsed
                    .as_bool()
                    .or_else(|| match parsed.as_str().map(str::trim) {
                        Some("true") => Some(true),
                        Some("false") => Some(false),
                        _ => None,
                    })
            });
        Ok(match flag {
            Some(true) => discover::Switch::On,
            Some(false) => discover::Switch::Off,
            None => discover::Switch::Refused(format!("{key} is not true or false")),
        })
    }

    /// Where this node's files are.
    #[must_use]
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// The root's lock, held for this node's lifetime (`spec/protocol.md §3.1`).
    #[must_use]
    pub fn lock(&self) -> &DataLock {
        &self.lock
    }

    /// This node's configuration, with defaults filled in.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The configuration, for the overrides a run may carry — `--port` and `--solo` of
    /// `spec/cli.md §2` — which hold for this run and never touch `config.toml`.
    ///
    /// Apply them before [`load_apps`](Self::load_apps): the mode decides where every app
    /// is mounted, and the port is what the handler renders its own origin from.
    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// This node's keypair and ID.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// This node's ID — the `dev` of every event it writes.
    #[must_use]
    pub fn id(&self) -> &NodeId {
        self.identity.id()
    }

    /// The framework's own log (`docs/plans/phase-1.md §2.6`).
    ///
    /// `_sys` is an app and is written through the same log an app would use. It is not
    /// discoverable, not mountable, and not lintable, which is why the app loader will skip
    /// it and why it is reachable here instead.
    #[must_use]
    pub fn sys_log(&self) -> &AppLog {
        &self.sys
    }

    /// The framework's own log, for appending.
    pub fn sys_log_mut(&mut self) -> &mut AppLog {
        &mut self.sys
    }

    /// `_sys` materialized into `cache/_sys.sqlite` (`spec/data-dictionary.md §3`).
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The same, for the framework's own maintenance of it.
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// The store for `app`: `_sys`'s, or a loaded app's.
    fn store_for(&self, app: &str) -> Result<&Store> {
        if app == sys::SLUG {
            Ok(&self.store)
        } else {
            self.apps
                .get(app)
                .map(App::store)
                .ok_or_else(|| Error::AppNotLoaded {
                    slug: app.to_owned(),
                })
        }
    }

    fn store_for_mut(&mut self, app: &str) -> Result<&mut Store> {
        if app == sys::SLUG {
            Ok(&mut self.store)
        } else {
            self.apps
                .get_mut(app)
                .map(App::store_mut)
                .ok_or_else(|| Error::AppNotLoaded {
                    slug: app.to_owned(),
                })
        }
    }

    /// The highest `seq` per device in `app`'s log.
    fn heads_for(&self, app: &str) -> Result<BTreeMap<String, u64>> {
        if app == sys::SLUG {
            Ok(self.sys.heads().clone())
        } else {
            self.apps
                .get(app)
                .map(|loaded| loaded.log().heads().clone())
                .ok_or_else(|| Error::AppNotLoaded {
                    slug: app.to_owned(),
                })
        }
    }

    /// The restore record for `app`: the live store's where one is open, and
    /// `local/state.jsonl`'s for an app this node materialized on some earlier run.
    fn restore_record(&self, app: &str) -> Option<RestoreRecord> {
        if app == sys::SLUG {
            self.store.restore_record().cloned()
        } else if let Some(loaded) = self.apps.get(app) {
            loaded.store().restore_record().cloned()
        } else {
            self.state
                .get(app)
                .and_then(|record| record.materialized.restore.clone())
        }
    }

    /// One `sys_setting` value as an integer, if set and integral.
    ///
    /// `value` is a JSON-encoded scalar (`§3.6`), so `365` and `"365"` both read as 365.
    fn setting_u64(&self, key: &str) -> Result<Option<u64>> {
        let value: Option<String> = match self.store.conn().query_row(
            &format!("SELECT value FROM {} WHERE id = ?", sys::SETTING),
            rusqlite::params![key],
            |row| row.get(0),
        ) {
            Ok(value) => Some(value),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(error) => return Err(boxed(StoreError::Sql(error))),
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let parsed: serde_json::Value = match serde_json::from_str(&value) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(None),
        };
        Ok(parsed
            .as_u64()
            .or_else(|| parsed.as_str().and_then(|s| s.trim().parse().ok())))
    }
}

/// Whether this node cannot be sure its own head in a log is everything it wrote there
/// (`spec/protocol.md §4.1`): `local/state.jsonl` was lost, it recorded more than the
/// files hold or a number no writer could issue, it holds no record of a log that has
/// lines of this node's, or its record says the head still waits for a pass to confirm
/// it. A node key generated by this start has written nothing anywhere.
fn own_head_in_doubt(
    recovered: &log::Recovered,
    recorded: bool,
    unconfirmed: bool,
    heads_unknown: bool,
    identity: &Identity,
) -> bool {
    !identity.generated()
        && (heads_unknown
            || unconfirmed
            || recovered.own_missing_after.is_some()
            || recovered.ignored_head.is_some()
            || (!recorded && recovered.own_seq > 0))
}

/// `StoreError` is boxed inside [`Error`]; this is the conversion at the call sites.
fn boxed(source: StoreError) -> Error {
    Error::Store(Box::new(source))
}

fn snap_err(source: SnapshotError) -> Error {
    boxed(StoreError::Snapshot(source))
}

/// Record `app`'s restore facts in `sys.v_health` through the `_sys` store, which writes
/// them only when they differ from the ones it holds.
fn note_health(sys_store: &Store, app_store: &Store, app: &str) -> Result<()> {
    if let Some(record) = app_store.restore_record() {
        let log_bytes = app_store.log_bytes().map_err(boxed)?;
        sys_store
            .note_health(
                app,
                record.tier,
                record.snapshot.as_deref(),
                &record.at,
                log_bytes,
            )
            .map_err(boxed)?;
    }
    Ok(())
}

/// Write a `node.cert` that load found missing beside an existing cluster key
/// (`spec/protocol.md §2.3.1`), putting back the certificate this node's own `sys_node`
/// row records for its current cluster, expired or not, so deleting the file renews
/// nothing. Before `bootstrap_sys`, which would otherwise record the certificate issued
/// at load in that row. Nothing happens when the file was there.
fn restore_missing_certificate(
    sys_log: &AppLog,
    identity: &mut Identity,
    dir: &Path,
) -> Result<()> {
    use store::events::{Op, read_log, winners};

    if !identity.certificate_missing() {
        return Ok(());
    }
    let events = read_log(sys_log.log_dir(), sys::SLUG, &store::cutoff_now()).map_err(boxed)?;
    let winners = winners(&events);
    let recorded = winners
        .get(&(sys::NODE, identity.id().as_str()))
        .filter(|event| event.op == Op::Put)
        .and_then(|event| event.d.as_deref())
        .and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
        .filter(|row| {
            row.get("cluster_id").and_then(serde_json::Value::as_str)
                == Some(identity.cluster_id().as_str())
        })
        .and_then(|row| row.get("cert")?.as_str().map(str::to_owned))
        .and_then(|cert| crate::identity::Certificate::from_base64(&cert).ok());
    identity.settle_certificate(dir, recorded, jiff::Timestamp::now())
}

/// Append changed public identity facts as one batch, preserving owner-set and unknown
/// row fields. Original lines remain untouched (spec/protocol.md §4.2, §4.5).
fn bootstrap_sys(sys_log: &mut AppLog, identity: &Identity) -> Result<()> {
    use base64::Engine as _;
    use serde_json::value::{RawValue, to_raw_value};
    use store::events::{Op, read_log, winners};

    type Row = BTreeMap<String, Box<RawValue>>;
    fn row<T: serde::Serialize>(value: &T) -> Result<Row> {
        Ok(serde_json::from_str(&serde_json::to_string(value)?)?)
    }
    fn changed(previous: Option<&Row>, next: &Row) -> bool {
        previous.is_none_or(|previous| {
            previous.len() != next.len()
                || next.iter().any(|(key, value)| {
                    previous.get(key).is_none_or(|old| old.get() != value.get())
                })
        })
    }

    let id = identity.id().as_str().to_owned();
    let pubkey = identity.public_key_base64();
    let events = read_log(sys_log.log_dir(), sys::SLUG, &store::cutoff_now()).map_err(boxed)?;
    let winners = winners(&events);
    let existing = |table: &str, key: &str| -> Result<Option<Row>> {
        winners
            .get(&(table, key))
            .filter(|event| event.op == Op::Put)
            .and_then(|event| event.d.as_deref())
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| Error::IdentityRow)
    };
    let device = existing(sys::DEVICE, &id)?;
    let node = existing(sys::NODE, &id)?;
    let cluster = existing(sys::CLUSTER, identity.cluster_id().as_str())?;
    let cert = identity.certificate().to_base64()?;
    let renewed = identity.renewed()
        || node.as_ref().is_some_and(|row| {
            row.get("cert")
                .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
                .is_some_and(|old| old != cert)
        });
    sys_log.batch(|batch| {
        let created_at = batch.ts().to_owned();
        let mut next_device = device.clone().unwrap_or(row(&sys::DeviceRow::this_node())?);
        next_device.insert("ed25519_pub".into(), to_raw_value(&pubkey)?);
        next_device.insert(
            "x25519_pub".into(),
            to_raw_value(&identity.x25519_public_base64())?,
        );
        if changed(device.as_ref(), &next_device) {
            batch.put(sys::DEVICE, &id, &next_device)?;
        }
        let mut next_node = node
            .clone()
            .unwrap_or(row(&sys::NodeRow::this_installation(&pubkey, &created_at))?);
        next_node.insert("pubkey".into(), to_raw_value(&pubkey)?);
        next_node.insert(
            "cluster_id".into(),
            to_raw_value(identity.cluster_id().as_str())?,
        );
        next_node.insert("cert".into(), to_raw_value(&cert)?);
        next_node.insert(
            "cert_expires_at".into(),
            to_raw_value(&identity.certificate().expires_at)?,
        );
        if changed(node.as_ref(), &next_node) {
            batch.put(sys::NODE, &id, &next_node)?;
        }
        // The cluster's row is the founder's to write, at founding (spec/data-dictionary.md
        // §3.1b): an admitted node holds none until sync brings the founder's. A first
        // bootstrap — a log with no record of this node at all — is a founding too, which
        // is what a zero-byte log left by a crash before the first append comes back as.
        // An existing current row is corrected from the verified keys, as the node's own
        // rows are.
        let founding = cluster.is_none() && (identity.founded() || node.is_none());
        if founding || cluster.is_some() {
            let mut next_cluster = cluster.clone().unwrap_or(row(&sys::ClusterRow {
                pubkey: base64::engine::general_purpose::STANDARD
                    .encode(identity.cluster_public().as_bytes()),
                pkarr_name: identity::pkarr_name(&identity.cluster_public()),
                created_at: &created_at,
                created_by: &id,
            })?);
            next_cluster.insert(
                "pubkey".into(),
                to_raw_value(
                    &base64::engine::general_purpose::STANDARD
                        .encode(identity.cluster_public().as_bytes()),
                )?,
            );
            next_cluster.insert(
                "pkarr_name".into(),
                to_raw_value(&identity::pkarr_name(&identity.cluster_public()))?,
            );
            if changed(cluster.as_ref(), &next_cluster) {
                batch.put(sys::CLUSTER, identity.cluster_id().as_str(), &next_cluster)?;
            }
        }
        Ok(())
    })?;
    let kind = if cluster.is_none() && (identity.founded() || node.is_none()) {
        Some(sys::KIND_CLUSTER_CREATED)
    } else if renewed {
        Some(sys::KIND_CERT_RENEWED)
    } else {
        None
    };
    if let Some(kind) = kind {
        sys_log.put(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::info(&log::now(), kind, Some(&id), "{}"),
        )?;
    }
    Ok(())
}

/// Turn what a log scan found into `sys_audit` rows (`spec/protocol.md §4.4`).
///
/// This lives on [`Node`] rather than on [`AppLog`] for one reason of order: `_sys` has to
/// be open before anything can be audited, and a log that reached into another log to
/// report itself would make that dependency impossible to see. Every app's diagnostics come
/// here, which is also why the app is named in the detail rather than assumed.
///
/// Rejections are reported **once**. The scan only offers an event whose `seq` is past the
/// head recorded in `local/state.jsonl`, so a bad line that has already been audited stays
/// in the log — `§3.1` forbids removing it — without producing a fresh row on every start.
///
/// When the scan was of `_sys` and found this node's own `_sys` file replaced by another
/// program, none of these rows can be written, because the node appends nothing to that
/// file again (`§3.1`). That is not an error here, as it is not in [`audit_replaced`]:
/// the caller goes on to rebuild the tables from the file as it is.
///
/// While this node's own `_sys` file ends in the middle of a line, no row can be written
/// either (`§4.1`), and that is not an error here for the same reason
/// ([`unless_sys_closed`]).
fn audit_recovery(sys_log: &mut AppLog, app: &str, recovered: &log::Recovered) -> Result<()> {
    let audited = audit_scan_findings(sys_log, app, recovered);
    match unless_sys_closed(sys_log, audited) {
        Err(Error::LogReplaced { .. }) if app == sys::SLUG => Ok(()),
        other => other,
    }
}

/// `result` of a row the node writes to `_sys` about itself, with the refusal it meets
/// while this node's own `_sys` file ends in the middle of a line taken as no row
/// written (`spec/protocol.md §4.1`). The node goes on without the row: it reads `_sys`
/// from the whole lines, the owner was told on standard error, and the Space settings
/// page says so and offers to set the line aside. A write the owner asked for is not
/// passed through here, so it fails with the message that says what to do.
fn unless_sys_closed<T: Default>(sys_log: &AppLog, result: Result<T>) -> Result<T> {
    match result {
        Err(Error::PartialLine { .. }) if sys_log.unfinished_line().is_some() => Ok(T::default()),
        other => other,
    }
}

/// [`audit_recovery`], with every failed write returned.
fn audit_scan_findings(sys_log: &mut AppLog, app: &str, recovered: &log::Recovered) -> Result<()> {
    for rejected in &recovered.rejected {
        let detail = serde_json::to_string(&serde_json::json!({
            "app": app,
            "dev": rejected.dev,
            "seq": rejected.seq,
            "ts": rejected.ts,
            "ahead_secs": rejected.ahead_secs,
            // The file name, never the full path. `sys_audit` is replicated (§3.10), and
            // this node's data root is nobody else's business.
            "segment": file_name(&rejected.segment),
            "offset": rejected.offset,
        }))?;
        let at = log::now();
        sys_log.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(
                &at,
                sys::KIND_EVENT_REJECTED,
                Some(rejected.dev.as_str()),
                &detail,
            ),
        )?;
    }

    // A batch that reached the disk short (`spec/protocol.md §4.1`): its lines are
    // skipped by every reader and stay in the file; the owner hears about it once.
    for short in &recovered.incomplete {
        let detail = serde_json::to_string(&serde_json::json!({
            "app": app,
            "dev": short.dev,
            "seq": short.seq,
            "expected": short.expected,
            "found": short.found,
            "segment": file_name(&short.segment),
            "offset": short.offset,
        }))?;
        let at = log::now();
        sys_log.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(
                &at,
                sys::KIND_BATCH_INCOMPLETE,
                Some(short.dev.as_str()),
                &detail,
            ),
        )?;
    }

    if let Some(skew) = &recovered.skew {
        let detail = serde_json::to_string(&serde_json::json!({
            "app": app,
            "tail_ts": skew.tail_ts,
            "behind_secs": skew.behind_secs,
        }))?;
        let at = log::now();
        // No subject. §3.10's subject is a device, app, or snapshot; this is about the
        // node's own clock, and `actor: system` already says whose.
        sys_log.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(&at, sys::KIND_CLOCK_SKEW, None, &detail),
        )?;
    }

    if let Some(reason) = &recovered.replaced {
        audit_replaced(sys_log, app, reason)?;
    }

    if let Some(unfinished) = &recovered.unfinished {
        audit_unfinished(sys_log, app, &unfinished.segment, unfinished.offset)?;
    }

    // Another device's file of this app that could not be read, left out until it can
    // (`spec/protocol.md §10.5`). The log said so on standard error as it found it.
    for left_out in &recovered.unreadable {
        let detail = serde_json::to_string(&serde_json::json!({
            "app": app,
            "segment": file_name(&left_out.segment),
            "device": left_out.dev,
        }))?;
        let at = log::now();
        sys_log.put_when_open(
            sys::AUDIT,
            &new_ulid(),
            &sys::AuditRow::warn(&at, sys::KIND_LOG_UNREADABLE, Some(app), &detail),
        )?;
    }

    Ok(())
}

/// Tell the owner that this node's own log file for `app` ends in the middle of a line
/// at `offset`, and that the node writes nothing to that log until the line is set aside
/// (`spec/protocol.md §4.1`): an `alert`, which the Space settings page shows, beside the
/// button on the Apps page. When the file is `_sys`'s own, the row cannot be written.
fn audit_unfinished(sys_log: &mut AppLog, app: &str, segment: &Path, offset: u64) -> Result<()> {
    let detail = serde_json::to_string(&serde_json::json!({
        "app": app,
        "segment": file_name(segment),
        "offset": offset,
    }))?;
    let at = log::now();
    let written = sys_log.put_when_open(
        sys::AUDIT,
        &new_ulid(),
        &sys::AuditRow::alert(&at, sys::KIND_LOG_UNFINISHED, Some(app), &detail),
    );
    unless_sys_closed(sys_log, written)
}

/// Tell the owner, once, that another program replaced this node's own log file for
/// `app` and the node stopped writing to it (`spec/protocol.md §3.1`): an `alert`, which
/// the node page shows. The writer already said so on standard error when it found it,
/// which is all there is when the file replaced is `_sys`'s own and the row cannot be
/// written.
fn audit_replaced(sys_log: &mut AppLog, app: &str, reason: &str) -> Result<()> {
    let detail = serde_json::to_string(&serde_json::json!({
        "app": app,
        "reason": reason,
    }))?;
    let at = log::now();
    let written = sys_log.put_when_open(
        sys::AUDIT,
        &new_ulid(),
        &sys::AuditRow::alert(&at, sys::KIND_LOG_REPLACED, Some(app), &detail),
    );
    match unless_sys_closed(sys_log, written) {
        Err(Error::LogReplaced { .. }) if app == sys::SLUG => Ok(()),
        other => other,
    }
}

/// Turn what a `spec/protocol.md §5.3` restore did into a `sys_audit` row, when it is
/// worth one. Returns whether a row was written.
///
/// Bounded on purpose, because `Store::refresh` runs per request and a row per refresh
/// would append to `sys_audit` forever:
///
/// - `restore.tier2` (warn) when CSV rescued a snapshot whose SQLite file failed, once per
///   `(tier, snapshot)` — `previous` is what `local/state.jsonl` last recorded.
/// - `restore.tier3` (alert, `§3.10`) when a snapshot that applied could not be read at
///   all, once per `(tier, snapshot)` likewise — or when the replay rebuilt a cache that
///   did not exist for a log that has events, which is `docs/backup-and-restore.md §3`'s
///   "I rebuilt from scratch" and happens once per deletion. Not on a first run, when the
///   only events are the ones this very open just wrote.
///
/// An *expected* tier 3 — no snapshot yet, a changed `schema.sql`, a tail that is not
/// causal — is not audited. `sys.v_health` still says what happened.
fn audit_restore(
    sys_log: &mut AppLog,
    app: &str,
    restored: &Restored,
    previous: Option<&RestoreRecord>,
    first_run: bool,
) -> Result<bool> {
    let transition =
        previous.is_none_or(|p| p.tier != restored.tier || p.snapshot != restored.snapshot);
    let (kind, alert) = match restored.tier {
        Tier::Sqlite => return Ok(false),
        Tier::Csv if transition => (sys::KIND_RESTORE_TIER2, false),
        Tier::Replay
            if (restored.unexpected() && transition) || (restored.from_scratch && !first_run) =>
        {
            (sys::KIND_RESTORE_TIER3, true)
        }
        _ => return Ok(false),
    };

    let detail = serde_json::to_string(&serde_json::json!({
        "app": app,
        "tier": restored.tier.as_u8(),
        "snapshot": restored.snapshot,
        "skipped": restored.skipped,
        "from_scratch": restored.from_scratch,
    }))?;
    let at = log::now();
    let subject = restored.snapshot.as_deref().unwrap_or(app);
    let row = if alert {
        sys::AuditRow::alert(&at, kind, Some(subject), &detail)
    } else {
        sys::AuditRow::warn(&at, kind, Some(subject), &detail)
    };
    let written = sys_log
        .put_when_open(sys::AUDIT, &new_ulid(), &row)
        .map(|()| true);
    unless_sys_closed(sys_log, written)
}

/// A fresh ULID, Crockford Base32, 26 characters (`spec/protocol.md §4.1`) — the default
/// row key, minted by whoever writes the row: `pv.ulid()`, the data API, and an
/// embedder's [`Event::put`].
#[must_use]
pub fn new_ulid() -> String {
    ulid::Ulid::generate().to_string()
}

/// The last component of a path, for a message that must not carry a filesystem layout.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Versions of the two foreign engines statically linked into this build.
///
/// Reported by `privatium` so the number CI prints for binary size is the size of a
/// binary that genuinely contains both engines, rather than one where the linker
/// discarded them as unreferenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedEngines {
    /// SQLite's own `sqlite_version()`, e.g. `3.53.2`.
    pub sqlite: String,
    /// Lua's `_VERSION`, which must be `Lua 5.4` — not LuaJIT, not Luau (`AGENTS.md`).
    pub lua: String,
}

/// Failures of the linkage probe.
#[derive(Debug, Error)]
pub enum EngineError {
    /// SQLite linked but did not answer.
    #[error("bundled SQLite failed to answer sqlite_version(): {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Lua linked but did not answer.
    #[error("vendored Lua failed to answer _VERSION: {0}")]
    Lua(#[from] mlua::Error),
}

/// Open an in-memory SQLite database and a fresh Lua state, and ask each its version.
///
/// This exists to fail loudly on any platform where the bundled C build of either engine
/// is broken, rather than deep in the store or the Lua host, where there is real code to
/// blame it on.
pub fn linked_engines() -> std::result::Result<LinkedEngines, EngineError> {
    let conn = rusqlite::Connection::open_in_memory()?;
    let sqlite: String = conn.query_row("SELECT sqlite_version()", [], |row| row.get(0))?;

    let lua = mlua::Lua::new();
    let lua: String = lua.load("return _VERSION").eval()?;

    Ok(LinkedEngines { sqlite, lua })
}
