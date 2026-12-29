// This file is part of Privatium
// crates/privatium-core/src/config.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: Where the node's data lives (spec/protocol.md §3) and what config.toml may say about it.
//          Both halves are here because --data-dir picks the root and --config defaults to a
//          file inside it, so neither resolves without the other.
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
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::Deserialize;

use crate::{Error, Result, io_at};

/// `spec/cli.md §2`. Ports below 1024 are never used (`AGENTS.md` 8).
pub const DEFAULT_PORT: u16 = 8420;

/// The lowest HTTP port a node listens on (`spec/protocol.md §6.6`). Most systems keep
/// the ports below it for programs with administrator rights.
pub const MIN_PORT: u16 = 1024;

/// Whether `port` may be named as the node's HTTP port: [`MIN_PORT`] or higher, or 0.
///
/// Port 0 is not a port to listen on. It asks the operating system to choose a free
/// port, and the ranges systems choose from are all above [`MIN_PORT`].
#[must_use]
pub fn is_allowed_port(port: u16) -> bool {
    port == 0 || port >= MIN_PORT
}

/// The XDG directory name, which is also the crate name, the binary name, and the mDNS
/// service type (`docs/naming.md`).
const DIR_NAME: &str = "privatium";

/// The folder beside the executable that makes an installation portable
/// (`spec/cli.md §1`): when it exists, it is the data root.
pub const PORTABLE_DIR: &str = "privatium-data";

/// Which rule of `spec/cli.md §1` chose the data root, most explicit first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootSource {
    /// `--data-dir`, or a program that named the root itself.
    Flag,
    /// A [`PORTABLE_DIR`] folder beside the executable.
    Portable,
    /// The platform data directory.
    Platform,
}

impl RootSource {
    /// The reason in words, for the line a start prints beside the path.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Flag => "named on the command line",
            Self::Portable => "the privatium-data folder beside the program",
            Self::Platform => "the platform data directory",
        }
    }
}

/// Every path under the node's data root, resolved once.
///
/// `spec/protocol.md §3` fixes this layout. It is reproduced here as accessors rather than
/// as string concatenation at call sites so that a rename is one edit, and so that no
/// caller can invent a directory the spec does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
    config: PathBuf,
    source: RootSource,
    unused_platform_root: Option<PathBuf>,
}

impl Paths {
    /// Resolve from the two CLI flags of `spec/cli.md §1`, either of which may be absent.
    ///
    /// The root is `--data-dir` when given; else a [`PORTABLE_DIR`] folder beside the
    /// running executable when one exists; else the platform data directory. `--config`
    /// defaults to `config.toml` inside whatever root was chosen.
    pub fn resolve(data_dir: Option<&Path>, config: Option<&Path>) -> Result<Self> {
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        Self::resolve_beside(data_dir, config, beside.as_deref())
    }

    /// [`resolve`](Self::resolve) with the executable's directory supplied — `None` when
    /// it is unknown — so the precedence can be held to a test without a binary.
    pub fn resolve_beside(
        data_dir: Option<&Path>,
        config: Option<&Path>,
        beside: Option<&Path>,
    ) -> Result<Self> {
        Self::resolve_among(data_dir, config, beside, default_root)
    }

