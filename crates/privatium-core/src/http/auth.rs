// This file is part of Privatium
// crates/privatium-core/src/http/auth.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: auth_layer (spec/app-contract.md §6) with its real signature — a tower::Layer — and the
//          bootstrap policy of spec/protocol.md §8.4: a request from this machine is this
//          node, a channel is its paired device, and public routes carry no device.
//          core::handle applies it, so every adapter gets it; an embedder wraps their own
//          router with it (§2.3), where the peer is axum's ConnectInfo and a request with no
//          peer at all is refused — the layer fails closed, never open.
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

use std::collections::BTreeSet;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::http::header::HOST;
use axum::http::{Method, StatusCode};
use tower::{Layer, Service};

use crate::http::headers;
use crate::identity::NodeId;
use crate::wire::{Request, Response};

/// The remote address of the connection a request arrived on, when the transport has one.
///
/// The framework's socket adapter inserts this as a request extension. Its in-process
/// callers — a test calling `handle` directly, a native shell's custom scheme — insert
/// nothing, and the layer `Handler` applies reads that as "the caller is this process".
/// The layer `Node::auth_layer` hands an embedder refuses a request with no peer; an
/// embedder calling their own router in-process inserts this extension to say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer(pub SocketAddr);

/// Who the request is from, as the layer established it — inserted as a request extension
/// for everything downstream. A channel carries its paired device; a local owner call
/// carries this node's own `sys_device` row (spec/protocol.md §8.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device(pub NodeId);

/// Standing established by a completed channel handshake. Only the channel can mint
/// it; incoming headers and a `Device` extension confer no standing (§8.3).
#[derive(Debug, Clone)]
pub struct Session {
    pub(crate) device: NodeId,
    pub(crate) node: NodeId,
    pub(crate) x25519: String,
    pub(crate) kind: SessionKind,
}

/// Capability established from the pairing registry, never supplied by a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// A paired browser or native application client.
    Device,
    /// A cluster node, confined to synchronization and public discovery routes.
    Node,
}

impl Session {
    /// Whether this is an authenticated node-to-node channel.
    #[must_use]
    pub fn is_node(&self) -> bool {
        self.kind == SessionKind::Node
    }
    /// The authenticated device; no key material is exposed.
    #[must_use]
    pub fn device(&self) -> &NodeId {
        &self.device
    }
}

/// The core router alone classifies the public bootstrap set (§8.4).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Public {
    Asset,
    Page,
}

/// A page request that dispatch must answer without application content.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bootstrap;

/// A request from another machine whose `Host` does not name this node
/// (`spec/protocol.md §8.4`). The core router marks it; the layer refuses it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnknownHost;

/// `node.auth_layer()`.
#[derive(Debug, Clone)]
pub struct AuthLayer {
    device: NodeId,
    /// Whether a request with neither a [`Peer`] nor a `ConnectInfo` is refused. On for
    /// the layer an embedder wraps their router with; off for the one `Handler` applies
    /// to `handle`, whose in-process callers have no peer to give.
    require_peer: bool,
}

impl AuthLayer {
    /// The layer for the node whose device row `device` is, as an embedder wraps their
    /// own router with it (`spec/app-contract.md §2.3`, `§6`). The peer is axum's
    /// `ConnectInfo<SocketAddr>` or an inserted [`Peer`]; a request with neither is
    /// refused, so a router served without `into_make_service_with_connect_info` admits
    /// nobody rather than everybody.
    #[must_use]
    pub fn new(device: NodeId) -> Self {
        Self {
            device,
            require_peer: true,
        }
    }

    /// The layer `Handler` applies to `handle`. The framework's own adapter always
    /// inserts [`Peer`], so a request with no peer came from inside the process and is
    /// this node's.
    pub(crate) fn for_adapter(device: NodeId) -> Self {
        Self {
            device,
            require_peer: false,
        }
    }
}

impl<S> Layer<S> for AuthLayer {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthService {
            inner,
            device: self.device.clone(),
            require_peer: self.require_peer,
        }
    }
}

