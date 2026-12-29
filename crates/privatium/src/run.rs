// This file is part of Privatium
// crates/privatium/src/run.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-04
// Last Modified: 2026-12-28
// Summary: Bare `privatium` (spec/cli.md §2) and `privatium dev` (§3): write the example apps on a
//          first run, open the node, apply the run's overrides, load every app, bind the LAN,
//          start discovery on the bound port, and serve `core::handle` until Ctrl-C. `dev` is
//          the same node with the app named — the reloading is the host's own, a stat on the
//          next request (§3, spec/lua-api.md §7), so there is nothing for this file to watch.
//          The weekly snapshots of spec/protocol.md §5 are written by a daily pass here, since
//          a node with no request loop of its own had nobody to write them, and the same pass
//          renews the node certificate when it is due (§2.3.1). While it serves, the bound port
//          is in local/port, so `privatium pair` finds a node started with --port (§2, §8).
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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use privatium::adapter;
use privatium_core::store::snapshot;
use privatium_core::{Handler, Mode, Node, Paths};

use crate::cli::Global;
use crate::{new, node};

/// What `run` and `dev` pass in.
pub struct Options {
    /// `--port`: for this run, never written to `config.toml`.
    pub port: Option<u16>,
    /// `--solo <slug>`: overrides `[node] mode` for this run (`§2`).
    pub solo: Option<String>,
    /// `--no-discovery`: start neither mDNS nor the UDP responder (`§2`).
    pub no_discovery: bool,
    /// `--open`: a browser on the node — or on the app, under `dev --app`.
    pub open: bool,
    /// `dev --app <slug>`: the app being edited, named in the URL printed and opened.
    pub dev_app: Option<String>,
    /// Whether this is `dev`.
    pub dev: bool,
}

/// How often the node checks whether a snapshot is due (`spec/data-dictionary.md §3.6`,
/// `snapshot.interval_days`, seven by default). Once a day is plenty for a weekly policy
/// and costs a directory listing per app.
const MAINTENANCE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