    /// [`resolve_beside`](Self::resolve_beside) with the platform data directory supplied
    /// as well, so a test can hold the rules to folders of its own. `platform` is asked
    /// only when no `--data-dir` was given.
    pub(crate) fn resolve_among(
        data_dir: Option<&Path>,
        config: Option<&Path>,
        beside: Option<&Path>,
        platform: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Self> {
        let (root, source, unused_platform_root) = match data_dir {
            Some(explicit) => (explicit.to_path_buf(), RootSource::Flag, None),
            None => match beside.map(|dir| dir.join(PORTABLE_DIR)) {
                Some(portable) if portable.is_dir() => {
                    // A platform directory that cannot be found is not an error here:
                    // the portable folder is the root either way.
                    let unused = platform()
                        .ok()
                        .filter(|other| *other != portable && other.join("data").is_dir());
                    (portable, RootSource::Portable, unused)
                }
                _ => (platform()?, RootSource::Platform, None),
            },
        };
        Ok(Self {
            config: config.map_or_else(|| root.join("config.toml"), Path::to_path_buf),
            root,
            source,
            unused_platform_root,
        })
    }

    /// Resolve against an explicit root, with the default config location inside it.
    #[must_use]
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config: root.join("config.toml"),
            root,
            source: RootSource::Flag,
            unused_platform_root: None,
        }
    }

    /// The data root. Every other path here is below it.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Which rule chose the root (`spec/cli.md §1`).
    #[must_use]
    pub fn source(&self) -> RootSource {
        self.source
    }

    /// The platform data directory, when the root is the portable folder and the
    /// platform directory holds a `data/` folder of its own; `None` in every other case.
    ///
    /// An owner who makes the portable folder after using the program gets a new, empty
    /// space, and their earlier records stay in the platform directory. A start and the
    /// launcher name this folder so the owner can find them.
    #[must_use]
    pub fn unused_platform_root(&self) -> Option<&Path> {
        self.unused_platform_root.as_deref()
    }

    /// `config.toml`. May be outside the root if `--config` said so.
    #[must_use]
    pub fn config_file(&self) -> &Path {
        &self.config
    }

    /// `identity/` — the keypair. Never synced, never in `data/`.
    #[must_use]
    pub fn identity_dir(&self) -> PathBuf {
        self.root.join("identity")
    }

    /// `identity/node.key`, mode `0600` (`spec/protocol.md §2.1`).
    #[must_use]
    pub fn node_key(&self) -> PathBuf {
        self.identity_dir().join("node.key")
    }

    /// `identity/cluster.key`, mode `0600` (`spec/protocol.md §2.3`).
    #[must_use]
    pub fn cluster_key(&self) -> PathBuf {
        self.identity_dir().join("cluster.key")
    }

    /// `identity/node.pub`.
    #[must_use]
    pub fn node_pub(&self) -> PathBuf {
        self.identity_dir().join("node.pub")
    }

    /// `apps/` — owner-installed app folders.
    #[must_use]
    pub fn apps_dir(&self) -> PathBuf {
        self.root.join("apps")
    }

    /// `data/` — the only thing that must be backed up.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    /// `data/<slug>/log/` — every log file of one app, this node's and its peers'.
    #[must_use]
    pub fn app_log_dir(&self, slug: &str) -> PathBuf {
        self.data_dir().join(slug).join("log")
    }

    /// `data/<slug>/log/<dev>.jsonl`.
    ///
    /// `§4.1` requires the `dev` field of every line to equal the filename, so this takes
    /// the same [`NodeId`](crate::NodeId) the writer stamps into the envelope.
    #[must_use]
    pub fn app_log(&self, slug: &str, dev: &crate::NodeId) -> PathBuf {
        self.app_log_dir(slug).join(format!("{dev}.jsonl"))
    }

    /// `data/<slug>/snap/`.
    #[must_use]
    pub fn app_snap_dir(&self, slug: &str) -> PathBuf {
        self.data_dir().join(slug).join("snap")
    }

    /// `local/` — node-local state. Never synced, not required for restore.
    #[must_use]
    pub fn local_dir(&self) -> PathBuf {
        self.root.join("local")
    }

    /// `local/state.jsonl`. Absent until something records local state in it.
    #[must_use]
    pub fn local_state(&self) -> PathBuf {
        self.local_dir().join("state.jsonl")
    }

    /// `local/lock` — held exclusively by the process that has this root open
    /// (`spec/protocol.md §3.1`, [`DataLock`](crate::lock::DataLock)).
    #[must_use]
    pub fn local_lock(&self) -> PathBuf {
        self.local_dir().join(crate::lock::LOCK_FILE)
    }

    /// `local/port` — the port the running node bound, so `privatium pair` finds a node
    /// started with `--port` (`spec/cli.md §2`, `§8`). Present only while a node runs, or
    /// after one that did not stop cleanly.
    #[must_use]
    pub fn local_port(&self) -> PathBuf {
        self.local_dir().join("port")
    }

    /// `cache/` — fully disposable. Deleting it must lose zero data.
    #[must_use]
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// `cache/<slug>.sqlite`.
    #[must_use]
    pub fn app_cache_db(&self, slug: &str) -> PathBuf {
        self.cache_dir().join(format!("{slug}.sqlite"))
    }

    /// Create the directory tree of `spec/protocol.md §3`, and nothing else.
    ///
    /// Idempotent, so it runs on every start rather than only on the first. Files are not
    /// created here: `config.toml` is optional and recreatable
    /// (`docs/backup-and-restore.md §1`), and `local/state.jsonl` appears when something
    /// first has local state to record. Creating either as an empty placeholder would
    /// claim a first run had produced something it had not.
    ///
    /// Per-app `data/<slug>/` directories belong to the app loader. `_sys` is the one
    /// exception, because the framework's own log must exist before any app is read
    /// (`docs/plans/phase-1.md §2.6`).
    ///
    /// Every folder it adds is the owner's alone on Unix ([`create_private_dir_all`]). On
    /// Windows, which has no modes, `identity/` gets an access list for the owner's account
    /// and SYSTEM alone that inherits nothing from the root, and the other folders take the
    /// access of the folder above them. A folder that already exists keeps the
    /// permissions it has, and [`open_to_others`](Self::open_to_others) is how a start
    /// finds out that other accounts can open it.
    pub fn create_tree(&self) -> Result<()> {
        create_private_dir_all(&self.root).map_err(io_at(&self.root))?;
        let identity = self.identity_dir();
        crate::owner_only::create_dir(&identity).map_err(io_at(&identity))?;
        for dir in [
            self.apps_dir(),
            self.data_dir(),
            self.app_log_dir(crate::sys::SLUG),
            self.app_snap_dir(crate::sys::SLUG),
            self.local_dir(),
            self.cache_dir(),
        ] {
            create_private_dir_all(&dir).map_err(io_at(&dir))?;
        }
        Ok(())
    }

    /// Whether the drive that holds `identity/` can keep files from other accounts. Always
    /// on Unix; on Windows a drive formatted as FAT32 or exFAT cannot, and every account can
    /// open every file on it (`owner_only::keeps_access_lists`).
    #[must_use]
    pub fn keeps_files_private(&self) -> bool {
        crate::owner_only::keeps_access_lists(&self.identity_dir())
    }

    /// The data root, `identity/`, `node.key` and `cluster.key`, in that order, whichever
    /// of them other accounts on this computer can open: on Unix any permission for the
    /// group or for others, and on Windows an entry in the access list for another account
    /// (`owner_only::open_to_others`). A path that does not exist is not listed.
    ///
    /// On Windows the data root is not checked. The node leaves it with the access its
    /// parent folder gives, as [`create_tree`](Self::create_tree) says, so a warning about
    /// it would follow every start from a portable folder that Privatium made itself.
    #[must_use]
    pub fn open_to_others(&self) -> Vec<PathBuf> {
        let root = (!cfg!(windows)).then(|| self.root.clone());
        root.into_iter()
            .chain([self.identity_dir(), self.node_key(), self.cluster_key()])
            .filter(|path| crate::owner_only::open_to_others(path))
            .collect()
    }
}