/// The service [`AuthLayer`] wraps around whatever serves the routes.
#[derive(Debug, Clone)]
pub struct AuthService<S> {
    inner: S,
    device: NodeId,
    require_peer: bool,
}

impl<S> Service<Request> for AuthService<S>
where
    S: Service<Request, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = AuthFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        request.extensions_mut().remove::<Device>();
        // A request another site made is refused before anything else is decided
        // (`spec/data-api.md §2.1`), except a link followed in the browser window, which
        // goes on to the owner check or the bootstrap page like any other page load.
        if request.extensions().get::<Session>().is_none()
            && is_cross_site(&request)
            && !is_window_navigation(&request)
        {
            return AuthFuture::Refused(Some(headers::text(StatusCode::FORBIDDEN, FORBIDDEN)));
        }
        if let Some(session) = request.extensions().get::<Session>() {
            if session.node != self.device {
                return AuthFuture::Refused(Some(headers::text(StatusCode::FORBIDDEN, FORBIDDEN)));
            }
            let device = session.device.clone();
            request.extensions_mut().insert(Device(device));
            return AuthFuture::Inner(Box::pin(self.inner.call(request)));
        }
        if request.extensions().get::<UnknownHost>().is_some() {
            return AuthFuture::Refused(Some(headers::text(StatusCode::FORBIDDEN, UNKNOWN_HOST)));
        }
        if request.extensions().get::<Public>().is_some() && !self.require_peer {
            if matches!(request.extensions().get::<Public>(), Some(Public::Page)) {
                request.extensions_mut().insert(Bootstrap);
            }
            return AuthFuture::Inner(Box::pin(self.inner.call(request)));
        }
        match check(&request, self.require_peer) {
            Err(refusal) => AuthFuture::Refused(Some(*refusal)),
            Ok(()) => {
                request.extensions_mut().insert(Device(self.device.clone()));
                AuthFuture::Inner(Box::pin(self.inner.call(request)))
            }
        }
    }
}

/// Either the refusal, ready now, or the inner service's future.
pub enum AuthFuture<F> {
    /// 403, built before the inner service was asked anything.
    Refused(Option<Response>),
    /// The request was allowed through.
    Inner(Pin<Box<F>>),
}

impl<F, E> Future for AuthFuture<F>
where
    F: Future<Output = Result<Response, E>>,
{
    type Output = Result<Response, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Both variants are `Unpin` — an `Option` and a boxed future — so the projection
        // is a plain `get_mut`.
        match self.get_mut() {
            Self::Refused(response) => Poll::Ready(Ok(response
                .take()
                .unwrap_or_else(|| headers::text(StatusCode::FORBIDDEN, FORBIDDEN)))),
            Self::Inner(future) => future.as_mut().poll(cx),
        }
    }
}

/// Whether a browser marks the request as made by another site (`Sec-Fetch-Site:
/// cross-site`).
fn is_cross_site(request: &Request) -> bool {
    header_is(request, "sec-fetch-site", "cross-site")
}

/// Whether the request loads a page into the browser window: a GET or HEAD the browser
/// marks `Sec-Fetch-Mode: navigate` and `Sec-Fetch-Dest: document`. A site that links
/// here cannot read that response. A page inside a frame, a fetch, and a form POST do not
/// qualify (`spec/data-api.md §2.1`).
fn is_window_navigation(request: &Request) -> bool {
    (request.method() == Method::GET || request.method() == Method::HEAD)
        && header_is(request, "sec-fetch-mode", "navigate")
        && header_is(request, "sec-fetch-dest", "document")
}

/// Whether the header `name` is present and equals `value`, ignoring ASCII case.
fn header_is(request: &Request, name: &str, value: &str) -> bool {
    request
        .headers()
        .get(name)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(value.as_bytes()))
}

/// What a refused caller reads: how to use the authenticated channel, with no node data.
pub(crate) const FORBIDDEN: &str = "403 Forbidden — pair this device and use the encrypted channel; \
                         web apps use pv.js (spec/protocol.md §8.4).\n";