pub fn run(global: &Global, options: Options) -> Result<u8> {
    write_examples_on_first_run(global)?;
    let mut node = node::open(global)?;
    apply_overrides(&mut node, &options)?;
    let report = node.load_apps(&node::roots(&node))?;
    node::print_report(&report, global.verbose || options.dev);
    // Solo mode has no launcher, so there is nowhere to answer and nothing to point at.
    if node.welcome_asked() && node.config().node.mode == Mode::Host {
        eprintln!(
            "privatium: open the launcher to say whether this is your first Privatium \
             computer; the example apps get example records only if it is \
             (spec/app-contract.md §9)"
        );
    }

    // `dev --app`: the app must be running, and its folder is what the owner edits.
    let mut dev_mount = None;
    if let Some(slug) = &options.dev_app {
        match node.app(slug) {
            Some(app) => {
                eprintln!(
                    "privatium dev: {slug} at {} — a save is served on the next request, \
                     with no restart (spec/cli.md §3)",
                    app.dir()
                        .map_or_else(|| "(no folder)".to_owned(), |dir| dir.display().to_string())
                );
                dev_mount = app.mount().map(str::to_owned);
            }
            None => {
                let why = node::failure_of(&report, slug)
                    .unwrap_or_else(|| "no such app under apps/ (spec/cli.md §3)".to_owned());
                bail!("dev --app {slug}: {why}");
            }
        }
    }

    let port = node.config().node.port;
    let port_file = node.paths().local_port();
    let slugs: Vec<String> = report.loaded.clone();
    let handler = Arc::new(Handler::new(node, report));

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            // Room for the connections the adapter allows (src/connections.rs). A limit the
            // system refuses to raise leaves the adapter allowing fewer.
            privatium::connections::raise_descriptor_limit();
            let listener = adapter::bind(port).await.map_err(|error| {
                let said = bind_failure(port, error.kind());
                anyhow::Error::new(error).context(said)
            })?;
            let addr = listener.local_addr()?;
            // Before the announce line, so whoever reads that line finds the file too.
            let _recorded = PortFile::write(port_file, addr.port());
            print!("{}", adapter::announce(addr));
            // Where the data is and which rule of spec/cli.md §1 put it there, every
            // start: the platform directory is hidden on Windows, and a portable folder
            // beside the program is easy to forget.
            {
                let node = handler
                    .node()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                eprintln!(
                    "privatium: data in {} ({})",
                    node.paths().root().display(),
                    node.paths().source().describe()
                );
                // The node creates its folders and keys for the owner alone and never
                // changes the permissions of ones that already exist, so a folder or key
                // others can open is said here, with how to close it.
                if let Some(warning) = open_folder_warning(node.paths()) {
                    eprintln!("{warning}");
                }
                // A portable folder made after the platform directory was used starts a
                // new space, and nothing else says where the earlier records are.
                if let Some(other) = node.paths().unused_platform_root() {
                    eprintln!(
                        "privatium: there is also a data folder at {}, which this run does \
                         not use. If the records you expect are missing, look in that \
                         folder. Stop Privatium, then either remove the {portable} folder to \
                         use that folder again, or empty the {portable} folder and move that \
                         folder's contents into it.",
                        other.display(),
                        portable = privatium_core::PORTABLE_DIR
                    );
                }
                // An expired or revoked node serves its owner alone (spec/protocol.md
                // §2.3.1, §2.3.4); said here as well as on the settings page.
                // A space with no other space of its cluster left renewed its own expired
                // certificate at start, so only one with other members is told to wait.
                if node.renewed_alone() {
                    eprintln!(
                        "privatium: this space's certificate had expired; no other space of its \
                         cluster is left, so it renewed the certificate itself and paired \
                         devices can connect again (spec/protocol.md §2.3.1)"
                    );
                }
                match node.standing(jiff::Timestamp::now()) {
                    Ok(privatium_core::Standing::Expired) => eprintln!(
                        "privatium: this space's certificate has expired; it serves this computer \
                         alone until another space of its cluster re-admits it: run \
                         `privatium pair --node` on one of the two and `privatium pair --join` \
                         on the other. If the other spaces are gone for good, revoke them on the \
                         Devices settings page, and this space renews its certificate at its \
                         next daily check or start (spec/protocol.md §2.3.1)"
                    ),
                    Ok(privatium_core::Standing::Revoked) => eprintln!(
                        "privatium: this space was revoked from its cluster; it serves this computer \
                         alone, and a fresh identity is needed to join again (spec/protocol.md §2.3.4)"
                    ),
                    _ => {}
                }
            }
            if global.verbose {
                match adapter::other_urls(addr.port()) {
                    Ok(urls) => for url in urls { eprintln!("privatium: interface at {url}"); },
                    Err(_) => eprintln!("privatium: could not enumerate other interfaces; use the announced address"),
                }
            }
            // The port is settled only now (`--port 0` asks the OS), and it is what the
            // pairing URL and the TXT record's `p` key carry; discovery starts on it.
            start_discovery(&handler, addr.port(), options.no_discovery, global.verbose)?;
            // A space that cannot sync still serves its owner, so a refusal here is
            // reported and nothing more (`spec/protocol.md §2.3.1`).
            let wake = {
                let mut node = handler
                    .node()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Err(error) = node.start_sync() {
                    eprintln!("privatium: synchronization did not start: {error}");
                }
                node.sync_events()
            };
            let drain = tokio::spawn(drain_on_sync(Arc::clone(&handler), wake));
            let origin = format!("http://127.0.0.1:{}", addr.port());
            let url = match &dev_mount {
                Some(mount) => format!("{origin}{mount}"),
                None => format!("{origin}/"),
            };
            if let Some(slug) = &options.dev_app {
                println!("privatium: {slug} at {url}");
            }
            if options.open {
                if !options.dev {
                    print_qr_and_first_run_code(&handler)?;
                }
                node::open_browser(&url);
            }

            let maintenance = tokio::spawn(maintain_daily(
                Arc::clone(&handler),
                slugs,
                global.verbose || options.dev,
            ));

            // `biased` polls the Ctrl-C branch first, which is when its handler is installed,
            // so Ctrl-C is caught, and local/port removed, from before the first request.
            let served = tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c() => {
                    signal.context("waiting for Ctrl-C")?;
                    eprintln!("privatium: stopping");
                    Ok(())
                }
                result = adapter::serve(listener, Arc::clone(&handler)) => result.map_err(anyhow::Error::from),
            };
            maintenance.abort();
            drain.abort();
            flush(&handler);
            served
        })?;
    Ok(0)
}