/// The platform data directory, plus `privatium`.
///
/// `spec/protocol.md §3` pins Linux exactly — `$XDG_DATA_HOME/privatium`, falling back to
/// `~/.local/share/privatium` — and says "the platform equivalent elsewhere".
///
/// This is `data_local_dir`, not `data_dir`, and the difference matters on exactly one
/// platform. On Linux and macOS the two are the same path. On Windows `data_dir` is
/// `%APPDATA%`, which roams: a domain profile would copy `identity/node.key` to a second
/// machine, giving two machines one Node ID and two writers on one log file, against
/// `§3.1` and `AGENTS.md` 2. `%LOCALAPPDATA%` does not roam.
fn default_root() -> Result<PathBuf> {
    let base = BaseDirs::new().ok_or(Error::NoDataDir)?;
    Ok(base.data_local_dir().join(DIR_NAME))
}

/// Create `path` and every missing folder above it, each `0700` on Unix, so only the
/// account that runs Privatium can open what is kept there. A folder that already exists
/// keeps the mode it has.
///
/// Every folder a node creates in its data root goes through here: records are plain text
/// by design, and the data root may sit where other accounts can reach it, such as a
/// portable folder or a `--data-dir` outside the home folder. `spec/protocol.md §2.1`
/// pins only the mode of `node.key`; the folders are defence in depth around that, and
/// `docs/security.md §1` tells owners what the modes do and do not prevent.
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }

    builder.create(path)
}

