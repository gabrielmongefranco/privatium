// This file is part of Privatium
// crates/privatium-core/src/wire/owner.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-06
// Last Modified: 2026-12-28
// Summary: What only the owner may do (spec/protocol.md §9.2, §7.1, §2.3.1): open and close a pairing
//          window — for devices or for a node — over /api/v1/pair and from the devices page,
//          join another node's cluster over /api/v1/join and from the node page, name the
//          node, label and revoke a device or a node, clear an app's data, and set aside the
//          incomplete line at the end of this node's own log file (spec/protocol.md §4.1).
//          The owner is the node's own standing — a
//          request from this machine or an in-process call — and a channel session is refused
//          whatever its device: physical presence is the authorization. Every form carries
//          csrf(); every answer to a refusal names the problem and nothing else.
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
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use axum::body::{Bytes, to_bytes};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{Method, StatusCode};
use serde::Deserialize;

use super::{Handler, Request, Response, SettingsPage};
use crate::http::auth::Session;
use crate::http::shell::{self, Context, Notice, NoticeKind};
use crate::http::{self, devices, headers};
use crate::pair::join::{self, JoinClient, JoinNode, JoinOutcome};
use crate::pair::{Code, Joined};
use crate::{Error, pair};

/// What a caller with a session reads: the act needs the owner at the node.
pub(super) const OWNER_ONLY: &str = "403 Forbidden — only the owner at the node can do this; open the \
                          settings on the node itself (spec/protocol.md §9.2).\n";

/// The most a `POST /api/v1/pair` or `/api/v1/join` body may carry: a short object and
/// whitespace.
const PAIR_BODY_LIMIT: usize = 1024;

/// `POST /api/v1/join`'s body (`spec/protocol.md §9.2`). Every other key is refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JoinRequest {
    /// `http://host:port`, as the other node printed it.
    url: String,
    /// The code the other node shows: the two words, or the four glyph labels.
    code: String,
}

/// What `POST /api/v1/join` says when the body is not its shape.
const JOIN_SHAPE: &str = "400 Bad Request: the body is {\"url\": \"http://host:port\", \"code\": \
                          \"two words\"} and nothing else\n";

/// A form's body past `http::FORM_LIMIT`.
const FORM_TOO_LARGE: &str = "413 Payload Too Large: a form here carries a token and a short \
                              value and nothing else\n";

/// A form without its token.
const FORM_REFUSED: &str = "403 Forbidden: the form token is missing, stale, or for another \
                            form — reload the page and try again\n";

/// The owner's acts behind `csrf()` under `/settings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OwnerAction {
    /// `POST /settings/name`.
    NodeName,
    /// `POST /settings/devices/pair`.
    PairOpen,
    /// `POST /settings/devices/admit` — a window for a node (`spec/protocol.md §7.1`).
    AdmitNode,
    /// `POST /settings/join` — join another node's cluster (`§2.3.1`).
    Join,
    /// `POST /settings/devices/pairing/close`.
    PairClose,
    /// `POST /settings/devices/<id>/label`.
    DeviceLabel(String),
    /// `POST /settings/devices/<id>/revoke`.
    DeviceRevoke(String),
}

/// `POST /api/v1/pair`'s body (`spec/protocol.md §9.2`). Every other key is refused.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairRequest {
    /// Whether the window is for a node rather than for devices (`§7.1`).
    node: Option<bool>,
    /// Seconds; the node clamps to `spec/protocol.md §7.5`'s 120.
    ttl: Option<u64>,
}

impl Handler {
    /// Whether the request has the node's own standing: no channel session. The auth
    /// layer has already refused a non-loopback peer without one (`§8.4`).
    pub(super) fn is_owner(request: &Request) -> bool {
        request.extensions().get::<Session>().is_none()
    }

