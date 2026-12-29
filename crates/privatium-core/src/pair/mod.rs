// This file is part of Privatium
// crates/privatium-core/src/pair/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-05
// Last Modified: 2026-12-28
// Summary: The pairing window (spec/protocol.md §7.1, §7.5): one code at a time, held in memory beside
//          its PAKE secret and never written, with its TTL, its attempt cap per code, its cap
//          on codes per window, its per-source rate limit and the refusals each produces.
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
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use curve25519_dalek::scalar::Scalar;
use serde::Serialize;
use zeroize::Zeroizing;

pub mod code;
pub mod handshake;
pub mod join;
mod node;
pub mod qr;
pub mod spake2;

pub use code::{Code, CodeError, GLYPHS, Glyph, WORDS};
pub use join::{JoinClient, JoinNode, JoinOutcome};
pub use node::{Admission, AdmitPending, PairOutcome};

/// The node's one pairing operation at a time (`spec/protocol.md §7.5`): an outgoing
/// join, or an incoming exchange from its accepted start to its end. Two that overlapped
/// would each act on what the node was when it began, such as its cluster or whether it
/// may still join another. The node and the handler that serves it share one slot, so
/// `Node::join` takes the same turn as the handler's joins and exchanges.
#[derive(Clone, Debug, Default)]
pub(crate) struct PairingSlot(Arc<AtomicBool>);

/// The turn of the operation that holds the [`PairingSlot`], given back when dropped.
pub(crate) struct PairingTurn(Arc<AtomicBool>);

impl PairingSlot {
    /// The turn, or `None` while another operation holds it.
    pub(crate) fn take(&self) -> Option<PairingTurn> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| PairingTurn(Arc::clone(&self.0)))
    }
}

impl Drop for PairingTurn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The outcome of a join (`spec/protocol.md §2.3.1`, `spec/app-contract.md §6`): the
/// cluster this node now belongs to, the node on the other side, whether this node was
/// the one that joined, and whether that was a re-admission of its own key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Joined {
    /// The cluster both nodes now belong to.
    pub cluster_id: String,
    /// The other node's ID.
    pub peer: String,
    /// `true` when this node adopted the peer's cluster; `false` when it admitted the
    /// peer into its own.
    pub joined: bool,
    /// Whether the joiner was re-admitted with the key it already held.
    pub readmitted: bool,
}

/// `spec/protocol.md §7.5`: a code lives 120 seconds. A window may be opened for less,
/// never for more.
pub const TTL: Duration = Duration::from_secs(120);

/// `§7.5`: five attempts per code; the fifth failure destroys it and, while the window
/// has a code left to issue, issues a new one.
pub const MAX_ATTEMPTS: u8 = 5;

/// `§7.5`: a window for devices issues at most three codes, so it accepts at most
/// fifteen attempts before the owner has to open pairing again.
pub const MAX_CODES_DEVICE: u32 = 3;

/// `§7.5`: a window for a node issues one code. Admission hands over the cluster key,
/// so it gets the smallest number of guesses that still forgives a slip of the hand.
pub const MAX_CODES_NODE: u32 = 1;

/// The value of [`PairingSnapshot::closed`] for a window whose codes are used up.
pub const CLOSED_ATTEMPTS: &str = "attempts";

/// `§7.5`: one attempt per two seconds per source.
pub const SOURCE_INTERVAL: Duration = Duration::from_secs(2);