/// `config.toml` (`spec/app-contract.md §2`, `spec/lua-api.md §5`).
///
/// Every key has a default and the whole file is optional, so a node starts with no
/// configuration at all. Unknown keys are rejected rather than ignored: a mistyped `prot`
/// that silently leaves the node on 8420 is a worse failure than one that refuses to
/// start and names the key. The cost is that a config written by a later version will not
/// load here, which is worth revisiting once the config surface grows past these two
/// tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// `[node]`.
    pub node: NodeConfig,
    /// `[lua]`.
    pub lua: LuaConfig,
}

impl Config {
    /// Load `config.toml`, or return the defaults if it is absent.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(io_at(path)(error)),
        };

        let config: Self = toml::from_str(&text).map_err(|source| Error::Config {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
        config.validate(path)?;
        Ok(config)
    }

    /// What this file can get wrong on its own: solo mode with no app named, an HTTP
    /// port below the lowest one allowed (`spec/protocol.md §6.6`), an `allowed_hosts`
    /// entry that is not a host name, and a `[lua]` limit outside its range.
    ///
    /// Whether the named app exists, whether its slug is well formed, and whether it is a
    /// reserved slug (`spec/protocol.md §1.1`) are all questions for the app loader, which
    /// is the only thing that can answer them.
    fn validate(&self, path: &Path) -> Result<()> {
        let invalid = |problem: String| Error::ConfigInvalid {
            path: path.to_path_buf(),
            problem,
        };
        if !is_allowed_port(self.node.port) {
            return Err(invalid(format!(
                "[node] port = {} is not allowed. Use a port from {MIN_PORT} to {}, such \
                     as {DEFAULT_PORT}.",
                self.node.port,
                u16::MAX
            )));
        }
        if let Some(entry) = self
            .node
            .allowed_hosts
            .iter()
            .find(|entry| !is_allowed_host_entry(entry))
        {
            return Err(invalid(format!(
                "[node] allowed_hosts has {entry:?}, which is not a host name. Write the name \
                 alone, with an optional port, such as \"proxy.example.org\" or \
                 \"proxy.example.org:8443\". Put an IPv6 address in brackets, such as \
                 \"[2001:db8::5]\"."
            )));
        }
        if self.node.mode == Mode::Solo && self.node.app.is_none() {
            return Err(invalid(
                "[node] mode = \"solo\" requires [node] app = \"<slug>\"".into(),
            ));
        }
        self.lua.validate().map_err(invalid)
    }
}

/// `[node]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NodeConfig {
    /// Host or solo (`spec/app-contract.md §2`). Embedded mode is a property of the
    /// program that links this crate, not a value this file can hold.
    pub mode: Mode,
    /// The single app, in solo mode.
    pub app: Option<String>,
    /// HTTP port. `spec/cli.md §2` defaults it to 8420; `--port` overrides for one run.
    /// 1024 or higher (`spec/protocol.md §6.6`), or 0 for a port the system chooses.
    pub port: u16,
    /// More names a device on another machine may use in `Host` to reach this node, such
    /// as a proxy's name or a DNS name, each with an optional port (`spec/protocol.md
    /// §8.4`). Empty by default: the node's own addresses and mDNS name need no entry.
    pub allowed_hosts: Vec<String>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Host,
            app: None,
            port: DEFAULT_PORT,
            allowed_hosts: Vec::new(),
        }
    }
}

/// Whether an `[node] allowed_hosts` entry is a host name or address with an optional
/// port, and nothing else: no scheme, path, user name or wildcard. An IPv6 address is
/// written in brackets, as a browser sends it in `Host`, so an entry that could never
/// match a request does not load.
fn is_allowed_host_entry(entry: &str) -> bool {
    if !crate::wire::is_authority(entry) || entry.starts_with(['.', ':']) {
        return false;
    }
    let (name_ok, port) = match entry.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((address, port)) => (address.parse::<std::net::Ipv6Addr>().is_ok(), port),
            None => return false,
        },
        None => {
            let (name, port) = entry.split_at(entry.find(':').unwrap_or(entry.len()));
            (!name.contains(['[', ']']), port)
        }
    };
    name_ok
        && (port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|port| port.parse::<u16>().is_ok()))
}

/// `[node] mode` (`spec/app-contract.md §2.1`, `§2.2`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Many apps at `/a/<slug>/`, with a launcher at `/`.
    #[default]
    Host,
    /// One app at `/`, no launcher and no prefix.
    Solo,
}