    /// `GET` and `POST /api/v1/pair` (`spec/protocol.md §9.2`): the open window as
    /// `PairingSnapshot` JSON, or `null`; a POST opens one for `ttl` seconds. A POST is
    /// read only as `application/json`, so no cross-origin page can send it without a
    /// preflight the node never answers (`spec/data-api.md §2.1`).
    pub(super) async fn pair_api(&self, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        let now = jiff::Timestamp::now();
        match *request.method() {
            Method::GET | Method::HEAD => {
                let head = request.method() == Method::HEAD;
                let window = self.with_node(move |node| node.refresh_pairing(now)).await;
                let response = match window {
                    Ok(window) => headers::json(StatusCode::OK, &serde_json::json!(window)),
                    Err(error) => self.failure(&error),
                };
                if head {
                    headers::strip_body(response)
                } else {
                    response
                }
            }
            Method::POST => {
                let json = request
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| {
                        v.split(';')
                            .next()
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
                    });
                if !json {
                    return headers::text(
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "415 Unsupported Media Type: send application/json, as {\"ttl\": 120}\n",
                    );
                }
                let declared = request
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<usize>().ok());
                if declared.is_some_and(|length| length > PAIR_BODY_LIMIT) {
                    return headers::text(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "413 Payload Too Large: the body is {\"ttl\": seconds} and nothing else\n",
                    );
                }
                let Ok(body) = to_bytes(request.into_body(), PAIR_BODY_LIMIT).await else {
                    return headers::text(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "413 Payload Too Large: the body is {\"ttl\": seconds} and nothing else\n",
                    );
                };
                let asked: PairRequest = if body.iter().all(u8::is_ascii_whitespace) {
                    PairRequest::default()
                } else {
                    match serde_json::from_slice(&body) {
                        Ok(asked) => asked,
                        Err(_) => {
                            return headers::text(
                                StatusCode::BAD_REQUEST,
                                "400 Bad Request: the body is {\"ttl\": seconds} and nothing else\n",
                            );
                        }
                    }
                };
                let ttl = asked.ttl.unwrap_or(pair::TTL.as_secs());
                if !(1..=pair::TTL.as_secs()).contains(&ttl) {
                    return headers::text(
                        StatusCode::BAD_REQUEST,
                        "400 Bad Request: ttl is between 1 and 120 seconds (spec/protocol.md §7.5)\n",
                    );
                }
                let for_node = asked.node.unwrap_or(false);
                let opened = self
                    .with_node(move |node| {
                        if for_node {
                            node.pair_node_at(Duration::from_secs(ttl), now)
                        } else {
                            node.pair_at(Duration::from_secs(ttl), now)
                        }
                    })
                    .await;
                match opened {
                    Ok(window) => headers::json(StatusCode::OK, &serde_json::json!(window)),
                    Err(error @ (Error::CertificateExpired { .. } | Error::NodeRevoked)) => {
                        headers::text(StatusCode::CONFLICT, format!("409 Conflict: {error}\n"))
                    }
                    Err(error) => self.failure(&error),
                }
            }
            _ => headers::method_not_allowed("GET, HEAD, POST"),
        }
    }

    /// `POST /api/v1/join` (`spec/protocol.md §9.2`, `§2.3.1`): join the cluster of the
    /// node at `url` with the code its owner read out, for the owner alone. Read only as
    /// `application/json` and bounded before it is read, as `/api/v1/pair` is; the URL
    /// and the code are checked by shape before anything is dialed, and the socket work
    /// runs with the node's lock released. Answers the outcome, or the refusal by name —
    /// never the code.
    pub(super) async fn join_api(&self, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        if request.method() != Method::POST {
            return headers::method_not_allowed("POST");
        }
        let json = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
            });
        if !json {
            return headers::text(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "415 Unsupported Media Type: send application/json, as {\"url\": \"http://host:port\", \"code\": \"two words\"}\n",
            );
        }
        let declared = request
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        if declared.is_some_and(|length| length > PAIR_BODY_LIMIT) {
            return headers::text(StatusCode::PAYLOAD_TOO_LARGE, JOIN_SHAPE);
        }
        let Ok(body) = to_bytes(request.into_body(), PAIR_BODY_LIMIT).await else {
            return headers::text(StatusCode::PAYLOAD_TOO_LARGE, JOIN_SHAPE);
        };
        let asked: JoinRequest = match serde_json::from_slice(&body) {
            Ok(asked) => asked,
            Err(_) => return headers::text(StatusCode::BAD_REQUEST, JOIN_SHAPE),
        };
        let code = match Code::parse(&asked.code) {
            Ok(code) => code,
            Err(error) => {
                return headers::text(
                    StatusCode::BAD_REQUEST,
                    format!("400 Bad Request: code: {error}\n"),
                );
            }
        };
        if let Err(error) = join::join_target(&asked.url) {
            return headers::text(
                StatusCode::BAD_REQUEST,
                format!("400 Bad Request: {error}\n"),
            );
        }
        match self.run_join(&asked.url, code).await {
            Ok(joined) => headers::json(StatusCode::OK, &serde_json::json!(joined)),
            Err(error) => headers::text(StatusCode::CONFLICT, format!("409 Conflict: {error}\n")),
        }
    }

    /// Join the cluster of the node at `url` (`§2.3.1`) with this handler's node, taking
    /// its lock for the two steps that read or write it and for nothing on the socket.
    /// Each of the two steps runs on a blocking thread and finishes once started.
    ///
    /// The exchange runs on a task of its own. A caller dropped before the second step
    /// is asked for stops the exchange at its next wait, and the other node treats that
    /// as a lost connection. A caller dropped from then on changes nothing: the step
    /// that adopts the cluster or writes the admitted node's row and the `joined`
    /// message that follows an adoption are both carried out, so the two nodes never
    /// disagree about whether the join happened.
    pub async fn run_join(&self, url: &str, code: Code) -> crate::Result<Joined> {
        let target = join::join_target(url)?;
        // One pairing operation at a time (`spec/protocol.md §7.5`); the exchange's task
        // holds the turn, so it is given back only when the exchange has ended.
        let Some(turn) = self.pairing.take() else {
            return Err(Error::Join {
                url: url.to_owned(),
                problem: join::JOIN_BUSY.to_owned(),
            });
        };
        let stage = Arc::new(AtomicU8::new(JOIN_OPEN));
        let mut node = Joining {
            handler: self.clone(),
            url: url.to_owned(),
            stage: stage.clone(),
        };
        let address = url.to_owned();
        let exchange = tokio::spawn(async move {
            let _turn = turn;
            join::join_over_socket(&target, &address, code, &mut node).await
        });
        let _caller = JoinCaller {
            stage,
            exchange: exchange.abort_handle(),
        };
        match exchange.await {
            Ok(result) => result,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                // Only a runtime that is shutting down ends the task this way while the
                // caller still waits, and the same shutdown is about to drop the caller.
                Err(_cancelled) => std::future::pending().await,
            },
        }
    }

    /// `GET /settings/devices/pairing`: the code page while a window is open, and a card
    /// saying pairing is closed — with the button to open it — otherwise. The owner's
    /// alone: the code is what `§7.1` puts on the screen for the person standing there.
    pub(super) async fn pairing_page(&self, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        if request.method() != Method::GET && request.method() != Method::HEAD {
            return headers::method_not_allowed("GET, HEAD");
        }
        let now = jiff::Timestamp::now();
        let response = self
            .blocking(move |handler| {
                let mut node = handler.lock();
                if let Err(error) = node.refresh() {
                    return handler.failure(&error);
                }
                let window = match node.refresh_pairing(now) {
                    Ok(window) => window,
                    Err(error) => return handler.failure(&error),
                };
                let cx = Context {
                    node: &node,
                    report: &handler.report,
                    csrf: &handler.csrf,
                    owner: true,
                };
                let card = match devices::pairing_card(&cx, window.as_ref(), now) {
                    Ok(card) => card,
                    Err(error) => return handler.failure(&error),
                };
                match shell::settings_frame(&cx, SettingsPage::Devices, "Pairing", None, &card) {
                    Ok(html) => headers::html(StatusCode::OK, html),
                    Err(error) => handler.failure(&error),
                }
            })
            .await;
        if request.method() == Method::HEAD {
            headers::strip_body(response)
        } else {
            response
        }
    }

    /// One of the owner's form posts under `/settings`.
    pub(super) async fn owner_action(
        &self,
        action: OwnerAction,
        path: &str,
        request: Request,
    ) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        if request.method() != Method::POST {
            return headers::method_not_allowed("POST");
        }
        let form = match self.form_with_token(path, request).await {
            Ok(form) => form,
            Err(refusal) => return refusal,
        };
        let now = jiff::Timestamp::now();
        let field = |name: &str| form.get(name).cloned().unwrap_or_default();
        let (page, outcome) = match &action {
            OwnerAction::NodeName => {
                let name = field("display_name");
                (
                    SettingsPage::Node,
                    self.with_node(move |node| node.set_display_name(&name))
                        .await,
                )
            }
            OwnerAction::PairOpen => (
                SettingsPage::Devices,
                self.with_node(move |node| node.pair_at(pair::TTL, now).map(|_| ()))
                    .await,
            ),
            OwnerAction::AdmitNode => (
                SettingsPage::Devices,
                self.with_node(move |node| node.pair_node_at(pair::TTL, now).map(|_| ()))
                    .await,
            ),
            OwnerAction::Join => {
                // The socket work runs here with the lock released (§2.3.1); the code is
                // parsed by shape first so a typo never dials anything. An address typed
                // without a scheme is read as `http://`.
                let typed = field("url");
                let outcome = match Code::parse(&field("code")) {
                    Ok(code) => {
                        self.run_join(&join::typed_url(&typed), code)
                            .await
                            .map_err(|error| {
                                (
                                    failure_status(&error),
                                    devices::JoinFailure::new(&typed, &error),
                                )
                            })
                    }
                    Err(error) => Err((
                        StatusCode::BAD_REQUEST,
                        devices::JoinFailure::code(&typed, &error),
                    )),
                };
                match outcome {
                    Ok(joined) => {
                        let text = if joined.joined {
                            format!(
                                "This space joined cluster {} through space {}{}.",
                                joined.cluster_id,
                                joined.peer,
                                if joined.readmitted {
                                    " and was re-admitted with its own key"
                                } else {
                                    ""
                                }
                            )
                        } else {
                            format!(
                                "Space {} was admitted to this cluster ({}).",
                                joined.peer, joined.cluster_id
                            )
                        };
                        return self
                            .blocking(move |handler| {
                                handler.settings_notice(
                                    SettingsPage::Node,
                                    StatusCode::OK,
                                    NoticeKind::Ok,
                                    text,
                                )
                            })
                            .await;
                    }
                    Err((status, failure)) => {
                        return self
                            .blocking(move |handler| handler.join_failed(status, &failure))
                            .await;
                    }
                }
            }
            OwnerAction::PairClose => (
                SettingsPage::Devices,
                self.with_node(move |node| node.close_pairing(now).map(|_| ()))
                    .await,
            ),
            OwnerAction::DeviceLabel(id) => {
                let (id, label) = (id.clone(), field("label"));
                (
                    SettingsPage::Devices,
                    self.with_node(move |node| node.label_device(&id, &label))
                        .await,
                )
            }
            OwnerAction::DeviceRevoke(id) => {
                let id = id.clone();
                // The revocation and the notice to the open channels are one piece of
                // work on one thread: a request that stops waiting after the row is
                // written cannot leave the device's channel open.
                let outcome = self
                    .blocking(move |handler| {
                        // A node is revoked as a node (`spec/protocol.md §2.3.4`), which
                        // revokes it as a device and adds a `sys_node_revocation` row; any
                        // other kind is revoked as a device.
                        let outcome = {
                            let mut node = handler.lock();
                            if node.device_is_node(&id).unwrap_or(false) {
                                node.revoke_node(&id, None, now)
                            } else {
                                node.revoke_device(&id, None, now)
                            }
                        };
                        if outcome.is_ok() {
                            // The device's open channel closes at once
                            // (`spec/data-dictionary.md §3.2`, "access denied
                            // immediately"); nobody listening is fine.
                            let _ = handler.revoked.send(id);
                        }
                        outcome
                    })
                    .await;
                (SettingsPage::Devices, outcome)
            }
        };
        match outcome {
            Ok(()) => {
                let to = match action {
                    OwnerAction::PairOpen | OwnerAction::AdmitNode => "/settings/devices/pairing",
                    _ => page.path(),
                };
                let mut response = headers::redirect(StatusCode::SEE_OTHER, to);
                if let Ok(value) = axum::http::HeaderValue::from_str(to) {
                    response.headers_mut().insert("hx-redirect", value);
                }
                response
            }
            Err(error) => {
                let status = failure_status(&error);
                let text = error.to_string();
                self.blocking(move |handler| {
                    handler.settings_notice(page, status, NoticeKind::Warn, text)
                })
                .await
            }
        }
    }

    /// `GET` and `POST /settings/apps/<slug>/clear`: the page that confirms **Clear
    /// data**, and the act itself (`spec/protocol.md §4.6`).
    ///
    /// The owner alone, as every act here. The post carries `csrf()` and the app's title
    /// typed by the owner; a title that does not match answers 422 with the page again
    /// and deletes nothing. A Tier 1 app's `pv.on('append')` sees the tombstones.
    pub(super) async fn app_clear(&self, slug: &str, path: &str, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        let method = request.method().clone();
        let slug = slug.to_owned();
        if method == Method::GET || method == Method::HEAD {
            let response = self
                .blocking(move |handler| {
                    let _ = handler.lock().refresh_app(&slug);
                    handler.render(true, |cx| shell::clear_page(cx, &slug, None))
                })
                .await;
            return if method == Method::HEAD {
                headers::strip_body(response)
            } else {
                response
            };
        }
        if method != Method::POST {
            return headers::method_not_allowed("GET, HEAD, POST");
        }
        let form = match self.form_with_token(path, request).await {
            Ok(form) => form,
            Err(refusal) => return refusal,
        };
        let typed = form
            .get("name")
            .map(|name| name.trim().to_owned())
            .unwrap_or_default();

        // The check of the name, the tombstones, the callbacks they set off and the page
        // that answers all run on one blocking thread, so a browser that stops waiting
        // cannot leave the callbacks unrun.
        self.blocking(move |handler| {
            let title = {
                let mut node = handler.lock();
                let _ = node.refresh_app(&slug);
                match node.app(&slug) {
                    // A browser does not show spaces around a title, so neither side of
                    // the comparison keeps them.
                    Some(app) => app.manifest().app.title.trim().to_owned(),
                    None => {
                        return handler.failure(&Error::AppNotLoaded { slug: slug.clone() });
                    }
                }
            };
            if typed != title {
                let message = format!(
                    "Nothing was deleted, because the name does not match. Type {title} \
                     exactly as shown, then choose Clear data again."
                );
                let mut response =
                    handler.render(true, |cx| shell::clear_page(cx, &slug, Some(&message)));
                if response.status() == StatusCode::OK {
                    *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
                }
                return response;
            }

            let outcome = handler.lock().clear_app(&slug);
            match outcome {
                Ok(cleared) => {
                    for appended in &cleared.appended {
                        handler.fire_append_now(&slug, appended, None);
                    }
                    let text = format!(
                        "{} record{} deleted from {title}. The old records stay in the \
                         history files in the data folder until you delete that folder.",
                        cleared.records,
                        if cleared.records == 1 {
                            " was"
                        } else {
                            "s were"
                        }
                    );
                    handler.settings_notice(
                        SettingsPage::Apps,
                        StatusCode::OK,
                        NoticeKind::Ok,
                        text,
                    )
                }
                Err(error) => handler.failure(&error),
            }
        })
        .await
    }

    /// `GET` and `POST /settings/apps/<slug>/incomplete-line`, and
    /// `/settings/incomplete-line` for `_sys`: the page that confirms setting aside the
    /// incomplete line at the end of this node's own log file, and the act itself
    /// (`spec/protocol.md §3.1`, `§4.1`).
    ///
    /// The owner alone, as every act here, and the post carries `csrf()`. The act moves
    /// only the bytes after the file's last newline into a file beside it, and the answer
    /// says where they went.
    pub(super) async fn set_aside(&self, slug: &str, path: &str, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        let method = request.method().clone();
        let slug = slug.to_owned();
        let page = if slug == crate::sys::SLUG {
            SettingsPage::Node
        } else {
            SettingsPage::Apps
        };
        if method == Method::GET || method == Method::HEAD {
            let response = self
                .blocking(move |handler| {
                    if slug != crate::sys::SLUG {
                        let _ = handler.lock().refresh_app(&slug);
                    }
                    handler.render(true, |cx| shell::set_aside_page(cx, &slug))
                })
                .await;
            return if method == Method::HEAD {
                headers::strip_body(response)
            } else {
                response
            };
        }
        if method != Method::POST {
            return headers::method_not_allowed("GET, HEAD, POST");
        }
        if let Err(refusal) = self.form_with_token(path, request).await {
            return refusal;
        }
        self.blocking(move |handler| {
            let outcome = handler.lock().set_aside_unfinished_line(&slug);
            match outcome {
                Ok(Some(done)) => {
                    let file = done
                        .file
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let text = format!(
                        "Privatium moved the incomplete line, {}, into the file {file} in the \
                         same folder as the history file. It saves new changes again.",
                        if done.bytes == 1 {
                            "1 byte".to_owned()
                        } else {
                            format!("{} bytes", done.bytes)
                        }
                    );
                    handler.settings_notice(page, StatusCode::OK, NoticeKind::Ok, text)
                }
                Ok(None) => handler.settings_notice(
                    page,
                    StatusCode::OK,
                    NoticeKind::Ok,
                    "Nothing was moved, because the history file already ends with a whole \
                     line."
                        .to_owned(),
                ),
                Err(error) => handler.failure(&error),
            }
        })
        .await
    }

    /// Read a form body of at most `http::FORM_LIMIT` bytes and verify the token
    /// `csrf()` put in it for `path`; either refusal is the response to send back.
    pub(super) async fn form_with_token(
        &self,
        path: &str,
        request: Request,
    ) -> Result<BTreeMap<String, String>, Response> {
        // A declared length past the limit is refused before the body is read at all, so a
        // client that sent `Expect: 100-continue` never sends it. A body with no declared
        // length is read up to the limit and refused there; the rest is never read.
        let declared = request
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        if declared.is_some_and(|length| length > http::FORM_LIMIT) {
            return Err(headers::text(StatusCode::PAYLOAD_TOO_LARGE, FORM_TOO_LARGE));
        }
        let body = to_bytes(request.into_body(), http::FORM_LIMIT)
            .await
            .map_err(|_| headers::text(StatusCode::PAYLOAD_TOO_LARGE, FORM_TOO_LARGE))?;
        let form = http::parse_form(&body);
        let token = form
            .get(http::csrf::FIELD)
            .map(String::as_str)
            .unwrap_or_default();
        if !self.csrf.verify(path, token) {
            return Err(headers::text(StatusCode::FORBIDDEN, FORM_REFUSED));
        }
        Ok(form)
    }

    /// `GET /settings/apps/<slug>/backup.zip` — download an app's data as a zip file.
    pub(super) async fn app_backup(&self, slug: &str, request: Request) -> Response {
        if !Self::is_owner(&request) {
            return headers::text(StatusCode::FORBIDDEN, OWNER_ONLY);
        }
        if request.method() != Method::GET && request.method() != Method::HEAD {
            return headers::method_not_allowed("GET, HEAD");
        }
        let head = request.method() == Method::HEAD;
        let slug = slug.to_owned();
        let response = self
            .blocking(move |handler| handler.backup_download(&slug))
            .await;
        if head {
            headers::strip_body(response)
        } else {
            response
        }
    }

    /// The zip of an app's data as a download, or, when the zip could not be made whole,
    /// the Apps page with a warning that says why and what to do. A partial zip is never
    /// sent knowingly, because the owner could not tell it from a whole one.
    ///
    /// The files are listed under the node lock, so every log is listed between two
    /// appends. Each file is then read once without the lock for its CRC-32, and the zip
    /// is sent as a stream with its length declared (`zip_body`). Runs on a blocking
    /// thread.
    fn backup_download(&self, slug: &str) -> Response {
        // The lock is released at the end of this statement; the notice takes it again.
        let listed = {
            let node = self.lock();
            if !node.can_back_up(slug) {
                // Said in the page's own words: the error for a missing store is about the
                // program's state, and the owner asked about their files.
                let detail = format!(
                    "{slug} has no saved data on this computer, so there is nothing to back up. \
                     The Apps tab of Space settings shows a Backup data button for each app \
                     that has data."
                );
                let page = shell::error(StatusCode::NOT_FOUND, &detail, self.solo());
                return headers::html(StatusCode::NOT_FOUND, page);
            }
            node.backup_app_files(slug)
        };
        match listed.and_then(crate::app::BackupFiles::into_zip) {
            Ok(archive) => {
                let length = archive.len();
                let mut response =
                    headers::with_body(StatusCode::OK, headers::ZIP, zip_body(slug, archive));
                response
                    .headers_mut()
                    .insert(CONTENT_LENGTH, axum::http::HeaderValue::from(length));
                if let Ok(value) = axum::http::HeaderValue::from_str(&format!(
                    "attachment; filename=\"{slug}-backup.zip\""
                )) {
                    response
                        .headers_mut()
                        .insert(axum::http::header::CONTENT_DISPOSITION, value);
                }
                response
            }
            Err(
                error @ (Error::BackupUnreadable { .. }
                | Error::BackupNotAFile { .. }
                | Error::BackupTooLarge { .. }),
            ) => self.settings_notice(
                SettingsPage::Apps,
                StatusCode::INTERNAL_SERVER_ERROR,
                NoticeKind::Warn,
                error.to_string(),
            ),
            Err(error) => self.failure(&error),
        }
    }

    /// The node page after a join from its form failed, under `status`, with the address
    /// kept and the error beside the field it is about. Takes the node lock and reads
    /// `_sys`, so it runs on a blocking thread.
    fn join_failed(&self, status: StatusCode, failure: &devices::JoinFailure) -> Response {
        let mut node = self.lock();
        if let Err(error) = node.refresh() {
            return self.failure(&error);
        }
        let cx = Context {
            node: &node,
            report: &self.report,
            csrf: &self.csrf,
            owner: true,
        };
        match shell::node_page_after_join(&cx, failure) {
            Ok(html) => headers::html(status, html),
            Err(error) => self.failure(&error),
        }
    }

    /// A settings page with a notice at the top, under `status` — how a refused form
    /// answers so the owner reads why on the page they were on. Takes the node lock and
    /// reads `_sys`, so it runs on a blocking thread.
    pub(super) fn settings_notice(
        &self,
        page: SettingsPage,
        status: StatusCode,
        kind: NoticeKind,
        text: String,
    ) -> Response {
        let notice = Notice { kind, text };
        let mut node = self.lock();
        if let Err(error) = node.refresh() {
            return self.failure(&error);
        }
        let cx = Context {
            node: &node,
            report: &self.report,
            csrf: &self.csrf,
            owner: true,
        };
        match shell::settings(&cx, page, Some(&notice)) {
            Ok(html) => headers::html(status, html),
            Err(error) => self.failure(&error),
        }
    }
}