/// Why the node refused a step of pairing. Each carries the WebSocket close code
/// `spec/protocol.md §7.4.2` assigns it, and none carries anything the peer sent.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PairError {
    /// No window is open (`§7.1`).
    #[error("pairing is closed; open it on the node first (spec/protocol.md §7.1)")]
    Closed,
    /// This source tried less than two seconds ago (`§7.5`).
    #[error("too many pairing attempts from this address; wait two seconds and try again")]
    RateLimited,
    /// The code's five attempts are spent (`§7.5`). A new code is on the node's screen,
    /// unless that was the window's last code and the window is now closed.
    #[error("that pairing code is used up; read the new code from the node and try again")]
    Exhausted,
    /// The confirmation did not verify: the other side had a different code (`§7.4.2`).
    #[error("the pairing code did not match; check the code on the node and try again")]
    WrongCode,
    /// A message was malformed, or the device ID did not derive from its key (`§7.4.2`).
    #[error("cannot pair: the other side sent an invalid message")]
    Format,
    /// The open window was not opened for this kind of client (`§7.1`): `node` is the
    /// kind of the window, not of the client.
    #[error(
        "this pairing window is for {}; open one with {} to pair this",
        if *.node { "a node" } else { "devices" },
        if *.node { "`privatium pair`" } else { "`privatium pair --node`" }
    )]
    WindowKind {
        /// Whether the window is for a node.
        node: bool,
    },
    /// A node's signature over the transcript was missing or did not verify (`§7.4.2`).
    #[error("cannot admit: the other node did not prove it holds its key")]
    Signature,
    /// Two established nodes met (`§2.3.1`): two clusters are never merged.
    #[error(
        "cannot admit: both nodes already belong to a cluster; to move one, rotate the cluster (spec/protocol.md §2.3.5)"
    )]
    TwoClusters,
    /// The two nodes' states leave nobody able to admit (`§2.3.1`): an expired node is
    /// re-admitted by an established member of its cluster and never by a fresh node,
    /// and two expired nodes cannot admit each other.
    #[error("cannot admit: {0}")]
    NoAdmitter(&'static str),
    /// The `admit` message could not be verified: a certificate that does not verify
    /// under the key it came with, or that names another node (`§7.4.2`).
    #[error("cannot join: the admission could not be verified")]
    Admit,
    /// A certificate the other node sent is dated more than a day ahead of this
    /// computer's clock (`§2.3.2`). Short enough to arrive whole as a close reason.
    #[error(
        "cannot pair: the two computers disagree about the date and time; correct the clock that is wrong and try again"
    )]
    Clock,
    /// The other node's key is in `sys_node_revocation` (`§2.3.4`).
    #[error("cannot admit: this node's key is revoked from the cluster (spec/protocol.md §2.3.4)")]
    Revoked,
    /// The device's key is already in `sys_device`, active or revoked. A key is never
    /// re-registered: a device that lost its pairing generates a new one (`§7.6`).
    #[error(
        "this device key is already registered on the node; generate a new device key and pair again"
    )]
    DeviceKnown,
    /// A joining node's key is already in the registry and is not re-admissible
    /// (`§2.3.1`, `§7.4.2`), as for a node re-founded with the key it had. A node joins
    /// again only as a new node, with a new key (`§2.3.5`). Short enough to arrive whole
    /// as a close reason.
    #[error(
        "cannot admit: the joining node's key is already registered; stop it, delete its identity folder, start it and join again"
    )]
    NodeKnown,
    /// `Node::pair` was asked for a window outside one second to two minutes.
    #[error("a pairing window lasts between 1 and 120 seconds (spec/protocol.md §7.5)")]
    Ttl,
    /// What a node told the other at the start of an admission no longer holds when it
    /// comes to write: it paired or admitted someone, changed clusters, or its registry
    /// now says something else about the other node (`§2.3`, `§2.3.1`).
    #[error(
        "cannot finish: a space paired, joined, admitted or revoked something meanwhile; open a new window and try again"
    )]
    Changed,
    /// The node is already running a pairing operation: an outgoing join, or another
    /// device's or node's exchange (`§7.5`). Refused before the attempt is counted.
    #[error("the space is busy with another pairing; wait a moment and try again")]
    Busy,
}

impl PairError {
    /// The WebSocket close code for this refusal (`spec/protocol.md §7.4.2`).
    #[must_use]
    pub fn close_code(&self) -> u16 {
        match self {
            Self::Closed => 4404,
            Self::RateLimited | Self::Exhausted | Self::Busy => 4429,
            Self::WrongCode => 4401,
            Self::Format | Self::Ttl | Self::Admit => 4400,
            Self::WindowKind { .. }
            | Self::Signature
            | Self::TwoClusters
            | Self::NoAdmitter(_)
            | Self::Revoked
            | Self::Clock
            | Self::DeviceKnown
            | Self::Changed
            | Self::NodeKnown => 4403,
        }
    }
}