/// Socket arrivals need a drain even while every app is idle (spec/protocol.md §10.2).
async fn drain_on_sync(handler: Arc<Handler>, mut wake: Option<tokio::sync::watch::Receiver<u64>>) {
    loop {
        if wake.is_none() {
            // Re-admission can make a node that started expired a member again.
            // The daemon owns automatic startup; an embedder opts in with start_sync.
            // Reading the node's standing reads `_sys`, so it is done on a blocking thread.
            wake = handler
                .with_node(|node| {
                    if !node
                        .standing(jiff::Timestamp::now())
                        .is_ok_and(|s| s == privatium_core::Standing::Member)
                    {
                        return None;
                    }
                    if let Err(error) = node.start_sync() {
                        eprintln!("privatium: synchronization did not start: {error}");
                    }
                    node.sync_events()
                })
                .await;
            if wake.is_none() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        }
        if let Err(error) = handler.drain_sync().await {
            eprintln!(
                "privatium: synchronized data could not be applied, and the node tries again when more arrives: {error}"
            );
        }
        if let Some(receiver) = &mut wake
            && receiver.changed().await.is_err()
        {
            wake = None;
        }
    }
}

/// The first run of `§2`: an `apps/` that holds no app folder gets the example apps
/// written into it before the node opens, so the launcher is never empty — on a data
/// directory that is brand new and on one that was used before the binary carried the
/// examples alike. A checkout already mounts the repository's copies as `bundled`
/// (`node::checkout_apps`) and gets nothing written, since a second copy of each slug
/// would shadow the one the developer is editing.
fn write_examples_on_first_run(global: &Global) -> Result<()> {
    let paths = node::paths(global)?;
    if !node::apps_dir_is_empty(&paths) {
        return Ok(());
    }
    if node::checkout_apps().is_some() {
        if global.verbose {
            eprintln!(
                "privatium: running from a checkout — the repository's apps/ serves the \
                 example apps, so none are written to {}",
                paths.apps_dir().display()
            );
        }
        return Ok(());
    }
    let apps_dir = paths.apps_dir();
    let written = new::write_examples(&apps_dir)
        .with_context(|| format!("writing the example apps to {}", apps_dir.display()))?;
    eprintln!(
        "privatium: no apps yet — {} example app(s) written to {} ({} files); edit or \
         delete them freely (spec/cli.md §2)",
        privatium_core::app::examples::SLUGS.len(),
        apps_dir.display(),
        written.len()
    );
    Ok(())
}

/// One warning when other accounts on this computer can open the data root, its
/// `identity/` folder or the private keys in it, naming them and how to let only the
/// owner in, or `None`.
fn open_folder_warning(paths: &Paths) -> Option<String> {
    let open = paths.open_to_others();
    if !open.is_empty() && !paths.keeps_files_private() {
        return Some(drive_warning(paths));
    }
    open_warning(paths, &open, cfg!(windows))
}

/// The warning for a data folder on a drive that cannot keep files from other accounts,
/// such as a USB drive formatted as FAT32 or exFAT on Windows. Such a drive has no access
/// list to change, so the warning says to move the folder instead.
fn drive_warning(paths: &Paths) -> String {
    format!(
        "privatium: the drive that holds {} cannot limit which accounts open its files, so \
         every account on this computer can open this space's keys in {}. Drives formatted \
         as FAT32 or exFAT, as many USB drives are, work this way. To keep the keys private, \
         stop Privatium and move its data folder to a drive formatted as NTFS, such as the \
         computer's own drive.",
        paths.root().display(),
        paths.identity_dir().display()
    )
}

