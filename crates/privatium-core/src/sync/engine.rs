// This file is part of Privatium
// crates/privatium-core/src/sync/engine.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Encrypted peer synchronization over the existing application channel, with durable inbox
//          acknowledgements and bounded failover (spec/protocol.md §10).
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
use std::time::{Duration, Instant};

use axum::body::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use super::{
    Control, Item, PeerEntry, PeerReport, PeerTable, SyncFacts, SyncReport, endpoints, source,
};
use crate::session::handshake::{ClientHandshake, NodePins};
use crate::wire::channel::{Frame, Kind};

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_LIMIT: usize = 1024 * 1024;
const FRAME_ALLOWANCE: usize = 64 * 1024 + 20;
const PAGE_LIMIT: usize = 1024;
/// How long local appends must pause before the pass that sends them starts.
const APPEND_SETTLE: Duration = Duration::from_secs(1);
/// The longest a local append waits for that pause before a pass starts anyway.
const APPEND_SETTLE_LIMIT: Duration = Duration::from_secs(5);
/// The longest one peer's part of a pass may take. Each exchange has its own limit, but
/// a peer that answered every page just inside it could hold the engine for hours.
const PEER_PASS_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long a peer whose pass did not complete waits before it is tried again: after the
/// first such pass, after the second, and after every later one (`spec/protocol.md §10.4`).
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
type Outcome<T> = std::result::Result<T, &'static str>;

