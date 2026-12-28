// This file is part of Privatium
// crates/privatium/src/connections.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: How many TCP connections the adapter holds open at one time, counted for this machine,
//          for the network as a whole and for each address on it, so that nobody on the network
//          can use up the process's open files and stop the node from answering its owner. Also
//          the process's open-file limit, and the rate-limited lines on standard error that say
//          why a connection was closed or could not be accepted.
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

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// The soft open-file limit the node asks for as it starts, when the hard limit allows it.
/// macOS refuses a soft limit above 10240, so the target stays below that.
pub const DESCRIPTOR_TARGET: u64 = 8192;

/// How often, at most, one kind of line in [`Notices`] is written.
const NOTICE_EVERY: Duration = Duration::from_secs(60);

/// How many connections the node holds open at one time, and how long a connection may
/// take to send a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Connections from this machine: loopback, or one of its own addresses. They have a
    /// count of their own, so a flood from the network cannot keep the owner from connecting.
    pub this_machine: usize,
    /// Connections from every other address together.
    pub others: usize,
    /// Connections from one address that is not this machine.
    pub per_address: usize,
    /// How long a connection may take to send the headers of a request. The time also
    /// runs while a connection kept open waits for its next request, so an idle
    /// connection is closed after it.
    pub request_wait: Duration,
}

impl Limits {
    /// The limits when the process may open enough files for them.
    pub const STANDARD: Limits = Limits {
        this_machine: 128,
        others: 512,
        per_address: 128,
        request_wait: Duration::from_secs(30),
    };

    /// The limits that fit a soft open-file limit of `descriptors`, where `None` means
    /// the platform sets no such limit. Half the descriptors are kept for the node's own
    /// files, databases and outgoing sockets; the other half is shared out in the
    /// proportions of [`Limits::STANDARD`].
    #[must_use]
    pub fn for_descriptors(descriptors: Option<u64>) -> Self {
        let standard = Self::STANDARD;
        let full = standard.this_machine + standard.others;
        let budget = descriptors.map_or(full, |limit| {
            usize::try_from(limit / 2).map_or(full, |half| half.min(full))
        });
        if budget >= full {
            return standard;
        }
        let this_machine = (budget / 5).max(1);
        let others = budget.saturating_sub(this_machine).max(1);
        Limits {
            this_machine,
            others,
            per_address: (others / 4).max(1),
            request_wait: standard.request_wait,
        }
    }

    /// The limits for this process's soft open-file limit as it stands now.
    #[must_use]
    pub fn for_this_process() -> Self {
        Self::for_descriptors(descriptor_limit())
    }
}

/// This process's soft open-file limit, or `None` when there is none to respect.
#[cfg(unix)]
#[must_use]
pub fn descriptor_limit() -> Option<u64> {
    rustix::process::getrlimit(rustix::process::Resource::Nofile).current
}

/// Windows counts sockets against no per-process file limit of this kind.
#[cfg(not(unix))]
#[must_use]
pub fn descriptor_limit() -> Option<u64> {
    None
}

/// Raise the soft open-file limit toward the hard limit, as far as
/// [`DESCRIPTOR_TARGET`], and return the soft limit that holds afterwards. A desktop
/// session often starts a program with a soft limit of 1024, or 256 in a macOS
/// terminal, while the hard limit allows far more. A limit already at or above the
/// target is left alone, and a refusal leaves the limit as it was.
#[cfg(unix)]
pub fn raise_descriptor_limit() -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let target = limit
        .maximum
        .map_or(DESCRIPTOR_TARGET, |hard| hard.min(DESCRIPTOR_TARGET));
    match limit.current {
        Some(soft) if soft < target => {
            let raised = Rlimit {
                current: Some(target),
                maximum: limit.maximum,
            };
            match setrlimit(Resource::Nofile, raised) {
                Ok(()) => Some(target),
                Err(_) => Some(soft),
            }
        }
        current => current,
    }
}

/// Windows counts sockets against no per-process file limit of this kind.
#[cfg(not(unix))]
pub fn raise_descriptor_limit() -> Option<u64> {
    None
}