/// The warning for `open`, the paths [`Paths::open_to_others`] listed, or `None` when it is
/// empty. `windows` says how the owner closes them: there are no modes on Windows, so the
/// warning says where its access list is changed instead of giving a `chmod` command.
fn open_warning(paths: &Paths, open: &[PathBuf], windows: bool) -> Option<String> {
    let root_open = open.iter().any(|path| path == paths.root());
    let identity_open = open.iter().any(|path| *path == paths.identity_dir());
    let folders: Vec<&PathBuf> = open
        .iter()
        .filter(|path| *path == paths.root() || **path == paths.identity_dir())
        .collect();
    let keys: Vec<&PathBuf> = open.iter().filter(|path| !folders.contains(path)).collect();
    let mut what = match (root_open, identity_open) {
        (false, false) => String::new(),
        (true, false) => format!("the data folder {}", paths.root().display()),
        (false, true) => format!(
            "the folder {}, which holds this space's keys",
            paths.identity_dir().display()
        ),
        (true, true) => format!(
            "the data folder {} and the keys in its identity folder",
            paths.root().display()
        ),
    };
    if !keys.is_empty() {
        let named: Vec<String> = keys.iter().map(|key| key.display().to_string()).collect();
        let files = match named.as_slice() {
            [one] => format!("the key file {one}"),
            [first @ .., last] => format!("the key files {} and {last}", first.join(", ")),
            [] => String::new(),
        };
        what = if what.is_empty() {
            files
        } else {
            format!("{what}, and {files}")
        };
    }
    if what.is_empty() {
        return None;
    }
    let one = open.len() == 1;
    let it = if one { "it" } else { "them" };
    if windows {
        let each = if one {
            "its Properties"
        } else {
            "the Properties of each one"
        };
        return Some(format!(
            "privatium: other accounts on this computer can open {what}. To let only your \
             account open {it}, stop Privatium. Then open {each} in File Explorer, choose \
             Advanced on the Security tab, choose Disable inheritance and then Convert \
             inherited permissions into explicit permissions on this object, and remove \
             every entry except your account, SYSTEM and Administrators."
        ));
    }
    let quoted = |list: &[&PathBuf]| -> String {
        list.iter()
            .map(|path| shell_quoted(path))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut commands = Vec::new();
    if !folders.is_empty() {
        commands.push(format!("chmod 700 {}", quoted(&folders)));
    }
    if !keys.is_empty() {
        commands.push(format!("chmod 600 {}", quoted(&keys)));
    }
    Some(format!(
        "privatium: other accounts on this computer can open {what}. To let only your \
         account open {it}, stop Privatium and run: {}",
        commands.join(" && ")
    ))
}

/// A path as this computer's shell reads it, for a command the owner is told to type.
pub(crate) fn shell_quoted(path: &Path) -> String {
    quoted_for(&path.display().to_string(), cfg!(windows))
}

/// `text` as it is when it holds only characters a shell leaves alone. Otherwise, on
/// Windows, in double quotes, which cmd.exe and PowerShell both read as one argument and
/// which a Windows path cannot contain; elsewhere in single quotes, with each single quote
/// inside written as `'\''`.
fn quoted_for(text: &str, windows: bool) -> String {
    // PowerShell reads `,` and `@` as operators, so on Windows they are quoted too.
    let plain_marks = if windows { "\\/._-:" } else { "/._-+,:@%=" };
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || plain_marks.contains(c));
    if plain {
        text.to_owned()
    } else if windows {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// What to say when the node cannot listen on `port`, by the kind of refusal: a port
/// another program holds and a port the system will not give this program need different
/// actions, so each names its own.
fn bind_failure(port: u16, kind: std::io::ErrorKind) -> String {
    match kind {
        std::io::ErrorKind::AddrInUse => format!(
            "port {port} is already in use, perhaps by another Privatium that is running. \
             Stop that program, or start this one on a different port with --port"
        ),
        std::io::ErrorKind::PermissionDenied => format!(
            "this computer did not let Privatium listen on port {port}. Start it on a \
             different port with --port, or allow Privatium in the firewall or security \
             program that refused it"
        ),
        _ => format!("Privatium could not listen on port {port}"),
    }
}

/// `local/port` while the node serves (`spec/cli.md §2`): written once the listener is
/// bound and removed when this value is dropped, which every way out of `run` after the
/// bind does. A crash leaves the file behind, and `privatium pair` checks the Node ID of
/// whatever answers on the port it names, so a stale file is never trusted.
struct PortFile {
    path: PathBuf,
}

impl PortFile {
    /// Write `port` under a temporary name and rename it into place, so a reader never
    /// sees half a number. A failure is reported, and the node serves anyway.
    fn write(path: PathBuf, port: u16) -> Option<Self> {
        let temp = path.with_extension("tmp");
        let written =
            std::fs::write(&temp, format!("{port}\n")).and_then(|()| std::fs::rename(&temp, &path));
        match written {
            Ok(()) => Some(Self { path }),
            Err(error) => {
                eprintln!(
                    "privatium: could not write {}, so `privatium pair` looks for this space \
                     on the port in config.toml instead: {error}",
                    path.display()
                );
                // Best effort: a file an earlier run left would name a port this run does
                // not hold, and the write that just failed may well fail to remove it too.
                let _ = std::fs::remove_file(&temp);
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }
}

impl Drop for PortFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "privatium: could not remove {}: {error}. `privatium pair` checks which space \
                 answers on the port it names, so you can leave the file or delete it",
                self.path.display()
            ),
        }
    }
}