/// How many bytes of a zip file are sent as one piece of the response.
const ZIP_PIECE: usize = 64 * 1024;

/// The body of a **Backup data** download: `archive` written on a blocking thread and
/// sent in pieces of [`ZIP_PIECE`] bytes through a short channel, so at most a few
/// pieces are in memory at once. A file that changed since it was planned ends the body
/// with an error, so the connection closes before the declared length and the browser
/// reports the download as failed. A download that is cancelled, or a `HEAD` request
/// whose body is dropped, closes the channel, and the writing stops there.
fn zip_body(slug: &str, archive: crate::zip::FileArchive) -> axum::body::Body {
    let (sender, receiver) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    let slug = slug.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut pieces = Pieces {
            sender: &sender,
            buffer: Vec::with_capacity(ZIP_PIECE),
        };
        let written = archive
            .write_to(&mut pieces)
            .and_then(|()| std::io::Write::flush(&mut pieces));
        if let Err(error) = written
            && !sender.is_closed()
        {
            eprintln!("privatium: {slug}: the Backup data download stopped: {error}");
            let _ = sender.blocking_send(Err(error));
        }
    });
    axum::body::Body::from_stream(ZipPieces(receiver))
}

/// A writer that sends what it is given down a channel in pieces of [`ZIP_PIECE`] bytes.
struct Pieces<'a> {
    sender: &'a tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    buffer: Vec<u8>,
}