/// What became of a consumed window (`spec/protocol.md §9.2`). A window is consumed at
/// the client's sealed message (`§7.4.2`), which for a node comes before `admit` and
/// `joined`, so being consumed is not yet a success: the surfaces that follow a window
/// report this instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Consumed, and what it was consumed for has not finished.
    Pending,
    /// A device paired and its row is written.
    Paired,
    /// This node admitted the other node and wrote its row.
    Admitted,
    /// This node joined the other node's cluster.
    Joined,
    /// It did not finish. The text is one sentence for the owner saying why.
    Failed(&'static str),
}

impl Outcome {
    /// The word `GET /api/v1/pair` answers for this outcome.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paired => "paired",
            Self::Admitted => "admitted",
            Self::Joined => "joined",
            Self::Failed(_) => "failed",
        }
    }
}

/// Why an admission failed, as the owner reads it: `joined` did not arrive or did not
/// open, so this node wrote no row for the other.
pub(crate) const FAILED_NOT_CONFIRMED: &str =
    "the other space did not confirm that it joined, so it was not admitted";
/// The other side went away, or an earlier step stopped, between its sealed message and
/// the end of the admission.
pub(crate) const FAILED_STOPPED: &str = "the other space stopped answering";
/// The `admit` this node was sent did not open or did not verify, so it adopted nothing.
pub(crate) const FAILED_NOT_VERIFIED: &str =
    "this space could not verify what the other space sent, so it joined nothing";
/// This node could not write what the outcome needs: the row, or its own identity.
pub(crate) const FAILED_NOT_SAVED: &str = "this space could not save the result";
/// This node paired, joined, admitted or revoked something while the admission ran, so
/// what it said at the start no longer held and it wrote nothing.
pub(crate) const FAILED_CHANGED: &str =
    "this space changed while the admission ran, so nothing was written";

/// The one open pairing window (`spec/data-dictionary.md §3.3`), in memory only.
///
/// The code is kept beside `w` for the length of the window because the window has to be
/// shown again on request (`spec/protocol.md §9.2`, `GET /api/v1/pair`) and because `w` is
/// a function of sixteen bits: dropping the code while keeping `w` would hide nothing.
/// Neither is ever written to a file. `Debug` is hand-written so neither can be printed.
pub struct Pairing {
    id: String,
    code: Code,
    w: Zeroizing<Scalar>,
    created_at: jiff::Timestamp,
    expires_at: jiff::Timestamp,
    attempts: u8,
    consumed_by: Option<String>,
    consumed_at: Option<jiff::Timestamp>,
    /// What became of the window once it was consumed; `None` until then.
    outcome: Option<Outcome>,
    /// How many codes this window has issued after its first; the settings page and the
    /// CLI compare it to notice a new code without comparing codes.
    generation: u32,
    /// The last attempt each source began, for the two-second rule. Entries older than
    /// the interval are dropped on every call, so the map never outgrows the window.
    sources: BTreeMap<SourceKey, jiff::Timestamp>,
    /// Whether the window was opened for a node (`spec/protocol.md §7.1`): it then
    /// answers `kind = "node"` alone, and a window for devices refuses that kind.
    node: bool,
    /// Whether the window closed because its last code was used up (`§7.5`). It then
    /// accepts nothing more, and the owner opens a new window.
    spent: bool,
    /// Whether the node has written the audit row for `spent`, so it writes one.
    spent_reported: bool,
}

/// What the two-second rule of `§7.5` counts as one source: an IPv4 address, or the /64
/// an IPv6 address is in. One machine usually holds a whole /64, so limiting each IPv6
/// address on its own would limit nothing. An IPv4-mapped IPv6 address is its IPv4
/// address, whichever form the socket reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceKey {
    V4(Ipv4Addr),
    V6Prefix(u64),
}

impl From<IpAddr> for SourceKey {
    fn from(source: IpAddr) -> Self {
        match source {
            IpAddr::V4(v4) => Self::V4(v4),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::V4(v4),
                None => Self::V6Prefix((u128::from(v6) >> 64) as u64),
            },
        }
    }
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing")
            .field("id", &self.id)
            .field("expires_at", &self.expires_at)
            .field("attempts", &self.attempts)
            .field("generation", &self.generation)
            .field("node", &self.node)
            .field("spent", &self.spent)
            .finish_non_exhaustive()
    }
}

