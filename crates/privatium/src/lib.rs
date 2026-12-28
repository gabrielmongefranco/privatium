// This file is part of Privatium
// crates/privatium/src/lib.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: The socket adapter (ADR 0003): a socket in, core::handle out. It holds no routing table, adds
//          no route and rewrites no path — every request goes to `Handler::handle` unchanged,
//          with the peer address attached so the core's auth layer can see it. It bounds the
//          connections it holds open and closes one that sends no request in time. A library
//          target beside the binary so tests can reach it.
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

pub mod connections;

pub mod adapter {
    //! The daemon's transport. `bind` opens all interfaces (spec/cli.md §2),
    //! with the port from config and no bind flag; `serve` runs both families.
    //!
    //! Every connection is accepted before anything about its sender is known, so the
    //! adapter bounds them itself ([`Limits`]): a count for this machine, one for the rest
    //! of the network and one for each address on it, and a time limit on sending a
    //! request. Without them anyone on the network could hold open every file the process
    //! may open, and the node would stop answering its owner too.

    use std::convert::Infallible;
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioIo, TokioTimer};
    use privatium_core::{Body, Handler, Peer, Request, Response};
    use tokio::net::TcpListener;

    pub use crate::connections::Limits;
    use crate::connections::{Held, Notices, Slots};

    /// Every IPv4 interface. Authorization belongs to the core (spec/protocol.md §8.4).
    pub const BIND_IP: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

    /// The required IPv4 listener and optional IPv6 listener, both on the same port.
    pub struct Listeners {
        ipv4: TcpListener,
        ipv6: Option<TcpListener>,
    }

    impl Listeners {
        /// The IPv4 bound address; returns a socket error if the address is unavailable.
        pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
            self.ipv4.local_addr()
        }
        /// The IPv6 address, or None when this platform could not bind IPv6.
        pub fn ipv6_addr(&self) -> std::io::Result<Option<SocketAddr>> {
            self.ipv6.as_ref().map(TcpListener::local_addr).transpose()
        }
    }

    /// Bind every interface. IPv4 failure is returned; IPv6 failure is reported while
    /// IPv4 remains available. Port 0 asks the OS for a free port, which tests use.
    pub async fn bind(port: u16) -> std::io::Result<Listeners> {
        let ipv4 = TcpListener::bind(SocketAddr::from((BIND_IP, port))).await?;
        let port = ipv4.local_addr()?.port();
        let ipv6 = (|| -> std::io::Result<TcpListener> {
            let socket = socket2::Socket::new(
                socket2::Domain::IPV6,
                socket2::Type::STREAM,
                Some(socket2::Protocol::TCP),
            )?;
            // A separate IPv4 listener avoids platform-dependent dual-stack defaults.
            socket.set_only_v6(true)?;
            socket.set_nonblocking(true)?;
            socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
            socket.listen(128)?;
            TcpListener::from_std(socket.into())
        })();
        let ipv6 = match ipv6 {
            Ok(listener) => Some(listener),
            Err(_) => {
                eprintln!("privatium: IPv6 could not bind; IPv4 remains available");
                None
            }
        };
        Ok(Listeners { ipv4, ipv6 })
    }

    /// Startup's default-route URL and the local browser URL (spec/cli.md §2).
    #[must_use]
    pub fn announce(addr: SocketAddr) -> String {
        let lan = SocketAddr::new(privatium_core::http::lan_address(), addr.port());
        format!(
            "privatium: listening on http://{lan}/\n\
             privatium: local browser at http://127.0.0.1:{}/\n",
            addr.port()
        )
    }

    /// Enumerate other interface URLs for verbose startup. Refuses an enumeration
    /// error rather than presenting an incomplete list as complete (spec/cli.md §2).
    pub fn other_urls(port: u16) -> std::io::Result<Vec<String>> {
        let primary = privatium_core::http::lan_address();
        let mut urls = std::collections::BTreeSet::new();
        for interface in if_addrs::get_if_addrs()? {
            let ip = interface.ip();
            if ip == primary || ip.is_loopback() || ip.is_unspecified() {
                continue;
            }
            let address = match ip {
                std::net::IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                    if let Some(index) = interface.index {
                        format!("[{ip}%25{index}]:{port}")
                    } else {
                        continue;
                    }
                }
                _ => SocketAddr::new(ip, port).to_string(),
            };
            urls.insert(format!("http://{address}/"));
        }
        Ok(urls.into_iter().collect())
    }

    /// Serve until the task is dropped, with the limits that fit this process's open-file
    /// limit ([`Limits::for_this_process`]).
    ///
    /// The whole adapter is [`serve_connection`]: take the connection's remote address, hand
    /// it to the core as a [`Peer`], call `handle`. No router, so there is nowhere for a
    /// route or a rewrite to hide. Bodies are `axum::body::Body` on both sides, which is the
    /// core's own type, so the "body conversion" ADR 0003 allows an adapter is a wrap of
    /// hyper's incoming body and nothing more.
    pub async fn serve(listeners: Listeners, handler: Arc<Handler>) -> std::io::Result<()> {
        serve_with(listeners, handler, Limits::for_this_process()).await
    }

    /// [`serve`] with the given limits, which tests make small.
    pub async fn serve_with(
        listeners: Listeners,
        handler: Arc<Handler>,
        limits: Limits,
    ) -> std::io::Result<()> {
        let slots = Slots::new(limits);
        let notices = Arc::new(Notices::default());
        if let Some(ipv6) = listeners.ipv6 {
            tokio::select! {
                result = serve_one(listeners.ipv4, handler.clone(), slots.clone(), notices.clone()) => result,
                result = serve_one(ipv6, handler, slots, notices) => result,
            }
        } else {
            serve_one(listeners.ipv4, handler, slots, notices).await
        }
    }

    /// How long the listener pauses after it fails to accept a connection. A process out
    /// of open files fails every accept at once until one closes, so retrying without a
    /// pause would spin.
    const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

    async fn serve_one(
        listener: TcpListener,
        handler: Arc<Handler>,
        slots: Arc<Slots>,
        notices: Arc<Notices>,
    ) -> std::io::Result<()> {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                // The peer gave up before the connection was accepted; nothing is wrong here.
                Err(error) if is_peer_error(&error) => continue,
                Err(error) => {
                    notices.accept_failed(&error);
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                    continue;
                }
            };
            let slot = match slots.take(peer.ip()) {
                Ok(slot) => slot,
                Err(refusal) => {
                    // Dropping the stream closes it before anything is read from it.
                    drop(stream);
                    notices.refused(refusal, slots.limits());
                    continue;
                }
            };
            let wait = slots.limits().request_wait;
            tokio::spawn(serve_connection(
                Held::new(stream, slot),
                peer,
                Arc::clone(&handler),
                wait,
            ));
        }
    }

    fn is_peer_error(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
        )
    }

    /// Serve one connection until it closes. hyper's timer closes a connection that takes
    /// longer than `request_wait` to send a request's headers, the first or the next.
    async fn serve_connection(
        held: Held,
        peer: SocketAddr,
        handler: Arc<Handler>,
        request_wait: Duration,
    ) {
        let service = service_fn(move |request: hyper::Request<Incoming>| {
            let handler = Arc::clone(&handler);
            async move {
                let mut request: Request = request.map(Body::new);
                request.extensions_mut().insert(Peer(peer));
                Ok::<Response, Infallible>(handler.handle(request).await)
            }
        });
        let mut builder = http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(request_wait);
        // A connection that ends in an error ended on the peer's side: it closed, reset, ran
        // out of time or sent something that is not HTTP. The core has answered every
        // request it received, so there is nothing to report.
        let _ = builder
            .serve_connection(TokioIo::new(held), service)
            .with_upgrades()
            .await;
    }
}
