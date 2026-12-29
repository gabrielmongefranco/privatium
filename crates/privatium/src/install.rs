// This file is part of Privatium
// crates/privatium/src/install.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-10-15
// Last Modified: 2026-12-28
// Summary: `privatium install <zip> [--yes]` (spec/cli.md §4.1): read an app zip, show what
//          will be written, surface security and privacy warnings, ask for confirmation
//          (unless --yes), then extract into <data-dir>/apps/<slug>/.
//          No file is written before the user confirms, and the app's folder appears
//          whole or not at all. The zip reader in
//          privatium_core::zip accepts only plain relative names, and every destination
//          is checked to be inside the app's folder before the owner is asked.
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
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use privatium_core::app::manifest::{Manifest, Tier};
use privatium_core::config::{Mode, create_private_dir_all};
use privatium_core::zip;

use crate::cli::Global;
use crate::node;

/// `privatium install <zip> [--yes]` (`spec/cli.md §4.1`).
///
/// Reads the zip at `zip_path`, locates `app.toml` (at the root of the archive or inside
/// a single top-level folder), validates the slug and refuses if the destination folder
/// already exists, prints everything that will be written, surfaces security and privacy
/// warnings, asks for confirmation (unless `--yes`), then extracts the app into
/// `<data-dir>/apps/<slug>/`.
pub fn install(global: &Global, zip_path: &Path, yes: bool) -> Result<u8> {
    // ### Read the zip ###
    let bytes = fs::read(zip_path).with_context(|| format!("reading {}", zip_path.display()))?;
    let all = match zip::entries(&bytes, zip::Limits::APP) {
        Ok(all) => all,
        Err(error) => return Err(refused(global, &error)),
    };

    // ### Locate app.toml and determine strip prefix ###
    let (app_toml_bytes, strip) = locate_manifest(&all)?;

    // ### Parse and validate the manifest ###
    let manifest_text =
        std::str::from_utf8(app_toml_bytes).context("app.toml is not valid UTF-8")?;
    let manifest = Manifest::parse(manifest_text).context("parsing app.toml")?;
    let slug = &manifest.app.slug;

    // Checked as solo mode checks it. `cross_origin_isolated` is refused only at load in
    // host mode (`spec/app-contract.md §5.4`), and a node runs in solo mode from its
    // configuration or from `--solo` for one run, so it is no reason to refuse here.
    manifest
        .validate(slug, Mode::Solo)
        .map_err(|e| anyhow::anyhow!("invalid manifest: {e}"))?;
    let solo_only = manifest.permissions.cross_origin_isolated;

    // ### Check the destination ###
    let paths = node::paths(global)?;
    let apps_dir = paths.apps_dir();
    let target = apps_dir.join(slug);
    if target.exists() {
        bail!(
            "{}: already exists; `privatium install` does not overwrite - delete it first \
             or choose another slug",
            target.display()
        );
    }

    // ### Collect files that will be written ###
    // Each is the path inside the app's folder as the archive spells it, the place it is
    // written, and its bytes. A name that would leave the folder stops the command here.
    let mut files: Vec<(&str, PathBuf, &[u8])> = Vec::new();
    for (name, data) in &all {
        if let Some(rel) = strip_prefix(name, strip) {
            let on_disk = zip::destination(&target, rel).map_err(|e| refused(global, &e))?;
            files.push((rel, on_disk, data.as_slice()));
        }
    }

    if files.is_empty() {
        bail!("install: zip contains no files to extract");
    }

    // Two entries that reach one file would leave the later one on disk, although the
    // warnings below come from the first `app.toml`. Names are compared without regard
    // to letter case, because Windows and macOS file systems compare them that way.
    let mut spelled: BTreeMap<String, &str> = BTreeMap::new();
    for (rel, _, _) in &files {
        if let Some(first) = spelled.insert(rel.to_lowercase(), rel) {
            bail!(
                "install: this zip file holds two files that would be written to the same \
                 place, {first:?} and {rel:?}. Nothing was installed. Ask the app's author \
                 for a corrected zip file."
            );
        }
    }

    // Check that the required file for the tier exists
    if let Some(required) = manifest.app.tier.required_file()
        && !files.iter().any(|(rel, _, _)| *rel == required)
    {
        bail!(
            "install: app declares tier {:?} but zip is missing required file {:?}",
            manifest.app.tier.as_str(),
            required
        );
    }

    // ### Show what will be installed and display warnings ###
    // The title and the file names come from the archive, so they are printed through
    // `shown`, which keeps them from changing what the terminal displays around them.
    eprintln!(
        "privatium install: {} ({}), from {}",
        shown(&manifest.app.title),
        slug,
        zip_path.display()
    );
    eprintln!(
        "  Will write {} file(s) to {}:",
        files.len(),
        target.display()
    );
    for (rel, _, _) in &files {
        eprintln!("    {}", shown(rel));
    }

    // Security warning (`spec/app-contract.md §9`)
    eprintln!("\nSecurity warning:");
    match manifest.app.tier {
        Tier::Lua => {
            eprintln!(
                "  Treat installing a third-party app the way you would treat running a \
                 script someone emailed you: this app's Lua runs on your node against your data."
            );
        }
        Tier::Web => {
            eprintln!(
                "  Treat installing a third-party app the way you would treat running a \
                 script someone emailed you: this app's JavaScript runs in your browser on your session's origin."
            );
        }
        Tier::Rust => {
            eprintln!(
                "  Treat installing a third-party app the way you would treat running a \
                 script someone emailed you."
            );
        }
    }

    // Privacy warning for non-default permissions (`spec/app-contract.md §5.4`)
    let widenings = manifest.permissions.widenings();
    if !widenings.is_empty() {
        eprintln!(
            "\nPrivacy warning{}:",
            if widenings.len() == 1 { "" } else { "s" }
        );
        for w in &widenings {
            eprintln!("  - {}", shown(&w.to_string()));
        }
    }

    // The owner learns before answering that the app does not open in host mode, and
    // how to open it.
    if solo_only {
        eprintln!(
            "\nThis app opens only in solo mode, in which Privatium runs this one app. To \
             open it, start Privatium with `privatium --solo {slug}`."
        );
    }

    // Confirmation prompt (skipped if --yes)
    if !yes {
        eprint!("\nInstall {slug:?}? [y/N] ");
        io::stderr().flush().ok();

        let mut answer = String::new();
        let bytes_read = io::stdin()
            .read_line(&mut answer)
            .context("reading confirmation")?;
        if bytes_read == 0 || !answer.trim().eq_ignore_ascii_case("y") {
            eprintln!("privatium install: cancelled");
            return Ok(1);
        }
    }

    // ### Write the files ###
    // Refuse before writing anything if any destination file already exists, as `new`
    // does (spec/cli.md §4).
    for (_, on_disk, _) in &files {
        if on_disk.exists() {
            bail!(
                "{}: exists; `privatium install` never overwrites",
                on_disk.display()
            );
        }
    }
    // The files are written into a folder beside the target, which becomes the app's
    // folder by one rename once every file is there. Its name starts with `_`, so the
    // loader never reads it as an app, and a failure removes it, so no partly written app
    // is left to load or to block the next try.
    create_private_dir_all(&apps_dir)
        .with_context(|| format!("creating {}", apps_dir.display()))?;
    let staging = apps_dir.join(format!("_install-{slug}-{}", std::process::id()));
    match fs::create_dir(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => bail!(
            "install: the folder {} is left from an install that did not finish. Delete it, \
             and then run the command again.",
            staging.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("creating {}", staging.display()));
        }
    }
    let write_all = || -> Result<()> {
        for (rel, _, data) in &files {
            let on_disk = zip::destination(&staging, rel)?;
            if let Some(parent) = on_disk.parent() {
                create_private_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            write_new(&on_disk, data)?;
        }
        retry_while(
            || fs::rename(&staging, &target),
            held_open_on_windows,
            &RENAME_WAITS,
        )
        .with_context(|| format!("moving {} to {}", staging.display(), target.display()))
    };
    if let Err(error) = write_all() {
        return Err(match fs::remove_dir_all(&staging) {
            Ok(()) => error.context(
                "install: nothing was installed, because the app's files could not be \
                 written. After you fix the reason that follows, run the command again",
            ),
            Err(cleanup) => error.context(format!(
                "install: nothing was installed, because the app's files could not be \
                 written, and the folder {} could not be removed ({cleanup}). Delete that \
                 folder, fix the reason that follows, and then run the command again",
                staging.display()
            )),
        });
    }
    for (_, on_disk, _) in &files {
        println!("{}", shown(&relative(on_disk, &apps_dir)));
    }
    let start = if solo_only {
        format!("privatium --solo {slug}")
    } else {
        format!("privatium dev --app {slug}")
    };
    eprintln!(
        "privatium install: {slug} installed to {} - `{start}` runs it",
        target.display()
    );
    Ok(0)
}