/// `[lua]` — the resource limits of `spec/lua-api.md §5`, all of which are REQUIRED.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LuaConfig {
    /// Instruction count per request.
    pub max_instructions: u64,
    /// Memory per VM, in megabytes.
    pub max_memory_mb: u64,
    /// Wall clock per request, in seconds.
    pub max_seconds: u64,
    /// VM pool size. Defaults to the CPU count.
    pub pool_size: usize,
}

impl Default for LuaConfig {
    fn default() -> Self {
        Self {
            max_instructions: 50_000_000,
            max_memory_mb: 64,
            max_seconds: 5,
            pool_size: std::thread::available_parallelism()
                .map_or(1, |cpus| cpus.get())
                .min(LuaConfig::MAX_POOL_SIZE),
        }
    }
}

impl LuaConfig {
    /// The longest wall clock a request may have: an hour.
    pub const MAX_SECONDS: u64 = 3_600;
    /// The most memory one VM may have, in megabytes: 64 GiB.
    pub const MAX_MEMORY_MB: u64 = 65_536;
    /// The most VMs one app's pool may hold. The node builds them all when the app loads.
    pub const MAX_POOL_SIZE: usize = 1_024;

    /// Each limit inside its range. Zero is refused everywhere: it would stop every request
    /// at once, build no VM, or (for memory) remove the limit `spec/lua-api.md §5` requires.
    /// A value past an upper bound is almost always a typing mistake, and a wall clock too
    /// large for the platform's clock used to stop the node at start.
    fn validate(&self) -> std::result::Result<(), String> {
        let outside = |key: &str, value: &dyn std::fmt::Display, range: &str, default: &str| {
            format!(
                "[lua] {key} = {value} is not allowed. Use {range}, or delete the line to use \
                 the default of {default}."
            )
        };
        if !(1..=Self::MAX_SECONDS).contains(&self.max_seconds) {
            return Err(outside(
                "max_seconds",
                &self.max_seconds,
                &format!("a number from 1 to {} seconds", Self::MAX_SECONDS),
                "5 seconds",
            ));
        }
        if !(1..=Self::MAX_MEMORY_MB).contains(&self.max_memory_mb) {
            return Err(outside(
                "max_memory_mb",
                &self.max_memory_mb,
                &format!("a number from 1 to {} megabytes", Self::MAX_MEMORY_MB),
                "64 megabytes",
            ));
        }
        if self.max_instructions == 0 {
            return Err(outside(
                "max_instructions",
                &self.max_instructions,
                "a number of 1 or more",
                "50000000",
            ));
        }
        if !(1..=Self::MAX_POOL_SIZE).contains(&self.pool_size) {
            return Err(outside(
                "pool_size",
                &self.pool_size,
                &format!("a number from 1 to {}", Self::MAX_POOL_SIZE),
                "the number of processor cores",
            ));
        }
        Ok(())
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let config = Config::default();
        assert_eq!(config.node.mode, Mode::Host);
        assert_eq!(config.node.port, 8420);
        assert_eq!(config.lua.max_instructions, 50_000_000);
        assert_eq!(config.lua.max_memory_mb, 64);
        assert_eq!(config.lua.max_seconds, 5);
        assert!(config.lua.pool_size >= 1);
    }

    #[test]
    fn a_partial_table_keeps_the_other_defaults() {
        let config: Config = toml::from_str("[node]\nport = 9000\n").unwrap();
        assert_eq!(config.node.port, 9000);
        assert_eq!(config.node.mode, Mode::Host);
        assert_eq!(config.lua.max_memory_mb, 64);
    }

    #[test]
    fn solo_mode_parses_the_app_contract_example() {
        let config: Config =
            toml::from_str("[node]\nmode = \"solo\"\napp  = \"medtracker\"\n").unwrap();
        assert_eq!(config.node.mode, Mode::Solo);
        assert_eq!(config.node.app.as_deref(), Some("medtracker"));
    }

    /// Write `text` as a config file and load it.
    fn load_text(text: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        Config::load(&path)
    }