/// Settle the bound port into this run's configuration, then start discovery
/// (`spec/protocol.md §6`, `spec/cli.md §2`) unless `--no-discovery` was given. Each
/// mechanism reports its own outcome: a refusal by the platform is a line here and never
/// a reason for the node not to serve.
fn start_discovery(
    handler: &Arc<Handler>,
    port: u16,
    no_discovery: bool,
    verbose: bool,
) -> Result<()> {
    let mut node = handler
        .node()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    node.config_mut().node.port = port;
    if no_discovery {
        eprintln!(
            "privatium: --no-discovery: not advertising on this network; other devices \
             reach this node by its URL alone (spec/protocol.md §6)"
        );
        return Ok(());
    }
    node.serve_discovery()
        .context("starting discovery (spec/protocol.md §6)")?;
    if let Some(status) = node.discovery_status() {
        for (name, outcome) in [("mDNS", &status.mdns), ("UDP 52525", &status.udp)] {
            match outcome {
                privatium_core::discover::Outcome::Started if verbose => {
                    eprintln!("privatium: discovery: {name} started");
                }
                privatium_core::discover::Outcome::Started => {}
                privatium_core::discover::Outcome::Off => {
                    eprintln!("privatium: discovery: {name} is off in sys_setting");
                }
                privatium_core::discover::Outcome::Failed(why) => {
                    eprintln!("privatium: discovery: {name} not started: {why}");
                }
            }
        }
        if !status.any_started() {
            eprintln!(
                "privatium: discovery: nothing is advertising; other devices reach this \
                 node by its URL alone"
            );
        }
    }
    Ok(())
}

/// `--open` on a bare run (`spec/cli.md §2`): the QR code of the LAN URL with the URL in
/// text beside it and, on a node whose `sys_device` holds no row but its own, one
/// pairing window opened as the node starts with its code printed beneath the QR code
/// (`spec/protocol.md §7.1`, first run). Once any device has paired, only the QR code.
fn print_qr_and_first_run_code(handler: &Arc<Handler>) -> Result<()> {
    let mut node = handler
        .node()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let url = node.listen_url();
    println!("privatium: on a phone on this network, scan this code or open {url}");
    match privatium_core::pair::qr::text(&url) {
        Some(code) => print!("{code}"),
        None => println!("privatium: (the URL is too long for a QR code; type it)"),
    }
    if node.has_paired_device()? {
        return Ok(());
    }
    let window = node
        .pair(privatium_core::pair::TTL)
        .context("opening the first-run pairing window (spec/protocol.md §7.1)")?;
    println!(
        "privatium: no device has paired yet, so pairing is open for {} seconds — on the \
         phone, tap these four emoji in order:",
        privatium_core::pair::TTL.as_secs()
    );
    for (glyph, label) in window.emoji.iter().zip(window.labels.iter()) {
        println!("    {glyph}  {label}");
    }
    println!(
        "privatium: or type these two words: {} {}",
        window.words[0], window.words[1]
    );
    Ok(())
}

