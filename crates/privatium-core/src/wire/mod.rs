// This file is part of Privatium
// crates/privatium-core/src/wire/mod.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: core::handle(Request) -> Response (ADR 0003): the one entry point for application traffic.
//          Bodies are streams in both directions. The router is built from Node::mounts(); the
//          auth layer runs here so every adapter gets it; the §9.3 headers go on every
//          response on the way out. How the Node is shared is decided here too — one mutex,
//          taken on a blocking thread for the node work of a request and never held across an
//          await; a Lua handler runs on a blocking thread outside it.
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
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use axum::body::to_bytes;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
use axum::http::{Method, StatusCode};
use tower::{Layer as _, ServiceExt as _};

use crate::app::manifest::Chrome;
use crate::app::{Appended, LoadReport, Tier, Welcome};
use crate::config::Mode;
use crate::http::shell::{Context, Notice, NoticeKind};
use crate::http::{self, AuthLayer, Csrf, api, apps, assets, headers, shell, skills};
use crate::lua::{
    Host, LimitKind, LuaRequest, LuaResponse, NodeFacts, RequestCtx, Resolved, RunError,
    UiSettings, context_in,
};
use crate::{Error, Node};

pub mod channel;
mod data;
mod handoff;
mod owner;
pub mod router;

pub use data::{ApiSettings, ApiState, PING as STREAM_PING};
pub use router::{FRAMEWORK_PREFIXES, Route, Router, SettingsPage, url};

/// A request or response body: a boxed stream of byte frames, never a `Vec<u8>`
/// (`AGENTS.md`). This is `axum`'s body type, taken for its shape rather than for axum — a
/// wrapper over any `http_body::Body` — so an adapter with a stream of its own wraps it and
/// converts nothing.
pub type Body = axum::body::Body;

/// A request, as the `http` crate spells one, with a streaming body.
pub type Request = axum::http::Request<Body>;

/// A response, likewise.
pub type Response = axum::http::Response<Body>;

pub use crate::http::auth::{Device, Peer};

/// The node behind `handle`, and everything a request needs that the node itself does not
/// hold: the load report, the CSRF issuer, the auth layer, the origin to fall back on.
///
/// **How the node is shared.** `Node` is `Send` and not `Sync` — its SQLite connections and
/// its log writers are single-threaded things — so it lives behind one `Mutex`. A request
/// takes the lock for its synchronous part: resolving the route, the stat-based
/// `refresh_app`/`refresh`, the `_sys` reads and the HTML they render, and releases it
/// before anything is awaited, so file streaming for a Tier 2 app never holds it.
///
/// **Node work runs on blocking threads.** The lock is a blocking one, and what is done
/// under it reads and writes files and SQLite. Asynchronous code therefore reaches the
/// node through [`Handler::with_node`], or `blocking` when the work goes on after the
/// lock is released: the thread that waits for the lock and for the disk is one of the
/// runtime's blocking threads, and the threads that serve requests stay free. Such work
/// finishes once started, even when the request, socket or timer that asked for it has
/// gone, so whatever must happen together with a write is done in the same closure. A
/// read of the node's memory goes through `peek`, which takes the lock where it stands
/// only when the lock is free.
///
/// Every
/// `app_conn()` is taken and dropped inside one locked section, which is what keeps the
/// rule — never hold one across a privileged window — true without further machinery. An
/// actor would give the same serialization with a channel in between; the mutex is the
/// same guarantee with less to read, and `refresh_app`/`load_seed` need `&mut Node` anyway.
/// A settings page holds the lock for the milliseconds its reads take.
///
/// **A Lua handler runs outside the lock.** The lock is taken once before it — to refresh
/// the app, open its read-only connection and take the facts `pv.node()` reports — and
/// released; the VM then runs on a blocking thread with that connection, so a handler
/// that takes `lua.max_seconds` blocks neither the shell nor another app. Only
/// `pv.append`, `pv.batch` and `pv.setting` take the lock, for the milliseconds a batch
/// write and its incremental apply take. The connection is opened after the refresh and
/// closed when the run ends; no VM keeps one across requests, which keeps that same rule
/// without machinery. The data API (`api`) takes the same shape: a query runs on a
/// blocking thread with a connection taken under the lock, an append takes the lock for
/// the write, and a stream subscribes under the lock and is pumped by a task after it.
#[derive(Clone)]
pub struct Handler {
    node: Arc<Mutex<Node>>,
    report: Arc<LoadReport>,
    csrf: Arc<Csrf>,
    auth: AuthLayer,
    mode: Mode,
    /// `http://127.0.0.1:<port>` — what `App::csp().header_for` is rendered against when a
    /// request carries no usable `Host`, which an in-process adapter's may not.
    default_origin: String,
    /// The data API's per-device state: SQL rate buckets and open streams.
    api: ApiState,
    handoffs: handoff::Handoffs,
    /// The ID of each device the owner revokes, as it happens: every open channel
    /// listens and closes its own device's socket at once (`spec/data-dictionary.md
    /// §3.2`, "access denied immediately"), rather than at its next frame.
    revoked: tokio::sync::broadcast::Sender<String>,
    /// How long a `/ws` or `/ws/pair` peer may take over its handshake.
    timeouts: channel::ChannelTimeouts,
    /// The `/ws` sockets that have not finished the handshake, which are bounded.
    handshakes: channel::Handshakes,
    /// The one pairing operation this node runs at a time (`spec/protocol.md §7.5`).
    pairing: crate::pair::PairingSlot,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handler")
            .field("mode", &self.mode)
            .field("default_origin", &self.default_origin)
            .finish_non_exhaustive()
    }
}

impl Handler {
    /// Wrap a node whose apps are loaded, with what `load_apps` reported.
    #[must_use]
    pub fn new(node: Node, report: LoadReport) -> Self {
        let csrf = Csrf::new(node.identity());
        // The adapter's layer, not the embedder's: `handle`'s in-process callers carry no
        // peer, and the framework's own socket adapter always inserts one.
        let auth = AuthLayer::for_adapter(node.id().clone());
        let mode = node.config().node.mode;
        let default_origin = format!("http://{}:{}", Ipv4Addr::LOCALHOST, node.config().node.port);
        let pairing = node.pairing_slot.clone();
        Self {
            node: Arc::new(Mutex::new(node)),
            report: Arc::new(report),
            csrf: Arc::new(csrf),
            auth,
            mode,
            default_origin,
            api: ApiState::default(),
            handoffs: handoff::Handoffs::default(),
            revoked: tokio::sync::broadcast::channel(64).0,
            timeouts: channel::ChannelTimeouts::default(),
            handshakes: channel::Handshakes::default(),
            pairing,
        }
    }

    /// The handshake bounds of `/ws` and `/ws/pair` — to shorten them in a test, or for
    /// an embedder whose link is slower than a LAN.
    pub fn channel_timeouts_mut(&mut self) -> &mut channel::ChannelTimeouts {
        &mut self.timeouts
    }

    /// The shared node. Lock it briefly and never across an `await`; on a runtime thread
    /// use [`Handler::with_node`], which waits for the lock on a blocking thread.
    #[must_use]
    pub fn node(&self) -> &Arc<Mutex<Node>> {
        &self.node
    }

    /// The data API's state — to shorten the stream's keep-alive in a test, or for an
    /// embedder whose link drops idle connections sooner than 30 seconds.
    pub fn api_mut(&mut self) -> &mut ApiState {
        &mut self.api
    }

    /// What `load_apps` reported when this handler was built.
    #[must_use]
    pub fn report(&self) -> &LoadReport {
        &self.report
    }

    /// The CSRF issuer — for a test that needs a valid token, or a template helper.
    #[must_use]
    pub fn csrf(&self) -> &Csrf {
        &self.csrf
    }

    /// The origin `App::csp().header_for` is rendered against for `request`: its `Host`
    /// header when it names an authority, otherwise this node's loopback origin.
    ///
    /// The value goes into a header verbatim, so it is accepted only when it is a bare
    /// authority — no `;`, no spaces — and `http` is the only scheme this origin is served on.
    #[must_use]
    pub fn origin_of(&self, request: &Request) -> String {
        request
            .headers()
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .filter(|host| is_authority(host))
            .map_or_else(
                || self.default_origin.clone(),
                |host| format!("http://{host}"),
            )
    }

