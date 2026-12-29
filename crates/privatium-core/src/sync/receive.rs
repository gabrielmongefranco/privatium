// This file is part of Privatium
// crates/privatium-core/src/sync/receive.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-29
// Summary: Foreign log validation, the rank-aware cache apply, and notification delivery for
//          spec/protocol.md §10.2, §4.3, §4.5 and spec/lua-api.md §3.4.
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

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use axum::body::Bytes;

use crate::app::rescan_over_unfinished;
use crate::log::Hold;
use crate::log::foreign::{Receiver, envelope_seq, inspect_tail};
use crate::store::events;
use crate::wire::ApiSettings;
use crate::{
    Appended, Durability, Error, Event, Node, Result, StreamEvent, audit_recovery, boxed, new_ulid,
    note_health, store, sys,
};

/// Durable reception outcome. Counts describe newly accepted events, not cache winners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiveReport {
    /// Highest complete sequence in the origin's log, including rejected events.
    pub head: u64,
    /// Complete physical lines received, including malformed and short-batch lines.
    pub lines: usize,
}

impl Node {
    /// The one way another device's lines enter this node, so every check a peer's
    /// bytes must pass is here rather than in each caller.
    ///
    /// Validates and durably copies `bytes` into `app`'s log owned by `dev`. The range
    /// must be contiguous and within `api.max_body` per line. A torn foreign tail must
    /// match the prefix of the first supplied line. Refuses this node's own device.
    /// Applies the new events to a loaded app's cache by rank (`spec/protocol.md §4.5`),
    /// rebuilding it instead when it was not current or the apply fails, folds causal
    /// counters, and queues origin-aware callbacks.
    /// Validation errors leave the file unchanged; an I/O failure may leave a prefix.
    pub fn receive(&mut self, app: &str, dev: &str, bytes: &[u8]) -> Result<ReceiveReport> {
        let reports =
            self.receive_ranges(app, &BTreeMap::from([(dev.to_owned(), bytes.to_vec())]))?;
        reports.into_values().next().ok_or(crate::Error::Sync {
            problem: "receive result missing",
        })?
    }

    pub(crate) fn receive_ranges(
        &mut self,
        app: &str,
        ranges: &BTreeMap<String, Vec<u8>>,
    ) -> Result<BTreeMap<String, Result<ReceiveReport>>> {
        self.receive_into(app, ranges, false)
    }

    /// Receive one page of this node's own log for `app` from `peer`: the lines after
    /// its envelope `after`, as the peer holds them, its head for this node there being
    /// `peer_head` (`spec/protocol.md §4.1`, `§10.2`).
    ///
    /// With `hold`, the log is held first, so nothing of this node's is written to it
    /// before the pass that brought the page completes. The page is compared byte for
    /// byte with this node's own file from the same envelope on. Where the file holds the
    /// page or the start of it, nothing is written; with `hold`, the part past the file's
    /// end is received as any origin's range is, and the log's counters follow it, and
    /// without it nothing is received. A page that differs from the file closes the log
    /// for as long as the node runs, tells the owner, and is refused; the file is never
    /// changed.
    pub(crate) fn receive_own(
        &mut self,
        app: &str,
        peer: &str,
        after: u64,
        bytes: &[u8],
        peer_head: u64,
        hold: bool,
    ) -> Result<ReceiveReport> {
        let own = self.id().as_str().to_owned();
        crate::log::foreign::validate_destination(app, &own)?;
        if hold {
            self.hold_own_log(app);
        }
        let limit = ApiSettings::read(self).max_body;
        match compare_own(&self.paths, app, &own, after, bytes, limit)? {
            Compared::Differs => {
                self.own_log_diverged(app, peer, peer_head)?;
                Err(Error::OwnLogHeld {
                    app: app.to_owned(),
                    hold: Hold::Diverged,
                })
            }
            Compared::Within { head } => Ok(ReceiveReport { head, lines: 0 }),
            // Only compared: the file agrees with the page as far as it goes.
            Compared::Beyond { .. } if !hold => Ok(ReceiveReport {
                head: after,
                lines: 0,
            }),
            Compared::Beyond {
                torn: Some(offset), ..
            } => Err(Error::PartialLine {
                path: self.paths.app_log(app, self.id()),
                offset,
            }),
            Compared::Beyond { at, torn: None } => {
                let range = BTreeMap::from([(own.clone(), bytes[at..].to_vec())]);
                self.receive_into(app, &range, true)?
                    .remove(&own)
                    .ok_or(Error::Sync {
                        problem: "receive result missing",
                    })?
            }
        }
    }