/// What a device on another machine reads when the address it used is not one this node
/// answers to: what happened, and what the owner can change.
const UNKNOWN_HOST: &str = "403 Forbidden — this node does not answer to the address this \
                            request used. Open it at the address it shows when it starts. \
                            If you reach it through another name, such as a proxy's, the \
                            node's owner can add that name to allowed_hosts under [node] in \
                            config.toml and restart the node (spec/protocol.md §8.4).\n";

/// What a request through a proxy on this machine reads: why it is refused and what works.
const PROXIED: &str = "403 Forbidden — this request came through a proxy or tunnel on the \
                       node's own computer, so the node cannot tell who sent it. Run the \
                       proxy on another computer, or open the node on this computer \
                       without it (spec/protocol.md §8.4).\n";

/// Headers a reverse proxy or tunnel adds when it forwards someone else's request,
/// lowercase as `HeaderMap` matches them. A request from this machine that carries one
/// is not the owner's, whatever its `Host` (`spec/protocol.md §8.4`).
const PROXY_HEADERS: [&str; 7] = [
    "forwarded",
    "via",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
];

/// What a caller with no peer reads from an embedder's layer: which call is missing.
const NO_PEER: &str = "403 Forbidden — the request carries no peer address, so this layer \
                       cannot tell where it came from. Serve the router with \
                       into_make_service_with_connect_info::<SocketAddr>(), or insert the \
                       Peer extension for a call made in-process \
                       (spec/app-contract.md §2.3).\n";

/// The whole admission policy, in one function.
///
/// The peer is the [`Peer`] the framework's adapter inserts or, on an embedder's own
/// axum router, the `ConnectInfo<SocketAddr>` that `into_make_service_with_connect_info`
/// attaches (`spec/app-contract.md §2.3`). A request with neither is allowed only where
/// `require_peer` is off — the layer over `handle`, whose in-process callers are this
/// process — and refused everywhere else, naming the missing call. One with a peer is
/// allowed only from this machine — loopback, or one of its own interface addresses,
/// which is where a browser opened on the node's LAN address from the node's own
/// keyboard connects from — and only with a `Host` header naming this machine the same
/// way, because a browser resolving an attacker's name to `127.0.0.1` (DNS rebinding)
/// still connects from loopback, and the `Host` it sends is the one thing that gives
/// the game away. An absent `Host` is allowed: HTTP/1.0 clients and custom schemes send
/// none. A request from this machine that carries a header from [`PROXY_HEADERS`] is
/// refused as well: a proxy or tunnel on this machine connects from loopback on behalf
/// of whoever reached it, and the header is the sign it left.
fn check(request: &Request, require_peer: bool) -> Result<(), Box<Response>> {
    let extensions = request.extensions();
    let peer = extensions.get::<Peer>().map(|peer| peer.0).or_else(|| {
        extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0)
    });
    let Some(addr) = peer else {
        return if require_peer {
            Err(Box::new(headers::text(StatusCode::FORBIDDEN, NO_PEER)))
        } else {
            Ok(())
        };
    };
    if !is_this_machine(addr.ip()) {
        return Err(Box::new(headers::text(StatusCode::FORBIDDEN, FORBIDDEN)));
    }
    if PROXY_HEADERS
        .iter()
        .any(|name| request.headers().contains_key(*name))
    {
        return Err(Box::new(headers::text(StatusCode::FORBIDDEN, PROXIED)));
    }
    if let Some(host) = request.headers().get(HOST) {
        let host = host.to_str().unwrap_or_default();
        if !host_names_this_machine(host) {
            return Err(Box::new(headers::text(StatusCode::FORBIDDEN, FORBIDDEN)));
        }
    }
    Ok(())
}

/// How long the interface list is trusted before it is read again: an address a cable
/// or a Wi-Fi network just gave this machine is the owner's within this long.
const INTERFACES_FOR: Duration = Duration::from_secs(5);