impl Pieces<'_> {
    /// Send the buffered bytes as one piece. A closed channel means nobody reads the
    /// body any more, which stops the writer.
    fn send(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let piece = Bytes::from(std::mem::replace(
            &mut self.buffer,
            Vec::with_capacity(ZIP_PIECE),
        ));
        self.sender.blocking_send(Ok(piece)).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the download was cancelled")
        })
    }
}

impl std::io::Write for Pieces<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let room = ZIP_PIECE - self.buffer.len();
        let taken = bytes.len().min(room);
        self.buffer.extend_from_slice(&bytes[..taken]);
        if self.buffer.len() == ZIP_PIECE {
            self.send()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

/// The receiving end of [`zip_body`]'s channel as a stream of body pieces.
struct ZipPieces(tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>);

impl futures_core::Stream for ZipPieces {
    type Item = std::io::Result<Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// The status a refused owner form post answers with.
fn failure_status(error: &Error) -> StatusCode {
    match error {
        Error::InvalidText { .. } | Error::OwnDevice => StatusCode::BAD_REQUEST,
        Error::DeviceUnknown { .. } => StatusCode::NOT_FOUND,
        Error::Pair(_) | Error::Join { .. } => StatusCode::BAD_REQUEST,
        Error::CertificateExpired { .. } | Error::NodeRevoked => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The daemon's node-side steps of a join (`spec/protocol.md §2.3.1`): each takes the
/// lock for its own duration, on a blocking thread, and nothing on the socket holds it.
/// A join whose second step has not been asked for; its caller may still stop it.
const JOIN_OPEN: u8 = 0;
/// A join whose second step has been asked for; it now runs to its end.
const JOIN_APPLYING: u8 = 1;
/// A join whose caller stopped waiting before the second step was asked for.
const JOIN_LEFT: u8 = 2;

/// The handler as the node of one join, with the stage the join's caller reads when it
/// stops waiting.
struct Joining {
    handler: Handler,
    url: String,
    stage: Arc<AtomicU8>,
}

impl JoinNode for Joining {
    fn join_start(
        &mut self,
        url: &str,
        code: Code,
        hello: &str,
    ) -> impl Future<Output = crate::Result<(JoinClient, String)>> + Send {
        self.handler.join_start(url, code, hello)
    }

    fn join_apply(
        &mut self,
        outcome: JoinOutcome,
        now: jiff::Timestamp,
    ) -> impl Future<Output = crate::Result<Joined>> + Send {
        // The stage changes before the step is asked for, so a caller that leaves sees
        // either a join it may stop, or one that it must let finish.
        let held = self
            .stage
            .compare_exchange(JOIN_OPEN, JOIN_APPLYING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        let apply = held.then(|| self.handler.join_apply(outcome, now));
        let url = self.url.clone();
        async move {
            match apply {
                Some(apply) => apply.await,
                None => Err(Error::Join {
                    url,
                    problem: "the request for this join ended before it was applied".to_owned(),
                }),
            }
        }
    }
}

/// The caller's end of a join. Dropping it stops the exchange unless the second step
/// has been asked for.
struct JoinCaller {
    stage: Arc<AtomicU8>,
    exchange: tokio::task::AbortHandle,
}

impl Drop for JoinCaller {
    fn drop(&mut self) {
        if self
            .stage
            .compare_exchange(JOIN_OPEN, JOIN_LEFT, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.exchange.abort();
        }
    }
}

impl JoinNode for Handler {
    fn join_start(
        &mut self,
        url: &str,
        code: Code,
        hello: &str,
    ) -> impl Future<Output = crate::Result<(JoinClient, String)>> + Send {
        let (url, hello) = (url.to_owned(), hello.to_owned());
        self.with_node(move |node| node.join_start_at(&url, code, &hello, jiff::Timestamp::now()))
    }

    fn join_apply(
        &mut self,
        outcome: JoinOutcome,
        now: jiff::Timestamp,
    ) -> impl Future<Output = crate::Result<Joined>> + Send {
        self.with_node(move |node| node.join_apply_at(outcome, now))
    }
}