/// Find `app.toml` among the zip entries.
///
/// Returns `(bytes_of_app_toml, strip_components)` where `strip_components` is the number
/// of leading path components to remove when writing each entry. Two layouts are accepted:
///
/// - **Flat**: `app.toml` is at the root of the archive. Strip 0 components.
/// - **Wrapped**: every entry starts with the same single top-level folder, e.g.
///   `hello/app.toml`. Strip that one component.
///
/// Any other layout is a usage error.
fn locate_manifest(all: &[(String, Vec<u8>)]) -> Result<(&[u8], usize)> {
    // Flat layout: app.toml at the top.
    if let Some((_, data)) = all.iter().find(|(n, _)| n == "app.toml") {
        return Ok((data, 0));
    }

    // Wrapped layout: a single top-level folder contains app.toml.
    let prefix = all
        .iter()
        .find_map(|(n, _)| {
            let (folder, rest) = n.split_once('/')?;
            (rest == "app.toml").then_some(folder)
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "install: zip does not contain app.toml at the top level or inside a \
                 single folder - is this a valid Privatium app bundle?"
            )
        })?;

    // Verify every entry sits under that same folder.
    for (name, _) in all {
        if !name.starts_with(&format!("{prefix}/")) {
            bail!(
                "install: zip mixes entries inside and outside {prefix:?}; expected a \
                 single wrapping folder or a flat archive"
            );
        }
    }

    let data = all
        .iter()
        .find_map(|(n, d)| (n == &format!("{prefix}/app.toml")).then_some(d.as_slice()))
        .ok_or_else(|| anyhow::anyhow!("install: {prefix}/app.toml not found"))?;

    Ok((data, 1))
}