/// Why one log's ranges stopped. A refusal concerns that log alone and leaves the
/// channel usable, so the rest of the pass still runs; a fault ends the pass. Either
/// way the pass is not completed, and nothing renews on it (`spec/protocol.md §2.3.1`).
enum Refused {
    /// This log alone cannot finish. The next log is still worth trying.
    Log(&'static str),
    /// The channel, the peer's answers or this node's standing cannot be relied on.
    Fault(&'static str),
}

impl From<&'static str> for Refused {
    fn from(reason: &'static str) -> Self {
        Self::Fault(reason)
    }
}

/// A peer whose latest pass did not complete: how many in a row have not, and when it is
/// tried again.
struct Retry {
    failures: u32,
    due: tokio::time::Instant,
}

/// One origin's log and how far each side has it.
struct LogRange<'a> {
    app: &'a str,
    dev: &'a str,
    ours: u64,
    theirs: u64,
}
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct Engine {
    facts: SyncFacts,
    peers: watch::Receiver<PeerTable>,
    append: watch::Receiver<u64>,
    inbox: mpsc::Sender<Item>,
    events: watch::Sender<u64>,
    candidates: BTreeMap<String, endpoints::Candidates>,
    seen: BTreeSet<String>,
    /// The peers and apps whose copy of this node's own log has been compared with the
    /// file since the engine started, `(peer, app)` (`spec/protocol.md §10.2`).
    checked_own: std::sync::Mutex<BTreeSet<(String, String)>>,
    answered: bool,
    /// [`PEER_PASS_LIMIT`], held here so a test can shorten it.
    peer_limit: Duration,
    /// The latest refusal in the peer's part of the current pass, and the app whose log
    /// it concerned, for the status the owner reads.
    last_refusal: Option<(&'static str, Option<String>)>,
    /// The peers whose latest pass did not complete, by ID.
    retry: BTreeMap<String, Retry>,
}

impl Engine {
    pub(super) fn new(
        facts: SyncFacts,
        peers: watch::Receiver<PeerTable>,
        append: watch::Receiver<u64>,
        inbox: mpsc::Sender<Item>,
        events: watch::Sender<u64>,
    ) -> Self {
        Self {
            facts,
            peers,
            append,
            inbox,
            events,
            candidates: BTreeMap::new(),
            seen: BTreeSet::new(),
            checked_own: std::sync::Mutex::new(BTreeSet::new()),
            answered: false,
            peer_limit: PEER_PASS_LIMIT,
            last_refusal: None,
            retry: BTreeMap::new(),
        }
    }

    /// Wait for a reason to sync and then sync: a peer appearing on the network, a
    /// local write settling, the peer table changing, an explicit request, a peer whose
    /// last pass failed coming due, or the timer that catches everything the others miss.
    /// A node that waited on the timer alone would leave a write sitting for a minute
    /// (`spec/protocol.md §10.4`).
    pub(super) async fn run(
        mut self,
        mut requests: mpsc::Receiver<oneshot::Sender<SyncReport>>,
        automatic: bool,
    ) {
        let mut poll = tokio::time::interval(Duration::from_secs(5));
        let mut periodic = tokio::time::interval(Duration::from_secs(60));
        poll.tick().await;
        periodic.tick().await;
        let mut discovery = self.discovered();
        // When the first local write since the last pass was seen, and the timer that
        // starts the pass those writes are waiting for.
        let mut unsent: Option<tokio::time::Instant> = None;
        let settled = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(settled);
        if automatic {
            self.pass().await;
        }
        loop {
            let next_retry = self.retry.values().map(|retry| retry.due).min();
            // Whether this pass is only for the peers whose retry has come due.
            let mut retrying = false;
            // Each arm answers with the caller waiting on this pass, if any. A dropped
            // channel or a lapsed standing ends the engine rather than spinning.
            let request = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => Some(request),
                    None => return,
                },

                // A local write. Waiting out a second of quiet keeps a burst of appends
                // to one pass instead of one pass each. The wait is a timer of its own
                // and is bounded, so the other arms stay live during a burst and writes
                // that never pause still leave the node.
                changed = self.append.changed(), if automatic => {
                    if changed.is_err() {
                        return;
                    }
                    let now = tokio::time::Instant::now();
                    let first = *unsent.get_or_insert(now);
                    settled
                        .as_mut()
                        .reset((now + APPEND_SETTLE).min(first + APPEND_SETTLE_LIMIT));
                    continue;
                },
                () = &mut settled, if unsent.is_some() => None,

                // A peer was admitted, revoked or re-keyed: what to dial has changed.
                changed = self.peers.changed(), if automatic => {
                    if changed.is_err() {
                        return;
                    }
                    None
                },

                // The fallback, once a peer has ever answered: it catches whatever the
                // other arms missed, such as a write on a node that cannot reach us.
                _ = periodic.tick(), if automatic && self.answered => None,

                // A peer whose last pass did not complete has a timer of its own, which
                // runs whether or not any peer has answered: a node whose first pass
                // failed before the network was up still syncs while idle.
                () = tokio::time::sleep_until(
                    next_retry.unwrap_or_else(tokio::time::Instant::now),
                ), if automatic && next_retry.is_some() => {
                    retrying = true;
                    None
                },

                // Discovery is a table another thread fills in, so it is read on a timer
                // rather than plumbed through as a callback. A pass follows only a
                // change; an unchanged table is not a reason to dial anyone.
                _ = poll.tick(), if automatic => {
                    let lapsed = self
                        .peers
                        .borrow()
                        .until
                        .is_none_or(|until| jiff::Timestamp::now() >= until);
                    if lapsed {
                        let _ = self.control(Control::Expired).await;
                        return;
                    }
                    let found = self.discovered();
                    if found == discovery {
                        continue;
                    }
                    discovery = found;
                    None
                },
            };
            // Any other reason for a pass offers every local write made so far to every
            // peer. A retry visits only the peers that are due, so the writes still wait
            // for their own pass to reach the rest.
            let due = retrying.then(|| self.due());
            if due.is_none() {
                unsent = None;
                self.append.mark_unchanged();
            }
            let report = self.pass_among(due.as_ref()).await;
            if let Some(request) = request {
                let _ = request.send(report);
            }
        }
    }

    fn discovered(&self) -> Vec<(String, Vec<std::net::IpAddr>, u16)> {
        self.facts
            .discovery
            .as_ref()
            .map(|d| d.discovered())
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.cluster == self.facts.cluster_id && d.id != self.facts.id)
            .map(|d| (d.id, d.addrs, d.port))
            .collect()
    }

    fn authorized(&self, peer: &PeerEntry) -> Outcome<()> {
        let table = self.peers.borrow();
        if table
            .until
            .is_none_or(|until| jiff::Timestamp::now() >= until)
        {
            return Err("local membership expired or was revoked");
        }
        if table.peers.get(&peer.id) != Some(peer) {
            return Err("peer pins changed or peer was revoked");
        }
        Ok(())
    }

    fn limit(&self) -> usize {
        self.peers.borrow().max_body
    }

    async fn enqueue(&self, item: Item) -> Outcome<()> {
        self.inbox
            .send(item)
            .await
            .map_err(|_| "node stopped receiving synchronization pages")?;
        self.events.send_modify(|n| *n = n.wrapping_add(1));
        Ok(())
    }

    async fn control(&self, control: Control) -> Outcome<()> {
        let (done, answer) = oneshot::channel();
        self.enqueue(Item::Control { control, done }).await?;
        answer
            .await
            .map_err(|_| "node stopped before recording synchronization control")?
    }

    async fn receive(
        &self,
        peer: &PeerEntry,
        app: &str,
        dev: &str,
        bytes: Vec<u8>,
    ) -> Outcome<super::ReceiveReport> {
        self.authorized(peer)?;
        let (done, answer) = oneshot::channel();
        self.enqueue(Item::Page {
            peer: peer.clone(),
            app: app.into(),
            dev: dev.into(),
            bytes,
            done,
        })
        .await?;
        // This is a local durability handoff, not an acknowledgement protocol in logs.
        // Completion cannot precede the receiver's fsync and cache rebuild (§10.2).
        answer
            .await
            .map_err(|_| "node stopped before durably receiving the range")?
    }

    /// Hand one page of this node's own log, as the peer holds it after envelope `after`,
    /// to the node, which compares it with its own file (`spec/protocol.md §10.2`). With
    /// `hold`, the node closes its writer for the log first and receives what lies past
    /// the file's end; without it, the page is only compared.
    async fn receive_own(
        &self,
        peer: &PeerEntry,
        app: &str,
        after: u64,
        peer_head: u64,
        bytes: Vec<u8>,
        hold: bool,
    ) -> Outcome<super::ReceiveReport> {
        self.authorized(peer)?;
        let (done, answer) = oneshot::channel();
        self.enqueue(Item::Own {
            peer: peer.clone(),
            app: app.into(),
            after,
            peer_head,
            bytes,
            hold,
            done,
        })
        .await?;
        answer
            .await
            .map_err(|_| "node stopped before comparing its own lines")?
    }

    /// One log frozen at its complete-line boundary by the node, between its writes.
    /// This thread does not hold the node lock, and a read of its own could stop inside
    /// a batch the writer has only partly written, which a peer would then audit as a
    /// batch a crash left short (`spec/protocol.md §4.1`, `§10.2`).
    async fn source(&self, app: &str, dev: &str) -> Outcome<source::Source> {
        let (done, answer) = oneshot::channel();
        self.enqueue(Item::Source {
            app: app.into(),
            dev: dev.into(),
            limit: self.limit(),
            done,
        })
        .await?;
        answer
            .await
            .map_err(|_| "node stopped before reading the local log")?
    }

    /// The peers whose retry has come due.
    fn due(&self) -> BTreeSet<String> {
        let now = tokio::time::Instant::now();
        self.retry
            .iter()
            .filter(|(_, retry)| retry.due <= now)
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn pass(&mut self) -> SyncReport {
        self.pass_among(None).await
    }

    /// A pass with every peer, or with those in `only`.
    async fn pass_among(&mut self, only: Option<&BTreeSet<String>>) -> SyncReport {
        let peers: Vec<_> = self.peers.borrow().peers.values().cloned().collect();
        let mut report = SyncReport::default();
        self.candidates
            .retain(|id, _| peers.iter().any(|peer| &peer.id == id));
        self.retry
            .retain(|id, _| peers.iter().any(|peer| &peer.id == id));
        let peers = peers
            .into_iter()
            .filter(|peer| only.is_none_or(|only| only.contains(&peer.id)));
        for peer in peers {
            let mut outcome = PeerReport {
                id: peer.id.clone(),
                ..PeerReport::default()
            };
            self.last_refusal = None;
            // What a peer already sent stays durable, so the next pass goes on from the
            // heads it reaches; a slow peer delays the others by this limit at most.
            let limit = self.peer_limit;
            let result = tokio::time::timeout(limit, self.visit(&peer, &mut outcome))
                .await
                .unwrap_or(Err("peer took too long to finish its part of the pass"));
            if let Err(reason) = result {
                outcome.refusals.push(reason.into());
                self.last_refusal = Some((reason, None));
            }
            self.note_outcome(&peer.id, outcome.completed).await;
            report.peers.push(outcome);
        }
        report
    }

    /// Keep count of the passes with `peer` that did not complete, set when it is tried
    /// again, and tell the node why the latest one stopped, so the owner can read it
    /// (`spec/protocol.md §10.4`).
    async fn note_outcome(&mut self, peer: &str, completed: bool) {
        if completed {
            self.retry.remove(peer);
            return;
        }
        let now = tokio::time::Instant::now();
        let retry = self.retry.entry(peer.to_owned()).or_insert(Retry {
            failures: 0,
            due: now,
        });
        retry.failures = retry.failures.saturating_add(1);
        let wait = usize::try_from(retry.failures.saturating_sub(1))
            .map_or(RETRY_AFTER.len() - 1, |index| {
                index.min(RETRY_AFTER.len() - 1)
            });
        retry.due = now + RETRY_AFTER[wait];
        let failures = retry.failures;
        let (reason, app) = self
            .last_refusal
            .take()
            .unwrap_or(("the pass stopped before it finished", None));
        // A node that stopped taking records has stopped the engine as well.
        let _ = self
            .control(Control::Stopped {
                peer: peer.to_owned(),
                reason,
                app,
                failures,
            })
            .await;
    }

    /// Record why one app's log was refused, once however many logs share the reason,
    /// and keep it as the latest refusal for the peer's status.
    fn refuse(&mut self, report: &mut PeerReport, app: &str, reason: &'static str) {
        if !report.refusals.iter().any(|seen| seen == reason) {
            report.refusals.push(reason.into());
        }
        self.last_refusal = Some((reason, Some(app.to_owned())));
    }

    /// One peer's part of a pass, tried once more when the channel dropped early.
    async fn visit(&mut self, peer: &PeerEntry, outcome: &mut PeerReport) -> Outcome<()> {
        let deadline = Instant::now() + endpoints::SEARCH_TIMEOUT;
        let first = self.peer_pass(peer, outcome, deadline).await;
        if first.as_ref().is_err_and(|reason| {
            matches!(
                *reason,
                "peer connection closed" | "peer connection was lost" | "peer response timed out"
            )
        }) && Instant::now() < deadline
        {
            self.peer_pass(peer, outcome, deadline).await
        } else {
            first
        }
    }

    async fn connect(
        &mut self,
        peer: &PeerEntry,
        report: &mut PeerReport,
        deadline: Instant,
    ) -> Outcome<Client> {
        self.authorized(peer)?;
        let candidates = self.candidates.entry(peer.id.clone()).or_default();
        if let Some(url) = &peer.url {
            candidates.merge(url, endpoints::Kind::Static);
        }
        if let Some(discovery) = &self.facts.discovery {
            for found in discovery
                .discovered()
                .into_iter()
                .filter(|found| found.id == peer.id && found.cluster == self.facts.cluster_id)
            {
                for addr in found.addrs {
                    let url = format!("http://{}", std::net::SocketAddr::new(addr, found.port));
                    candidates.merge(
                        &url,
                        if found.instance.is_empty() {
                            endpoints::Kind::LanUdp
                        } else {
                            endpoints::Kind::LanMdns
                        },
                    );
                }
            }
        }
        let ordered = candidates.ordered();
        // The endpoint that last worked, remembered before anything is tried: answering
        // on a different one is what failover means, and the owner is told once it
        // happens (`spec/protocol.md §10.4`).
        let previous = ordered
            .iter()
            .find(|candidate| candidate.last_ok.is_some())
            .cloned();
        let mut reason = "no usable endpoint is known";
        for candidate in ordered {
            if Instant::now() >= deadline {
                break;
            }
            report.url = candidate.url.clone();
            let started = Instant::now();
            let target = endpoints::target(&candidate.url)?;
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(endpoints::CONNECT_TIMEOUT);
            // One envelope plus its bounded preceding filler may exceed one request
            // body. The page cap is twice that body; frame metadata has its own bound.
            let maximum = self
                .limit()
                .saturating_mul(2)
                .max(HEAD_LIMIT)
                .saturating_add(FRAME_ALLOWANCE);
            let config = WebSocketConfig::default()
                .max_message_size(Some(maximum))
                .max_frame_size(Some(maximum));
            let connected = tokio::time::timeout(
                remaining,
                tokio_tungstenite::connect_async_with_config(&target, Some(config), false),
            )
            .await;
            let result = match connected {
                Ok(Ok((socket, _))) => tokio::time::timeout(
                    EXCHANGE_TIMEOUT,
                    Client::handshake(socket, &self.facts, peer),
                )
                .await
                .unwrap_or(Err("peer handshake timed out")),
                _ => Err("endpoint connection failed or timed out"),
            };
            if let Some(candidates) = self.candidates.get_mut(&peer.id) {
                candidates.note(&candidate.url, result.is_ok(), started.elapsed());
            }
            match result {
                Ok(client) => {
                    self.answered = true;
                    if let Some(previous) = &previous
                        && previous.url != candidate.url
                    {
                        self.control(Control::Failover {
                            peer: peer.id.clone(),
                            from: previous.kind,
                            to: candidate.kind,
                        })
                        .await?;
                    }
                    if self.seen.insert(peer.id.clone()) {
                        self.control(Control::PeerSeen(peer.id.clone())).await?;
                    }
                    return Ok(client);
                }
                Err(why) => {
                    if why == "peer certificate expired" {
                        self.control(Control::PeerExpired(peer.id.clone())).await?;
                    }
                    reason = why;
                }
            }
        }
        Err(reason)
    }

    async fn peer_pass(
        &mut self,
        peer: &PeerEntry,
        report: &mut PeerReport,
        deadline: Instant,
    ) -> Outcome<()> {
        let mut client = self.connect(peer, report, deadline).await?;
        let remote = client.heads(None).await?;
        let local = source::heads(&self.facts.paths, self.limit())
            .map_err(|_| "local log heads could not be read")?;
        let mut apps: BTreeSet<String> = local.keys().chain(remote.keys()).cloned().collect();
        apps.remove("_sys");
        let apps = std::iter::once("_sys".to_owned()).chain(apps);
        let mut whole = true;
        for app in apps {
            self.authorized(peer)?;
            // Ask again after _sys is durable; it may have taught either node new peers.
            let remote = client
                .heads(Some(&app))
                .await?
                .remove(&app)
                .unwrap_or_default();
            // An app or a log this node cannot read to its head is refused alone, like a
            // log a peer will not take: the logs after it would never sync while it stood.
            let Ok(local) = source::app_heads(&self.facts.paths, &app, self.limit()) else {
                whole = false;
                self.refuse(report, &app, "local app heads could not be read");
                continue;
            };
            let mut devices: BTreeSet<_> = local
                .heads
                .keys()
                .chain(&local.unreadable)
                .chain(remote.keys())
                .cloned()
                .collect();
            // A log held for this node's own head is confirmed by this pass even where
            // neither side holds a line of this node's in it.
            if self.peers.borrow().held.contains(&app) {
                devices.insert(self.facts.id.clone());
            }
            for dev in devices {
                if local.unreadable.contains(&dev) {
                    whole = false;
                    self.refuse(report, &app, "local log head could not be read");
                    continue;
                }
                let ours = local.heads.get(&dev).copied().unwrap_or(0);
                let theirs = remote.get(&dev).copied().unwrap_or(0);
                let range = LogRange {
                    app: &app,
                    dev: &dev,
                    ours,
                    theirs,
                };
                match self.sync_log(&mut client, peer, range, report).await {
                    Ok(()) => {}
                    // One log a peer will not take, or will not give, must not stop the
                    // apps after it: they would never sync while it stood.
                    Err(Refused::Log(reason)) => {
                        whole = false;
                        self.refuse(report, &app, reason);
                    }
                    Err(Refused::Fault(reason)) => return Err(reason),
                }
            }
        }
        if whole {
            self.authorized(peer)?;
            self.control(Control::Completed(peer.id.clone())).await?;
            report.completed = true;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), client.socket.close(None)).await;
        Ok(())
    }

    /// Bring one origin's log level with a peer's, in whichever direction is behind.
    /// A problem with this one log is a [`Refused::Log`], so the pass goes on to the
    /// next; only a channel or standing problem is a [`Refused::Fault`].
    ///
    /// This node's own log is first read from the peer and compared with this node's
    /// file when the peer holds more of it, or when the node holds the log until a pass
    /// confirms its head (`spec/protocol.md §4.1`); the lines the file lacks are copied
    /// back, and the rest of the log goes on as usual. Otherwise the peer's last line of
    /// it is compared with the file once per peer and app while the engine runs, so a
    /// difference found before a restart is found again before anything is pushed.
    async fn sync_log(
        &self,
        client: &mut Client,
        peer: &PeerEntry,
        range: LogRange<'_>,
        report: &mut PeerReport,
    ) -> std::result::Result<(), Refused> {
        let LogRange {
            app,
            dev,
            mut ours,
            theirs,
        } = range;
        if dev == self.facts.id {
            let held = self.peers.borrow().held.contains(app);
            if theirs > ours || (theirs > 0 && held) {
                ours = ours.max(self.pull_own(client, peer, app, theirs, report).await?);
            } else if theirs > 0 && !self.own_checked(&peer.id, app) {
                self.check_own(client, peer, app, theirs).await?;
            }
            // Every line of this node's own that the peer holds here is now on this disk,
            // so a log held for its head can open (`spec/protocol.md §4.1`).
            if held {
                self.control(Control::Confirmed {
                    peer: peer.id.clone(),
                    app: app.into(),
                })
                .await?;
            }
        }
        if theirs > ours {
            let mut after = ours;
            for page in 0..PAGE_LIMIT {
                self.authorized(peer)?;
                let response = client
                    .request(
                        "GET",
                        &format!("/api/v1/sync/pull?app={app}&dev={dev}&after={after}"),
                        Vec::new(),
                        self.limit().saturating_mul(2),
                    )
                    .await?;
                if response.status != 200 {
                    return Err(Refused::Log("peer refused a pull range"));
                }
                let next = response.number("pv-next")?;
                let head = response.number("pv-head")?;
                if next <= after || next > head || head < theirs || response.body.is_empty() {
                    return Err(Refused::Log("pull page made no valid sequence progress"));
                }
                let received =
                    self.receive(peer, app, dev, response.body)
                        .await
                        .map_err(|reason| {
                            // A closed inbox is the node going away, not this log's problem.
                            if self.inbox.is_closed() {
                                Refused::Fault(reason)
                            } else {
                                Refused::Log(reason)
                            }
                        })?;
                if received.head != next {
                    return Err(Refused::Log(
                        "pull cursor differs from the durable received head",
                    ));
                }
                report.pulled_lines += received.lines;
                after = next;
                if after == head {
                    break;
                }
                if page + 1 == PAGE_LIMIT {
                    return Err(Refused::Log("pull range exceeded the page limit"));
                }
            }
        } else if ours > theirs {
            let mut source = self.source(app, dev).await.map_err(|reason| {
                if self.inbox.is_closed() {
                    Refused::Fault(reason)
                } else {
                    Refused::Log(reason)
                }
            })?;
            let mut after = theirs;
            for index in 0..PAGE_LIMIT {
                self.authorized(peer)?;
                let page = source
                    .page(after)
                    .map_err(|_| Refused::Log("local log cannot form a bounded page"))?;
                if page.next <= after {
                    return Err(Refused::Log("local push range made no sequence progress"));
                }
                let body: Vec<u8> = page.lines.into_iter().flatten().collect();
                if body.len() > self.limit() {
                    return Err(Refused::Log(
                        "push range exceeds the peer request body bound",
                    ));
                }
                let count = body.iter().filter(|b| **b == b'\n').count();
                let response = client
                    .request(
                        "POST",
                        &format!("/api/v1/sync/push?app={app}&dev={dev}"),
                        body,
                        HEAD_LIMIT,
                    )
                    .await?;
                if response.status != 200 {
                    return Err(Refused::Log(
                        "peer refused a push range; ask its heads on the next pass",
                    ));
                }
                let value: serde_json::Value = serde_json::from_slice(&response.body)
                    .map_err(|_| Refused::Log("invalid push response"))?;
                if value.get("head").and_then(serde_json::Value::as_u64) != Some(page.next) {
                    return Err(Refused::Log(
                        "push acknowledgement differs from the sent range",
                    ));
                }
                report.pushed_lines += count;
                after = page.next;
                if after == page.head {
                    break;
                }
                if index + 1 == PAGE_LIMIT {
                    return Err(Refused::Log("push range exceeded the page limit"));
                }
            }
        }
        Ok(())
    }

    /// Read the peer's copy of this node's own log for `app` from its first line, up to
    /// `theirs`, page by page, and hand each page to the node to compare with its own file
    /// and to receive what lies past the file's end. Returns the head the node's own file
    /// then reaches with the pages read.
    async fn pull_own(
        &self,
        client: &mut Client,
        peer: &PeerEntry,
        app: &str,
        theirs: u64,
        report: &mut PeerReport,
    ) -> std::result::Result<u64, Refused> {
        let dev = self.facts.id.as_str();
        let mut after = 0;
        for page in 0..PAGE_LIMIT {
            self.authorized(peer)?;
            let response = client
                .request(
                    "GET",
                    &format!("/api/v1/sync/pull?app={app}&dev={dev}&after={after}"),
                    Vec::new(),
                    self.limit().saturating_mul(2),
                )
                .await?;
            if response.status != 200 {
                return Err(Refused::Log("peer refused a pull range"));
            }
            let next = response.number("pv-next")?;
            let head = response.number("pv-head")?;
            if next <= after || next > head || head < theirs || response.body.is_empty() {
                return Err(Refused::Log("pull page made no valid sequence progress"));
            }
            let received = self
                .receive_own(peer, app, after, theirs, response.body, true)
                .await
                .map_err(|reason| self.own_refusal(reason))?;
            if received.head != next {
                return Err(Refused::Log(
                    "pull cursor differs from the durable received head",
                ));
            }
            report.pulled_lines += received.lines;
            after = next;
            if after == head {
                return Ok(after);
            }
            if page + 1 == PAGE_LIMIT {
                return Err(Refused::Log("pull range exceeded the page limit"));
            }
        }
        Ok(after)
    }

    /// A refusal of a page of this node's own log: the node going away when its inbox is
    /// closed, and otherwise a problem with this one log.
    fn own_refusal(&self, reason: &'static str) -> Refused {
        if self.inbox.is_closed() {
            Refused::Fault(reason)
        } else {
            Refused::Log(reason)
        }
    }

    /// Whether the peer's copy of this node's own log for `app` has been compared with
    /// the file since the engine started.
    fn own_checked(&self, peer: &str, app: &str) -> bool {
        self.checked_own
            .lock()
            .is_ok_and(|checked| checked.contains(&(peer.to_owned(), app.to_owned())))
    }

    /// Compare the peer's last line of this node's own log for `app`, at `theirs`, with
    /// the same line of this node's file, without writing anything (`spec/protocol.md
    /// §10.2`). A difference closes the log, and the pass sends the peer nothing of it.
    async fn check_own(
        &self,
        client: &mut Client,
        peer: &PeerEntry,
        app: &str,
        theirs: u64,
    ) -> std::result::Result<(), Refused> {
        let dev = self.facts.id.as_str();
        let after = theirs.saturating_sub(1);
        self.authorized(peer)?;
        let response = client
            .request(
                "GET",
                &format!("/api/v1/sync/pull?app={app}&dev={dev}&after={after}"),
                Vec::new(),
                self.limit().saturating_mul(2),
            )
            .await?;
        if response.status != 200 {
            return Err(Refused::Log("peer refused a pull range"));
        }
        let next = response.number("pv-next")?;
        let head = response.number("pv-head")?;
        if next <= after || next > head || response.body.is_empty() {
            return Err(Refused::Log("pull page made no valid sequence progress"));
        }
        self.receive_own(peer, app, after, theirs, response.body, false)
            .await
            .map_err(|reason| self.own_refusal(reason))?;
        if let Ok(mut checked) = self.checked_own.lock() {
            checked.insert((peer.id.clone(), app.to_owned()));
        }
        Ok(())
    }
}