    /// Hold `app`'s own log, which a peer has just shown may lack lines of this node's,
    /// so nothing is written to it before they are copied back. A log found to differ
    /// from another peer's copy is held already and stays held that way; it is still
    /// compared with this peer's copy, so a peer that agrees with the file can complete
    /// its pass.
    fn hold_own_log(&mut self, app: &str) {
        if app == sys::SLUG {
            self.sys.hold_until_confirmed();
        } else if let Some(loaded) = self.apps.get_mut(app) {
            loaded.log.hold_until_confirmed();
        }
    }

    /// A peer holds other lines under this node's numbers in `app`, up to `peer_head`:
    /// close the log for as long as the node runs, record those numbers as used, and tell
    /// the owner once (`spec/protocol.md §10.2`). The row cannot be written when the log
    /// is `_sys`'s own, and the error stream is all there is.
    fn own_log_diverged(&mut self, app: &str, peer: &str, peer_head: u64) -> Result<()> {
        let first = self.diverged.insert(app.to_owned());
        if app == sys::SLUG {
            self.sys.diverge(peer_head);
        } else if let Some(loaded) = self.apps.get_mut(app) {
            loaded.log.diverge(peer_head);
        } else {
            let known = self.state.get(app).cloned().unwrap_or_default();
            let mut heads = known.heads;
            let used = heads.entry(self.id().as_str().to_owned()).or_default();
            *used = (*used).max(peer_head);
            self.state.set(app, known.lam.max(peer_head), heads);
        }
        if first {
            let what = if app == sys::SLUG {
                "Privatium's own records".to_owned()
            } else {
                format!("the app \"{app}\"")
            };
            eprintln!(
                "privatium: {what}: another node of this cluster, {peer}, holds events under \
                 this node's own numbers that are not the ones in this node's log, so this \
                 node writes nothing more there. Its own log file is left as it is. Restore \
                 the newest backup of the data folder, or start this computer with a new \
                 identity and join it to the cluster again (docs/backup-and-restore.md)."
            );
            if app != sys::SLUG {
                let detail = serde_json::to_string(&serde_json::json!({
                    "app": app,
                    "peer": peer,
                    "peer_head": peer_head,
                }))?;
                let at = crate::log::now();
                self.sys.put_when_open(
                    sys::AUDIT,
                    &new_ulid(),
                    &sys::AuditRow::warn(&at, sys::KIND_LOG_DIVERGED, Some(app), &detail),
                )?;
                self.refresh_sys(&store::cutoff_now())?;
            }
        }
        self.flush()?;
        self.publish_peers()
    }