/// `--port` and `--solo` hold for this run and are never written back (`§2`).
fn apply_overrides(node: &mut Node, options: &Options) -> Result<()> {
    let config = node.config_mut();
    if let Some(port) = options.port {
        config.node.port = port;
    }
    if let Some(slug) = &options.solo {
        if !privatium_core::app::manifest::is_valid_slug(slug) {
            bail!("--solo {slug:?}: not a slug (spec/protocol.md §1.1)");
        }
        config.node.mode = Mode::Solo;
        config.node.app = Some(slug.clone());
    }
    Ok(())
}

/// Write `local/state.jsonl` on the way out. A cache, so a missed flush costs a little
/// work at the next start and nothing else.
fn flush(handler: &Arc<Handler>) {
    let mut node = handler
        .node()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(error) = node.flush() {
        eprintln!("privatium: could not write local/state.jsonl: {error}");
    }
}

/// The scheduled maintenance of `spec/protocol.md §5`: the certificate renewal check of
/// `§2.3.1`, then a snapshot when one is due under the policy, then retention — for
/// `_sys` and every loaded app, now and once a day. On
/// a blocking thread, and under the node lock only to decide and to record: the job takes
/// each log segment's length under the lock, then reads that bounded prefix and writes the
/// files with it released, so a request never waits on a read or a checksum.
async fn maintain_daily(handler: Arc<Handler>, slugs: Vec<String>, verbose: bool) {
    let mut ticker = tokio::time::interval(MAINTENANCE_EVERY);
    loop {
        ticker.tick().await;
        let handler = Arc::clone(&handler);
        let slugs = slugs.clone();
        let pass = tokio::task::spawn_blocking(move || maintain_once(&handler, &slugs, verbose));
        if let Err(error) = pass.await {
            eprintln!("privatium: the maintenance pass panicked: {error}");
        }
    }
}

