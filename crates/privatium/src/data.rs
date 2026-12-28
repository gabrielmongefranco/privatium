// This file is part of Privatium
// crates/privatium/src/data.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-04
// Last Modified: 2026-12-28
// Summary: `privatium snapshot` and `privatium restore` (spec/cli.md §7). Snapshot writes the SQLite +
//          CSV + schema.sql set of spec/protocol.md §5 for one app or all of them, or with
//          --verify recomputes every existing snapshot's checksums and writes nothing. Restore
//          brings a backed-up data/ folder in (core::backup), then rebuilds each app's cache
//          by the three tiers and says which one it used; --dry-run prints the plan and the
//          prediction instead, read without opening a node, so it changes nothing.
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

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use privatium_core::app::{Prediction, predict_restore};
use privatium_core::backup::{self, Plan};
use privatium_core::store::snapshot;
use privatium_core::{DataLock, Node, Paths, Restored, Tier, sys};

use crate::cli::Global;
use crate::node;

/// The apps a `--app`-less command works on: `_sys` and every loaded app.
fn targets(
    node: &Node,
    app: Option<&str>,
    report: &privatium_core::LoadReport,
) -> Result<Vec<String>> {
    match app {
        Some(slug) if slug == sys::SLUG || node.app(slug).is_some() => Ok(vec![slug.to_owned()]),
        Some(slug) => {
            let why = node::failure_of(report, slug)
                .unwrap_or_else(|| "no such app under apps/".to_owned());
            bail!("--app {slug}: not loaded — {why}")
        }
        None => Ok(std::iter::once(sys::SLUG.to_owned())
            .chain(report.loaded.iter().cloned())
            .collect()),
    }
}

pub fn snapshot(global: &Global, app: Option<&str>, verify: bool) -> Result<u8> {
    let (mut node, report) = node::open_loaded(global)?;
    let apps = targets(&node, app, &report)?;
    let mut mismatches = 0usize;

    for slug in &apps {
        if verify {
            let dir = node.paths().app_snap_dir(slug);
            let ids = snapshot::list(&dir).with_context(|| format!("listing {}", dir.display()))?;
            if ids.is_empty() {
                println!("{slug}: no snapshots");
                continue;
            }
            for id in ids {
                let verification = node
                    .verify_snapshot(slug, &id)
                    .with_context(|| format!("{slug}: verifying {id}"))?;
                for table in &verification.tables {
                    let problem = match (table.sqlite_ok, table.csv_ok) {
                        (true, true) => continue,
                        (false, true) => "sqlite mismatch",
                        (true, false) => "csv mismatch",
                        (false, false) => "sqlite and csv mismatch",
                    };
                    mismatches += 1;
                    println!("{slug}: {id}: {}: {problem}", table.name);
                }
                println!(
                    "{slug}: {id}: {}",
                    if verification.ok() { "ok" } else { "MISMATCH" }
                );
            }
        } else {
            let written = node
                .snapshot(slug)
                .with_context(|| format!("{slug}: writing a snapshot"))?;
            println!(
                "{slug}: {} — {} table(s), {} bytes, {}",
                written.id,
                written.manifest.tables.len(),
                written.bytes,
                written.dir.display()
            );
        }
    }
    node.flush()?;

    if mismatches > 0 {
        eprintln!(
            "privatium: {mismatches} file(s) do not match MANIFEST.json; the three-tier read \
             will skip them (spec/protocol.md §5.3)"
        );
        return Ok(1);
    }
    Ok(0)
}

pub fn restore(global: &Global, from: &Path, app: Option<&str>, dry_run: bool) -> Result<u8> {
    let paths = node::paths(global)?;
    // A name the backup holds no folder for is refused before anything is created or
    // locked, so a mistyped name never reads as a restore that worked.
    if let Some(slug) = app {
        let held = backup::apps_in(from).with_context(|| format!("reading {}", from.display()))?;
        if !held.iter().any(|name| name == slug) {
            bail!(
                "--app {slug}: the backup at {} holds no app named {slug}. It holds {}. Check \
                 the name, or leave out --app to restore every app in the backup",
                from.display(),
                names_in_prose(&held)
            );
        }
    }
    if dry_run {
        return predict(&paths, from, app);
    }
    // The root's lock, from before the plan reads a log until the rebuild is done — a
    // node that is running would otherwise append to a file this is about to grow
    // (`spec/protocol.md §3.1`, `spec/cli.md §7`).
    paths.create_tree().context("creating the data directory")?;
    let lock = DataLock::acquire(paths.clone()).context("locking the data directory")?;
    let plan = read_plan(from, &paths, app)?;
    plan.apply().context("copying the backup in")?;

    // The rebuild. The node opens after the copy, so the logs it scans are the merged
    // ones — holding the same lock, so nothing else opened them in between.
    let (mut node, report) = node::open_loaded_holding(global, lock)?;
    // A node that holds a restored backup is not a first computer, so it never offers to
    // add example records on its own (spec/app-contract.md §9).
    node.dismiss_welcome()?;
    let mut unexpected = false;
    let mut not_loaded = 0usize;
    let mut slugs = plan.slugs();
    if let Some(only) = app {
        slugs.retain(|slug| slug == only);
    }
    for slug in &slugs {
        let loaded = slug == sys::SLUG || node.app(slug).is_some();
        if !loaded {
            match report.failed.iter().find(|failure| failure.folder == *slug) {
                Some(failure) => {
                    println!(
                        "{slug}: data in place, but the app did not load, so its cache is not \
                         built: {}",
                        failure.reason
                    );
                    not_loaded += 1;
                }
                None => println!(
                    "{slug}: data in place; no app folder loaded, so its cache is not built"
                ),
            }
            continue;
        }
        let restored = node.restore(slug)?;
        report_tier(slug, &restored, false);
        unexpected |= restored.unexpected();
    }
    node.flush()?;

    if unexpected {
        eprintln!(
            "privatium: a snapshot that applied could not be read and the full replay was used \
             (spec/cli.md §7, spec/protocol.md §5.3)"
        );
    }
    // A restore whose data no app can use yet has not finished, so it does not succeed.
    if not_loaded > 0 {
        let what = if not_loaded == 1 {
            "1 app did not load. Its data is in place".to_owned()
        } else {
            format!("{not_loaded} apps did not load. Their data is in place")
        };
        eprintln!(
            "privatium: {what}. Fix the problem named above, then start Privatium; the cache \
             is built when the app loads."
        );
    }
    if unexpected || not_loaded > 0 {
        return Ok(1);
    }
    Ok(0)
}