/// What a caller may see of a window: both renderings of the code, the expiry, the
/// attempt count and the outcome. This is the object `POST /api/v1/pair` and `GET
/// /api/v1/pair` answer with (`spec/protocol.md §9.2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairingSnapshot {
    /// The window's ULID.
    pub id: String,
    /// The four glyphs, in order. Empty strings once the window closed for attempts.
    pub emoji: [&'static str; 4],
    /// Their four labels, in the same order. Empty strings once the window closed for
    /// attempts.
    pub labels: [&'static str; 4],
    /// The two words, in order. Empty strings once the window closed for attempts.
    pub words: [&'static str; 2],
    /// The URL a device opens to reach this node — what the QR code encodes.
    pub url: String,
    /// When the window opened (RFC 3339 UTC).
    pub created_at: String,
    /// When it closes (RFC 3339 UTC).
    pub expires_at: String,
    /// Attempts made against the current code.
    pub attempts: u8,
    /// How many times the code has been replaced after exhaustion.
    pub generation: u32,
    /// Whether the window is for a node rather than for devices (`§7.1`).
    pub node: bool,
    /// `"attempts"` once the window's last code was used up and the window closed
    /// (`§7.5`); absent otherwise. The code fields of such a window name no usable code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<&'static str>,
    /// The device whose sealed message consumed the window, once one has. For a node
    /// that is before its admission ends; `outcome` says how it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumed_by: Option<String>,
    /// When it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<String>,
    /// What became of a consumed window: `"pending"`, `"paired"`, `"admitted"`,
    /// `"joined"` or `"failed"` ([`Outcome`]). Absent until the window is consumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<&'static str>,
    /// Why, when `outcome` is `"failed"`: one sentence for the owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<&'static str>,
}

impl Pairing {
    /// Open a window at `now` for `ttl`, which is clamped to [`TTL`]; a `ttl` under one
    /// second is [`PairError::Ttl`]. The code is fresh CSPRNG output.
    pub fn open(ttl: Duration, now: jiff::Timestamp) -> Result<Self, PairError> {
        if ttl < Duration::from_secs(1) {
            return Err(PairError::Ttl);
        }
        let ttl = ttl.min(TTL);
        let expires_at = now
            .checked_add(jiff::SignedDuration::from_secs(ttl.as_secs() as i64))
            .map_err(|_| PairError::Ttl)?;
        let (code, w) = fresh_code()?;
        Ok(Self {
            id: crate::new_ulid(),
            code,
            w,
            created_at: now,
            expires_at,
            attempts: 0,
            consumed_by: None,
            consumed_at: None,
            outcome: None,
            generation: 0,
            sources: BTreeMap::new(),
            node: false,
            spent: false,
            spent_reported: false,
        })
    }

    /// [`Pairing::open`] with the code supplied — for a conformance test or the vector
    /// file, which need a known code. In production the code is CSPRNG output (`§7.2`).
    pub fn open_with(code: Code, ttl: Duration, now: jiff::Timestamp) -> Result<Self, PairError> {
        let mut window = Self::open(ttl, now)?;
        window.code = code;
        window.w = spake2::password(code).map_err(|_| PairError::Format)?;
        Ok(window)
    }

    /// The same window opened for a node (`spec/protocol.md §7.1`): it answers `kind =
    /// "node"` alone.
    #[must_use]
    pub fn for_node(mut self) -> Self {
        self.node = true;
        self
    }

    /// Whether the window is for a node rather than for devices.
    #[must_use]
    pub fn is_for_node(&self) -> bool {
        self.node
    }

    /// The window's ULID — the `subject` of its audit rows.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The current code, for the surface that displays it. Never log it.
    #[must_use]
    pub fn code(&self) -> Code {
        self.code
    }

    /// When the window closes.
    #[must_use]
    pub fn expires_at(&self) -> jiff::Timestamp {
        self.expires_at
    }

    /// Whether the window has passed its expiry.
    #[must_use]
    pub fn expired(&self, now: jiff::Timestamp) -> bool {
        now >= self.expires_at
    }

    /// Whether a device can pair right now: not expired, not yet consumed, and with a
    /// code left to guess against. This is the manifest's `pair` flag
    /// (`spec/protocol.md §9.2`).
    #[must_use]
    pub fn is_open(&self, now: jiff::Timestamp) -> bool {
        !self.expired(now) && self.consumed_by.is_none() && !self.spent
    }

    /// Whether the window closed because its last code was used up (`§7.5`).
    #[must_use]
    pub fn spent(&self) -> bool {
        self.spent
    }

    /// How many codes this kind of window issues before it closes (`§7.5`).
    #[must_use]
    pub fn max_codes(&self) -> u32 {
        if self.node {
            MAX_CODES_NODE
        } else {
            MAX_CODES_DEVICE
        }
    }

    /// Whether the window is spent and nobody has been told yet. Answers `true` once,
    /// so the node audits the closing once.
    pub(crate) fn report_spent(&mut self) -> bool {
        let report = self.spent && !self.spent_reported;
        self.spent_reported |= report;
        report
    }

    /// The device that paired through this window, if one has.
    #[must_use]
    pub fn consumed_by(&self) -> Option<&str> {
        self.consumed_by.as_deref()
    }

    /// What became of the window once it was consumed, or `None` before that.
    #[must_use]
    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome
    }

    /// Attempts against the current code.
    #[must_use]
    pub fn attempts(&self) -> u8 {
        self.attempts
    }

    /// How many codes have been issued after the first.
    #[must_use]
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// The window as a caller may see it, with the URL the node is reached at.
    #[must_use]
    pub fn snapshot(&self, url: String) -> PairingSnapshot {
        let glyphs = self.code.glyphs();
        // A spent window accepts no code, so the one drawn at closing is not shown.
        let (emoji, labels, words) = if self.spent {
            ([""; 4], [""; 4], [""; 2])
        } else {
            (
                glyphs.map(|g| g.glyph),
                glyphs.map(|g| g.label),
                self.code.words(),
            )
        };
        PairingSnapshot {
            id: self.id.clone(),
            emoji,
            labels,
            words,
            url,
            created_at: crate::log::format_ts(self.created_at),
            expires_at: crate::log::format_ts(self.expires_at),
            attempts: self.attempts,
            generation: self.generation,
            node: self.node,
            closed: self.spent.then_some(CLOSED_ATTEMPTS),
            consumed_by: self.consumed_by.clone(),
            consumed_at: self.consumed_at.map(crate::log::format_ts),
            outcome: self.outcome.map(Outcome::name),
            failure: match self.outcome {
                Some(Outcome::Failed(why)) => Some(why),
                _ => None,
            },
        }
    }

    /// Count an attempt from `source` and hand back `w` for it (`§7.5`). Refuses when the
    /// window is closed, when the source tried within the last two seconds, and when the
    /// current code's five attempts are spent — in which case the code is replaced first,
    /// so the refusal names a code that no longer exists. When that was the window's last
    /// code the window closes instead, and every later call finds it closed.
    ///
    /// An attempt is counted here, when `pA` arrives, and not when `cA` does: the reply
    /// to `pA` already lets the other side learn whether its guess was right, so a peer
    /// that never sends `cA` would otherwise guess for free.
    pub(crate) fn begin_attempt(
        &mut self,
        source: IpAddr,
        now: jiff::Timestamp,
    ) -> Result<Zeroizing<Scalar>, PairError> {
        if !self.is_open(now) {
            return Err(PairError::Closed);
        }
        let horizon = now
            .checked_sub(jiff::SignedDuration::from_secs(
                SOURCE_INTERVAL.as_secs() as i64
            ))
            .unwrap_or(jiff::Timestamp::MIN);
        self.sources.retain(|_, at| *at > horizon);
        let source = SourceKey::from(source);
        if self.sources.contains_key(&source) {
            return Err(PairError::RateLimited);
        }
        self.sources.insert(source, now);
        if self.attempts >= MAX_ATTEMPTS {
            self.rotate()?;
            return Err(PairError::Exhausted);
        }
        self.attempts += 1;
        Ok(self.w.clone())
    }

    /// Record that a counted attempt failed — a wrong `cA`, or a peer that went away
    /// without one. Returns whether this was the fifth failure and the code was replaced
    /// (`§7.5`); a fifth failure against the window's last code closes the window and
    /// answers `false`, since no new code exists.
    pub(crate) fn record_failure(&mut self) -> Result<bool, PairError> {
        if self.attempts >= MAX_ATTEMPTS && !self.spent {
            self.rotate()?;
            return Ok(!self.spent);
        }
        Ok(false)
    }

    /// Record the first success of the key exchange: the window is consumed and no
    /// further attempt is accepted (`§7.4` step 6). What it was consumed for is pending
    /// until [`settle`](Self::settle) says how it ended.
    pub(crate) fn consume(&mut self, device: &str, now: jiff::Timestamp) {
        self.consumed_by = Some(device.to_owned());
        self.consumed_at = Some(now);
        self.outcome = Some(Outcome::Pending);
    }

    /// Record how a consumed window ended. The first answer stands: a window that is
    /// not pending keeps what it has.
    pub(crate) fn settle(&mut self, outcome: Outcome) {
        if self.outcome == Some(Outcome::Pending) {
            self.outcome = Some(outcome);
        }
    }

    /// Destroy the current code. A window that has issued every code it may closes; any
    /// other gets a new code and a new count of attempts. The generation is left alone
    /// on closing, so an exchange begun against the last code is refused as closed.
    fn rotate(&mut self) -> Result<(), PairError> {
        let (code, w) = fresh_code()?;
        self.code = code;
        self.w = w;
        if self.generation.saturating_add(1) >= self.max_codes() {
            self.spent = true;
            return Ok(());
        }
        self.attempts = 0;
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }
}

fn fresh_code() -> Result<(Code, Zeroizing<Scalar>), PairError> {
    // A code whose `w` reduces to zero is a one in 2²⁵² event; drawing again is the
    // whole handling it needs.
    for _ in 0..8 {
        let code = Code::random();
        if let Ok(w) = spake2::password(code) {
            return Ok((code, w));
        }
    }
    Err(PairError::Format)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_800_000_000 + secs).unwrap_or(jiff::Timestamp::MIN)
    }

    /// The node sends a refusal's text as the reason of the WebSocket close frame, which
    /// holds 123 bytes and which the node cuts at 120, so each text has to fit whole for
    /// the other side to read the next step at its end.
    #[test]
    fn every_refusal_fits_a_close_reason_whole() {
        let refusals = [
            PairError::Closed,
            PairError::RateLimited,
            PairError::Exhausted,
            PairError::WrongCode,
            PairError::Format,
            PairError::WindowKind { node: true },
            PairError::WindowKind { node: false },
            PairError::Signature,
            PairError::TwoClusters,
            PairError::NoAdmitter(handshake::EXPIRED_ELSEWHERE),
            PairError::Admit,
            PairError::Revoked,
            PairError::DeviceKnown,
            PairError::Ttl,
            PairError::Changed,
            PairError::Busy,
        ];
        for refusal in refusals {
            let text = refusal.to_string();
            assert!(text.len() <= 120, "{} bytes: {text}", text.len());
        }
    }

    #[test]
    fn a_window_clamps_its_ttl_and_refuses_zero() {
        assert_eq!(
            Pairing::open(Duration::ZERO, at(0)).err(),
            Some(PairError::Ttl)
        );
        let Ok(window) = Pairing::open(Duration::from_secs(10_000), at(0)) else {
            panic!("open")
        };
        assert_eq!(window.expires_at(), at(120));
        assert!(window.is_open(at(119)));
        assert!(!window.is_open(at(120)));
    }

    #[test]
    fn a_source_is_an_ipv4_address_or_an_ipv6_slash_64() {
        let key = |text: &str| {
            SourceKey::from(
                text.parse::<IpAddr>()
                    .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            )
        };
        assert_eq!(key("2001:db8:0:1::1"), key("2001:db8:0:1:ffff::2"));
        assert_ne!(key("2001:db8:0:1::1"), key("2001:db8:0:2::1"));
        assert_eq!(key("::ffff:192.0.2.9"), key("192.0.2.9"));
        assert_ne!(key("::ffff:192.0.2.9"), key("::ffff:192.0.2.10"));
    }

    #[test]
    fn debug_prints_neither_the_code_nor_w() {
        let Ok(window) = Pairing::open(TTL, at(0)) else {
            panic!("open")
        };
        let text = format!("{window:?}");
        for word in window.code().words() {
            assert!(!text.contains(word));
        }
        assert!(text.contains("Pairing"));
    }
}
