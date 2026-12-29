// This file is part of Privatium
// crates/privatium-core/src/app/folder.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: Reading files from an app folder. A symbolic link in the folder whose real target
//          lies outside it is refused wherever the node reads or serves a file of the app
//          (docs/security.md §7), so a folder cloned with a link to identity/node.key or a
//          file in the owner's home cannot hand that file to the app or to a browser.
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

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// How deep [`links_outside`] looks for links. App folders are a few levels deep; the
/// bound only keeps a pathological tree from holding the load.
const MAX_DEPTH: usize = 32;

/// The refusal [`real_path_within`] returns. Its text follows the file's name, as in
/// `schema.sql: a link to a file outside the app folder is not read; …`.
#[derive(Debug)]
struct OutsideAppFolder;

impl fmt::Display for OutsideAppFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "a link to a file outside the app folder is not read; replace the link with a \
             copy of the file",
        )
    }
}

impl std::error::Error for OutsideAppFolder {}

/// The real path of `path`, every link resolved, when it lies inside the folder `root`.
///
/// `root` may itself be a link, as an app folder linked from a development checkout is:
/// both sides are resolved, so a file of that checkout is inside it. A missing file is the
/// usual `NotFound`; a real target outside `root` is an error [`is_outside`] recognizes.
/// The caller reads the returned path rather than `path`, so the file read is the file
/// that was checked.
pub(crate) fn real_path_within(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    let root = fs::canonicalize(root)?;
    if real.starts_with(&root) {
        Ok(real)
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            OutsideAppFolder,
        ))
    }
}

/// Whether `error` is the refusal of [`real_path_within`].
pub(crate) fn is_outside(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<OutsideAppFolder>())
}

/// `fs::read` for a file inside the folder `root`.
pub(crate) fn read(root: &Path, path: &Path) -> io::Result<Vec<u8>> {
    fs::read(real_path_within(root, path)?)
}

/// `fs::read_to_string` for a file inside the folder `root`.
pub(crate) fn read_to_string(root: &Path, path: &Path) -> io::Result<String> {
    fs::read_to_string(real_path_within(root, path)?)
}

/// Whether `path` is a file whose real path lies inside the folder `root`.
pub(crate) fn is_file_within(root: &Path, path: &Path) -> bool {
    real_path_within(root, path).is_ok_and(|real| real.is_file())
}

/// Every link in the app folder `root` whose real target lies outside it, as a path inside
/// the folder with `/` between its parts, such as `static/k.bin`, sorted.
///
/// Links are not followed, so a link to a folder is named once or passed over whole, and a
/// link to one of its own parents cannot loop. A link whose target does not exist cannot
/// be read at all, so it is not named.
pub(crate) fn links_outside(root: &Path) -> Vec<String> {
    let Ok(real_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    walk(root, "", &real_root, 0, &mut found);
    found.sort();
    found
}

fn walk(dir: &Path, rel: &str, real_root: &Path, depth: usize, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if kind.is_symlink() {
            if fs::canonicalize(entry.path()).is_ok_and(|real| !real.starts_with(real_root)) {
                found.push(child);
            }
        } else if kind.is_dir() && depth < MAX_DEPTH {
            walk(&entry.path(), &child, real_root, depth + 1, found);
        }
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_link_inside_is_read_and_a_link_outside_is_refused_by_name() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "synthetic").unwrap();
        let app = tempfile::tempdir().unwrap();
        let root = app.path();
        fs::create_dir_all(root.join("static/deep")).unwrap();
        fs::write(root.join("static/real.txt"), "inside").unwrap();
        symlink("real.txt", root.join("static/alias.txt")).unwrap();
        symlink(
            outside.path().join("secret.txt"),
            root.join("static/deep/out.txt"),
        )
        .unwrap();
        symlink(outside.path(), root.join("shared")).unwrap();
        symlink("..", root.join("static/up")).unwrap();
        symlink("missing.txt", root.join("static/dangling.txt")).unwrap();

        assert_eq!(
            read_to_string(root, &root.join("static/alias.txt")).unwrap(),
            "inside"
        );
        let refused = read_to_string(root, &root.join("static/deep/out.txt")).unwrap_err();
        assert!(is_outside(&refused), "{refused}");
        assert!(refused.to_string().starts_with("a link to a file outside"));
        let through = read(root, &root.join("shared/secret.txt")).unwrap_err();
        assert!(is_outside(&through), "a linked folder on the way counts");
        let missing = read(root, &root.join("static/dangling.txt")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(!is_outside(&missing));
        assert!(is_file_within(
            root,
            &root.join("static/up/static/real.txt")
        ));
        assert!(!is_file_within(root, &root.join("shared/secret.txt")));

        assert_eq!(links_outside(root), ["shared", "static/deep/out.txt"]);
    }

    #[test]
    fn an_app_folder_that_is_itself_a_link_holds_its_own_files() {
        let checkout = tempfile::tempdir().unwrap();
        fs::write(checkout.path().join("app.toml"), "synthetic").unwrap();
        let apps = tempfile::tempdir().unwrap();
        let linked = apps.path().join("tracker");
        symlink(checkout.path(), &linked).unwrap();
        assert_eq!(
            read_to_string(&linked, &linked.join("app.toml")).unwrap(),
            "synthetic"
        );
        assert!(links_outside(&linked).is_empty());
    }
}