/// Whether `ip` is one of this machine's own addresses (`spec/protocol.md §8.4`):
/// loopback, or an address one of its interfaces holds. A connection with such a
/// source completed a handshake with this machine's own stack, so it came from here.
#[must_use]
pub fn is_this_machine(ip: IpAddr) -> bool {
    ip.is_loopback() || local_addresses().contains(&canonical(ip))
}

/// An IPv4-mapped IPv6 address compared as the IPv4 it maps, since a dual-stack
/// listener reports peers that way.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// This machine's interface addresses, read at most once per [`INTERFACES_FOR`]. An
/// enumeration that fails yields the empty set — loopback alone — rather than a stale
/// one, so an error never widens the owner's standing.
fn local_addresses() -> BTreeSet<IpAddr> {
    static CACHE: Mutex<Option<(Instant, BTreeSet<IpAddr>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((read_at, addresses)) = cache.as_ref()
        && read_at.elapsed() < INTERFACES_FOR
    {
        return addresses.clone();
    }
    let addresses: BTreeSet<IpAddr> = if_addrs::get_if_addrs()
        .map(|interfaces| {
            interfaces
                .into_iter()
                .map(|interface| canonical(interface.ip()))
                .filter(|ip| !ip.is_unspecified())
                .collect()
        })
        .unwrap_or_default();
    *cache = Some((Instant::now(), addresses.clone()));
    addresses
}

/// Whether an HTTP `Host` value names this machine (`spec/protocol.md §8.4`):
/// `localhost`, `*.localhost`, a loopback address, or one of this machine's own
/// interface addresses, each with an optional port. A name that resolves here but is
/// not one of these — an attacker's domain pointed at this machine — is refused.
#[must_use]
pub fn host_names_this_machine(host: &str) -> bool {
    host_is_loopback(host)
        || host_address(host).is_some_and(|ip| local_addresses().contains(&canonical(ip)))
}

/// Whether an HTTP `Host` value names this node to a device on another machine
/// (`spec/protocol.md §8.4`): a name [`host_names_this_machine`] accepts, the host name of
/// the node's mDNS record (`<node ID>.local`), or an entry of `allowed`, the
/// `[node] allowed_hosts` of `config.toml`. Any of them may carry a port, and an entry
/// without a port matches every port. Letter case and a final dot are ignored.
///
/// Refusing every other name is what stops DNS rebinding from another machine: a web page
/// whose own name an attacker pointed at this node sends that name as `Host`, and its
/// `Origin` matches, so the `Origin` check alone lets it in.
#[must_use]
pub fn host_names_this_node(host: &str, node_id: &str, allowed: &[String]) -> bool {
    if host_names_this_machine(host) {
        return true;
    }
    let (name, port) = name_and_port(host);
    if name.is_empty() {
        return false;
    }
    if !node_id.is_empty()
        && name
            .strip_suffix(".local")
            .is_some_and(|id| id.eq_ignore_ascii_case(node_id))
    {
        return true;
    }
    allowed.iter().any(|entry| {
        let (entry_name, entry_port) = name_and_port(entry);
        entry_name == name && entry_port.is_none_or(|entry_port| Some(entry_port) == port)
    })
}

/// A `Host` value or an `allowed_hosts` entry split into its name, in lowercase and
/// without a final dot, and its port when it has one. A value that is not shaped as
/// `name[:port]` or `[address][:port]` comes back whole, with no port.
fn name_and_port(host: &str) -> (String, Option<&str>) {
    let is_port = |port: &str| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let (name, port) = if host.starts_with('[') {
        match host.find(']').map(|end| host.split_at(end + 1)) {
            Some((name, "")) => (name, None),
            Some((name, rest)) => match rest.strip_prefix(':') {
                Some(port) if is_port(port) => (name, Some(port)),
                _ => (host, None),
            },
            None => (host, None),
        }
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if is_port(port) => (name, Some(port)),
            _ => (host, None),
        }
    };
    (
        name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase(),
        port,
    )
}