    /// `spec/lua-api.md §5` — a `[lua]` value outside its range stops the node at start
    /// with a message naming the setting and the range, never a panic.
    #[test]
    fn test_spec_lua_5_a_limit_outside_its_range_is_refused_naming_the_setting() {
        for (line, key, range) in [
            (
                "max_seconds = 18446744073709551615",
                "max_seconds",
                "1 to 3600",
            ),
            ("max_seconds = 0", "max_seconds", "1 to 3600"),
            ("max_seconds = 3601", "max_seconds", "1 to 3600"),
            ("max_memory_mb = 0", "max_memory_mb", "1 to 65536"),
            ("max_memory_mb = 65537", "max_memory_mb", "1 to 65536"),
            ("max_instructions = 0", "max_instructions", "1 or more"),
            ("pool_size = 0", "pool_size", "1 to 1024"),
            ("pool_size = 100000", "pool_size", "1 to 1024"),
        ] {
            let error = load_text(&format!("[lua]\n{line}\n")).unwrap_err();
            let text = error.to_string();
            assert!(
                matches!(error, Error::ConfigInvalid { .. }),
                "{line}: {text}"
            );
            assert!(text.contains(&format!("[lua] {key}")), "{line}: {text}");
            assert!(text.contains(range), "{line}: {text}");
            assert!(text.contains("config.toml"), "{line}: {text}");
        }
    }

    #[test]
    fn the_lua_limits_at_their_bounds_and_the_defaults_load() {
        let config = load_text(
            "[lua]\nmax_seconds = 3600\nmax_memory_mb = 65536\n\
             max_instructions = 18446744073709551615\npool_size = 1024\n",
        )
        .unwrap();
        assert_eq!(config.lua.max_seconds, 3600);
        let config =
            load_text("[lua]\nmax_seconds = 1\nmax_memory_mb = 1\npool_size = 1\n").unwrap();
        assert_eq!(config.lua.pool_size, 1);
        let defaults = load_text("[node]\nport = 9000\n").unwrap();
        assert_eq!(defaults.lua, LuaConfig::default());
    }

    #[test]
    fn an_unknown_key_is_an_error_and_names_itself() {
        let error = toml::from_str::<Config>("[node]\nprot = 8421\n").unwrap_err();
        assert!(error.to_string().contains("prot"), "{error}");
    }

    #[test]
    fn an_unknown_table_is_an_error() {
        assert!(toml::from_str::<Config>("[discovery]\nmdns = true\n").is_err());
    }

    /// `spec/cli.md §1` — `--data-dir` first, then a `privatium-data` folder beside the
    /// executable, then the platform directory; a file of that name beside the
    /// executable is not a folder and counts for nothing.
    #[test]
    fn test_spec_cli_1_data_root_precedence_is_flag_then_portable_then_platform() {
        let beside = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();

        let platform = Paths::resolve_beside(None, None, Some(beside.path())).unwrap();
        assert_eq!(platform.source(), RootSource::Platform);
        assert!(!platform.root().starts_with(beside.path()));

        std::fs::write(beside.path().join(PORTABLE_DIR), "not a folder").unwrap();
        let still = Paths::resolve_beside(None, None, Some(beside.path())).unwrap();
        assert_eq!(still.source(), RootSource::Platform);
        std::fs::remove_file(beside.path().join(PORTABLE_DIR)).unwrap();

        std::fs::create_dir(beside.path().join(PORTABLE_DIR)).unwrap();
        let portable = Paths::resolve_beside(None, None, Some(beside.path())).unwrap();
        assert_eq!(portable.source(), RootSource::Portable);
        assert_eq!(portable.root(), beside.path().join(PORTABLE_DIR));
        assert_eq!(
            portable.config_file(),
            beside.path().join(PORTABLE_DIR).join("config.toml")
        );

        let flagged =
            Paths::resolve_beside(Some(elsewhere.path()), None, Some(beside.path())).unwrap();
        assert_eq!(flagged.source(), RootSource::Flag);
        assert_eq!(flagged.root(), elsewhere.path());
        let unknown = Paths::resolve_beside(Some(elsewhere.path()), None, None).unwrap();
        assert_eq!(unknown.source(), RootSource::Flag);
        assert_eq!(Paths::rooted("/tmp/root").source(), RootSource::Flag);
    }