    /// `core::handle` (ADR 0003). Infallible: anything that goes wrong is a response.
    pub fn handle(
        &self,
        mut request: Request,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + '_>> {
        Box::pin(async move {
            if !self.classify(&mut request).await {
                let mut response = headers::text(
                    StatusCode::FORBIDDEN,
                    "403 Forbidden — this session is no longer authorized; pair again.\n",
                );
                headers::secure(&mut response, headers::CSP_DEFAULT);
                if self.isolated().await {
                    headers::isolate(&mut response);
                }
                return response;
            }
            let inner = tower::service_fn(|request: Request| async move {
                Ok::<Response, std::convert::Infallible>(self.dispatch(request).await)
            });
            let mut response = match self.auth.layer(inner).oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
            headers::secure(&mut response, headers::CSP_DEFAULT);
            if self.isolated().await {
                headers::isolate(&mut response);
            }
            response
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Node> {
        self.node.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `work` with the node locked, on a blocking thread, and wait for its result.
    ///
    /// This is how asynchronous code does node work that reads or writes a file or a
    /// database: the thread that waits for the lock, and then for the disk, is not one of
    /// the runtime's, so other requests keep being served meanwhile.
    ///
    /// `work` runs to its end even when the caller stops waiting: a caller that is
    /// dropped at this `await` (a timeout, a cancelled request, a closed socket) does not
    /// undo it and does not see its result. Anything that must happen together with the
    /// node work therefore belongs inside `work`, not after the `await`.
    ///
    /// A panic in `work` is raised again in the caller, and the node stays usable. The
    /// only other way the blocking task ends without a result is that the runtime is
    /// shutting down and never started it; the caller is then about to be dropped by the
    /// same shutdown, so this future stays pending and the node is left untouched.
    pub async fn with_node<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Node) -> T + Send + 'static,
    ) -> T {
        self.blocking(move |handler| work(&mut handler.lock()))
            .await
    }

    /// Run `work` on a blocking thread with a copy of this handler, and wait for its
    /// result. For work that takes the node lock, releases it, and goes on: writing a
    /// batch and then running the app's Lua callbacks, which must run without the lock.
    /// What [`Handler::with_node`] says about a dropped caller, a panic and a runtime that
    /// is shutting down is true here as well.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Handler) -> T + Send + 'static,
    ) -> T {
        let handler = self.clone();
        match tokio::task::spawn_blocking(move || work(&handler)).await {
            Ok(value) => value,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_cancelled) => std::future::pending().await,
            },
        }
    }

    /// Read the node without waiting for its lock on a runtime thread. `read` looks at
    /// the node's memory, or makes a few short queries of the `_sys` cache: a device's
    /// standing, which a channel checks for every frame, or the settings a route needs
    /// before it reads a body. It never writes, refreshes or reads a log file. When the lock
    /// is free it runs here, at once; when another thread holds the lock it runs on a
    /// blocking thread, as [`Handler::with_node`] does, so a long write elsewhere never
    /// stops this thread from serving other requests.
    pub(crate) async fn peek<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Node) -> T + Send + 'static,
    ) -> T {
        match self.node.try_lock() {
            Ok(node) => return read(&node),
            Err(TryLockError::Poisoned(poisoned)) => return read(&poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
        self.with_node(move |node| read(node)).await
    }

    /// Whether the request may go on, and what a stranger may read of it. A request with
    /// a session has the `_sys` files read first, on a blocking thread; any other is
    /// decided from the node's memory.
    async fn classify(&self, request: &mut Request) -> bool {
        use http::auth::{Public, Session};
        request.extensions_mut().remove::<Public>();
        request.extensions_mut().remove::<http::auth::Bootstrap>();
        request.extensions_mut().remove::<http::auth::UnknownHost>();
        let mode = self.mode;
        let path = request.uri().path().to_owned();
        if let Some(session) = request.extensions().get::<Session>().cloned() {
            return self
                .with_node(move |node| {
                    if node.refresh().is_err()
                        || session.node != *node.id()
                        || !channel::active(node, &session)
                    {
                        return false;
                    }
                    // A node session belongs to a peer copying logs, not to a person
                    // browsing: it reaches the sync routes and the two public facts, and
                    // answers 403 everywhere else (`spec/protocol.md §8.4`).
                    let route =
                        Router::new(mode, node.mounts().map(|(mount, app)| (mount, app.slug())))
                            .resolve(&path);
                    !session.is_node()
                        || matches!(
                            route,
                            Route::SyncHeads
                                | Route::SyncPull
                                | Route::SyncPush
                                | Route::Health
                                | Route::Manifest
                        )
                })
                .await;
        }
        let peer = request.extensions().get::<Peer>().map(|p| p.0).or_else(|| {
            request
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|p| p.0)
        });
        // This machine's own request — loopback, or the node's LAN address opened from
        // its own keyboard — is the owner's (spec/protocol.md §8.4); the layer holds it
        // to the Host rule below.
        if peer.is_none_or(|p| http::auth::is_this_machine(p.ip())) {
            return true;
        }
        // Another machine reaches the node only by a name the node answers to, so a page
        // whose own name an attacker pointed here (DNS rebinding) gets nothing, not even
        // the bootstrap set (`spec/protocol.md §8.4`). A request with no `Host` is refused.
        let host = request
            .headers()
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .map(str::to_owned);
        let named = match host {
            Some(host) => {
                // Copied out so the interface list is read without the node lock held.
                let (id, allowed) = self
                    .peek(|node| {
                        (
                            node.id().as_str().to_owned(),
                            node.config().node.allowed_hosts.clone(),
                        )
                    })
                    .await;
                http::auth::host_names_this_node(&host, &id, &allowed)
            }
            None => false,
        };
        if !named {
            request.extensions_mut().insert(http::auth::UnknownHost);
            return true;
        }
        if request.method() != Method::GET && request.method() != Method::HEAD {
            return true;
        }
        let html = request
            .headers()
            .get("accept")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',').any(|t| {
                    t.split(';')
                        .next()
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("text/html"))
                })
            });
        let cross_site = data::is_cross_site(request);
        let public = self
            .peek(move |node| {
                let route =
                    Router::new(mode, node.mounts().map(|(mount, app)| (mount, app.slug())))
                        .resolve(&path);
                match &route {
                    Route::SyncHeads | Route::SyncPull | Route::SyncPush => None,
                    Route::Ws
                    | Route::WsPair
                    | Route::Health
                    | Route::Manifest
                    | Route::Static { .. } => Some(Public::Asset),
                    // A link from another site to the data API gets no bootstrap page,
                    // whose channel would load the API address without that marking
                    // (`spec/data-api.md §2.1`).
                    Route::App { rest, .. }
                        if cross_site && (rest == "/api" || rest.starts_with("/api/")) =>
                    {
                        None
                    }
                    _ if html => Some(Public::Page),
                    Route::App { slug, rest, .. }
                        if rest != "/api" && !rest.starts_with("/api/") =>
                    {
                        node.app(slug)
                            .and_then(|app| match app.manifest().app.tier {
                                Tier::Web => Some(Public::Asset),
                                Tier::Lua if rest.starts_with("/static/") => Some(Public::Asset),
                                _ => None,
                            })
                    }
                    _ => None,
                }
            })
            .await;
        if let Some(public) = public {
            request.extensions_mut().insert(public);
        }
        true
    }

    fn solo(&self) -> bool {
        self.mode == Mode::Solo
    }

    /// Whether the solo app has `permissions.cross_origin_isolated`
    /// (`spec/app-contract.md §5.4`): then every response of the origin carries the two
    /// headers, the framework's own included, since the app owns the origin. Read from
    /// the node each time, because an `app.toml` edit is reloaded on the next request.
    async fn isolated(&self) -> bool {
        self.solo()
            && self
                .peek(|node| {
                    node.mounts().any(|(mount, app)| {
                        mount == "/" && app.manifest().permissions.cross_origin_isolated
                    })
                })
                .await
    }

    async fn dispatch(&self, request: Request) -> Response {
        if request
            .extensions()
            .get::<http::auth::Bootstrap>()
            .is_some()
        {
            let origin = self.origin_of(&request);
            let uri = request.uri().clone();
            let mode = self.mode;
            // The app's folder is read again before its content policy is taken from it.
            let answered = self
                .with_node(move |node| {
                    let route =
                        Router::new(mode, node.mounts().map(|(mount, app)| (mount, app.slug())))
                            .resolve(uri.path());
                    let name = api::display_name(node)
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| node.id().as_str().to_owned());
                    let mut response = http::pairing::bootstrap(&uri, node.id().as_str(), &name);
                    if let Route::App { slug, .. } = route {
                        if node.refresh_app(&slug).is_err() {
                            return Err(headers::text(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "Cannot load this app. Ask the owner to check its configuration.",
                            ));
                        }
                        if let Some(app) = node.app(&slug) {
                            headers::secure(&mut response, &app.csp().header_for(&origin));
                        }
                    }
                    Ok(response)
                })
                .await;
            let response = match answered {
                Ok(response) => response,
                Err(refusal) => return refusal,
            };
            return if request.method() == Method::HEAD {
                headers::strip_body(response)
            } else {
                response
            };
        }
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let head = method == Method::HEAD;
        let get = method == Method::GET || head;
        let owner = Self::is_owner(&request);

        let route = {
            let (mode, path) = (self.mode, path.clone());
            self.peek(move |node| {
                Router::new(mode, node.mounts().map(|(mount, app)| (mount, app.slug())))
                    .resolve(&path)
            })
            .await
        };

        let response = match route {
            Route::SyncHeads => return self.sync_heads(request).await,
            Route::SyncPull => return self.sync_pull(request).await,
            Route::SyncPush => return self.sync_push(request).await,
            Route::Ws | Route::WsPair => {
                return channel::upgrade(self.clone(), request, route == Route::WsPair).await;
            }
            Route::Launcher => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                self.blocking(move |handler| handler.render(owner, |cx| shell::launcher(cx, None)))
                    .await
            }
            Route::Settings(page) => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                self.blocking(move |handler| {
                    if page == SettingsPage::Apps {
                        handler.refresh_all_apps();
                    }
                    handler.render(owner, |cx| shell::settings(cx, page, None))
                })
                .await
            }
            Route::Seed { slug } => {
                if method != Method::POST {
                    return headers::method_not_allowed("POST");
                }
                return self.seed(&slug, &path, request).await;
            }
            Route::Welcome => {
                if method != Method::POST {
                    return headers::method_not_allowed("POST");
                }
                return self.welcome(&path, request).await;
            }
            Route::AppClear { slug } => {
                return self.app_clear(&slug, &path, request).await;
            }
            Route::SetAside { slug } => {
                return self.set_aside(&slug, &path, request).await;
            }
            Route::AppBackup { slug } => {
                return self.app_backup(&slug, request).await;
            }
            Route::NodeName => {
                return self
                    .owner_action(owner::OwnerAction::NodeName, &path, request)
                    .await;
            }
            Route::PairOpen => {
                return self
                    .owner_action(owner::OwnerAction::PairOpen, &path, request)
                    .await;
            }
            Route::PairClose => {
                return self
                    .owner_action(owner::OwnerAction::PairClose, &path, request)
                    .await;
            }
            Route::DeviceLabel { id } => {
                return self
                    .owner_action(owner::OwnerAction::DeviceLabel(id), &path, request)
                    .await;
            }
            Route::DeviceRevoke { id } => {
                return self
                    .owner_action(owner::OwnerAction::DeviceRevoke(id), &path, request)
                    .await;
            }
            Route::AdmitNode => {
                return self
                    .owner_action(owner::OwnerAction::AdmitNode, &path, request)
                    .await;
            }
            Route::Join => {
                return self
                    .owner_action(owner::OwnerAction::Join, &path, request)
                    .await;
            }
            Route::PairPage => return self.pairing_page(request).await,
            Route::PairApi => return self.pair_api(request).await,
            Route::JoinApi => return self.join_api(request).await,
            Route::Health => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                let node = self.lock();
                headers::with_body(StatusCode::OK, headers::JSON, api::health(&node))
            }
            Route::Manifest => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                let manifest = self
                    .with_node(|node| node.refresh().and_then(|_| api::manifest(node)))
                    .await;
                match manifest {
                    Ok(value) => headers::json(StatusCode::OK, &value),
                    Err(error) => self.failure(&error),
                }
            }
            Route::Skill { name } => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                match skills::skill(&name).zip(skills::etag(&name)) {
                    Some((text, etag)) => {
                        let mut response = if headers::matches_etag(request.headers(), etag) {
                            headers::with_body(
                                StatusCode::NOT_MODIFIED,
                                headers::MARKDOWN,
                                Body::empty(),
                            )
                        } else {
                            headers::with_body(StatusCode::OK, headers::MARKDOWN, text)
                        };
                        headers::cache_asset(&mut response, false, etag);
                        response
                    }
                    None => self.not_found(&path),
                }
            }
            Route::SkillBundle => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                let (Ok(bundle), Some(etag)) = (skills::bundle(), skills::bundle_etag()) else {
                    return headers::text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "This build of Privatium could not make the skills zip file. To save \
                         the skills as files instead, run `privatium skill export` on the \
                         computer that runs Privatium.",
                    );
                };
                let mut response = if headers::matches_etag(request.headers(), etag) {
                    headers::with_body(StatusCode::NOT_MODIFIED, headers::ZIP, Body::empty())
                } else {
                    headers::with_body(StatusCode::OK, headers::ZIP, bundle)
                };
                headers::cache_asset(&mut response, false, etag);
                response
            }
            Route::Static { rest } => {
                if !get {
                    return headers::method_not_allowed("GET, HEAD");
                }
                match assets::get(&rest) {
                    // A browser revalidating the fixed path gets 304 and no bytes; the
                    // content-addressed path is fresh for a day (`spec/protocol.md §9.3`).
                    Some(asset) => {
                        let mut response = if headers::matches_etag(request.headers(), asset.etag) {
                            headers::with_body(
                                StatusCode::NOT_MODIFIED,
                                asset.content_type,
                                Body::empty(),
                            )
                        } else {
                            headers::with_body(StatusCode::OK, asset.content_type, asset.bytes)
                        };
                        headers::cache_asset(&mut response, asset.addressed, asset.etag);
                        response
                    }
                    None => return self.solo_static(&rest, request).await,
                }
            }
            Route::Redirect { to } => headers::redirect(StatusCode::PERMANENT_REDIRECT, &to),
            Route::NotFound => self.not_found(&path),
            Route::App { slug, mount, rest } => {
                return self.app(&slug, &mount, &rest, request).await;
            }
        };

        if head {
            headers::strip_body(response)
        } else {
            response
        }
    }

    /// `/static/<rest>` the framework has no asset for. In solo mode the mounted Tier 1
    /// app's `static/` answers — `url('/static/animals.css')` has to reach the app's own
    /// stylesheet when the mount is `/` (`spec/protocol.md §9.1`); the framework's names
    /// still win, since they were tried first. Anywhere else it is a 404.
    async fn solo_static(&self, rest: &str, request: Request) -> Response {
        let path = request.uri().path().to_owned();
        if !self.solo() {
            return self.not_found(&path);
        }
        let origin = self.origin_of(&request);
        let plan = {
            let node = self.lock();
            node.mounts()
                .find(|(mount, app)| *mount == "/" && app.manifest().app.tier == Tier::Lua)
                .and_then(|(_, app)| {
                    app.dir()
                        .map(|dir| (dir.join("static"), app.csp().header_for(&origin)))
                })
        };
        match plan {
            Some((dir, csp)) if dir.is_dir() => {
                apps::serve_web(
                    dir,
                    "/static/",
                    &format!("/{rest}"),
                    request,
                    &csp,
                    true,
                    None,
                )
                .await
            }
            _ => self.not_found(&path),
        }
    }

    /// A route beneath an app's mount. The read path refreshes the app first — the
    /// `echo >>` reload of `apps/hello/README.md`, and the edit loop of `spec/cli.md §3`
    /// — then serves it by tier. An edit that did not load is the error page, with the
    /// traceback and the offending line, until the next edit does. `api/` is the
    /// framework's beneath every mount (`spec/protocol.md §9.1`) and is resolved before
    /// a Tier 1 route table or a Tier 2 `web/` is consulted (`data`).
    async fn app(&self, slug: &str, mount: &str, rest: &str, request: Request) -> Response {
        let origin = self.origin_of(&request);
        let path = request.uri().path().to_owned();
        // The auth layer gives every request it admits a device, except a stranger's
        // request for the bootstrap set (`spec/protocol.md §8.4`).
        let stranger = request.extensions().get::<Device>().is_none();
        let (app_slug, app_mount, app_rest) = (slug.to_owned(), mount.to_owned(), rest.to_owned());
        // One blocking thread reads the app's folder, decides what to serve, and then
        // runs the callbacks for batches received by sync, which need the lock released.
        let planned: Result<Plan, Box<Response>> = self
            .blocking(move |handler| {
                let plan = handler.plan(&app_slug, &app_mount, &app_rest, &origin, &path)?;
                handler.fire_pending_now(&app_slug);
                Ok(plan)
            })
            .await;
        let plan = match planned {
            Ok(plan) => plan,
            Err(response) => return *response,
        };
        // A stranger was let in on the tier the node held in memory, and the plan read
        // the app's folder again since. Only an app's `web/` and `static/` files are
        // public, so a stranger is held to the tier that is actually served.
        if stranger && !matches!(plan, Plan::Web { .. } | Plan::Static { .. }) {
            return headers::text(StatusCode::FORBIDDEN, http::auth::FORBIDDEN);
        }
        match plan {
            Plan::Api => self.data_api(slug, rest, request).await,
            Plan::Web {
                web_dir,
                csp,
                chrome,
            } => {
                apps::serve_web(
                    web_dir,
                    mount,
                    rest,
                    request,
                    &csp,
                    self.solo(),
                    chrome.as_ref(),
                )
                .await
            }
            Plan::Static { dir, csp } => {
                let base = format!("{mount}static/");
                let file = rest.strip_prefix("/static").unwrap_or("/");
                let file = if file.is_empty() { "/" } else { file };
                apps::serve_web(dir, &base, file, request, &csp, self.solo(), None).await
            }
            Plan::Done(response) => response,
            Plan::Lua(plan) => self.lua(slug, mount, rest, request, *plan).await,
        }
    }

    /// What `app` will serve, or the response that ends the request here. Takes the node
    /// lock and reads the app's folder, so it runs on a blocking thread; `path` is the
    /// request's whole path, for the page that says nothing is there.
    fn plan(
        &self,
        slug: &str,
        mount: &str,
        rest: &str,
        origin: &str,
        path: &str,
    ) -> Result<Plan, Box<Response>> {
        let is_api = rest == "/api" || rest.starts_with("/api/");
        let mut node = self.lock();
        if let Err(error) = node.refresh_app(slug) {
            if let Error::AppReloadFailed { reason, .. } = &error
                && let Some(app) = node.app(slug)
            {
                let at = app.dir().and_then(|dir| context_in(dir, reason));
                eprintln!("privatium: {slug}: not reloaded — {reason}");
                if let Some(at) = &at {
                    eprint!("{}", at.render_text());
                }
                return Err(Box::new(apps::lua_failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("{slug}: not reloaded — {reason}"),
                    at.as_ref(),
                    &app.csp().header_for(origin),
                    self.solo(),
                )));
            }
            return Err(Box::new(self.failure(&error)));
        }
        let Some(app) = node.app(slug) else {
            return Err(Box::new(self.not_found(path)));
        };
        // A mounted app has a folder; an embedder's (`Node::open_app`) has neither a
        // folder nor a mount, so this is never reached for one — said in the type.
        let Some(dir) = app.dir() else {
            return Err(Box::new(self.not_found(path)));
        };
        let csp = app.csp().header_for(origin);
        if is_api {
            return Ok(Plan::Api);
        }
        let plan = match app.manifest().app.tier {
            Tier::Web => {
                let chrome = match app.manifest().ui.chrome {
                    Chrome::None => None,
                    Chrome::Standard => {
                        let mut frame = shell::Frame::for_app(app.manifest(), mount, None);
                        frame.held = node.own_log_notice(slug);
                        let label = match api::display_name(&node) {
                            Ok(name) => name.unwrap_or_else(|| node.id().as_str().to_owned()),
                            Err(error) => return Err(Box::new(self.failure(&error))),
                        };
                        Some(shell::chrome_pieces(&frame, self.solo(), &label))
                    }
                };
                Plan::Web {
                    web_dir: dir.join("web"),
                    csp,
                    chrome,
                }
            }
            // `static/` beneath a Tier 1 mount is the app's directory of that name
            // (`spec/lua-api.md §2`), served as a Tier 2 app's `web/` is.
            Tier::Lua if rest == "/static" || rest.starts_with("/static/") => Plan::Static {
                dir: dir.join("static"),
                csp,
            },
            Tier::Lua => match app.lua_host() {
                Some(host) => {
                    let conn = match app.store().app_conn() {
                        Ok(conn) => conn,
                        Err(error) => {
                            return Err(Box::new(self.failure(&Error::Store(Box::new(error)))));
                        }
                    };
                    Plan::Lua(Box::new(LuaPlan {
                        host: Arc::clone(host),
                        frame: shell::Frame {
                            held: node.own_log_notice(slug),
                            ..shell::Frame::for_app(
                                app.manifest(),
                                mount,
                                app.dir().map(|dir| dir.join("static")).as_deref(),
                            )
                        },
                        node_label: match api::display_name(&node) {
                            Ok(name) => name.unwrap_or_else(|| node.id().as_str().to_owned()),
                            Err(error) => return Err(Box::new(self.failure(&error))),
                        },
                        csp,
                        conn,
                        facts: node_facts(&node, slug),
                        ui: ui_settings(&node),
                        csrf_token: self.csrf.token(mount),
                        max_body: ApiSettings::read(&node).max_body,
                    }))
                }
                None => Plan::Done(apps::no_handler(slug, &csp, self.solo())),
            },
            // A tier 3 entry is never mounted (`App::mount`), so the router never gets
            // here; if it ever did, nothing is served.
            Tier::Rust => return Err(Box::new(self.not_found(path))),
        };
        Ok(plan)
    }

    /// A Tier 1 route: resolve it against the app's route table, read the body — bounded,
    /// Tier 1 does not stream (`docs/plans/phase-1.md §8`, R6) — and run the handler on a
    /// blocking thread with the connection and facts taken under the lock.
    async fn lua(
        &self,
        slug: &str,
        mount: &str,
        rest: &str,
        request: Request,
        plan: LuaPlan,
    ) -> Response {
        let solo = self.solo();
        let method = request.method().clone();
        let (index, params) = match plan.host.resolve(method.as_str(), rest) {
            Resolved::Match { index, params } => (index, params),
            Resolved::MethodNotAllowed { allow } => {
                return apps::method_not_allowed_under(&allow, &plan.csp);
            }
            Resolved::NotFound => {
                return apps::not_found_under(&url(mount, rest), &plan.csp, solo);
            }
        };

        let declared = request
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        if declared.is_some_and(|length| length > http::FORM_LIMIT) {
            return apps::lua_failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                TOO_LARGE,
                None,
                &plan.csp,
                solo,
            );
        }
        let (parts, body) = request.into_parts();
        let body = match to_bytes(body, http::FORM_LIMIT).await {
            Ok(body) => body,
            Err(_) => {
                return apps::lua_failure(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    TOO_LARGE,
                    None,
                    &plan.csp,
                    solo,
                );
            }
        };
        let query = parts
            .uri
            .query()
            .map(|q| http::parse_form(q.as_bytes()))
            .unwrap_or_default();
        let content_type = parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let form = if content_type.starts_with("application/x-www-form-urlencoded")
            || (content_type.is_empty() && !body.is_empty())
        {
            http::parse_form(&body)
        } else {
            BTreeMap::new()
        };
        // `spec/lua-api.md §4.1`: every non-GET request beneath the mount carries the
        // mount's token — as the `_csrf` field `csrf()` emitted, or as the header the
        // page frame gives htmx — or it is refused before any handler runs.
        if method != Method::GET && method != Method::HEAD {
            let presented = form
                .get(http::csrf::FIELD)
                .cloned()
                .or_else(|| {
                    parts
                        .headers
                        .get(http::csrf::HEADER)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if !self.csrf.verify(mount, &presented) {
                return apps::lua_failure(
                    StatusCode::FORBIDDEN,
                    CSRF_REFUSED,
                    None,
                    &plan.csp,
                    solo,
                );
            }
        }
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        // A boosted request is htmx navigating, not asking for a fragment
        // (`spec/lua-api.md §3.1`).
        let is_htmx =
            parts.headers.contains_key("hx-request") && !parts.headers.contains_key("hx-boosted");
        let device = parts
            .extensions
            .get::<Device>()
            .map(|device| device.0.as_str().to_owned())
            .unwrap_or_else(|| plan.facts.id.clone());
        let lua_request = LuaRequest {
            method: method.as_str().to_owned(),
            path: rest.to_owned(),
            params,
            query,
            form,
            body: body.to_vec(),
            headers,
            device: device.clone(),
            is_htmx,
        };
        let route = format!(
            "{method} {}",
            plan.host
                .routes()
                .get(index)
                .map_or(rest, |route| route.pattern.as_str())
        );
        let ctx = RequestCtx {
            conn: plan.conn,
            node: Arc::clone(&self.node),
            facts: plan.facts,
            device,
            ui: plan.ui,
            csrf_token: plan.csrf_token.clone(),
            max_body: plan.max_body,
        };
        let host = Arc::clone(&plan.host);
        let mut frame = plan.frame;
        // The frame's asset hashes are read from disk on the same blocking thread as the
        // handler, and only when the answer is a view the frame will wrap.
        // A run stopped by a limit is audited on the same thread, so the row is written
        // whether or not the request is still waiting for its answer.
        let (auditor, audited_app, audited_route) = (self.clone(), slug.to_owned(), route.clone());
        let outcome = tokio::task::spawn_blocking(move || {
            let answer = host.run(index, lua_request, ctx);
            if let Err(RunError::Limit { kind, detail }) = &answer {
                auditor.audit_limit(&audited_app, &audited_route, *kind, detail);
            }
            if matches!(
                answer,
                Ok(LuaResponse::View {
                    complete: false,
                    ..
                })
            ) {
                frame.hash_assets();
            }
            (answer, frame)
        })
        .await;

        let response = match outcome {
            Ok((Ok(answer), frame)) => apps::lua_response(
                answer,
                &frame,
                &plan.csrf_token,
                &plan.node_label,
                &plan.csp,
                solo,
            ),
            Ok((Err(RunError::Limit { kind, .. }), _)) => apps::lua_failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!(
                    "{slug}: {route}: the {kind} limit was exceeded (spec/lua-api.md §5). \
                         The request was abandoned; the node and the next request are \
                         unaffected."
                ),
                None,
                &plan.csp,
                solo,
            ),
            // The browser and the terminal see the same thing: the traceback, and the
            // offending line with its neighbours (`spec/cli.md §3`).
            Ok((Err(RunError::Lua { message, at }), _)) => {
                eprintln!("privatium: {slug}: {route}: {message}");
                if let Some(at) = &at {
                    eprint!("{}", at.render_text());
                }
                apps::lua_failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("{slug}: {route}: {message}"),
                    at.as_ref(),
                    &plan.csp,
                    solo,
                )
            }
            Ok((Err(error), _)) => {
                eprintln!("privatium: {slug}: {route}: {error}");
                apps::lua_failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("{slug}: {route}: {error}"),
                    None,
                    &plan.csp,
                    solo,
                )
            }
            Err(join) => {
                eprintln!("privatium: {slug}: {route}: the handler's thread panicked: {join}");
                apps::lua_failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("{slug}: {route}: the handler's thread panicked: {join}"),
                    None,
                    &plan.csp,
                    solo,
                )
            }
        };
        if method == Method::HEAD {
            headers::strip_body(response)
        } else {
            response
        }
    }

    /// Write the `lua.limit_exceeded` audit row for a run of `route` that a `[lua]` limit
    /// stopped, and say so on standard error. Takes the node lock for the write, so it
    /// runs on a blocking thread.
    fn audit_limit(&self, slug: &str, route: &str, kind: LimitKind, detail: &str) {
        let audit = serde_json::json!({
            "app": slug,
            "route": route,
            "limit": kind.as_str(),
            "detail": detail,
        })
        .to_string();
        if let Err(error) = self.lock().audit_lua_limit(slug, &audit) {
            eprintln!("privatium: {slug}: could not write lua.limit_exceeded: {error}");
        }
        eprintln!("privatium: {slug}: {route}: {kind} limit exceeded: {detail}");
    }

    /// Fire a Tier 1 app's `pv.on('append')` handlers for a batch written outside a
    /// handler — the seed. A failing handler is the app's bug and is logged, not the
    /// owner's act undone: the batch is already durable.
    ///
    /// Runs on a blocking thread, and on the thread that wrote the batch where there is
    /// one, so the handlers run even when the request that wrote it is no longer waiting.
    /// The node lock is taken to prepare the run and released before any Lua runs, since
    /// a handler may append in turn.
    pub(crate) fn fire_append_now(&self, slug: &str, appended: &Appended, device: Option<String>) {
        let (host, ctx) = {
            let node = self.lock();
            let Some(app) = node.app(slug) else {
                return;
            };
            let Some(host) = app.lua_host() else {
                return;
            };
            let conn = match app.store().app_conn() {
                Ok(conn) => conn,
                Err(error) => {
                    eprintln!("privatium: {slug}: pv.on('append') not fired: {error}");
                    return;
                }
            };
            let facts = node_facts(&node, slug);
            let mount = app
                .mount()
                .map_or_else(|| format!("/a/{slug}/"), str::to_owned);
            let ctx = RequestCtx {
                conn,
                node: Arc::clone(&self.node),
                device: device.unwrap_or_else(|| facts.id.clone()),
                facts,
                ui: ui_settings(&node),
                csrf_token: self.csrf.token(&mount),
                max_body: ApiSettings::read(&node).max_body,
            };
            (Arc::clone(host), ctx)
        };
        // A panic in a handler ends that handler alone: the caller has more batches to
        // deliver and an answer to give for a write that is already durable.
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.fire(appended, ctx)));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(RunError::Limit { kind, detail })) => {
                self.audit_limit(slug, "pv.on('append')", kind, &detail);
            }
            Ok(Err(error)) => eprintln!("privatium: {slug}: pv.on('append'): {error}"),
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                eprintln!("privatium: {slug}: pv.on('append'): thread panicked: {message}");
            }
        }
    }

    /// Deliver received `pv.on('append')` callbacks for `slug`, with the origin device,
    /// on a blocking thread. Callback failures follow the normal Lua audit path.
    pub async fn fire_pending(&self, slug: &str) {
        let slug = slug.to_owned();
        self.blocking(move |handler| handler.fire_pending_now(&slug))
            .await;
    }

    /// [`Handler::fire_pending`] for a caller already on a blocking thread. Takes the
    /// pending batches under the node lock and releases it before running Lua; callbacks
    /// may append.
    pub(crate) fn fire_pending_now(&self, slug: &str) {
        let pending = self.lock().take_unfired(slug);
        for (appended, origin) in pending {
            self.fire_append_now(slug, &appended, Some(origin));
        }
    }

    /// Drain synchronized logs for every loaded app, then run Lua callbacks outside
    /// the node lock, all on one blocking thread. Returns storage failures without
    /// exposing received row contents.
    pub async fn drain_sync(&self) -> crate::Result<()> {
        self.blocking(Handler::drain_sync_now).await
    }

    /// [`Handler::drain_sync`] for a caller already on a blocking thread.
    ///
    /// Each app is brought up to date on its own, and every app's callbacks run, so one
    /// app that cannot be refreshed holds back none of the others. The first such
    /// failure is returned once all of them were tried. An edit that did not load is not
    /// a failure here: the received lines are already on disk, and the reason is
    /// recorded in `sys_app.last_error` and shown when the owner opens that app.
    pub fn drain_sync_now(&self) -> crate::Result<()> {
        let (slugs, failure) = {
            let mut node = self.lock();
            node.refresh()?;
            let slugs = node
                .apps()
                .map(|app| app.slug().to_owned())
                .collect::<Vec<_>>();
            let mut failure = None;
            for slug in &slugs {
                match node.refresh_app(slug) {
                    Ok(_) | Err(crate::Error::AppReloadFailed { .. }) => {}
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
            (slugs, failure)
        };
        for slug in slugs {
            self.fire_pending_now(&slug);
        }
        failure.map_or(Ok(()), Err)
    }

    /// `POST /settings/apps/<slug>/seed`: the owner's explicit act
    /// (`spec/app-contract.md §9`), behind `csrf()` — the launcher's offer of example
    /// records. The owner alone: a session is refused whatever its token, since the
    /// records reach every paired device. On success the owner lands on the app, where the
    /// records now are; a refusal shows the launcher again with the reason.
    async fn seed(&self, slug: &str, path: &str, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, owner::OWNER_ONLY);
        }
        let device = request
            .extensions()
            .get::<Device>()
            .map(|device| device.0.as_str().to_owned());
        if let Err(refusal) = self.form_with_token(path, request).await {
            return refusal;
        }

        // The seed and the callbacks it sets off run on one blocking thread, so both
        // happen even when the browser stops waiting for the answer.
        let slug = slug.to_owned();
        self.blocking(move |handler| {
            let outcome = {
                let mut node = handler.lock();
                node.load_seed(&slug).map(|seeded| {
                    let target = node
                        .app(&slug)
                        .and_then(crate::App::mount)
                        .map_or_else(|| "/".to_owned(), |mount| router::url(mount, ""));
                    (seeded, target)
                })
            };
            match outcome {
                Ok((seeded, target)) => {
                    let mut response = headers::redirect(StatusCode::SEE_OTHER, &target);
                    // htmx follows `HX-Redirect` client-side; a plain form follows
                    // `Location`.
                    if let Ok(value) = axum::http::HeaderValue::from_str(&target) {
                        response.headers_mut().insert("hx-redirect", value);
                    }
                    // The seed is this node's own append, so a Tier 1 app's
                    // `pv.on('append')` sees it (`spec/lua-api.md §3.4`) — after the lock
                    // is released, since a handler may append in turn.
                    if let Some(appended) = seeded.appended.filter(|a| !a.events.is_empty()) {
                        handler.fire_append_now(&slug, &appended, device);
                    }
                    response
                }
                Err(error) => {
                    let status = match error {
                        Error::SeedRefused { .. } => StatusCode::CONFLICT,
                        Error::AppNotLoaded { .. } | Error::NoSeed { .. } => StatusCode::NOT_FOUND,
                        _ => StatusCode::INTERNAL_SERVER_ERROR,
                    };
                    let notice = Notice {
                        kind: NoticeKind::Warn,
                        text: error.to_string(),
                    };
                    handler.launcher_with(status, &notice)
                }
            }
        })
        .await
    }

    /// `POST /settings/welcome`: the owner's answer to the first-start question
    /// (`spec/app-contract.md §9`), behind `csrf()`. `answer=first` loads the seed of every
    /// app that ships one and holds no record, then returns to the launcher; a seed that
    /// fails is named there. `answer=adding` loads nothing and goes to the form that joins
    /// another node's cluster. A question already settled — answered, or this node joined
    /// a cluster — loads nothing whatever the answer. The owner alone: a session is
    /// refused whatever its token, since the question is about this computer.
    async fn welcome(&self, path: &str, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, owner::OWNER_ONLY);
        }
        let device = request
            .extensions()
            .get::<Device>()
            .map(|device| device.0.as_str().to_owned());
        let form = match self.form_with_token(path, request).await {
            Ok(form) => form,
            Err(refusal) => return refusal,
        };
        let answer = match form.get("answer").map(String::as_str) {
            Some("first") => Welcome::FirstComputer,
            Some("adding") => Welcome::AddingComputer,
            _ => return headers::text(StatusCode::BAD_REQUEST, WELCOME_SHAPE),
        };

        // The answer, the seeds and the callbacks they set off run on one blocking
        // thread, so all of them happen even when the browser stops waiting.
        self.blocking(move |handler| {
            let (welcomed, failures) = {
                let mut node = handler.lock();
                let welcomed = match node.answer_welcome(answer) {
                    Ok(welcomed) => welcomed,
                    Err(error) => return handler.failure(&error),
                };
                // Named by title, as the launcher names the app.
                let failures: Vec<String> = welcomed
                    .failed
                    .iter()
                    .map(|failure| {
                        let title = node
                            .app(&failure.slug)
                            .map_or(failure.slug.as_str(), |app| {
                                app.manifest().app.title.as_str()
                            });
                        format!(
                            "Example records could not be added to {title}: {}. The app works \
                             without them.",
                            failure.reason
                        )
                    })
                    .collect();
                (welcomed, failures)
            };
            // Each seed is this node's own append, as for the launcher's offer.
            for seeded in welcomed.seeded {
                if let Some(appended) = seeded.appended.filter(|a| !a.events.is_empty()) {
                    handler.fire_append_now(&seeded.slug, &appended, device.clone());
                }
            }
            if !failures.is_empty() {
                let notice = Notice {
                    kind: NoticeKind::Warn,
                    text: failures.join(" "),
                };
                return handler.launcher_with(StatusCode::OK, &notice);
            }
            match answer {
                Welcome::FirstComputer => headers::redirect(StatusCode::SEE_OTHER, "/"),
                Welcome::AddingComputer => headers::redirect(
                    StatusCode::SEE_OTHER,
                    &format!("{}#join", SettingsPage::Node.path()),
                ),
            }
        })
        .await
    }

    /// The launcher with `notice` at its top, as the answer to a form posted from it. Only
    /// the owner may post those forms, so the page is the owner's. Takes the node lock and
    /// reads `_sys`, so it runs on a blocking thread.
    fn launcher_with(&self, status: StatusCode, notice: &Notice) -> Response {
        let page = {
            let node = self.lock();
            let cx = Context {
                node: &node,
                report: &self.report,
                csrf: &self.csrf,
                owner: true,
            };
            shell::launcher(&cx, Some(notice))
        };
        match page {
            Ok(html) => headers::html(status, html),
            Err(error) => self.failure(&error),
        }
    }

    /// Render a shell page under the lock, after refreshing `_sys` (per request: the read
    /// path notices a `_sys` log that grew behind it). Runs on a blocking thread.
    fn render(
        &self,
        owner: bool,
        page: impl FnOnce(&Context<'_>) -> crate::Result<String>,
    ) -> Response {
        let mut node = self.lock();
        if let Err(error) = node.refresh() {
            return self.failure(&error);
        }
        let cx = Context {
            node: &node,
            report: &self.report,
            csrf: &self.csrf,
            owner,
        };
        match page(&cx) {
            Ok(html) => headers::html(StatusCode::OK, html),
            Err(error) => self.failure(&error),
        }
    }

    /// The apps page shows each app's tables, so each loaded app is refreshed first. A
    /// refresh that fails is not fatal to the page; the app's row will say what it can.
    /// Runs on a blocking thread.
    fn refresh_all_apps(&self) {
        let mut node = self.lock();
        let slugs: Vec<String> = node.apps().map(|app| app.slug().to_owned()).collect();
        for slug in slugs {
            let _ = node.refresh_app(&slug);
        }
    }

    fn not_found(&self, path: &str) -> Response {
        headers::html(StatusCode::NOT_FOUND, shell::not_found(path, self.solo()))
    }

    fn failure(&self, error: &Error) -> Response {
        let status = match error {
            Error::AppNotLoaded { .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        headers::html(
            status,
            shell::error(status, &error.to_string(), self.solo()),
        )
    }
}

/// What `app` decided under the lock, to be served after it.
enum Plan {
    /// The data API beneath the mount, either tier (`api`).
    Api,
    /// Tier 2: stream `web/`; an HTML document receives `chrome` when the manifest did not
    /// decline it (`spec/app-contract.md §5`).
    Web {
        web_dir: PathBuf,
        csp: String,
        chrome: Option<shell::ChromePieces>,
    },
    /// Tier 1: stream the app's `static/`.
    Static { dir: PathBuf, csp: String },
    /// Tier 1: run a handler. Boxed: the plan carries a connection, the node facts and
    /// three strings, many times the size of the other variants.
    Lua(Box<LuaPlan>),
    /// Already answered.
    Done(Response),
}

/// Everything a Tier 1 request takes from under the lock.
struct LuaPlan {
    host: Arc<Host>,
    /// What the page frame carries for this app: title, menu items, declared assets.
    frame: shell::Frame,
    node_label: String,
    csp: String,
    conn: rusqlite::Connection,
    facts: NodeFacts,
    ui: UiSettings,
    /// The mount's token: what `csrf()` emits and the frame hands htmx.
    csrf_token: String,
    /// `api.max_body`: the most bytes one append may write.
    max_body: usize,
}

/// The 413 a Tier 1 request gets for a body past `http::FORM_LIMIT`.
const TOO_LARGE: &str = "413 Payload Too Large: a Tier 1 request body is at most 64 KiB — \
                         Tier 1 does not stream (docs/plans/phase-1.md §8, R6)";

/// The 400 a first-start answer gets when it is neither of the launcher's two buttons.
const WELCOME_SHAPE: &str = "400 Bad Request: the answer is first or adding, the value of one of \
                             the two buttons on the launcher; reload it and choose again\n";

/// The 403 a non-GET Tier 1 request gets without the mount's token.
const CSRF_REFUSED: &str = "403 Forbidden: the request carries no valid token — a form needs \
                            <?= csrf() ?>, a request without a form the X-CSRF-Token header; \
                            a token from before the node restarted is stale, so reload the \
                            page and try again (spec/lua-api.md §4.1)";

/// What `pv.node()` reports, taken while the lock is held.
fn node_facts(node: &Node, slug: &str) -> NodeFacts {
    let id = node.id().as_str().to_owned();
    let name = api::display_name(node)
        .ok()
        .flatten()
        .unwrap_or_else(|| id.clone());
    NodeFacts {
        id,
        name,
        solo: node.config().node.mode == Mode::Solo,
        peers: node.paired_node_count().unwrap_or(0),
        restore_tier: node.restore_tier(slug).map(|tier| tier.as_u8()),
    }
}

/// The `ui.*` settings `fmt.*` reads, taken while the lock is held.
fn ui_settings(node: &Node) -> UiSettings {
    let read = |key: &str| {
        node.setting_value(key)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<String>(&text).ok())
    };
    let mut ui = UiSettings::default();
    if let Some(locale) = read("ui.locale") {
        ui.locale = locale;
    }
    if let Some(format) = read("ui.date_format") {
        ui.date_format = format;
    }
    ui
}

/// `host[:port]` and nothing else: letters, digits, `.`, `-`, `:`, and brackets for IPv6.
/// What may follow `http://` in a CSP `host-source`.
pub(crate) fn is_authority(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn authorities() {
        assert!(is_authority("127.0.0.1:8420"));
        assert!(is_authority("localhost"));
        assert!(is_authority("[::1]:8420"));
        assert!(!is_authority("a; script-src *"));
        assert!(!is_authority("host/path"));
        assert!(!is_authority(""));
    }

    /// The whole sharing story rests on this: a `Mutex<Node>` is `Sync` only if `Node` is
    /// `Send`.
    #[test]
    fn the_node_can_be_shared_across_threads() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<Node>();
        assert_sync::<Handler>();
    }

    fn handler(root: &tempfile::TempDir) -> Handler {
        Handler::new(Node::open(root.path()).unwrap(), LoadReport::default())
    }

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The longest a test waits for something that should happen at once.
    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// The owner's browser can stop waiting for the answer to a revocation at any
    /// moment. The revocation and the notice that closes the device's open channel are
    /// one piece of work, so a request dropped as soon as that work starts still
    /// delivers the notice.
    #[test]
    fn a_revocation_whose_request_is_dropped_still_tells_the_open_channels() {
        const DEVICE: &str = "b3nn8t2q";
        let root = tempfile::tempdir().unwrap();
        let handler = handler(&root);
        {
            let mut node = handler.lock();
            node.sys_log_mut()
                .put(
                    crate::sys::DEVICE,
                    DEVICE,
                    &serde_json::json!({
                        "label": "Synthetic tablet",
                        "kind": "browser",
                        "replica": false,
                        "ed25519_pub": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                        "x25519_pub": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                        "paired_at": "2026-09-06T10:00:00.000Z",
                        "paired_via": "lan",
                    }),
                )
                .unwrap();
            node.refresh().unwrap();
        }
        let mut notices = handler.revoked.subscribe();
        let path = format!("/settings/devices/{DEVICE}/revoke");
        let request = axum::http::Request::builder()
            .method(Method::POST)
            .uri(&path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={}", handler.csrf().token(&path))))
            .unwrap();
        let notice = current_thread().block_on(async {
            let mut answer = Box::pin(handler.handle(request));
            let waiting = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(answer.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(waiting, "the revocation runs on a blocking thread");
            drop(answer);
            tokio::time::timeout(BOUND, notices.recv()).await
        });
        assert_eq!(notice.unwrap().unwrap(), DEVICE);
        let revoked: bool = handler
            .lock()
            .store()
            .conn()
            .query_row(
                "SELECT revoked_at IS NOT NULL FROM sys_device WHERE id = ?",
                [DEVICE],
                |row| row.get(0),
            )
            .unwrap();
        assert!(revoked);
    }

    /// A runtime with a single thread keeps running other tasks while a request waits
    /// for the node lock, which another thread holds for as long as it likes.
    #[test]
    fn a_request_waiting_for_the_node_lock_does_not_stop_other_tasks() {
        use std::sync::mpsc;
        let root = tempfile::tempdir().unwrap();
        let handler = handler(&root);
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (other_done_tx, other_done_rx) = mpsc::channel::<()>();
        let node = Arc::clone(handler.node());
        // Holds the lock until the unrelated task says it finished, or the bound passes.
        let holder = std::thread::spawn(move || {
            let guard = node.lock().unwrap();
            held_tx.send(()).unwrap();
            let finished_while_held = other_done_rx.recv_timeout(BOUND).is_ok();
            drop(guard);
            finished_while_held
        });
        held_rx.recv_timeout(BOUND).unwrap();

        let runtime = current_thread();
        let status = runtime.block_on(async {
            let serving = handler.clone();
            let request = tokio::spawn(async move {
                let request = axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap();
                serving.handle(request).await.status()
            });
            // Scheduled after the request, so it runs only if the request yields.
            let other = tokio::spawn(async move {
                tokio::task::yield_now().await;
                let _ = other_done_tx.send(());
            });
            other.await.unwrap();
            request.await.unwrap()
        });
        assert!(
            holder.join().unwrap(),
            "the unrelated task did not finish while the node lock was held"
        );
        assert_eq!(status, StatusCode::OK);
    }

    /// The data API's reads of the node and a sync push's first look at it query the
    /// `_sys` cache for the API settings. Each hands that read to a blocking thread when
    /// another thread holds the node lock, so a runtime with a single thread keeps
    /// running other tasks meanwhile, and the answer is the one given with the lock free.
    #[test]
    fn a_data_api_read_waiting_for_the_node_lock_does_not_stop_other_tasks() {
        use crate::NodeId;
        use crate::http::auth::{Session, SessionKind};
        use std::sync::mpsc;
        type Answer = std::pin::Pin<Box<dyn Future<Output = Response> + Send>>;
        let root = tempfile::tempdir().unwrap();
        let handler = handler(&root);
        let id = handler.lock().id().clone();
        type Route = fn(Handler, NodeId) -> Answer;
        let routes: [(&str, Route); 4] = [
            ("GET /api/events", |handler, _| {
                Box::pin(async move {
                    let request = axum::http::Request::builder()
                        .uri("/api/events")
                        .body(Body::empty())
                        .unwrap();
                    handler.data_api("notes", "/api/events", request).await
                })
            }),
            ("POST /api/events", |handler, _| {
                Box::pin(async move {
                    let request = axum::http::Request::builder()
                        .method(Method::POST)
                        .uri("/api/events")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"events":[]}"#))
                        .unwrap();
                    handler.data_api("notes", "/api/events", request).await
                })
            }),
            ("GET /api/node", |handler, _| {
                Box::pin(async move {
                    let request = axum::http::Request::builder()
                        .uri("/api/node")
                        .body(Body::empty())
                        .unwrap();
                    handler.data_api("notes", "/api/node", request).await
                })
            }),
            ("POST /sync/push", |handler, id| {
                Box::pin(async move {
                    let mut request = axum::http::Request::builder()
                        .method(Method::POST)
                        .uri(format!("/sync/push?app=notes&dev={id}"))
                        .body(Body::empty())
                        .unwrap();
                    request.extensions_mut().insert(Session {
                        device: id.clone(),
                        node: id,
                        x25519: String::new(),
                        kind: SessionKind::Node,
                    });
                    handler.sync_push(request).await
                })
            }),
        ];
        let runtime = current_thread();
        for (name, route) in routes {
            let free = runtime
                .block_on(route(handler.clone(), id.clone()))
                .status();
            let (held_tx, held_rx) = mpsc::channel::<()>();
            let (other_done_tx, other_done_rx) = mpsc::channel::<()>();
            let node = Arc::clone(handler.node());
            // Holds the lock until the unrelated task says it finished, or the bound passes.
            let holder = std::thread::spawn(move || {
                let guard = node.lock().unwrap();
                held_tx.send(()).unwrap();
                let finished_while_held = other_done_rx.recv_timeout(BOUND).is_ok();
                drop(guard);
                finished_while_held
            });
            held_rx.recv_timeout(BOUND).unwrap();
            let status = runtime.block_on(async {
                let request = tokio::spawn(route(handler.clone(), id.clone()));
                // Scheduled after the request, so it runs only if the request yields.
                let other = tokio::spawn(async move {
                    tokio::task::yield_now().await;
                    let _ = other_done_tx.send(());
                });
                other.await.unwrap();
                request.await.unwrap().status()
            });
            assert!(
                holder.join().unwrap(),
                "{name}: the unrelated task did not finish while the node lock was held"
            );
            assert_eq!(status, free, "{name}");
        }
    }

    /// A panic inside the node work reaches the caller, and the node answers afterward:
    /// the poisoned lock is taken over, not left closed.
    #[test]
    fn a_panic_in_node_work_reaches_the_caller_and_the_node_stays_usable() {
        let root = tempfile::tempdir().unwrap();
        let handler = handler(&root);
        let id = handler.lock().id().clone();
        let runtime = current_thread();
        runtime.block_on(async {
            let failing = handler.clone();
            let task = tokio::spawn(async move {
                failing
                    .with_node(|_| -> () { panic!("synthetic failure in node work") })
                    .await;
            });
            let error = task.await.unwrap_err();
            let panic = error.into_panic();
            assert_eq!(
                panic.downcast_ref::<&str>().copied(),
                Some("synthetic failure in node work")
            );
            assert!(handler.node().is_poisoned());
            assert_eq!(handler.with_node(|node| node.id().clone()).await, id);
            assert_eq!(handler.peek(|node| node.id().clone()).await, id);
            let request = axum::http::Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap();
            assert_eq!(handler.handle(request).await.status(), StatusCode::OK);
        });
    }

    /// Node work started through `with_node` finishes even when the caller is dropped
    /// while it runs, and a read of memory does not wait on the calling thread when the
    /// lock is held elsewhere.
    #[test]
    fn node_work_finishes_after_its_caller_is_dropped() {
        use std::sync::mpsc;
        let root = tempfile::tempdir().unwrap();
        let handler = handler(&root);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let runtime = current_thread();
        runtime.block_on(async {
            let working = handler.clone();
            let task = tokio::spawn(async move {
                working
                    .with_node(move |_| {
                        started_tx.send(()).unwrap();
                        go_rx.recv_timeout(BOUND).unwrap();
                        done_tx.send(()).unwrap();
                    })
                    .await;
            });
            tokio::task::yield_now().await;
            started_rx.recv_timeout(BOUND).unwrap();
            // The lock is held by the work: a read of memory is handed to a blocking
            // thread, so this thread goes on to drop the caller and release the work.
            let reading = handler.clone();
            let read = tokio::spawn(async move { reading.peek(|node| node.id().clone()).await });
            tokio::task::yield_now().await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            go_tx.send(()).unwrap();
            read.await.unwrap();
        });
        done_rx.recv_timeout(BOUND).unwrap();
    }

    /// A paired device reads the apps page but cannot download a backup, so the page
    /// does not offer it the button or the note about the file. A session that asks for
    /// the file by its address is still refused.
    #[test]
    fn a_paired_device_is_not_offered_backup_data_and_cannot_download_it() {
        use crate::app::AppRoot;
        use crate::http::auth::{Session, SessionKind};
        const LINK: &str = "/settings/apps/notes/backup.zip";
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(root.path()).unwrap();
        let apps = node.paths().apps_dir();
        std::fs::create_dir_all(apps.join("notes")).unwrap();
        std::fs::write(
            apps.join("notes").join("app.toml"),
            "[app]\nslug = \"notes\"\ntitle = \"Notes\"\nversion = \"1.0.0\"\napi = 1\ntier = \"lua\"\n",
        )
        .unwrap();
        std::fs::write(apps.join("notes").join("app.lua"), "").unwrap();
        let report = node.load_apps(&[AppRoot::local(apps)]).unwrap();
        assert!(node.app("notes").is_some(), "the app loaded");
        assert!(node.paths().data_dir().join("notes").is_dir());
        let id = node.id().clone();
        let handler = Handler::new(node, report);

        let ask = |path: &str, paired: bool| {
            let mut request = axum::http::Request::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap();
            if paired {
                request.extensions_mut().insert(Session {
                    device: id.clone(),
                    node: id.clone(),
                    x25519: String::new(),
                    kind: SessionKind::Device,
                });
            }
            request
        };
        current_thread().block_on(async {
            let text = |response: Response| async move {
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                String::from_utf8_lossy(&bytes).into_owned()
            };

            let owner = handler.dispatch(ask("/settings/apps", false)).await;
            assert_eq!(owner.status(), StatusCode::OK);
            let owner = text(owner).await;
            assert!(owner.contains(LINK), "{owner}");
            assert!(owner.contains("id=\"backup-note-notes\""), "{owner}");

            let paired = handler.dispatch(ask("/settings/apps", true)).await;
            assert_eq!(paired.status(), StatusCode::OK);
            let paired = text(paired).await;
            assert!(paired.contains("id=\"app-notes\""), "{paired}");
            assert!(!paired.contains("backup.zip"), "{paired}");
            assert!(!paired.contains("backup-note-notes"), "{paired}");
            assert!(!paired.contains("Backup data"), "{paired}");

            let refused = handler.dispatch(ask(LINK, true)).await;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            let allowed = handler.dispatch(ask(LINK, false)).await;
            assert_eq!(allowed.status(), StatusCode::OK);
        });
    }

    /// Setting aside the incomplete line at the end of a log is the owner's act: a paired
    /// device is told the app saves nothing new but gets no button, and its request for
    /// the page or with a valid token is refused, for an app and for the space, and
    /// nothing moves.
    #[test]
    fn a_paired_device_cannot_set_aside_an_incomplete_line() {
        use crate::app::AppRoot;
        use crate::http::auth::{Session, SessionKind};
        const PAGE: &str = "/settings/apps/notes/incomplete-line";
        const SPACE: &str = "/settings/incomplete-line";
        let root = tempfile::tempdir().unwrap();
        let (apps, logs) = {
            let mut node = Node::open(root.path()).unwrap();
            let apps = node.paths().apps_dir();
            std::fs::create_dir_all(apps.join("notes")).unwrap();
            std::fs::write(
                apps.join("notes").join("app.toml"),
                "[app]\nslug = \"notes\"\ntitle = \"Notes\"\nversion = \"1.0.0\"\napi = 1\ntier = \"lua\"\n",
            )
            .unwrap();
            std::fs::write(apps.join("notes").join("app.lua"), "").unwrap();
            node.load_apps(&[AppRoot::local(apps.clone())]).unwrap();
            node.append(
                "notes",
                crate::Event::put("note", "a", serde_json::json!({ "body": "Example" })),
            )
            .unwrap();
            let logs = [
                node.paths().app_log("notes", node.id()),
                node.paths().app_log(crate::sys::SLUG, node.id()),
            ];
            (apps, logs)
        };
        let torn = |path: &std::path::Path| {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(br#"{"seq":9,"lam":"#).unwrap();
        };
        for log in &logs {
            torn(log);
        }
        let before: Vec<Vec<u8>> = logs.iter().map(|log| std::fs::read(log).unwrap()).collect();
        let mut node = Node::open(root.path()).unwrap();
        let report = node.load_apps(&[AppRoot::local(apps)]).unwrap();
        assert!(node.app("notes").is_some(), "the app loaded");
        let id = node.id().clone();
        let handler = Handler::new(node, report);

        let ask = |method: Method, path: &str, body: String| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(
                    axum::http::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(Body::from(body))
                .unwrap();
            request.extensions_mut().insert(Session {
                device: id.clone(),
                node: id.clone(),
                x25519: String::new(),
                kind: SessionKind::Device,
            });
            request
        };
        current_thread().block_on(async {
            let apps_page = handler
                .dispatch(ask(Method::GET, "/settings/apps", String::new()))
                .await;
            assert_eq!(apps_page.status(), StatusCode::OK);
            let bytes = to_bytes(apps_page.into_body(), usize::MAX).await.unwrap();
            let apps_page = String::from_utf8_lossy(&bytes).into_owned();
            assert!(
                apps_page.contains("ends in an incomplete line"),
                "{apps_page}"
            );
            assert!(!apps_page.contains(PAGE), "{apps_page}");

            for path in [PAGE, SPACE] {
                let token = handler.csrf().token(path);
                let page = handler
                    .dispatch(ask(Method::GET, path, String::new()))
                    .await;
                assert_eq!(page.status(), StatusCode::FORBIDDEN, "{path}");
                let post = handler
                    .dispatch(ask(Method::POST, path, format!("_csrf={token}")))
                    .await;
                assert_eq!(post.status(), StatusCode::FORBIDDEN, "{path}");
            }
        });
        for (log, before) in logs.iter().zip(before) {
            assert_eq!(std::fs::read(log).unwrap(), before, "nothing moved");
        }
    }

    /// A new space in the portable folder, on a computer whose platform folder holds
    /// data, tells its owner where that folder is before the first-start question. A
    /// paired device is not told, and a space with no such folder shows nothing.
    #[test]
    fn the_launcher_names_an_unused_platform_data_folder_before_the_first_question() {
        use crate::http::auth::{Session, SessionKind};
        let beside = tempfile::tempdir().unwrap();
        let platform = tempfile::tempdir().unwrap();
        std::fs::create_dir(beside.path().join(crate::PORTABLE_DIR)).unwrap();
        std::fs::create_dir(platform.path().join("data")).unwrap();
        let paths = crate::Paths::resolve_among(None, None, Some(beside.path()), || {
            Ok(platform.path().to_path_buf())
        })
        .unwrap();
        let other = crate::icons::escape(&platform.path().display().to_string());
        let mut node = Node::open_paths(paths).unwrap();
        let report = node.load_apps(&[]).unwrap();
        assert!(node.welcome_asked(), "the first-start question waits");
        let id = node.id().clone();
        let handler = Handler::new(node, report);

        let ask = |paired: bool| {
            let mut request = axum::http::Request::builder()
                .uri("/")
                .body(Body::empty())
                .unwrap();
            if paired {
                request.extensions_mut().insert(Session {
                    device: id.clone(),
                    node: id.clone(),
                    x25519: String::new(),
                    kind: SessionKind::Device,
                });
            }
            request
        };
        current_thread().block_on(async {
            let text = |response: Response| async move {
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                String::from_utf8_lossy(&bytes).into_owned()
            };

            let owner = text(handler.dispatch(ask(false)).await).await;
            let findings = crate::lint::html::element_findings(&crate::lint::html::parse(&owner));
            assert!(findings.is_empty(), "{findings:#?}");
            assert!(owner.contains("id=\"pv-other-folder\""), "{owner}");
            assert!(owner.contains(&format!("<code>{other}</code>")), "{owner}");
            assert!(
                owner.contains("do not answer the question below"),
                "{owner}"
            );
            let notice = owner.find("id=\"pv-other-folder\"").unwrap();
            let question = owner.find("id=\"pv-welcome-heading\"").unwrap();
            assert!(notice < question, "the notice comes before the question");

            let paired = text(handler.dispatch(ask(true)).await).await;
            assert!(!paired.contains("pv-other-folder"), "{paired}");
            assert!(!paired.contains(&other), "{paired}");
        });

        let alone = tempfile::tempdir().unwrap();
        let mut node = Node::open(alone.path()).unwrap();
        let report = node.load_apps(&[]).unwrap();
        let handler = Handler::new(node, report);
        current_thread().block_on(async {
            let request = axum::http::Request::builder()
                .uri("/")
                .body(Body::empty())
                .unwrap();
            let response = handler.dispatch(request).await;
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let page = String::from_utf8_lossy(&bytes);
            assert!(page.contains("id=\"pv-welcome-heading\""), "{page}");
            assert!(!page.contains("pv-other-folder"), "{page}");
        });
    }
}