struct Client {
    socket: Socket,
    crypto: crate::session::Session,
    id: u64,
}
struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    fn number(&self, name: &str) -> Outcome<u64> {
        self.headers
            .get(name)
            .and_then(|n| n.parse().ok())
            .ok_or("missing or invalid sequence header")
    }
}

impl Client {
    async fn handshake(mut socket: Socket, facts: &SyncFacts, peer: &PeerEntry) -> Outcome<Self> {
        let pins = NodePins {
            id: peer.id.clone(),
            cluster: facts.cluster,
            x25519: x25519_dalek::PublicKey::from(peer.x25519),
        };
        let (handshake, hello) = ClientHandshake::start(&facts.id, facts.secret.clone(), pins)
            .map_err(|_| "could not start the pinned handshake")?;
        socket
            .send(Message::Text(hello.into()))
            .await
            .map_err(|_| "peer disconnected during handshake")?;
        let Message::Text(hello) = next(&mut socket).await? else {
            return Err("peer sent an invalid handshake message");
        };
        if hello.len() > 8192 {
            return Err("peer handshake exceeds the message bound");
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&hello)
            && let Some(cert) = value.get("cert").and_then(serde_json::Value::as_str)
            && let Ok(cert) = crate::identity::Certificate::from_base64(cert)
            && cert.node_id == peer.id
            && matches!(
                cert.verify(&facts.cluster, jiff::Timestamp::now()),
                Err(crate::identity::CertificateError::Expired)
            )
        {
            return Err("peer certificate expired");
        }
        let (crypto, confirm) = handshake
            .finish(&hello, jiff::Timestamp::now())
            .map_err(|error| match error {
                // Dated too far ahead means the clocks differ (spec/protocol.md §2.3.2).
                crate::session::SessionError::Clock => {
                    "peer certificate is dated more than a day ahead; the two computers disagree about the date and time"
                }
                _ => "peer certificate or pinned identity was refused",
            })?;
        socket
            .send(Message::Binary(confirm.into()))
            .await
            .map_err(|_| "peer disconnected during handshake")?;
        let mut client = Self {
            socket,
            crypto,
            id: 0,
        };
        let response = client
            .request("GET", "/api/v1/health", Vec::new(), HEAD_LIMIT)
            .await?;
        if response.status != 200 {
            return Err("peer refused the authenticated health request");
        }
        Ok(client)
    }