    /// [`receive_ranges`](Self::receive_ranges), taking this node's own range as well when
    /// `own_closed` says its writer for the log is held closed.
    fn receive_into(
        &mut self,
        app: &str,
        ranges: &BTreeMap<String, Vec<u8>>,
        own_closed: bool,
    ) -> Result<BTreeMap<String, Result<ReceiveReport>>> {
        for dev in ranges.keys() {
            crate::log::foreign::validate_destination(app, dev)?;
        }
        let own = self.id().as_str().to_owned();
        let receives_own = own_closed && ranges.contains_key(&own);
        let cutoff = store::cutoff_now();
        // Whether the tables matched the log before the copy. Only then do the events the
        // copy adds, applied by rank, bring them level with the log again; a cache that
        // was already behind (a line appended by hand, a failed apply, a future-dated
        // event the clock has since reached) is rebuilt.
        let current = match self.apps.get(app) {
            Some(loaded) => !loaded.store.is_stale().map_err(boxed)?,
            None => false,
        };
        let mut reports = BTreeMap::new();
        let mut touched = false;
        // Whether a refusal was written to the `_sys` log for the owner.
        let mut reported = false;
        let mut added: BTreeMap<String, Added> = BTreeMap::new();
        for (dev, bytes) in ranges {
            let result = (|| {
                let limit = ApiSettings::read(self).max_body;
                let mut receiver = if receives_own && *dev == own {
                    Receiver::open_own(&self.paths, app, self.id(), Durability::Sync, limit)?
                } else {
                    Receiver::open(&self.paths, app, dev, self.id(), Durability::Sync, limit)?
                };
                added.insert(
                    dev.clone(),
                    Added {
                        path: receiver.path().to_path_buf(),
                        from: receiver.end(),
                        to: None,
                    },
                );
                let head = if bytes.is_empty() {
                    receiver.head()
                } else if receiver.torn_tail().is_empty() {
                    receiver.append(bytes)?
                } else {
                    receiver.complete_torn(bytes)?
                };
                if let Some(range) = added.get_mut(dev) {
                    range.to = Some((receiver.end(), head));
                }
                Ok(ReceiveReport {
                    head,
                    lines: bytes.iter().filter(|b| **b == b'\n').count(),
                })
            })();
            let key = (app.to_owned(), dev.clone());
            match &result {
                Err(crate::Error::ForeignDiverged { path, offset }) => {
                    eprintln!(
                        "privatium: cannot complete foreign log {} at byte {offset}: origin prefix differs; compare the origin and this copy before retrying",
                        path.display()
                    );
                    // The owner of a node that runs in the background reads no standard
                    // error, so the first refusal is also an audit row (§10.2).
                    if !self.sync_diverged.contains(&key) {
                        let segment = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let detail =
                            serde_json::json!({ "app": app, "segment": segment, "offset": offset })
                                .to_string();
                        self.sys.put_when_open(
                            sys::AUDIT,
                            &crate::new_ulid(),
                            &sys::AuditRow::warn(
                                &crate::log::now(),
                                sys::KIND_SYNC_DIVERGED,
                                Some(dev),
                                &detail,
                            ),
                        )?;
                        self.sync_diverged.insert(key);
                        reported = true;
                    }
                }
                Ok(_) if !bytes.is_empty() => {
                    self.sync_diverged.remove(&key);
                }
                _ => {}
            }
            touched |= !bytes.is_empty() && result.is_ok();
            reports.insert(dev.clone(), result);
        }
        if !touched {
            if reported {
                self.refresh_sys(&cutoff)?;
                self.flush()?;
            }
            return Ok(reports);
        }
        // Read from the added bytes alone where that reads them as a replay of the whole
        // log does, so a page costs the same however long the log has grown.
        let tails = added_events(&added, app, &cutoff).map_err(boxed)?;
        if app == sys::SLUG {
            let recovered = self.sys.rescan()?;
            audit_recovery(&mut self.sys, app, &recovered)?;
            self.store.restore(&cutoff).map_err(boxed)?;
            self.audit_standing(jiff::Timestamp::now())?;
            self.refresh_sys(&cutoff)?;
        } else if let Some(loaded) = self.apps.get_mut(app) {
            // A cache that was behind the log before the copy can be behind because another
            // program added lines the added bytes do not hold. The whole log is then read
            // again, so the counters cover those lines too (`spec/protocol.md §4.1`, `§4.3`).
            // Lines of this node's own are read that way too, so its writer continues
            // after them.
            let tails = tails.filter(|_| current && !receives_own);
            // The events new to this node, so that each is applied and announced once
            // (`spec/data-api.md §3`).
            let (accepted, deferred): (BTreeMap<(String, u64), events::Event>, _) = match &tails {
                Some(tails) => {
                    for (dev, events) in tails {
                        let head = added
                            .get(dev)
                            .and_then(|range| range.to)
                            .map_or(0, |(_, head)| head);
                        let lam = events.iter().map(|event| event.lam).max().unwrap_or(0);
                        loaded.log.note_received(dev, head, lam);
                    }
                    let accepted = tails
                        .values()
                        .flatten()
                        .map(|event| ((event.dev.clone(), event.seq), event.clone()))
                        .collect();
                    (accepted, loaded.store.deferred())
                }
                None => {
                    // A received device's events as its file held them before the copy.
                    // A completed batch can bring in events that were in the file already.
                    let before = held_before(&self.paths, app, &added, &cutoff)?;
                    let recovered = rescan_over_unfinished(&mut self.sys, app, &mut loaded.log)?;
                    audit_recovery(&mut self.sys, app, &recovered)?;
                    let read = loaded.store.read_log_deferring(&cutoff).map_err(boxed)?;
                    let (after, deferred) = (read.events, read.deferred);
                    // Only a device whose file was opened for its range can hold new
                    // events; one refused before anything was written added none.
                    let accepted = after
                        .into_iter()
                        .filter(|event| {
                            added.contains_key(&event.dev)
                                && !before.contains(&(event.dev.clone(), event.seq))
                        })
                        .map(|event| ((event.dev.clone(), event.seq), event))
                        .collect();
                    (accepted, deferred)
                }
            };
            // A received event may rank below the row's winner, so each is compared
            // before it is applied (store/materialize.rs, `apply`). The order they are
            // applied in does not matter: each row ends at its highest rank either way.
            match current.then(|| {
                loaded.store.apply_received(
                    accepted.values(),
                    deferred,
                    ranges.keys().map(String::as_str),
                )
            }) {
                Some(Ok(())) => {}
                Some(Err(apply)) => {
                    loaded
                        .store
                        .restore(&cutoff)
                        .map_err(|rebuild| store::StoreError::Schema {
                            problem: format!(
                                "the received events could not be applied ({apply}) and \
                                 the rebuild that followed failed too: {rebuild}"
                            ),
                        })
                        .map_err(boxed)?;
                }
                None => {
                    loaded.store.restore(&cutoff).map_err(boxed)?;
                }
            }
            note_health(&self.store, &loaded.store, app)?;
            // The lines that hold the accepted events: the added bytes when the events
            // were read from them, and each received device's whole file otherwise.
            let reader = crate::log::Reader::open(loaded.log.log_dir())?;
            let lines: Box<dyn Iterator<Item = Result<(String, Vec<u8>)>> + '_> = match &tails {
                Some(_) => Box::new(added_lines(&added)?.into_iter().map(Ok)),
                None => Box::new(
                    reader
                        .segments()
                        .iter()
                        .filter(|segment| ranges.contains_key(segment.dev()))
                        .flat_map(|segment| {
                            let dev = segment.dev().to_owned();
                            let lines: Box<dyn Iterator<Item = Result<(String, Vec<u8>)>>> =
                                match segment.lines() {
                                    Ok(lines) => Box::new(lines.map(move |line| {
                                        line.map(|line| (dev.clone(), line.raw().to_vec()))
                                    })),
                                    Err(error) => Box::new(std::iter::once(Err(error))),
                                };
                            lines
                        }),
                ),
            };
            let mut batch: Option<Appended> = None;
            for line in lines {
                let (dev, raw) = line?;
                let Some(seq) = crate::log::foreign::envelope_seq(&raw, app, &dev)? else {
                    continue;
                };
                let Some(event) = accepted.get(&(dev.clone(), seq)) else {
                    continue;
                };
                let _ = loaded.stream.send(StreamEvent::Append {
                    lam: event.lam,
                    line: Bytes::from(raw.clone()),
                });
                // Embedded and web apps have no Lua callback consumer. Retaining
                // their batches would turn routine drains into an unbounded queue.
                if loaded.lua_host().is_none() {
                    continue;
                }
                let ts = event.ts.clone().unwrap_or_default();
                let starts = batch.as_ref().is_none_or(|b| {
                    b.dev != dev || b.ts != ts || b.seq + b.events.len() as u64 != seq
                });
                if starts {
                    if let Some(previous) = batch.take() {
                        let origin = previous.dev.clone();
                        loaded.unfired.push((previous, origin));
                    }
                    batch = Some(Appended {
                        ts,
                        seq,
                        lam: event.lam,
                        dev: dev.clone(),
                        app: app.into(),
                        events: Vec::new(),
                        lines: Vec::new(),
                    });
                }
                if let Some(batch) = &mut batch {
                    batch.events.push(Event {
                        tbl: event.tbl.clone(),
                        id: event.id.clone(),
                        d: event.d.as_deref().map(serde_json::from_str).transpose()?,
                    });
                    batch.lines.push(raw);
                }
            }
            if let Some(batch) = batch {
                let origin = batch.dev.clone();
                loaded.unfired.push((batch, origin));
            }
            self.refresh_sys(&cutoff)?;
        } else {
            // Unmounted data participates in the same recovery and audit rules, without
            // creating an app cache or opening a local writer (spec/protocol.md §10.2).
            // An app this node has scanned before folds in the added bytes alone.
            match (&tails, self.state.get(app).cloned()) {
                (Some(tails), Some(known)) => {
                    let mut lam = known.lam;
                    let mut heads = known.heads;
                    for (dev, events) in tails {
                        if let Some((_, head)) = added.get(dev).and_then(|range| range.to) {
                            let known = heads.entry(dev.clone()).or_default();
                            *known = (*known).max(head);
                        }
                        lam = events.iter().map(|event| event.lam).fold(lam, u64::max);
                    }
                    self.state.set(app, lam, heads);
                }
                (_, known) => {
                    let known = known.unwrap_or_default();
                    let reader = crate::log::Reader::open(&self.paths.app_log_dir(app))?;
                    let mut recovered = crate::log::recover(
                        &reader,
                        self.id(),
                        known.lam,
                        &known.heads,
                        jiff::Timestamp::now(),
                        app != sys::SLUG,
                    )?;
                    // No app is served from this data, so nothing is shown without a file
                    // left out here; the owner hears about it when the app loads.
                    recovered.unreadable.clear();
                    audit_recovery(&mut self.sys, app, &recovered)?;
                    self.state.set(app, recovered.lam.get(), recovered.heads);
                }
            }
            self.refresh_sys(&cutoff)?;
        }
        self.flush()?;
        self.publish_peers()?;
        Ok(reports)
    }

    /// Take durable received batches awaiting `pv.on('append')` for `slug`. Callbacks
    /// run after the node lock is released. Unknown apps have no pending callbacks.
    pub fn take_unfired(&mut self, slug: &str) -> Vec<(Appended, String)> {
        self.apps
            .get_mut(slug)
            .map(|app| std::mem::take(&mut app.unfired))
            .unwrap_or_default()
    }
}