/// Remove `strip` leading slash-separated components from `name`.
///
/// Returns `None` if `name` has fewer components than `strip` after splitting, which
/// means the entry represents the folder itself and has no file payload to write.
fn strip_prefix(name: &str, strip: usize) -> Option<&str> {
    if strip == 0 {
        return Some(name);
    }
    let mut rest = name;
    for _ in 0..strip {
        rest = rest.split_once('/')?.1;
    }
    if rest.is_empty() { None } else { Some(rest) }
}

/// The error for a zip file the reader refused: what is wrong with it, then what the
/// owner can do about it, which for a file the computer's own zip tool can open is the
/// other way to install an app, as a folder inside `apps/`.
fn refused(global: &Global, error: &zip::ZipError) -> anyhow::Error {
    let next = match error.remedy() {
        zip::Remedy::GetAgain => {
            "The file may be damaged or not fully downloaded. Download it again, and then run \
             the command again."
                .to_owned()
        }
        zip::Remedy::UnzipElsewhere => match node::paths(global) {
            Ok(paths) => format!(
                "To install the app another way, unzip the file with your computer's own \
                 tool, and move the app's folder, the one that holds `app.toml`, into {}. \
                 Then start Privatium again.",
                paths.apps_dir().display()
            ),
            Err(_) => "To install the app another way, unzip the file with your computer's \
                       own tool, and move the app's folder, the one that holds `app.toml`, \
                       into the `apps` folder beside `data`. Then start Privatium again."
                .to_owned(),
        },
        zip::Remedy::AskForAnother => "Ask the app's author for a corrected zip file.".to_owned(),
        zip::Remedy::CheckFile => {
            "Check that the file is there and that you can open it, and then run the command \
             again."
                .to_owned()
        }
    };
    anyhow::anyhow!("install: {error} {next}")
}

/// How long to wait before each new try to rename the folder the files were written
/// into, about three seconds in all.
const RENAME_WAITS: [std::time::Duration; 6] = [
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(400),
    std::time::Duration::from_millis(800),
    std::time::Duration::from_millis(1600),
];

/// Whether `error` is Windows refusing to rename a folder while a program has one of its
/// files open. Antivirus and search programs often open a file just after it is written
/// and close it soon after, so the rename is tried again.
fn held_open_on_windows(error: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5) and ERROR_SHARING_VIOLATION (32).
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32))
}

/// Run `step` until it succeeds, it fails with an error that `passes` does not accept,
/// or `waits` runs out. Before each new try it sleeps for the next wait. The error of
/// the last try is returned.
fn retry_while(
    mut step: impl FnMut() -> io::Result<()>,
    passes: impl Fn(&io::Error) -> bool,
    waits: &[std::time::Duration],
) -> io::Result<()> {
    let mut waits = waits.iter();
    loop {
        match step() {
            Err(error) if passes(&error) => match waits.next() {
                Some(wait) => std::thread::sleep(*wait),
                None => return Err(error),
            },
            done => return done,
        }
    }
}