    async fn heads(&mut self, app: Option<&str>) -> Outcome<source::Heads> {
        let path = app.map_or_else(
            || "/api/v1/sync/heads".into(),
            |app| format!("/api/v1/sync/heads?app={app}"),
        );
        let response = self.request("GET", &path, Vec::new(), HEAD_LIMIT).await?;
        if response.status != 200 {
            return Err("peer refused its sequence heads");
        }
        let heads: source::Heads = if let Some(app) = app {
            let heads = serde_json::from_slice::<BTreeMap<String, u64>>(&response.body)
                .map_err(|_| "invalid peer sequence heads")?;
            BTreeMap::from([(app.into(), heads)])
        } else {
            serde_json::from_slice(&response.body).map_err(|_| "invalid peer sequence heads")?
        };
        for (app, devices) in &heads {
            crate::log::foreign::validate_destination(app, "00000000")
                .map_err(|_| "invalid app in peer heads")?;
            if devices.keys().any(|dev| !crate::NodeId::is_valid(dev)) {
                return Err("invalid device in peer heads");
            }
        }
        Ok(heads)
    }

    async fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        limit: usize,
    ) -> Outcome<Response> {
        tokio::time::timeout(EXCHANGE_TIMEOUT, self.exchange(method, path, body, limit))
            .await
            .unwrap_or(Err("peer response timed out"))
    }

    async fn exchange(
        &mut self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        limit: usize,
    ) -> Outcome<Response> {
        self.id = self
            .id
            .checked_add(1)
            .ok_or("channel request counter exhausted")?;
        let mut frame = Frame::new(self.id, Kind::Req);
        frame.method = Some(method.into());
        frame.headers = Some(BTreeMap::new());
        frame.path = Some(path.into());
        frame.payload = Bytes::from(body);
        if method == "POST" {
            frame.headers = Some(BTreeMap::from([(
                "content-type".into(),
                "application/x-ndjson".into(),
            )]));
        }
        let encoded = frame
            .encode()
            .map_err(|_| "could not encode sync request")?;
        let sealed = self
            .crypto
            .send
            .seal(&encoded)
            .map_err(|_| "channel encryption failed")?;
        self.socket
            .send(Message::Binary(sealed.into()))
            .await
            .map_err(|_| "peer connection was lost")?;
        let mut response = None;
        loop {
            let Message::Binary(bytes) = next(&mut self.socket).await? else {
                return Err("peer sent a nonbinary response");
            };
            let plain = self
                .crypto
                .receive
                .open(&bytes)
                .map_err(|_| "peer response authentication failed")?;
            let frame = Frame::decode(&plain).map_err(|_| "invalid encrypted response frame")?;
            if frame.id != self.id
                || frame.method.is_some()
                || frame.path.is_some()
                || frame.navigation.is_some()
                || frame.handoff.is_some()
            {
                return Err("peer response has invalid request metadata");
            }
            match frame.kind {
                Kind::Res if response.is_none() && frame.payload.is_empty() => {
                    response = Some(Response {
                        status: frame.status.ok_or("peer omitted response status")?,
                        headers: frame.headers.unwrap_or_default(),
                        body: Vec::new(),
                    });
                }
                Kind::Chunk if frame.status.is_none() && frame.headers.is_none() => {
                    let response = response
                        .as_mut()
                        .ok_or("peer sent a body before its response head")?;
                    if frame.payload.len() > limit.saturating_sub(response.body.len()) {
                        return Err("peer response exceeds its byte bound");
                    }
                    response.body.extend_from_slice(&frame.payload);
                }
                Kind::End
                    if frame.status.is_none()
                        && frame.headers.is_none()
                        && frame.payload.is_empty() =>
                {
                    return response.ok_or("peer ended a response without its head");
                }
                _ => return Err("peer sent an unexpected response frame"),
            }
        }
    }
}