/// How a page of this node's own log compares with its own file.
enum Compared {
    /// The page holds bytes other than the file's at the same place.
    Differs,
    /// The file holds the whole page; `head` is the page's last envelope.
    Within { head: u64 },
    /// The file is a prefix of the page, which goes on past the file's end. The range to
    /// receive starts `at` bytes into the page: the whole lines after the file's last
    /// envelope, which the receiver recognizes as held, and what follows them. `torn` is
    /// where the file's unfinished last line starts, if it ends in one; the range cannot
    /// be received then.
    Beyond { at: usize, torn: Option<u64> },
}

/// Compare `bytes`, a peer's page of this node's own log for `app` after envelope
/// `after`, with this node's own file from the same place on: just past that envelope,
/// or from the first envelope above it when the file skips that number. The file is read up to
/// its last whole line. A log in more than one segment is refused rather than compared.
fn compare_own(
    paths: &crate::Paths,
    app: &str,
    own: &str,
    after: u64,
    bytes: &[u8],
    limit: usize,
) -> Result<Compared> {
    use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
    let reader = crate::log::Reader::open(&paths.app_log_dir(app))?;
    let segments: Vec<_> = reader.segments_for(own).collect();
    if segments.len() > 1 {
        return Err(Error::ForeignLine {
            problem: "this node's own log has more than one segment",
        });
    }
    let Some(segment) = segments.first() else {
        if after > 0 {
            return Err(Error::ForeignLine {
                problem: "the page does not follow this node's own lines",
            });
        }
        return Ok(Compared::Beyond { at: 0, torn: None });
    };
    let path = segment.path();
    let tail = inspect_tail(path, limit)?;
    let mut file = std::fs::File::open(path).map_err(crate::io_at(path))?;
    // Where the page starts, found as a peer's pull finds it: just past envelope
    // `after`, or at the first envelope above it when `seq` skips `after`, which a
    // device's own log may do after a partial restore (`spec/protocol.md §4.1`).
    let mut start = 0;
    if after > 0 {
        let mut lines = BufReader::new((&mut file).take(tail.complete));
        let mut position = 0;
        let mut seen = 0;
        loop {
            let mut line = Vec::new();
            let read = lines
                .read_until(b'\n', &mut line)
                .map_err(crate::io_at(path))?;
            if read == 0 {
                break;
            }
            let seq = envelope_seq(&line, app, own).ok().flatten();
            if let Some(seq) = seq {
                seen = seq;
            }
            if seen >= after && seq.is_none_or(|seq| seq > after) {
                break;
            }
            position += read as u64;
        }
        if seen < after {
            return Err(Error::ForeignLine {
                problem: "the page does not follow this node's own lines",
            });
        }
        start = position;
    }
    let held = usize::try_from(tail.complete - start).map_err(|_| Error::ForeignLine {
        problem: "this node's own log is too long to compare",
    })?;
    let overlap = held.min(bytes.len());
    let mut stored = vec![0; overlap];
    file.seek(SeekFrom::Start(start))
        .map_err(crate::io_at(path))?;
    file.read_exact(&mut stored).map_err(crate::io_at(path))?;
    if stored != bytes[..overlap] {
        return Ok(Compared::Differs);
    }
    if bytes.len() <= held {
        let head = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .rev()
            .find_map(|line| envelope_seq(line, app, own).ok().flatten())
            .unwrap_or(after);
        return Ok(Compared::Within { head });
    }
    let at = tail.after_seq.max(start) - start;
    Ok(Compared::Beyond {
        torn: (!tail.torn.is_empty()).then_some(tail.complete),
        at: usize::try_from(at).map_err(|_| Error::ForeignLine {
            problem: "this node's own log is too long to compare",
        })?,
    })
}