/// Whether an HTTP `Host` value names this machine's loopback: `localhost`,
/// `*.localhost`, an IPv4 loopback address, or `[::1]`, each with an optional port.
#[must_use]
pub fn host_is_loopback(host: &str) -> bool {
    if let Some(ip) = host_address(host) {
        return ip.is_loopback();
    }
    let name = host_name(host).to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost")
}

/// The name part of a `Host` value: the port stripped, brackets kept.
fn host_name(host: &str) -> &str {
    if host.starts_with('[') {
        return host;
    }
    host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            name
        } else {
            host
        }
    })
}

/// The IP address a `Host` value names, when it names one rather than a hostname:
/// `192.0.2.5`, `192.0.2.5:8420`, `[::1]`, `[fd00::5]:8420`.
fn host_address(host: &str) -> Option<IpAddr> {
    if let Some(rest) = host.strip_prefix('[') {
        let end = rest.find(']')?;
        let after = &rest[end + 1..];
        if !(after.is_empty() || after.starts_with(':')) {
            return None;
        }
        return rest[..end].parse::<IpAddr>().ok();
    }
    host_name(host).parse::<IpAddr>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        for ok in [
            "localhost",
            "localhost:8420",
            "LOCALHOST",
            "app.localhost:1",
            "127.0.0.1",
            "127.0.0.1:8420",
            "127.1.2.3:80",
            "[::1]",
            "[::1]:8420",
        ] {
            assert!(host_is_loopback(ok), "{ok}");
        }
        for bad in [
            "192.168.1.5:8420",
            "example.com",
            "evil.com:8420",
            "localhost.evil.com",
            "[2001:db8::1]:8420",
            "",
            "[::1",
            "[::1]x",
        ] {
            assert!(!host_is_loopback(bad), "{bad}");
        }
    }

    /// The names a device on another machine may use, beyond this machine's own: the
    /// mDNS host name and the configured entries, with the ports each allows.
    #[test]
    fn names_of_this_node() {
        let allowed = vec![
            "proxy.example.test".to_owned(),
            "pinned.example.test:8443".to_owned(),
            "[2001:db8::5]".to_owned(),
        ];
        let names = |host: &str| host_names_this_node(host, "k7m2q9xf", &allowed);
        for ok in [
            "localhost:8420",
            "127.0.0.1",
            "k7m2q9xf.local",
            "k7m2q9xf.local:8420",
            "K7M2Q9XF.LOCAL.",
            "proxy.example.test",
            "proxy.example.test:443",
            "PROXY.example.test.",
            "pinned.example.test:8443",
            "[2001:db8::5]",
            "[2001:db8::5]:8420",
        ] {
            assert!(names(ok), "{ok}");
        }
        for bad in [
            "",
            ":8420",
            "attacker.example",
            "attacker.example:8420",
            "local",
            ".local",
            "other.local:8420",
            "k7m2q9xf.local.attacker.example",
            "k7m2q9xf.localhost.attacker.example",
            "proxy.example.test.attacker.example",
            "attacker.proxy.example.test",
            "pinned.example.test",
            "pinned.example.test:8444",
            "[2001:db8::6]:8420",
            "[2001:db8::5]x",
            "203.0.113.5:8420",
        ] {
            assert!(!names(bad), "{bad}");
        }
        assert!(!host_names_this_node("attacker.example", "", &[]));
    }

    /// Every address of this machine's interfaces names it, with or without the port.
    #[test]
    fn interface_addresses_name_this_node() {
        for ip in local_addresses() {
            let (bare, with_port) = match ip {
                IpAddr::V4(v4) => (v4.to_string(), format!("{v4}:8420")),
                IpAddr::V6(v6) => (format!("[{v6}]"), format!("[{v6}]:8420")),
            };
            assert!(host_names_this_node(&bare, "k7m2q9xf", &[]), "{bare}");
            assert!(
                host_names_this_node(&with_port, "k7m2q9xf", &[]),
                "{with_port}"
            );
        }
    }
}