async fn next(socket: &mut Socket) -> Outcome<Message> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                return Err("peer connection closed");
            }
            Some(Ok(message)) => return Ok(message),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// An engine with no peers, the sender that stands for local appends and the queue
    /// its pages would land on. The senders are returned so the engine keeps running.
    fn engine(
        root: &std::path::Path,
    ) -> (
        Engine,
        watch::Sender<PeerTable>,
        watch::Sender<u64>,
        mpsc::Receiver<Item>,
    ) {
        let facts = SyncFacts {
            paths: crate::Paths::rooted(root),
            id: "aaaaaaaa".into(),
            cluster_id: "synthetic".into(),
            cluster: ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key(),
            secret: x25519_dalek::StaticSecret::from([9; 32]),
            discovery: None,
        };
        let (peers, peer_rx) = watch::channel(PeerTable {
            max_body: 1024 * 1024,
            peers: BTreeMap::new(),
            until: Some(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24)),
            held: BTreeSet::new(),
        });
        let (append, append_rx) = watch::channel(0);
        let (inbox, items) = mpsc::channel(8);
        let (events, _) = watch::channel(0);
        (
            Engine::new(facts, peer_rx, append_rx, inbox, events),
            peers,
            append,
            items,
        )
    }

    /// How a fake peer answers one request: after how long, and with what body.
    type Answer = Box<dyn Fn(&str, &[u8]) -> (Duration, Vec<u8>) + Send>;

    /// An engine rooted at `root` whose one peer completes the pinned handshake and then
    /// answers every request with status 200 as `answer` says. Returns the engine, the
    /// queue its records and pages land on, and what must stay alive while it runs.
    async fn engine_with_peer(
        root: &std::path::Path,
        answer: Answer,
    ) -> (
        Engine,
        mpsc::Receiver<Item>,
        (
            watch::Sender<PeerTable>,
            watch::Sender<u64>,
            tokio::task::JoinHandle<()>,
            tempfile::TempDir,
        ),
    ) {
        use crate::session::handshake::{DevicePins, Handshake};
        use base64::Engine as _;
        let peer_root = tempfile::tempdir().unwrap();
        let identity = crate::Identity::load_or_create(peer_root.path()).unwrap();
        let secret = x25519_dalek::StaticSecret::from([9; 32]);
        let device = base64::engine::general_purpose::STANDARD
            .encode(x25519_dalek::PublicKey::from(&secret).as_bytes());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let entry = PeerEntry {
            id: identity.id().to_string(),
            x25519: x25519_dalek::PublicKey::from(&identity.x25519_static()).to_bytes(),
            url: Some(format!("http://{}", listener.local_addr().unwrap())),
        };
        let facts = SyncFacts {
            paths: crate::Paths::rooted(root),
            id: "aaaaaaaa".into(),
            cluster_id: "synthetic".into(),
            cluster: identity.cluster_public(),
            secret,
            discovery: None,
        };
        let server = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let Some(Ok(Message::Text(hello))) = socket.next().await else {
                    continue;
                };
                let pins = DevicePins {
                    x25519: Some(device.clone()),
                    revoked: false,
                    signed_by: None,
                };
                let (pending, reply) = Handshake::node(&identity, |_| Some(pins), &hello).unwrap();
                socket.send(Message::Text(reply.into())).await.unwrap();
                let Some(Ok(Message::Binary(confirm))) = socket.next().await else {
                    continue;
                };
                let mut session = pending.confirm(&confirm).unwrap();
                while let Some(Ok(Message::Binary(bytes))) = socket.next().await {
                    let request = Frame::decode(&session.receive.open(&bytes).unwrap()).unwrap();
                    let (delay, body) = answer(
                        request.path.as_deref().unwrap_or_default(),
                        &request.payload,
                    );
                    tokio::time::sleep(delay).await;
                    let mut head = Frame::new(request.id, Kind::Res);
                    head.status = Some(200);
                    head.headers = Some(BTreeMap::new());
                    let mut chunk = Frame::new(request.id, Kind::Chunk);
                    chunk.payload = Bytes::from(body);
                    for frame in [head, chunk, Frame::new(request.id, Kind::End)] {
                        let sealed = session.send.seal(&frame.encode().unwrap()).unwrap();
                        if socket.send(Message::Binary(sealed.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let (peers, peer_rx) = watch::channel(PeerTable {
            max_body: 1024 * 1024,
            peers: BTreeMap::from([(entry.id.clone(), entry)]),
            until: Some(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24)),
            held: BTreeSet::new(),
        });
        let (append, append_rx) = watch::channel(0);
        let (inbox, items) = mpsc::channel(8);
        let (events, _) = watch::channel(0);
        (
            Engine::new(facts, peer_rx, append_rx, inbox, events),
            items,
            (peers, append, server, peer_root),
        )
    }

    /// A peer that answers every request inside the exchange limit, but slowly enough
    /// that its part of a pass would last for minutes, is refused once its part has used
    /// the time it is given. The pass then ends, so the peers after it and the engine's
    /// other reasons to sync are not held up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_a_slow_peer_cannot_hold_a_pass_past_its_time_limit() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("data")).unwrap();
        // A thousand apps whose heads each take a fifth of a second to arrive.
        let listed: BTreeMap<String, BTreeMap<String, u64>> = (0..1000)
            .map(|n| (format!("slow-{n}"), BTreeMap::new()))
            .collect();
        let listed = serde_json::to_vec(&listed).unwrap();
        let answer: Answer = Box::new(move |path, _| {
            if path == "/api/v1/sync/heads" {
                (Duration::ZERO, listed.clone())
            } else if path.starts_with("/api/v1/sync/heads?") {
                (Duration::from_millis(200), b"{}".to_vec())
            } else {
                (Duration::ZERO, Vec::new())
            }
        });
        let (mut engine, mut items, alive) = engine_with_peer(root.path(), answer).await;
        // The node's side of the queue: every record the engine asks for is accepted.
        let node = tokio::spawn(async move {
            while let Some(item) = items.recv().await {
                if let Item::Control { done, .. } = item {
                    let _ = done.send(Ok(()));
                }
            }
        });
        engine.peer_limit = Duration::from_secs(1);
        let report = tokio::time::timeout(Duration::from_secs(30), engine.pass())
            .await
            .expect("the pass ends once the peer has used its time");
        let peer = &report.peers[0];
        assert!(!peer.completed, "{report:?}");
        assert_eq!(
            peer.refusals,
            ["peer took too long to finish its part of the pass"],
            "{report:?}"
        );
        alive.2.abort();
        node.abort();
    }

    /// One synthetic envelope of this engine's own `hello` log, the first line of a batch
    /// of `batch` lines when it is given.
    fn own_line(seq: u64, batch: Option<u64>) -> String {
        let batch = batch.map(|n| format!(",\"batch\":{n}")).unwrap_or_default();
        format!(
            "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"2026-01-01T00:00:00.000Z\",\"dev\":\"aaaaaaaa\",\"app\":\"hello\"{batch},\"op\":\"put\",\"tbl\":\"item\",\"id\":\"row-{seq}\",\"d\":{{}}}}\n"
        )
    }

    /// `spec/protocol.md §4.1`, `§10.2`: a push reads this node's log as the node holds
    /// it between writes. A batch the writer has only partly written when the pass
    /// starts is sent whole once the write ends, never short, so the peer does not take
    /// it for a batch a crash left short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_spec_10_2_a_push_never_sends_a_batch_the_writer_is_still_writing() {
        let root = tempfile::tempdir().unwrap();
        for app in ["_sys", "hello"] {
            std::fs::create_dir_all(root.path().join(format!("data/{app}/log"))).unwrap();
        }
        let log = root.path().join("data/hello/log/aaaaaaaa.jsonl");
        let first = [own_line(1, Some(4)), own_line(2, None)].concat();
        let rest = [own_line(3, None), own_line(4, None)].concat();
        // The writer has written half of the batch when the pass starts.
        std::fs::write(&log, &first).unwrap();
        let pushed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = pushed.clone();
        let answer: Answer = Box::new(move |path, body| {
            if path == "/api/v1/sync/heads" {
                return (Duration::ZERO, br#"{"hello":{}}"#.to_vec());
            }
            if path.starts_with("/api/v1/sync/heads?") {
                return (Duration::ZERO, b"{}".to_vec());
            }
            if path.starts_with("/api/v1/sync/push?") {
                record.lock().unwrap().extend_from_slice(body);
                let head = body
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty())
                    .count();
                return (Duration::ZERO, format!("{{\"head\":{head}}}").into_bytes());
            }
            (Duration::ZERO, Vec::new())
        });
        let (mut engine, mut items, alive) = engine_with_peer(root.path(), answer).await;
        // The node's side of the queue. The writer still holds the node lock, so the
        // node reads the log for the engine only once the batch is written whole.
        let paths = crate::Paths::rooted(root.path());
        let (held, written) = (first.clone(), rest.clone());
        let node = tokio::spawn(async move {
            while let Some(item) = items.recv().await {
                match item {
                    Item::Control { done, .. } => {
                        let _ = done.send(Ok(()));
                    }
                    Item::Source {
                        app,
                        dev,
                        limit,
                        done,
                    } => {
                        if std::fs::metadata(&log).unwrap().len()
                            < (held.len() + written.len()) as u64
                        {
                            let mut file =
                                std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                            std::io::Write::write_all(&mut file, written.as_bytes()).unwrap();
                        }
                        let _ = done.send(
                            source::Source::open(&paths, &app, &dev, limit)
                                .map_err(|_| "local log source could not be opened"),
                        );
                    }
                    Item::Page { done, .. } => {
                        let _ = done.send(Err("no page is expected"));
                    }
                    Item::Own { done, .. } => {
                        let _ = done.send(Err("no page of the node's own log is expected"));
                    }
                }
            }
        });
        let report = tokio::time::timeout(Duration::from_secs(30), engine.pass())
            .await
            .unwrap();
        assert_eq!(report.peers[0].pushed_lines, 4, "{report:?}");
        assert_eq!(
            *pushed.lock().unwrap(),
            [first.as_bytes(), rest.as_bytes()].concat()
        );
        alive.2.abort();
        node.abort();
    }

    /// `spec/protocol.md §10.4`: a peer whose pass did not complete is tried again after
    /// five seconds, then thirty, then every sixty, though no peer has ever answered,
    /// nothing was discovered and nothing was written here. A node whose first pass
    /// failed at start, before the network was up, still syncs while it sits idle. The
    /// clock is paused, so the test waits for no real time.
    #[tokio::test(start_paused = true)]
    async fn test_a_peer_whose_pass_failed_is_retried_on_a_backoff_while_nothing_else_happens() {
        let root = tempfile::tempdir().unwrap();
        let (mut engine, peers, _append, mut items) = engine(root.path());
        // A peer with no address: every pass with it fails at once, and no socket opens.
        peers.send_modify(|table| {
            table.peers.insert(
                "cccccccc".into(),
                PeerEntry {
                    id: "cccccccc".into(),
                    x25519: [1; 32],
                    url: None,
                },
            );
        });
        engine.peers.mark_unchanged();
        let (_requests, request_rx) = mpsc::channel(8);
        let start = tokio::time::Instant::now();
        let run = tokio::spawn(engine.run(request_rx, true));
        let mut tries = Vec::new();
        let watched = tokio::time::timeout(Duration::from_secs(600), async {
            while tries.len() < 6 {
                match items.recv().await.expect("the engine keeps running") {
                    Item::Control {
                        control: Control::Stopped { failures, .. },
                        done,
                    } => {
                        tries.push((start.elapsed().as_secs(), failures));
                        let _ = done.send(Ok(()));
                    }
                    Item::Control { done, .. } => {
                        let _ = done.send(Ok(()));
                    }
                    Item::Page { .. } | Item::Own { .. } | Item::Source { .. } => {
                        panic!("a peer with no address sends or asks for no records")
                    }
                }
            }
        })
        .await;
        assert!(watched.is_ok(), "tries in ten minutes: {tries:?}");
        assert_eq!(
            tries,
            [(0, 1), (5, 2), (35, 3), (95, 4), (155, 5), (215, 6)]
        );
        run.abort();
    }

    /// `spec/protocol.md §10.4`: local appends that keep arriving do not hold the engine.
    /// A pass someone asks for while the engine waits for the appends to settle is
    /// answered at once, so the other reasons to sync stay live through a long burst.
    #[tokio::test(start_paused = true)]
    async fn test_a_requested_pass_is_answered_while_local_appends_keep_arriving() {
        let root = tempfile::tempdir().unwrap();
        let (engine, _peers, append, _items) = engine(root.path());
        let (requests, request_rx) = mpsc::channel(8);
        let run = tokio::spawn(engine.run(request_rx, true));
        let writer = tokio::spawn(async move {
            loop {
                append.send_modify(|mark| *mark += 1);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (sender, answer) = oneshot::channel();
        requests.send(sender).await.unwrap();
        let report = tokio::time::timeout(Duration::from_secs(2), answer)
            .await
            .expect("the engine answers a requested pass while appends keep arriving")
            .unwrap();
        assert!(report.peers.is_empty());
        writer.abort();
        run.abort();
    }
}