/// Write `data` to `on_disk`, which must not exist yet.
///
/// The file system refuses the write when the name reaches a file that is already there
/// under its own rules for comparing names: letter case, Unicode forms, or the short
/// names Windows keeps. So no entry replaces a file an earlier entry wrote, including
/// the `app.toml` whose warnings the owner read (`spec/app-contract.md §5.4`).
fn write_new(on_disk: &Path, data: &[u8]) -> Result<()> {
    let opened = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(on_disk);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => bail!(
            "{}: a file with this name is already there, and `privatium install` never \
             overwrites a file",
            on_disk.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("writing {}", on_disk.display()));
        }
    };
    file.write_all(data)
        .with_context(|| format!("writing {}", on_disk.display()))
}

/// `text` as it is safe to print on a terminal.
///
/// A control character, or a character that changes the direction or the line of the
/// text around it, is written as `\u{..}`. Sent as it is, such a character could move
/// the cursor, erase a line or reorder a name, and so hide a file or a warning that the
/// owner must read before answering the prompt. Every other character is kept.
fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // Besides the control characters: the marks and overrides that set the direction
        // of text, and the line and paragraph separators.
        let obeyed = c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
        if obeyed {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn relative(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_manifest(slug: &str, tier: &str) -> String {
        format!(
            r#"[app]
slug = "{slug}"
title = "Sample App"
version = "0.1.0"
api = 1
tier = "{tier}"
"#
        )
    }

    #[test]
    fn locate_manifest_flat() {
        let manifest = sample_manifest("testapp", "web");
        let entries = vec![
            ("app.toml".to_string(), manifest.into_bytes()),
            ("web/index.html".to_string(), b"<h1>Hello</h1>".to_vec()),
        ];
        let (data, strip) = locate_manifest(&entries).unwrap();
        assert_eq!(strip, 0);
        assert!(std::str::from_utf8(data).unwrap().contains("testapp"));
    }

    #[test]
    fn locate_manifest_wrapped() {
        let manifest = sample_manifest("testapp", "web");
        let entries = vec![
            ("testapp/app.toml".to_string(), manifest.into_bytes()),
            (
                "testapp/web/index.html".to_string(),
                b"<h1>Hello</h1>".to_vec(),
            ),
        ];
        let (data, strip) = locate_manifest(&entries).unwrap();
        assert_eq!(strip, 1);
        assert!(std::str::from_utf8(data).unwrap().contains("testapp"));
    }

    #[test]
    fn locate_manifest_missing() {
        let entries = vec![("other.txt".to_string(), b"hello".to_vec())];
        assert!(locate_manifest(&entries).is_err());
    }

    #[test]
    fn locate_manifest_mixed_folders_refused() {
        let manifest = sample_manifest("testapp", "web");
        let entries = vec![
            ("folder1/app.toml".to_string(), manifest.into_bytes()),
            ("folder2/index.html".to_string(), b"hello".to_vec()),
        ];
        assert!(locate_manifest(&entries).is_err());
    }

    #[test]
    fn install_extracts_files() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };

        let manifest = sample_manifest("myweb", "web");
        let zip_bytes = zip::stored(&[
            ("myweb/app.toml".to_string(), manifest.as_bytes()),
            (
                "myweb/web/index.html".to_string(),
                b"<h1>Test</h1>".as_slice(),
            ),
        ])
        .unwrap();

        let zip_path = dir.path().join("myweb.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        let res = install(&global, &zip_path, true).unwrap();
        assert_eq!(res, 0);

        let app_dir = dir.path().join("apps").join("myweb");
        assert!(app_dir.join("app.toml").exists());
        assert!(app_dir.join("web").join("index.html").exists());
        assert_eq!(
            fs::read_to_string(app_dir.join("web").join("index.html")).unwrap(),
            "<h1>Test</h1>"
        );

        // Second install of same app is refused
        let err = install(&global, &zip_path, true).unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    /// The manifest the warnings come from is the first `app.toml`. A later entry for the
    /// same file, spelled the same or with other letter case, would be the one left on
    /// disk, so the archive is refused and nothing is written.
    #[test]
    fn install_refuses_two_entries_that_name_one_file() {
        let shown = sample_manifest("twin", "web");
        let hidden = format!("{shown}\n[permissions]\neval = true\n");
        for second in ["app.toml", "APP.TOML", "App.Toml"] {
            let dir = TempDir::new().unwrap();
            let global = Global {
                data_dir: Some(dir.path().to_path_buf()),
                config: None,
                verbose: false,
            };
            let zip_bytes = zip::stored(&[
                ("app.toml".to_string(), shown.as_bytes()),
                ("web/index.html".to_string(), b"<h1>Twin</h1>".as_slice()),
                (second.to_string(), hidden.as_bytes()),
            ])
            .unwrap();
            let zip_path = dir.path().join("twin.zip");
            fs::write(&zip_path, zip_bytes).unwrap();

            let err = install(&global, &zip_path, true).unwrap_err().to_string();
            assert!(err.contains("the same place"), "{second:?}: {err}");
            assert!(err.contains("Nothing was installed"), "{second:?}: {err}");
            assert!(!dir.path().join("apps").join("twin").exists(), "{second:?}");
        }
    }

    /// Two files in one folder whose names differ only in letter case are one file on
    /// Windows and macOS, so they are refused on every platform, wrapped or flat.
    #[test]
    fn install_refuses_names_that_differ_only_in_letter_case() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };
        let manifest = sample_manifest("twin", "web");
        let zip_bytes = zip::stored(&[
            ("twin/app.toml".to_string(), manifest.as_bytes()),
            (
                "twin/web/index.html".to_string(),
                b"<h1>One</h1>".as_slice(),
            ),
            (
                "twin/Web/INDEX.html".to_string(),
                b"<h1>Two</h1>".as_slice(),
            ),
        ])
        .unwrap();
        let zip_path = dir.path().join("twin.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        let err = install(&global, &zip_path, true).unwrap_err().to_string();
        assert!(err.contains("web/index.html"), "{err}");
        assert!(err.contains("Web/INDEX.html"), "{err}");
        assert!(!dir.path().join("apps").join("twin").exists());
    }

    /// A file is only ever created new. A second write to a place that already holds a
    /// file fails and leaves the first file as it was, under whatever rule the file
    /// system uses to compare names.
    #[test]
    fn write_new_never_replaces_a_file() {
        let dir = TempDir::new().unwrap();
        let on_disk = dir.path().join("app.toml");
        write_new(&on_disk, b"first").unwrap();
        let err = write_new(&on_disk, b"second").unwrap_err().to_string();
        assert!(err.contains("never overwrites"), "{err}");
        assert_eq!(fs::read(&on_disk).unwrap(), b"first");
    }

    /// Text from the archive reaches the terminal with nothing in it that the terminal
    /// would obey: a control character or a character that reorders the line is written
    /// as an escape. Letters, accents, combining marks and quotes stay as they are.
    #[test]
    fn shown_escapes_what_a_terminal_would_obey_and_nothing_else() {
        assert_eq!(shown("Fine\u{1b}[1A\u{1b}[2K"), "Fine\\u{1b}[1A\\u{1b}[2K");
        assert_eq!(shown("a\rb\nc\td\u{7f}"), "a\\u{d}b\\u{a}c\\u{9}d\\u{7f}");
        assert_eq!(shown("\u{9b}2K"), "\\u{9b}2K");
        assert_eq!(shown("txt.\u{202e}exe"), "txt.\\u{202e}exe");
        assert_eq!(
            shown("a\u{2028}b\u{2066}c\u{200f}"),
            "a\\u{2028}b\\u{2066}c\\u{200f}"
        );
        for plain in [
            "Kid's \"Chores\"",
            "Caf\u{e9} cafe\u{301}",
            "\u{939}\u{93f}\u{902}",
            "a b/c.d",
        ] {
            assert_eq!(shown(plain), plain);
        }
    }

    /// `cross_origin_isolated` is allowed in solo mode and refused at load in host mode,
    /// and a node runs in solo mode from its configuration or from `--solo` for one run.
    /// So the command installs such an app whatever the configuration says.
    #[test]
    fn install_accepts_an_app_that_runs_only_in_solo_mode() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };
        let manifest = format!(
            "{}\n[permissions]\ncross_origin_isolated = true\n",
            sample_manifest("solo-game", "web")
        );
        let zip_bytes = zip::stored(&[
            ("app.toml".to_string(), manifest.as_bytes()),
            ("web/index.html".to_string(), b"<h1>Game</h1>".as_slice()),
        ])
        .unwrap();
        let zip_path = dir.path().join("solo-game.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        assert_eq!(install(&global, &zip_path, true).unwrap(), 0);
        let app_dir = dir.path().join("apps").join("solo-game");
        assert_eq!(
            fs::read_to_string(app_dir.join("app.toml")).unwrap(),
            manifest
        );
        assert!(app_dir.join("web").join("index.html").is_file());
    }

    /// Every other rule for the manifest still applies: a `remote` entry that is not an
    /// origin is refused, and nothing is written.
    #[test]
    fn install_still_refuses_a_manifest_that_breaks_another_rule() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };
        let manifest = format!(
            "{}\n[permissions]\ncross_origin_isolated = true\nremote = [\"https://cdn.example/x; script-src *\"]\n",
            sample_manifest("solo-game", "web")
        );
        let zip_bytes = zip::stored(&[
            ("app.toml".to_string(), manifest.as_bytes()),
            ("web/index.html".to_string(), b"<h1>Game</h1>".as_slice()),
        ])
        .unwrap();
        let zip_path = dir.path().join("solo-game.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        let err = install(&global, &zip_path, true).unwrap_err().to_string();
        assert!(err.contains("invalid manifest"), "{err}");
        assert!(err.contains("not an origin"), "{err}");
        assert!(!dir.path().join("apps").join("solo-game").exists());
    }

    /// A step that fails for a reason that passes is tried again after each wait, and
    /// its last error is returned once the waits run out. Any other error is returned at
    /// once, with no wait.
    #[test]
    fn retry_while_tries_again_only_while_the_error_passes() {
        let waits = [std::time::Duration::ZERO; 3];
        let busy = || io::Error::from(io::ErrorKind::PermissionDenied);
        let passes = |error: &io::Error| error.kind() == io::ErrorKind::PermissionDenied;

        let mut tries = 0;
        let result = retry_while(
            || {
                tries += 1;
                if tries < 3 { Err(busy()) } else { Ok(()) }
            },
            passes,
            &waits,
        );
        assert!(result.is_ok());
        assert_eq!(tries, 3);

        let mut tries = 0;
        let result = retry_while(
            || {
                tries += 1;
                Err(busy())
            },
            passes,
            &waits,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tries, waits.len() + 1);

        let mut tries = 0;
        let result = retry_while(
            || {
                tries += 1;
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            passes,
            &waits,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(tries, 1);
    }

    /// A zip file compressed in a way the reader does not unpack is refused, and the
    /// message gives the way that works for any zip file: unzip it and move the app's
    /// folder into `apps/`, which it names.
    #[test]
    fn install_says_how_to_install_a_zip_it_cannot_unpack() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };
        let manifest = sample_manifest("myweb", "web");
        let mut zip_bytes = zip::stored(&[
            ("app.toml".to_string(), manifest.as_bytes()),
            ("web/index.html".to_string(), b"<h1>Test</h1>".as_slice()),
        ])
        .unwrap();
        // bzip2 for every entry, in the local headers and the central directory.
        let mut at = 0;
        while let Some(found) = zip_bytes[at..]
            .windows(4)
            .position(|w| w == b"PK\x03\x04" || w == b"PK\x01\x02")
        {
            let header = at + found;
            let method = if zip_bytes[header + 2] == 3 { 8 } else { 10 };
            zip_bytes[header + method] = 12;
            at = header + 4;
        }
        let zip_path = dir.path().join("myweb.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        let error = install(&global, &zip_path, true).unwrap_err().to_string();
        assert!(error.contains("cannot unpack"), "{error}");
        assert!(error.contains("unzip the file"), "{error}");
        let apps = dir.path().join("apps");
        assert!(error.contains(&apps.display().to_string()), "{error}");
        assert!(!apps.join("myweb").exists());
    }

    #[test]
    fn install_refuses_missing_required_file() {
        let dir = TempDir::new().unwrap();
        let global = Global {
            data_dir: Some(dir.path().to_path_buf()),
            config: None,
            verbose: false,
        };

        let manifest = sample_manifest("mylua", "lua");
        let zip_bytes =
            zip::stored(&[("mylua/app.toml".to_string(), manifest.as_bytes())]).unwrap();

        let zip_path = dir.path().join("mylua.zip");
        fs::write(&zip_path, zip_bytes).unwrap();

        let err = install(&global, &zip_path, true).unwrap_err();
        assert!(err.to_string().contains("missing required file"));
    }
}