/// Where one device's file stood before its range was written, and where it ends after.
struct Added {
    /// The segment the range went into.
    path: PathBuf,
    /// Where its whole lines ended before the range.
    from: u64,
    /// Where they end once the range is written, and the head the file reached. `None`
    /// when the write was refused or failed, and part of it may be on disk.
    to: Option<(u64, u64)>,
}

/// The events each range added, by device, read from the added bytes alone, or `None`
/// when a range has to be read with the rest of its file to be read as a replay reads it
/// ([`events::read_tail`]): a batch that reached the disk short, a batch a range
/// completed, an event past `spec/protocol.md §4.4`'s horizon, or a write that did not
/// finish.
fn added_events(
    added: &BTreeMap<String, Added>,
    app: &str,
    cutoff: &str,
) -> std::result::Result<Option<BTreeMap<String, Vec<events::Event>>>, store::StoreError> {
    let mut tails = BTreeMap::new();
    for (dev, range) in added {
        let Some((to, _)) = range.to else {
            return Ok(None);
        };
        let events = if to > range.from {
            match events::read_tail(&range.path, range.from, to, app, cutoff)? {
                Some(events) => events,
                None => return Ok(None),
            }
        } else {
            Vec::new()
        };
        tails.insert(dev.clone(), events);
    }
    Ok(Some(tails))
}