    /// The mode bits of a folder, without the file type.
    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// On Unix every folder the tree adds is `0700`, the root among them, so other
    /// accounts on the computer cannot open what the node keeps there.
    #[cfg(unix)]
    #[test]
    fn the_tree_is_created_for_the_owner_alone() {
        let parent = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(parent.path().join("root"));
        paths.create_tree().unwrap();
        for dir in [
            paths.root().to_path_buf(),
            paths.identity_dir(),
            paths.apps_dir(),
            paths.data_dir(),
            paths.app_log_dir(crate::sys::SLUG),
            paths.app_snap_dir(crate::sys::SLUG),
            paths.local_dir(),
            paths.cache_dir(),
        ] {
            assert_eq!(mode_of(&dir), 0o700, "{}", dir.display());
        }
        assert!(paths.open_to_others().is_empty());
    }

    /// A folder that already exists keeps its mode, and one other accounts can open is
    /// reported, so a start can say so instead of changing it.
    #[cfg(unix)]
    #[test]
    fn an_existing_root_keeps_its_mode_and_is_reported_when_open() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let paths = Paths::rooted(&root);
        paths.create_tree().unwrap();
        assert_eq!(mode_of(&root), 0o755, "an existing folder keeps its mode");
        assert_eq!(paths.open_to_others(), vec![root.clone()]);

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(paths.identity_dir(), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        assert_eq!(paths.open_to_others(), vec![paths.identity_dir()]);
        std::fs::set_permissions(paths.identity_dir(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        assert!(paths.open_to_others().is_empty());
    }

    /// On Windows the keys and `identity/` are the owner's alone even under a data root
    /// that lets every account read, and that root is not reported, since the node gives
    /// it the access of its parent folder by design.
    #[cfg(windows)]
    #[test]
    fn on_windows_the_keys_are_for_the_owner_alone_under_an_open_root() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        std::fs::create_dir(&root).unwrap();
        // Everyone (S-1-1-0) may read the root and what is made inside it.
        let status = std::process::Command::new("icacls")
            .arg(&root)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls failed");
        let paths = Paths::rooted(&root);
        paths.create_tree().unwrap();
        crate::Identity::load_or_create(&paths.identity_dir()).unwrap();
        assert!(paths.node_key().is_file() && paths.cluster_key().is_file());

        assert!(crate::owner_only::open_to_others(&root));
        assert!(crate::owner_only::open_to_others(&paths.data_dir()));
        assert!(
            paths.open_to_others().is_empty(),
            "{:?}",
            paths.open_to_others()
        );
    }

    /// A private key other accounts can open is reported beside the folders, and one
    /// that is the owner's alone, or missing, is not.
    #[cfg(unix)]
    #[test]
    fn a_key_file_others_can_open_is_reported() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(parent.path().join("root"));
        paths.create_tree().unwrap();
        for key in [paths.node_key(), paths.cluster_key()] {
            std::fs::write(&key, b"synthetic").unwrap();
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(paths.open_to_others().is_empty());

        std::fs::set_permissions(paths.cluster_key(), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert_eq!(paths.open_to_others(), vec![paths.cluster_key()]);
        std::fs::set_permissions(paths.node_key(), std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            paths.open_to_others(),
            vec![paths.node_key(), paths.cluster_key()]
        );
        std::fs::remove_file(paths.node_key()).unwrap();
        assert_eq!(paths.open_to_others(), vec![paths.cluster_key()]);
    }

    #[test]
    fn paths_follow_the_section_3_layout() {
        let paths = Paths::rooted("/tmp/root");
        let id = crate::NodeId::derive(
            &ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]).verifying_key(),
        );

        assert!(paths.node_key().ends_with("identity/node.key"));
        assert!(paths.app_snap_dir("hello").ends_with("data/hello/snap"));
        assert!(paths.local_state().ends_with("local/state.jsonl"));
        assert!(paths.app_cache_db("hello").ends_with("cache/hello.sqlite"));
        assert!(
            paths
                .app_log("hello", &id)
                .ends_with(format!("data/hello/log/{id}.jsonl"))
        );
    }