/// `restore --dry-run`: the plan, then the tier each app's rebuild would use as the data
/// root stands, all read without opening a node. Nothing in the root is created or
/// written, not even the root itself (`spec/cli.md §7`).
fn predict(paths: &Paths, from: &Path, app: Option<&str>) -> Result<u8> {
    // The lock only when the root already has its file, so a running node refuses a dry
    // run as it refuses a restore, and a root that has none is not created to hold one.
    let _lock = if paths.local_lock().is_file() {
        Some(DataLock::acquire(paths.clone()).context("locking the data directory")?)
    } else {
        None
    };
    let plan = read_plan(from, paths, app)?;
    println!("dry run: nothing copied. The tiers as the node stands now:");
    let roots = node::roots_of(paths);
    let mut unexpected = false;
    for slug in &plan.slugs() {
        match predict_restore(paths, &roots, slug)? {
            Prediction::Tier(restored) => {
                report_tier(slug, &restored, true);
                unexpected |= restored.unexpected();
            }
            Prediction::NoFolder => {
                println!("{slug}: data in place; no app folder, so its cache would not be built")
            }
            Prediction::Refused(reason) => println!(
                "{slug}: data in place; its app folder would not load ({reason}), so its \
                 cache would not be built"
            ),
        }
    }

    if unexpected {
        eprintln!(
            "privatium: a snapshot that would apply cannot be read, so the full replay would \
             be used (spec/cli.md §7, spec/protocol.md §5.3)"
        );
        return Ok(1);
    }
    Ok(0)
}

/// Read the backup against `paths`, print the plan, and refuse it when a log has diverged.
fn read_plan(from: &Path, paths: &Paths, app: Option<&str>) -> Result<Plan> {
    let plan =
        Plan::build(from, paths, app).with_context(|| format!("reading {}", from.display()))?;
    println!("restore from {}:", plan.from.display());
    for copy in &plan.copies {
        let unfinished = if copy.unfinished {
            "; the backup's last line is unfinished and is left out"
        } else {
            ""
        };
        println!(
            "  copy  {}/{} ({}{unfinished})",
            copy.slug,
            copy.what,
            copy.reason.as_str()
        );
    }
    for skip in &plan.skipped {
        println!("  keep  {}/{} ({})", skip.slug, skip.what, skip.reason);
    }
    for conflict in &plan.conflicts {
        println!("  DIVERGED  {}/{}", conflict.slug, conflict.what);
    }
    if plan.copies.is_empty() && plan.skipped.is_empty() && plan.conflicts.is_empty() {
        println!("  nothing for {}", app.unwrap_or("any app"));
    }
    if !plan.is_applicable() {
        // The error names the count and the first file; nothing was written.
        plan.apply()?;
    }
    Ok(plan)
}

/// `a`, `a and b`, `a, b and c`: names joined the way a sentence lists them.
fn names_in_prose(names: &[String]) -> String {
    match names {
        [] => "no apps".to_owned(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn report_tier(slug: &str, restored: &Restored, predicted: bool) {
    let verb = if predicted { "would use" } else { "used" };
    let source = match (&restored.snapshot, restored.tier) {
        (Some(id), Tier::Sqlite | Tier::Csv) => format!(" from {id}"),
        _ => String::new(),
    };
    println!(
        "{slug}: {verb} tier {} ({}){source}",
        restored.tier.as_u8(),
        restored.tier.name()
    );
    for skipped in &restored.skipped {
        println!(
            "  tier {} skipped: {}",
            skipped.tier.as_u8(),
            skipped.reason
        );
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::names_in_prose;

    /// One name, two and three each read as a sentence would list them.
    #[test]
    fn names_are_listed_as_a_sentence_lists_them() {
        let names =
            |list: &[&str]| -> Vec<String> { list.iter().map(|n| (*n).to_owned()).collect() };
        assert_eq!(names_in_prose(&names(&["hello"])), "hello");
        assert_eq!(names_in_prose(&names(&["_sys", "hello"])), "_sys and hello");
        assert_eq!(
            names_in_prose(&names(&["_sys", "hello", "notes"])),
            "_sys, hello and notes"
        );
    }
}