/// The `(dev, seq)` of every event each received device's file held before its range,
/// read as a replay reads it: the file the range went into up to where it then ended, and
/// the device's other segments whole.
fn held_before(
    paths: &crate::Paths,
    app: &str,
    added: &BTreeMap<String, Added>,
    cutoff: &str,
) -> Result<BTreeSet<(String, u64)>> {
    let reader = crate::log::Reader::open(&paths.app_log_dir(app))?;
    let mut held = BTreeSet::new();
    for (dev, range) in added {
        let mut segments = Vec::new();
        for segment in reader.segments_for(dev) {
            let len = if segment.path() == range.path {
                range.from
            } else {
                std::fs::metadata(segment.path())
                    .map_err(crate::io_at(segment.path()))?
                    .len()
            };
            segments.push((segment.path().to_path_buf(), len));
        }
        let (events, _) = events::read_log_upto(&segments, app, cutoff).map_err(boxed)?;
        for event in events {
            held.insert((event.dev, event.seq));
        }
    }
    Ok(held)
}

/// Each range's added lines, by device, without their newlines.
fn added_lines(added: &BTreeMap<String, Added>) -> Result<Vec<(String, Vec<u8>)>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut lines = Vec::new();
    for (dev, range) in added {
        let Some((to, _)) = range.to else {
            continue;
        };
        if to <= range.from {
            continue;
        }
        let mut file = std::fs::File::open(&range.path).map_err(crate::io_at(&range.path))?;
        file.seek(SeekFrom::Start(range.from))
            .map_err(crate::io_at(&range.path))?;
        let mut bytes = Vec::new();
        file.take(to - range.from)
            .read_to_end(&mut bytes)
            .map_err(crate::io_at(&range.path))?;
        lines.extend(
            bytes
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| (dev.clone(), line.to_vec())),
        );
    }
    Ok(lines)
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const APP: &str = "hello";
    const PEER: &str = "bbbbbbbb";

    /// One synthetic envelope of `PEER`'s log, the first line of a batch of `batch`
    /// lines when it is given.
    fn line(seq: u64, batch: Option<u64>) -> Vec<u8> {
        let batch = batch.map(|n| format!(",\"batch\":{n}")).unwrap_or_default();
        format!(
            "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-09-01T00:00:00.000Z\",\"dev\":\"{PEER}\",\"app\":\"{APP}\"{batch},\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"synthetic-{seq}\",\"d\":{{\"display_name\":\"example\"}}}}\n"
        )
        .into_bytes()
    }

    /// A device whose range was refused before anything was written added no events. When
    /// another device's range has to be read with the rest of its file, the refused
    /// device's earlier events are not applied or announced a second time.
    #[test]
    fn test_a_refused_range_announces_none_of_its_devices_earlier_events() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        node.open_app(
            APP,
            "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT);",
        )
        .unwrap();
        node.append(
            APP,
            crate::Event::put("profile", "own", serde_json::json!({"display_name": "x"})),
        )
        .unwrap();
        let mut stream = node.subscribe(APP).unwrap();
        let own = node.id().to_string();
        // This node's own log is refused, and the other range is a batch that reached the
        // disk short, which only a read of the whole file can tell.
        let ranges = BTreeMap::from([
            (own.clone(), line(1, None)),
            (PEER.to_owned(), [line(1, Some(3)), line(2, None)].concat()),
        ]);
        let reports = node.receive_ranges(APP, &ranges).unwrap();
        assert!(reports[&own].is_err());
        assert_eq!(reports[PEER].as_ref().unwrap().head, 2);
        assert!(stream.try_recv().is_err());
    }

    /// `spec/protocol.md §10.2` — a log this node found to differ from one peer's copy
    /// stays closed, but another peer whose copy of this node's own log agrees with the
    /// file is still compared, so a pass with that peer is not refused for the first
    /// peer's difference.
    #[test]
    fn test_spec_10_2_a_diverged_log_is_still_compared_with_a_peer_that_agrees() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        node.open_app(
            APP,
            "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT);",
        )
        .unwrap();
        for id in ["one", "two"] {
            node.append(
                APP,
                crate::Event::put("profile", id, serde_json::json!({"display_name": "x"})),
            )
            .unwrap();
        }
        let own = node.id().to_string();
        let path = root.path().join(format!("data/{APP}/log/{own}.jsonl"));
        let file = std::fs::read(&path).unwrap();
        let first_line = file.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let other = format!(
            "{{\"seq\":2,\"lam\":2,\"ts\":\"2026-09-01T00:00:00.000Z\",\"dev\":\"{own}\",\"app\":\"{APP}\",\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"other\",\"d\":{{\"display_name\":\"y\"}}}}\n"
        );
        let differs = [&file[..first_line], other.as_bytes()].concat();

        let refused = node
            .receive_own(APP, PEER, 0, &differs, 2, true)
            .unwrap_err();
        assert!(
            matches!(
                refused,
                Error::OwnLogHeld {
                    hold: Hold::Diverged,
                    ..
                }
            ),
            "{refused}"
        );
        let agrees = node
            .receive_own(APP, "cccccccc", 0, &file, 2, true)
            .unwrap();
        assert_eq!(agrees.head, 2);
        assert_eq!(agrees.lines, 0);
        assert_eq!(node.own_log_hold(APP), Some(Hold::Diverged));
        assert_eq!(std::fs::read(&path).unwrap(), file);
    }

    /// A peer's copy of this node's own log is compared with the whole lines of the file
    /// even when the file ends in an unfinished line, so the comparison a pass makes does
    /// not stop at a tear the node writes nothing after anyway (`spec/protocol.md §4.1`).
    #[test]
    fn a_torn_own_tail_does_not_stop_the_comparison_of_whole_lines() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        node.open_app(
            APP,
            "CREATE TABLE profile (id TEXT PRIMARY KEY, display_name TEXT);",
        )
        .unwrap();
        for id in ["one", "two"] {
            node.append(
                APP,
                crate::Event::put("profile", id, serde_json::json!({"display_name": "x"})),
            )
            .unwrap();
        }
        let own = node.id().to_string();
        let path = root.path().join(format!("data/{APP}/log/{own}.jsonl"));
        let file = std::fs::read(&path).unwrap();
        let first_line = file.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let mut torn = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut torn, b"{\"seq\":3,\"lam\"").unwrap();
        drop(torn);

        let compared = node
            .receive_own(APP, PEER, 1, &file[first_line..], 2, false)
            .unwrap();
        assert_eq!(compared.lines, 0);
        assert_eq!(node.own_log_hold(APP), None);
    }
}