    /// A portable folder made after the platform folder was used starts a new, empty
    /// space. The platform folder is reported then, and only then, so a start and the
    /// launcher can say where the earlier records are.
    #[test]
    fn the_portable_root_reports_a_platform_folder_that_holds_data() {
        let beside = tempfile::tempdir().unwrap();
        let platform = tempfile::tempdir().unwrap();
        let named = tempfile::tempdir().unwrap();
        let resolve = |data_dir: Option<&Path>| {
            Paths::resolve_among(data_dir, None, Some(beside.path()), || {
                Ok(platform.path().to_path_buf())
            })
            .unwrap()
        };

        std::fs::create_dir(platform.path().join("data")).unwrap();
        let in_use = resolve(None);
        assert_eq!(in_use.source(), RootSource::Platform);
        assert_eq!(in_use.root(), platform.path());
        assert_eq!(in_use.unused_platform_root(), None);

        std::fs::create_dir(beside.path().join(PORTABLE_DIR)).unwrap();
        let portable = resolve(None);
        assert_eq!(portable.source(), RootSource::Portable);
        assert_eq!(portable.unused_platform_root(), Some(platform.path()));
        assert_eq!(resolve(Some(named.path())).unused_platform_root(), None);

        // A platform folder with no `data/` in it was never a space, and a file named
        // `data` is not a folder of records.
        std::fs::remove_dir(platform.path().join("data")).unwrap();
        assert_eq!(resolve(None).unused_platform_root(), None);
        std::fs::write(platform.path().join("data"), "not a folder").unwrap();
        assert_eq!(resolve(None).unused_platform_root(), None);

        // With no platform directory to find, the portable folder still resolves.
        let unknown =
            Paths::resolve_among(None, None, Some(beside.path()), || Err(Error::NoDataDir))
                .unwrap();
        assert_eq!(unknown.source(), RootSource::Portable);
        assert_eq!(unknown.unused_platform_root(), None);
        assert_eq!(Paths::rooted("/tmp/root").unused_platform_root(), None);
    }

    /// `spec/protocol.md §6.6` — the HTTP port MUST be 1024 or higher. A `config.toml`
    /// that names a lower one does not load, and the error names the file, the value and
    /// the ports that are allowed. Port 0 is not a port to listen on: it asks the
    /// operating system to choose one.
    #[test]
    fn test_spec_6_6_config_refuses_an_http_port_below_1024() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for port in [1u16, 80, 1023] {
            std::fs::write(&path, format!("[node]\nport = {port}\n")).unwrap();
            let error = Config::load(&path).unwrap_err();
            assert!(matches!(error, Error::ConfigInvalid { .. }), "{error:?}");
            let text = error.to_string();
            assert!(text.contains("config.toml"), "{text}");
            assert!(text.contains(&format!("port = {port}")), "{text}");
            assert!(text.contains("1024 to 65535"), "{text}");
        }
        for port in [0u16, 1024, 8420, 65535] {
            std::fs::write(&path, format!("[node]\nport = {port}\n")).unwrap();
            assert_eq!(Config::load(&path).unwrap().node.port, port);
        }
        assert!(!is_allowed_port(1023));
        assert!(is_allowed_port(MIN_PORT));
        assert!(is_allowed_port(0));
    }

    /// `[node] allowed_hosts` takes host names and addresses, each with an optional port.
    /// An entry with a scheme, a path or a wildcard does not load, and the error names the
    /// file, the key and the entry, and shows what to write instead.
    #[test]
    fn allowed_hosts_takes_names_and_refuses_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[node]\nallowed_hosts = [\"proxy.example.test\", \"203.0.113.5:8443\", \"[2001:db8::5]\"]\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(&path).unwrap().node.allowed_hosts,
            ["proxy.example.test", "203.0.113.5:8443", "[2001:db8::5]"]
        );
        for bad in [
            "https://proxy.example.test",
            "proxy.example.test/",
            "*.example.test",
            "user@proxy.example.test",
            "",
            ":8443",
            "proxy example",
            "2001:db8::5",
            "proxy.example.test:",
            "proxy.example.test:https",
            "proxy.example.test:99999",
            "[2001:db8::5",
            "[2001:db8::5]x",
            "[proxy.example.test]",
            "proxy[1].example.test",
        ] {
            std::fs::write(&path, format!("[node]\nallowed_hosts = [{bad:?}]\n")).unwrap();
            let error = Config::load(&path).unwrap_err();
            assert!(
                matches!(error, Error::ConfigInvalid { .. }),
                "{bad}: {error:?}"
            );
            let text = error.to_string();
            assert!(text.contains("config.toml"), "{text}");
            assert!(text.contains("allowed_hosts"), "{text}");
            assert!(text.contains(&format!("{bad:?}")), "{text}");
            assert!(text.contains("proxy.example.org"), "{text}");
        }
        assert!(Config::default().node.allowed_hosts.is_empty());
    }
}