fn maintain_once(handler: &Arc<Handler>, slugs: &[String], verbose: bool) {
    let lock = || {
        handler
            .node()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let now = jiff::Timestamp::now();
    // Daily as well as at start and after a completed sync, so a space with no other space
    // to sync with renews too (spec/protocol.md §2.3.1). An expired space with other members
    // waits for re-admission, or for the owner to revoke them, as its start message explained.
    match lock().renew_certificate_if_due(now) {
        Ok(true) => eprintln!("privatium: node certificate renewed (spec/protocol.md §2.3.1)"),
        Ok(false) => {}
        Err(privatium_core::Error::Certificate(
            privatium_core::identity::CertificateError::Expired,
        )) => {}
        Err(error) => eprintln!(
            "privatium: node certificate not renewed: {error}; it is tried again tomorrow and at the next start"
        ),
    }
    for slug in std::iter::once(privatium_core::sys::SLUG).chain(slugs.iter().map(String::as_str)) {
        // Decide under the lock; read and write with it released; record under it again.
        let job = lock().snapshot_due(slug, now);
        match job {
            Ok(Some(job)) => match job.write() {
                Ok(snapshot) => match lock().record_snapshot(&snapshot) {
                    Ok(()) => eprintln!(
                        "privatium: {slug}: snapshot {} written ({} bytes)",
                        snapshot.id, snapshot.bytes
                    ),
                    Err(error) => {
                        eprintln!(
                            "privatium: {slug}: snapshot {} not recorded: {error}",
                            snapshot.id
                        );
                    }
                },
                Err(error) => eprintln!("privatium: {slug}: snapshot not written: {error}"),
            },
            Ok(None) => {
                if verbose {
                    eprintln!("privatium: {slug}: no snapshot due");
                }
            }
            Err(error) => eprintln!("privatium: {slug}: maintenance failed: {error}"),
        }

        let retention = {
            let node = lock();
            node.snapshot_retention()
                .map(|retention| (retention, node.paths().app_snap_dir(slug)))
        };
        match retention {
            Ok((retention, dir)) => match snapshot::prune(&dir, now, &retention) {
                Ok(pruned) => {
                    for id in &pruned.removed {
                        eprintln!(
                            "privatium: {slug}: snapshot {id} pruned (spec/protocol.md §5.4)"
                        );
                    }
                    if let Err(error) = lock().record_pruned(slug, &pruned, &retention) {
                        eprintln!("privatium: {slug}: pruning not recorded: {error}");
                    }
                }
                Err(error) => eprintln!("privatium: {slug}: pruning failed: {error}"),
            },
            Err(error) => eprintln!("privatium: {slug}: maintenance failed: {error}"),
        }
    }
    if let Err(error) = lock().flush() {
        eprintln!("privatium: could not write local/state.jsonl: {error}");
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    #[cfg(unix)]
    use super::open_folder_warning;
    use super::{bind_failure, drive_warning, open_warning, quoted_for, shell_quoted};

    /// A port the system would not give this program is not blamed on another program,
    /// and a port another program holds is. Both say what the owner can do.
    #[test]
    fn a_refused_port_and_a_port_in_use_get_different_advice() {
        let in_use = bind_failure(8420, ErrorKind::AddrInUse);
        assert!(in_use.contains("port 8420 is already in use"), "{in_use}");
        assert!(in_use.contains("--port"), "{in_use}");

        let refused = bind_failure(8420, ErrorKind::PermissionDenied);
        assert!(
            refused.contains("did not let Privatium listen on port 8420"),
            "{refused}"
        );
        assert!(!refused.contains("in use"), "{refused}");
        assert!(refused.contains("--port"), "{refused}");

        let other = bind_failure(8420, ErrorKind::Other);
        assert!(other.contains("port 8420"), "{other}");
        assert!(!other.contains("in use"), "{other}");
    }

    /// A path a shell would split or expand is quoted, and one it reads as typed is not.
    #[test]
    fn a_path_is_quoted_only_when_a_shell_needs_it() {
        use std::path::Path;
        // A plain path needs no quotes on any platform; the rest is the Linux and macOS
        // form, which a test below checks for Windows.
        assert_eq!(shell_quoted(Path::new("/srv/privatium")), "/srv/privatium");
        assert_eq!(quoted_for("/home/x/My Data", false), "'/home/x/My Data'");
        assert_eq!(quoted_for("/tmp/it's", false), "'/tmp/it'\\''s'");
        assert_eq!(quoted_for("/tmp/$HOME", false), "'/tmp/$HOME'");
    }

    /// On Windows a path is quoted the way both cmd.exe and PowerShell read it as one
    /// argument: in double quotes, since single quotes reach the program in cmd.exe.
    #[test]
    fn a_windows_path_is_quoted_in_double_quotes() {
        assert_eq!(
            quoted_for(r"C:\Users\x\privatium-data", true),
            r"C:\Users\x\privatium-data"
        );
        assert_eq!(
            quoted_for(r"C:\Users\Ana Example\privatium-data", true),
            r#""C:\Users\Ana Example\privatium-data""#
        );
        assert_eq!(quoted_for(r"D:\it's", true), r#""D:\it's""#);
        assert_eq!(quoted_for(r"D:\100%", true), r#""D:\100%""#);
        assert_eq!(quoted_for(r"D:\a,b", true), r#""D:\a,b""#);
    }

    /// A key file others can open is named after the folders, with `chmod 600`, and the
    /// warning reads as a sentence for one path and for several.
    #[test]
    fn a_key_file_others_can_open_is_named_with_its_fix() {
        let paths = privatium_core::Paths::rooted("/srv/privatium");
        let (root, identity) = (paths.root().to_path_buf(), paths.identity_dir());
        let (node_key, cluster_key) = (paths.node_key(), paths.cluster_key());
        assert_eq!(open_warning(&paths, &[], false), None);

        let one = open_warning(&paths, std::slice::from_ref(&node_key), false).unwrap();
        assert_eq!(
            one,
            format!(
                "privatium: other accounts on this computer can open the key file {key}. To \
                 let only your account open it, stop Privatium and run: chmod 600 {key}",
                key = node_key.display()
            )
        );

        let all = [
            root.clone(),
            identity.clone(),
            node_key.clone(),
            cluster_key.clone(),
        ];
        let every = open_warning(&paths, &all, false).unwrap();
        let named = format!(
            "can open the data folder {} and the keys in its identity folder, and the key \
             files {} and {}. To let only your account open them,",
            root.display(),
            node_key.display(),
            cluster_key.display()
        );
        assert!(every.contains(&named), "{every}");
        let fix = format!(
            "run: chmod 700 {} {} && chmod 600 {} {}",
            root.display(),
            identity.display(),
            node_key.display(),
            cluster_key.display()
        );
        assert!(every.ends_with(&fix), "{every}");
    }

    /// On Windows the warning says where to change the access list, since there is no
    /// `chmod`, and names each path as Windows writes it, without quotes.
    #[test]
    fn on_windows_the_warning_says_how_to_change_the_access_list() {
        let paths = privatium_core::Paths::rooted("/srv/My Data");
        let one = open_warning(&paths, &[paths.identity_dir()], true).unwrap();
        let start = format!(
            "privatium: other accounts on this computer can open the folder {}, which holds \
             this space's keys. To let only your account open it, stop Privatium. Then open \
             its Properties in File Explorer,",
            paths.identity_dir().display()
        );
        assert!(one.starts_with(&start), "{one}");
        assert!(one.contains("Security tab"), "{one}");
        assert!(one.contains("Disable inheritance"), "{one}");
        assert!(
            one.ends_with("remove every entry except your account, SYSTEM and Administrators."),
            "{one}"
        );
        assert!(!one.contains("chmod"), "{one}");
        let quoted = format!("'{}", paths.identity_dir().display());
        assert!(!one.contains(&quoted), "{one}");

        let both = [paths.root().to_path_buf(), paths.identity_dir()];
        let two = open_warning(&paths, &both, true).unwrap();
        assert!(
            two.contains("open them, stop Privatium. Then open the Properties of each one"),
            "{two}"
        );
    }

    /// A data folder on a drive that cannot keep files from other accounts is told to
    /// move, since no access list there can be changed, and the warning names the folder
    /// and the keys.
    #[test]
    fn a_drive_without_access_lists_is_named_with_its_fix() {
        let paths = privatium_core::Paths::rooted("/srv/My Data");
        let warning = drive_warning(&paths);
        assert_eq!(
            warning,
            format!(
                "privatium: the drive that holds {} cannot limit which accounts open its \
                 files, so every account on this computer can open this space's keys in {}. \
                 Drives formatted as FAT32 or exFAT, as many USB drives are, work this way. \
                 To keep the keys private, stop Privatium and move its data folder to a drive \
                 formatted as NTFS, such as the computer's own drive.",
                paths.root().display(),
                paths.identity_dir().display()
            )
        );
    }

    /// One warning names whichever folders others can open, with one command for both,
    /// and reads as a sentence for one folder and for two. No warning when neither is.
    #[cfg(unix)]
    #[test]
    fn a_folder_others_can_open_is_named_once_with_its_fix() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = tempfile::tempdir().unwrap();
        let paths = privatium_core::Paths::rooted(parent.path().join("root"));
        paths.create_tree().unwrap();
        assert_eq!(open_folder_warning(&paths), None);
        let open = |dir: &std::path::Path, mode: u32| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        open(paths.root(), 0o755);
        let one = open_folder_warning(&paths).unwrap();
        assert!(one.contains("can open the data folder"), "{one}");
        assert!(one.contains("open it, stop Privatium"), "{one}");
        assert!(
            one.ends_with(&format!("chmod 700 {}", paths.root().display())),
            "{one}"
        );

        open(&paths.identity_dir(), 0o755);
        let two = open_folder_warning(&paths).unwrap();
        assert!(two.contains("and the keys in its identity folder"), "{two}");
        assert!(two.contains("open them, stop Privatium"), "{two}");
        assert!(
            two.ends_with(&format!(
                "chmod 700 {} {}",
                paths.root().display(),
                paths.identity_dir().display()
            )),
            "{two}"
        );

        open(paths.root(), 0o700);
        let keys = open_folder_warning(&paths).unwrap();
        assert!(keys.contains("which holds this space's keys"), "{keys}");
    }
}