/// Why a connection was not given a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// This machine already has [`Limits::this_machine`] connections open.
    ThisMachine,
    /// The connection's address already has [`Limits::per_address`] open.
    Address,
    /// Other addresses already have [`Limits::others`] open together.
    Network,
}

/// The connections open now, counted the way [`Limits`] bounds them.
#[derive(Debug)]
pub struct Slots {
    limits: Limits,
    open: Mutex<Open>,
}

#[derive(Debug, Default)]
struct Open {
    this_machine: usize,
    others: usize,
    by_address: HashMap<IpAddr, usize>,
}

/// A connection's place among the open ones. Dropping it gives the place back.
#[derive(Debug)]
pub struct Slot {
    slots: Arc<Slots>,
    /// The address counted for, or `None` for a connection from this machine.
    from: Option<IpAddr>,
}

impl Slots {
    /// No connection open yet.
    #[must_use]
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            open: Mutex::new(Open::default()),
        })
    }

    /// The limits these places are counted against.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// A place for a connection from `peer`, or why there is none. Whether `peer` is this
    /// machine is the core's own test (`spec/protocol.md §8.4`).
    ///
    /// # Errors
    ///
    /// The [`Refusal`] that names the limit the connection would pass.
    pub fn take(self: &Arc<Self>, peer: IpAddr) -> Result<Slot, Refusal> {
        let peer = peer.to_canonical();
        let this_machine = privatium_core::http::auth::is_this_machine(peer);
        self.admit(peer, this_machine)
    }

    fn admit(self: &Arc<Self>, peer: IpAddr, this_machine: bool) -> Result<Slot, Refusal> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if this_machine {
            if open.this_machine >= self.limits.this_machine {
                return Err(Refusal::ThisMachine);
            }
            open.this_machine += 1;
            return Ok(Slot {
                slots: Arc::clone(self),
                from: None,
            });
        }
        if open.others >= self.limits.others {
            return Err(Refusal::Network);
        }
        if open.by_address.get(&peer).copied().unwrap_or(0) >= self.limits.per_address {
            return Err(Refusal::Address);
        }
        *open.by_address.entry(peer).or_insert(0) += 1;
        open.others += 1;
        Ok(Slot {
            slots: Arc::clone(self),
            from: Some(peer),
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self
            .slots
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(peer) = self.from else {
            open.this_machine = open.this_machine.saturating_sub(1);
            return;
        };
        open.others = open.others.saturating_sub(1);
        if let Entry::Occupied(mut entry) = open.by_address.entry(peer) {
            let left = entry.get().saturating_sub(1);
            if left == 0 {
                entry.remove();
            } else {
                *entry.get_mut() = left;
            }
        }
    }
}

/// A connection's socket together with its place among the open ones, so the place is
/// given back when the socket closes, including after an upgrade to a WebSocket.
#[derive(Debug)]
pub struct Held {
    stream: TcpStream,
    _slot: Slot,
}

impl Held {
    /// `stream`, counted in `slot` for as long as it is open.
    #[must_use]
    pub fn new(stream: TcpStream, slot: Slot) -> Self {
        Self {
            stream,
            _slot: slot,
        }
    }
}

impl AsyncRead for Held {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Held {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Counts events of one kind and says when a line about them is due: the first time,
/// then at most once every [`NOTICE_EVERY`].
#[derive(Debug, Default)]
struct Tally {
    last: Option<Instant>,
    unreported: u64,
}

impl Tally {
    /// Count one event at `now`. When a line is due, the number of events it reports and
    /// whether an earlier line was written.
    fn count(&mut self, now: Instant) -> Option<(u64, bool)> {
        self.unreported += 1;
        let earlier = self.last;
        if earlier.is_some_and(|last| now.duration_since(last) < NOTICE_EVERY) {
            return None;
        }
        self.last = Some(now);
        Some((std::mem::take(&mut self.unreported), earlier.is_some()))
    }
}

/// The lines on standard error that say why connections were closed or could not be
/// accepted. Each kind is written at most once a minute, so a flood of connections
/// cannot fill the terminal. No line names an address.
#[derive(Debug, Default)]
pub struct Notices {
    this_machine: Mutex<Tally>,
    address: Mutex<Tally>,
    network: Mutex<Tally>,
    accept: Mutex<Tally>,
}

impl Notices {
    /// Say, when a line is due, that a connection was closed for `refusal`.
    pub fn refused(&self, refusal: Refusal, limits: Limits) {
        let tally = match refusal {
            Refusal::ThisMachine => &self.this_machine,
            Refusal::Address => &self.address,
            Refusal::Network => &self.network,
        };
        let due = tally
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .count(Instant::now());
        if let Some((count, earlier)) = due {
            eprintln!("{}", refused_line(refusal, limits, count, earlier));
        }
    }

    /// Say, when a line is due, that the listener could not accept a connection.
    pub fn accept_failed(&self, error: &io::Error) {
        let due = self
            .accept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .count(Instant::now());
        if let Some((count, earlier)) = due {
            eprintln!("{}", accept_line(error, count, earlier));
        }
    }
}

/// "a connection" for the first line, then "N more connections" since the last one.
fn connections(count: u64, earlier: bool) -> String {
    match (earlier, count) {
        (false, 1) => "a connection".to_owned(),
        (false, count) => format!("{count} connections"),
        (true, 1) => "1 more connection".to_owned(),
        (true, count) => format!("{count} more connections"),
    }
}

fn refused_line(refusal: Refusal, limits: Limits, count: u64, earlier: bool) -> String {
    let closed = connections(count, earlier);
    match refusal {
        Refusal::ThisMachine => format!(
            "privatium: closed {closed} from this computer because it already has {} open, \
             the most the node allows. Close browser tabs or programs that use the node, \
             then try again.",
            limits.this_machine
        ),
        Refusal::Address => format!(
            "privatium: closed {closed} from one address on the network because it already \
             has {} open, the most the node allows from one address. Devices that are \
             connected keep working. If one of your devices cannot connect, look for a \
             device on the network that opens many connections.",
            limits.per_address
        ),
        Refusal::Network => format!(
            "privatium: closed {closed} from the network because other devices already have \
             {} open, the most the node allows. Devices that are connected keep working, \
             and this computer can still connect. If one of your devices cannot connect, \
             look for a device on the network that opens many connections.",
            limits.others
        ),
    }
}

fn accept_line(error: &io::Error, count: u64, earlier: bool) -> String {
    format!(
        "privatium: could not accept {} ({error}). The node keeps trying. If this repeats, \
         close programs you do not need or restart the node, because the computer may have \
         too many files or connections open.",
        connections(count, earlier)
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn limits(this_machine: usize, others: usize, per_address: usize) -> Limits {
        Limits {
            this_machine,
            others,
            per_address,
            request_wait: Duration::from_secs(30),
        }
    }

    #[test]
    fn test_limits_fit_the_open_file_limit() {
        assert_eq!(Limits::for_descriptors(None), Limits::STANDARD);
        assert_eq!(Limits::for_descriptors(Some(8192)), Limits::STANDARD);
        assert_eq!(Limits::for_descriptors(Some(1280)), Limits::STANDARD);
        let desktop = Limits::for_descriptors(Some(1024));
        assert_eq!(
            (desktop.this_machine, desktop.others, desktop.per_address),
            (102, 410, 102)
        );
        let terminal = Limits::for_descriptors(Some(256));
        assert_eq!(
            (terminal.this_machine, terminal.others, terminal.per_address),
            (25, 103, 25)
        );
        // Every count stays at one or more, however small the limit.
        let tiny = Limits::for_descriptors(Some(1));
        assert_eq!(
            (tiny.this_machine, tiny.others, tiny.per_address),
            (1, 1, 1)
        );
        for limit in [Some(0), Some(64), Some(1024), Some(u64::MAX), None] {
            let limits = Limits::for_descriptors(limit);
            assert!(limits.this_machine + limits.others <= 640, "{limit:?}");
            assert!(limits.per_address <= limits.others, "{limit:?}");
        }
    }

    #[test]
    fn test_one_address_cannot_take_every_place() {
        let slots = Slots::new(limits(1, 4, 2));
        let stranger: IpAddr = "192.0.2.10".parse().unwrap();
        let first = slots.admit(stranger, false).unwrap();
        let _second = slots.admit(stranger, false).unwrap();
        assert_eq!(slots.admit(stranger, false).unwrap_err(), Refusal::Address);
        // Another address still connects, and so does this machine.
        let _other = slots.admit("192.0.2.11".parse().unwrap(), false).unwrap();
        let _owner = slots.admit("127.0.0.1".parse().unwrap(), true).unwrap();
        // A place given back is a place the same address can take again.
        drop(first);
        let _again = slots.admit(stranger, false).unwrap();
    }

    #[test]
    fn test_the_network_cannot_take_this_machines_places() {
        let slots = Slots::new(limits(2, 3, 3));
        let held: Vec<Slot> = ["192.0.2.10", "192.0.2.11", "2001:db8::1"]
            .into_iter()
            .map(|ip| slots.admit(ip.parse().unwrap(), false).unwrap())
            .collect();
        assert_eq!(
            slots
                .admit("192.0.2.12".parse().unwrap(), false)
                .unwrap_err(),
            Refusal::Network
        );
        let owner: IpAddr = "127.0.0.1".parse().unwrap();
        let _first = slots.admit(owner, true).unwrap();
        let _second = slots.admit(owner, true).unwrap();
        assert_eq!(slots.admit(owner, true).unwrap_err(), Refusal::ThisMachine);
        drop(held);
        let open = slots.open.lock().unwrap();
        assert_eq!(open.others, 0);
        assert!(open.by_address.is_empty(), "{:?}", open.by_address);
    }

    #[test]
    fn test_a_stranger_is_counted_as_one_of_the_network() {
        let slots = Slots::new(limits(1, 1, 1));
        let _held = slots.take("192.0.2.10".parse().unwrap()).unwrap();
        assert_eq!(
            slots.take("192.0.2.11".parse().unwrap()).unwrap_err(),
            Refusal::Network
        );
        let _owner = slots.take("127.0.0.1".parse().unwrap()).unwrap();
        // An IPv4 address mapped into IPv6 is the same machine as the IPv4 address.
        assert_eq!(
            slots.take("::ffff:127.0.0.1".parse().unwrap()).unwrap_err(),
            Refusal::ThisMachine
        );
    }

    #[test]
    fn test_a_line_is_due_at_most_once_a_minute() {
        let mut tally = Tally::default();
        let start = Instant::now();
        assert_eq!(tally.count(start), Some((1, false)));
        assert_eq!(tally.count(start + Duration::from_secs(1)), None);
        assert_eq!(tally.count(start + Duration::from_secs(59)), None);
        assert_eq!(
            tally.count(start + Duration::from_secs(60)),
            Some((3, true))
        );
        assert_eq!(
            tally.count(start + Duration::from_secs(200)),
            Some((1, true))
        );
    }

    #[test]
    fn test_lines_read_correctly_for_one_and_for_several() {
        let limits = limits(1, 3, 3);
        let first = refused_line(Refusal::ThisMachine, limits, 1, false);
        assert!(
            first.starts_with("privatium: closed a connection from this computer"),
            "{first}"
        );
        assert!(first.contains("already has 1 open"), "{first}");
        let later = refused_line(Refusal::Address, limits, 1, true);
        assert!(later.contains("closed 1 more connection from"), "{later}");
        let later = refused_line(Refusal::Network, limits, 3, true);
        assert!(later.contains("closed 3 more connections from"), "{later}");
        assert!(later.contains("already have 3 open"), "{later}");
        let error = io::Error::other("synthetic failure");
        let line = accept_line(&error, 3, false);
        assert!(
            line.starts_with("privatium: could not accept 3 connections (synthetic failure)"),
            "{line}"
        );
    }
}
