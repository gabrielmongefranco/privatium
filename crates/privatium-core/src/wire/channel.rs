// This file is part of Privatium
// crates/privatium-core/src/wire/channel.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-05
// Last Modified: 2026-12-27
// Summary: Encrypted WebSocket adapter over core::handle and live pairing (§7.4, §8.3), including a
//          node's admission in either direction (§2.3.1) and the refusal an expired or revoked
//          node gives every channel.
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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{FromRequestParts as _, WebSocketUpgrade};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, Uri};
use futures_util::StreamExt as _;
use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

use super::{ApiSettings, Body, Handler, Peer, Request, Response};
use crate::http::{auth::Session, headers};
use crate::pair::{Admission, AdmitPending, PairOutcome};
use crate::session::handshake::{DevicePins, Handshake};
use crate::{Node, identity::NodeId};

// Bound metadata and pending work independently of the owner's body quota. A slow
// consumer must not turn an SSE stream into an unbounded plaintext queue (§8.3).
const HEAD_LIMIT: usize = 64 * 1024;
const CHUNK: usize = 64 * 1024;
const IN_FLIGHT: usize = 64;
const IDS: usize = 65_536;

/// How long a peer has to complete a handshake before its socket is closed with nothing
/// counted (`spec/protocol.md §7.4.2`, `§8.3`). Both exchanges are machine-paced — the
/// person has already typed the code when `/ws/pair` opens — so a peer that is silent
/// this long is holding a task, not thinking. Shortened by a test; an embedder on a slow
/// link may lengthen them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelTimeouts {
    /// The two text frames and the confirm of `/ws`.
    pub handshake: Duration,
    /// The six messages of `/ws/pair`, from the node's hello to the device's sealed
    /// message.
    pub pairing: Duration,
}

impl Default for ChannelTimeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            pairing: Duration::from_secs(30),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn session() -> Session {
        let key = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
        let id = NodeId::derive(&key.verifying_key());
        Session {
            device: id.clone(),
            node: id,
            x25519: "synthetic".into(),
            kind: crate::http::auth::SessionKind::Device,
        }
    }

    fn request(body: &'static [u8]) -> Frame {
        let mut frame = Frame::new(1, Kind::Req);
        frame.method = Some("POST".into());
        frame.path = Some("/a/hello/name".into());
        frame.headers = Some(BTreeMap::new());
        frame.payload = Bytes::from_static(body);
        frame
    }

    #[test]
    fn test_spec_8_3_metadata_and_body_limits_include_empty_and_boundary() {
        for bytes in [b"".as_slice(), &[0, 0, 0], &[255, 255, 255, 255]] {
            assert!(Frame::decode(bytes).is_err());
        }
        let mut frame = request(b"x");
        frame.id = 9_007_199_254_740_991;
        assert_eq!(
            Frame::decode(&frame.encode().unwrap()).unwrap().id,
            frame.id
        );
        frame.id += 1;
        assert!(Frame::decode(&frame.encode().unwrap()).is_err());
        let peer = Peer("192.0.2.1:4000".parse().unwrap());
        let host = HeaderValue::from_static("192.0.2.2:8420");
        assert!(
            request(b"")
                .request(peer, host.clone(), session(), 0)
                .is_ok()
        );
        assert!(
            request(b"x")
                .request(peer, host.clone(), session(), 1)
                .is_ok()
        );
        assert!(matches!(
            request(b"xx").request(peer, host, session(), 1),
            Err(ChannelError::BodyLimit)
        ));
    }

    #[test]
    fn test_spec_8_3_request_cannot_supply_transport_authority_or_inject_headers() {
        let peer = Peer("192.0.2.1:4000".parse().unwrap());
        let host = HeaderValue::from_static("192.0.2.2:8420");
        let mut frame = request(b"");
        frame.headers = Some(
            [
                ("host", "localhost"),
                ("authorization", "synthetic"),
                ("sec-fetch-site", "same-origin"),
                ("x-forwarded-for", "127.0.0.1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        );
        let req = frame.request(peer, host.clone(), session(), 0).unwrap();
        assert_eq!(req.headers()["host"], host);
        assert!(!req.headers().contains_key("authorization"));
        assert!(!req.headers().contains_key("sec-fetch-site"));
        assert!(!req.headers().contains_key("x-forwarded-for"));
        let mut frame = request(b"");
        frame
            .headers
            .as_mut()
            .unwrap()
            .insert("x-example".into(), "value\r\nHost: localhost".into());
        assert!(frame.request(peer, host.clone(), session(), 0).is_err());
        let mut frame = request(b"");
        frame.headers = None;
        assert!(frame.request(peer, host, session(), 0).is_err());
    }

    use crate::pair::handshake::Client;

    /// The longest a test waits for something that should happen at once.
    const BOUND: Duration = Duration::from_secs(10);

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// Poll `future` once, which starts its work, and say whether it is still waiting.
    fn pending_after_one_poll<F: Future>(future: std::pin::Pin<&mut F>) -> bool {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        future.poll(&mut context).is_pending()
    }

    /// A node with an open device window, and a client holding its code.
    fn pairing(root: &tempfile::TempDir) -> (Handler, Peer, Client, String) {
        let mut node = Node::open(root.path()).unwrap();
        let now = jiff::Timestamp::now();
        node.pair_at(crate::pair::TTL, now).unwrap();
        let code = node.pairing().unwrap().code();
        let hello = node.pairing_hello(now);
        let (client, start) = Client::start(&hello, code, "browser").unwrap();
        let handler = Handler::new(node, crate::LoadReport::default());
        let peer = Peer(SocketAddr::from(([192, 0, 2, 7], 40000)));
        (handler, peer, client, start)
    }

    /// The step that makes the node count the attempt, as `serve_ws_pair` runs it.
    async fn begin(attempt: &Attempt, start: String) -> (crate::pair::handshake::Exchange, String) {
        let source = attempt.peer.0.ip();
        attempt
            .step(move |node, device| {
                let begun = node
                    .pairing_begin(source, jiff::Timestamp::now(), &start)
                    .unwrap();
                *device = Some(begun.0.device().to_owned());
                begun
            })
            .await
    }

    /// How many `pair.failed` rows the node has audited, and whether `device` is paired.
    fn audited(handler: &Handler, device: &str) -> (i64, bool) {
        let mut node = handler.lock();
        node.refresh().unwrap();
        let failed = node
            .store()
            .conn()
            .query_row(
                "SELECT count(*) FROM sys_audit WHERE kind = 'pair.failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (failed, registered(&node, device))
    }

    fn registered(node: &Node, device: &str) -> bool {
        peer_pins(node, device).is_some()
    }

    /// The timeout of `/ws/pair` can drop the socket's task between a step's write and
    /// the next line of the task. The record that the node audited the outcome is kept
    /// by the step itself, so the paired device is not also audited as abandoned.
    #[test]
    fn a_pairing_step_cancelled_after_its_write_is_not_audited_as_abandoned() {
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, mut client, start) = pairing(&root);
        let device = client.device().to_owned();
        current_thread().block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            let (exchange, reply) = begin(&attempt, start).await;
            let confirm = client.reply(&reply).unwrap();
            let (sealed, node_sealed) = attempt
                .step(move |node, _| {
                    node.pairing_confirm(exchange, &confirm, jiff::Timestamp::now())
                        .unwrap()
                })
                .await;
            let (_, client_sealed) = client
                .finish(
                    &node_sealed,
                    Some("Synthetic phone"),
                    Some("synthetic"),
                    jiff::Timestamp::now(),
                )
                .unwrap();
            let (written_tx, written_rx) = std::sync::mpsc::channel();
            let finish = attempt.step(move |node, device| {
                let outcome = node
                    .pairing_finish(sealed, &client_sealed, jiff::Timestamp::now())
                    .unwrap();
                assert!(matches!(outcome, PairOutcome::Device(_)));
                *device = None;
                written_tx.send(()).unwrap();
            });
            let mut finish = Box::pin(finish);
            assert!(pending_after_one_poll(finish.as_mut()));
            // The row is written; the task is dropped before it reads the answer.
            written_rx.recv_timeout(BOUND).unwrap();
            drop(finish);
            if let Some(job) = attempt.release() {
                job.await.unwrap();
            }
            drop(attempt);
        });
        assert_eq!(audited(&handler, &device), (0, true));
    }

    /// The same, with the task dropped before the step has run at all: the step still
    /// runs to its end, the device is paired, and nothing is audited as abandoned.
    #[test]
    fn a_pairing_step_cancelled_before_it_runs_still_finishes_and_is_not_audited() {
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, mut client, start) = pairing(&root);
        let device = client.device().to_owned();
        let runtime = current_thread();
        runtime.block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            let (exchange, reply) = begin(&attempt, start).await;
            let confirm = client.reply(&reply).unwrap();
            let (sealed, node_sealed) = attempt
                .step(move |node, _| {
                    node.pairing_confirm(exchange, &confirm, jiff::Timestamp::now())
                        .unwrap()
                })
                .await;
            let (_, client_sealed) = client
                .finish(
                    &node_sealed,
                    Some("Synthetic phone"),
                    Some("synthetic"),
                    jiff::Timestamp::now(),
                )
                .unwrap();
            // The step cannot start while this thread holds the node lock.
            let held = handler.lock();
            let finish = attempt.step(move |node, device| {
                node.pairing_finish(sealed, &client_sealed, jiff::Timestamp::now())
                    .unwrap();
                *device = None;
            });
            let mut finish = Box::pin(finish);
            assert!(pending_after_one_poll(finish.as_mut()));
            drop(finish);
            assert!(attempt.release().is_none(), "the step holds the device");
            drop(attempt);
            drop(held);
        });
        // Dropping the runtime waits for the step.
        drop(runtime);
        assert_eq!(audited(&handler, &device), (0, true));
    }

    /// A counted attempt whose socket task ends without an outcome is audited once,
    /// whichever way the attempt is left.
    #[test]
    fn an_abandoned_pairing_attempt_is_audited_exactly_once() {
        // Released and waited for, as `serve_ws_pair` does, then dropped.
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, client, start) = pairing(&root);
        current_thread().block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            begin(&attempt, start).await;
            attempt.release().unwrap().await.unwrap();
            assert!(attempt.release().is_none());
            drop(attempt);
        });
        assert_eq!(audited(&handler, client.device()), (1, false));

        // Dropped inside a runtime, as a cancelled task drops it.
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, client, start) = pairing(&root);
        let runtime = current_thread();
        runtime.block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            begin(&attempt, start).await;
            drop(attempt);
        });
        // Dropping the runtime waits for the audit, or runs it if it never started.
        drop(runtime);
        assert_eq!(audited(&handler, client.device()), (1, false));

        // Dropped where no runtime is running.
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, client, start) = pairing(&root);
        let runtime = current_thread();
        let attempt = runtime.block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            begin(&attempt, start).await;
            attempt
        });
        drop(attempt);
        assert_eq!(audited(&handler, client.device()), (1, false));
        drop(runtime);
    }

    /// An attempt left while a step that leaves the device counted is still waiting for
    /// the node lock is audited by that step, once.
    #[test]
    fn an_attempt_left_during_a_step_is_audited_once_by_that_step() {
        let root = tempfile::tempdir().unwrap();
        let (handler, peer, client, start) = pairing(&root);
        let runtime = current_thread();
        runtime.block_on(async {
            let attempt = Attempt::new(handler.clone(), peer);
            let held = handler.lock();
            let begun = begin(&attempt, start);
            let mut begun = Box::pin(begun);
            assert!(pending_after_one_poll(begun.as_mut()));
            drop(begun);
            assert!(attempt.release().is_none(), "the step holds the device");
            drop(attempt);
            drop(held);
        });
        drop(runtime);
        assert_eq!(audited(&handler, client.device()), (1, false));
    }
}

/// Direction-specific message kinds of spec/protocol.md §8.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Client request head and complete bounded body.
    Req,
    /// Node response status and headers.
    Res,
    /// Node response body bytes.
    Chunk,
    /// Node response completion.
    End,
    /// Client cancellation of a response.
    Cancel,
    /// Attach to a response retained across a document transition (§8.3.1).
    Resume,
    /// Discard a response retained across a document transition (§8.3.1).
    Release,
}

/// JSON metadata plus uninterpreted payload. Application bytes are never parsed here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    /// Client-chosen integer, exactly representable in JavaScript, unique per connection.
    pub id: u64,
    /// Frame direction and purpose.
    pub kind: Kind,
    /// Request method; absent in every other kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Origin-relative request path with query; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Response status; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Request or response headers; absent on body and control frames.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// Request a full-page response handoff; only on a non-GET, non-HEAD request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub navigation: Option<bool>,
    /// Canonical response reference on a handoff head, resume or release frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
    /// Bytes after the metadata, bounded before allocation by the WebSocket transport.
    #[serde(skip)]
    pub payload: Bytes,
}

/// A channel refusal containing no peer input or application bytes.
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    /// Metadata, sequencing or direction violated §8.3.
    #[error("invalid channel frame; reconnect")]
    Format,
    /// An upload attempted the reserved request chunk direction.
    #[error("streamed request bodies are not accepted on this channel; send one bounded request")]
    Upload,
    /// The complete request body exceeded the current setting.
    #[error("request exceeds api.max_body; send a smaller request")]
    BodyLimit,
    /// The owner revoked this device while the channel was open
    /// (`spec/data-dictionary.md §3.2`).
    #[error("this device was revoked; pair it again")]
    Revoked,
}

impl ChannelError {
    /// The WebSocket close code: `4403` for a revoked device, as the handshake refuses
    /// one (`spec/protocol.md §8.3`), and `4400` for a frame the channel could not use.
    #[must_use]
    pub fn close_code(&self) -> u16 {
        match self {
            Self::Revoked => 4403,
            Self::Format | Self::Upload | Self::BodyLimit => 4400,
        }
    }
}

impl Frame {
    /// Empty frame of a chosen kind; callers supply only that kind's required fields.
    #[must_use]
    pub fn new(id: u64, kind: Kind) -> Self {
        Self {
            id,
            kind,
            method: None,
            path: None,
            status: None,
            headers: None,
            navigation: None,
            handoff: None,
            payload: Bytes::new(),
        }
    }

    /// Encode length, JSON and raw payload (§8.3). Refuses oversized metadata.
    pub fn encode(&self) -> Result<Vec<u8>, ChannelError> {
        let head = serde_json::to_vec(self).map_err(|_| ChannelError::Format)?;
        if head.len() > HEAD_LIMIT {
            return Err(ChannelError::Format);
        }
        let mut bytes = Vec::with_capacity(4 + head.len() + self.payload.len());
        bytes.extend_from_slice(&(head.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&head);
        bytes.extend_from_slice(&self.payload);
        Ok(bytes)
    }

    /// Decode bounded metadata without interpreting payload bytes. Refuses malformed
    /// fields and identifiers outside JavaScript's exact integer range.
    pub fn decode(bytes: &[u8]) -> Result<Self, ChannelError> {
        let prefix: [u8; 4] = bytes
            .get(..4)
            .ok_or(ChannelError::Format)?
            .try_into()
            .map_err(|_| ChannelError::Format)?;
        let len = u32::from_be_bytes(prefix) as usize;
        if len > HEAD_LIMIT || len > bytes.len() - 4 {
            return Err(ChannelError::Format);
        }
        let mut frame: Self =
            serde_json::from_slice(&bytes[4..4 + len]).map_err(|_| ChannelError::Format)?;
        if frame.id > 9_007_199_254_740_991 {
            return Err(ChannelError::Format);
        }
        frame.payload = Bytes::copy_from_slice(&bytes[4 + len..]);
        Ok(frame)
    }

    fn request(
        self,
        peer: Peer,
        host: HeaderValue,
        session: Session,
        limit: usize,
    ) -> Result<Request, ChannelError> {
        if self.kind == Kind::Chunk {
            return Err(ChannelError::Upload);
        }
        if self.kind != Kind::Req || self.status.is_some() || self.handoff.is_some() {
            return Err(ChannelError::Format);
        }
        if self.payload.len() > limit {
            return Err(ChannelError::BodyLimit);
        }
        let method: Method = self
            .method
            .ok_or(ChannelError::Format)?
            .parse()
            .map_err(|_| ChannelError::Format)?;
        if !matches!(
            method,
            Method::GET
                | Method::HEAD
                | Method::POST
                | Method::PUT
                | Method::PATCH
                | Method::DELETE
                | Method::OPTIONS
        ) {
            return Err(ChannelError::Format);
        }
        let path = self.path.ok_or(ChannelError::Format)?;
        if self.navigation.is_some()
            && (self.navigation != Some(true) || matches!(method, Method::GET | Method::HEAD))
        {
            return Err(ChannelError::Format);
        }
        let uri: Uri = path.parse().map_err(|_| ChannelError::Format)?;
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.contains(['\\', '#'])
            || uri.authority().is_some()
            || uri.scheme().is_some()
        {
            return Err(ChannelError::Format);
        }
        let mut req = Request::new(Body::from(self.payload));
        *req.method_mut() = method;
        *req.uri_mut() = uri;
        for (name, value) in self.headers.ok_or(ChannelError::Format)? {
            let name: HeaderName = name.parse().map_err(|_| ChannelError::Format)?;
            // Connection state comes only from the verified upgrade. Fetch metadata
            // describes the outer request, never one inside an authenticated channel.
            if name == "host"
                || name.as_str().starts_with("sec-")
                || matches!(
                    name.as_str(),
                    "connection"
                        | "upgrade"
                        | "transfer-encoding"
                        | "content-length"
                        | "cookie"
                        | "authorization"
                        | "proxy-authorization"
                        | "forwarded"
                        | "x-forwarded-for"
                        | "x-forwarded-host"
                        | "x-forwarded-proto"
                )
            {
                continue;
            }
            let value = HeaderValue::from_str(&value).map_err(|_| ChannelError::Format)?;
            if req.headers_mut().insert(name, value).is_some() {
                return Err(ChannelError::Format);
            }
        }
        req.headers_mut().insert("host", host);
        req.extensions_mut().insert(peer);
        req.extensions_mut().insert(session);
        Ok(req)
    }
}

/// Recheck a channel's original pins and kind against current local membership.
pub(crate) fn active(node: &Node, session: &Session) -> bool {
    node.standing(jiff::Timestamp::now())
        .is_ok_and(|s| s == crate::Standing::Member)
        && peer_pins(node, session.device.as_str()).is_some_and(|(_, p, kind)| {
            !p.revoked && p.x25519.as_deref() == Some(&session.x25519) && kind == session.kind
        })
}

/// [`active`] for a channel's own task: read at once when the node lock is free, and on
/// a blocking thread when it is held.
async fn still_active(handler: &Handler, session: &Session) -> bool {
    let session = session.clone();
    handler.peek(move |node| active(node, &session)).await
}

/// Registry rows supersede bootstrap hints even when their keys or kind are invalid.
pub(crate) fn peer_pins(
    node: &Node,
    dev: &str,
) -> Option<(NodeId, DevicePins, crate::http::auth::SessionKind)> {
    use crate::http::auth::SessionKind;
    use base64::Engine as _;
    if dev == node.id().as_str() || !NodeId::is_valid(dev) {
        return None;
    }
    let row = node
        .store()
        .conn()
        .query_row(
            "SELECT ed25519_pub, x25519_pub, kind, revoked_at IS NOT NULL, \
             COALESCE(signed_sessions, 0) <> 0 FROM sys_device WHERE id = ?",
            rusqlite::params![dev],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()
        .ok()?;
    let Some((key, x25519, kind, revoked, signed_sessions)) = row else {
        let hint = node.peer_hints().into_iter().find(|hint| hint.id == dev)?;
        return Some((
            NodeId::from_peer(dev)?,
            DevicePins {
                x25519: Some(hint.x25519_pub),
                revoked: node.node_revoked(dev).unwrap_or(true),
                signed_by: None,
            },
            SessionKind::Node,
        ));
    };
    let kind = match kind.as_str() {
        "node" => SessionKind::Node,
        "browser" | "desktop" | "mobile" => SessionKind::Device,
        _ => return None,
    };
    let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(key?)
        .ok()?
        .try_into()
        .ok()?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&bytes).ok()?;
    let id = NodeId::derive(&key);
    (id.as_str() == dev).then_some((
        id,
        DevicePins {
            x25519,
            revoked: revoked || node.node_revoked(dev).unwrap_or(true),
            // A node's row never carries the declaration (`spec/data-dictionary.md
            // §3.2`), and a node peer does not sign, so only a device is asked.
            signed_by: (signed_sessions && kind == SessionKind::Device).then_some(key),
        },
        kind,
    ))
}

fn pins(node: &Node, dev: &str) -> Option<DevicePins> {
    peer_pins(node, dev).map(|(_, pins, _)| pins)
}

pub(super) async fn upgrade(handler: Handler, request: Request, pairing: bool) -> Response {
    if request.method() != Method::GET {
        return headers::method_not_allowed("GET");
    }
    if request.extensions().get::<Session>().is_some() {
        return headers::text(
            StatusCode::BAD_REQUEST,
            "a channel cannot contain another WebSocket upgrade\n",
        );
    }
    let host = match request
        .headers()
        .get("host")
        .filter(|h| h.to_str().is_ok_and(super::is_authority))
    {
        Some(host) => host.clone(),
        None => {
            return headers::text(
                StatusCode::UPGRADE_REQUIRED,
                "426 Upgrade Required — open a WebSocket with a valid Host\n",
            );
        }
    };
    // `spec/protocol.md §8.4`: only a page of this node's own host may open the socket.
    // The page has an `https` origin when a proxy that holds a certificate serves it.
    if let Some(origin) = request.headers().get("origin") {
        let origin = origin.as_bytes();
        let named = origin
            .strip_prefix(b"http://")
            .or_else(|| origin.strip_prefix(b"https://"));
        if named != Some(host.as_bytes()) {
            return headers::text(
                StatusCode::FORBIDDEN,
                "403 Forbidden — WebSocket origin differs from this node\n",
            );
        }
    }
    let peer = request.extensions().get::<Peer>().copied().or_else(|| {
        request
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|p| Peer(p.0))
    });
    let Some(peer) = peer else {
        return headers::text(
            StatusCode::UPGRADE_REQUIRED,
            "426 Upgrade Required — a WebSocket needs a socket transport\n",
        );
    };
    let limit = if pairing {
        8192
    } else {
        handler
            .peek(|node| ApiSettings::read(node).max_body)
            .await
            .saturating_add(HEAD_LIMIT + 20)
            .max(8192)
    };
    let (mut parts, _) = request.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(_) => {
            return headers::text(
                StatusCode::UPGRADE_REQUIRED,
                "426 Upgrade Required — open a WebSocket at this path\n",
            );
        }
    };
    ws.max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |socket| async move {
            if pairing {
                serve_ws_pair(handler, peer, socket).await;
            } else {
                serve_ws(handler, peer, host, socket).await;
            }
        })
}

async fn receive(socket: &mut WebSocket) -> Result<Message, ()> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(()),
            Some(Ok(message)) => return Ok(message),
        }
    }
}

async fn close(socket: &mut WebSocket, code: u16, reason: &str) {
    let end = reason
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|i| *i <= 120)
        .last()
        .unwrap_or(0);
    let reason = if reason.len() > 120 {
        &reason[..end]
    } else {
        reason
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_owned().into(),
        }))),
    )
    .await;
}

/// Drive a node's session handshake, then dispatch concurrently through `handle`.
/// Every error closes the socket and drops all pending responses and encryption keys.
pub async fn serve_ws(handler: Handler, peer: Peer, host: HeaderValue, mut socket: WebSocket) {
    // An expired or revoked node presents no certificate and answers nobody on `/ws`
    // (spec/protocol.md §2.3.1, §2.3.4): refused before the hello is read.
    let member = handler
        .peek(|node| {
            node.standing(jiff::Timestamp::now())
                .is_ok_and(|standing| standing == crate::Standing::Member)
        })
        .await;
    if !member {
        close(
            &mut socket,
            4403,
            "this node serves its owner alone until it is re-admitted",
        )
        .await;
        return;
    }
    let handshake = async {
        let Message::Text(hello) = receive(&mut socket).await? else {
            return Err(());
        };
        // Nothing is kept from this step outside the closure, so a handshake that times
        // out while it runs loses nothing.
        let (pending, reply, node_id, authenticated_key) = handler
            .with_node(move |node| {
                node.refresh().map_err(|_| ())?;
                let mut authenticated_key = None;
                let (pending, reply) = Handshake::node(
                    node.identity(),
                    |dev| {
                        let found = pins(node, dev)?;
                        authenticated_key = found.x25519.clone();
                        Some(found)
                    },
                    &hello,
                )
                .map_err(|_| ())?;
                Ok::<_, ()>((pending, reply, node.id().clone(), authenticated_key))
            })
            .await?;
        socket
            .send(Message::Text(reply.into()))
            .await
            .map_err(|_| ())?;
        let Message::Binary(confirm) = receive(&mut socket).await? else {
            return Err(());
        };
        let crypto = pending.confirm(&confirm).map_err(|_| ())?;
        let claimed = crypto.device.clone();
        let session = handler
            .peek(move |node| {
                let (device, _, kind) = peer_pins(node, &claimed)?;
                let session = Session {
                    kind,
                    device,
                    node: node_id,
                    x25519: authenticated_key?,
                };
                active(node, &session).then_some(session)
            })
            .await
            .ok_or(())?;
        Ok((crypto, session))
    };
    let Ok(Ok((mut crypto, session))) =
        tokio::time::timeout(handler.timeouts.handshake, handshake).await
    else {
        close(&mut socket, 4403, "session refused; pair this device again").await;
        return;
    };
    // `last_seen_at` at the handshake, and again on a request once an hour has passed
    // (`spec/data-dictionary.md §3.2`); the node decides whether a write is due.
    device_seen(&handler, &session).await;
    let mut revoked = handler.revoked.subscribe();
    let (tx, mut rx) = mpsc::channel::<Frame>(8);
    let mut jobs = JoinSet::new();
    let mut running: HashMap<u64, AbortHandle> = HashMap::new();
    let mut seen = HashSet::new();
    let outcome: Result<(), ChannelError> = async {
        loop {
            tokio::select! {
                notice = revoked.recv() => {
                    // A lagged receiver missed some IDs; the registry says whether this
                    // device was among them.
                    let mine = match notice {
                        Ok(device) => device == session.device.as_str(),
                        Err(broadcast::error::RecvError::Lagged(_)) => !still_active(&handler, &session).await,
                        Err(broadcast::error::RecvError::Closed) => false,
                    };
                    if mine { return Err(ChannelError::Revoked); }
                }
                message = receive(&mut socket) => {
                    let Message::Binary(bytes) = message.map_err(|_| ChannelError::Format)? else { return Err(ChannelError::Format); };
                    let plaintext = crypto.receive.open(&bytes).map_err(|_| ChannelError::Format)?;
                    let frame = Frame::decode(&plaintext)?;
                    if frame.kind == Kind::Req { device_seen(&handler, &session).await; }
                    if frame.kind == Kind::Cancel {
                        if !frame.payload.is_empty() || frame.method.is_some() || frame.path.is_some() || frame.status.is_some() || frame.headers.is_some() || frame.navigation.is_some() || frame.handoff.is_some() || !seen.contains(&frame.id) { return Err(ChannelError::Format); }
                        if let Some(job) = running.remove(&frame.id) { job.abort(); }
                    } else {
                        let id = frame.id;
                        if running.len() >= IN_FLIGHT || seen.len() >= IDS || !seen.insert(id) { return Err(ChannelError::Format); }
                        let h = handler.clone(); let sender = tx.clone();
                        if matches!(frame.kind, Kind::Resume | Kind::Release) {
                            if session.is_node() { return Err(ChannelError::Format); }
                            if !frame.payload.is_empty() || frame.method.is_some() || frame.path.is_some() || frame.status.is_some() || frame.headers.is_some() || frame.navigation.is_some() { return Err(ChannelError::Format); }
                            let reference = frame.handoff.ok_or(ChannelError::Format)?;
                            let authorized = { let session = session.clone(); handler.with_node(move |node| node.refresh().is_ok() && active(node, &session)).await };
                            if !authorized { return Err(ChannelError::Format); }
                            let response = match h.handoffs.take(&session, &reference) {
                                Some(response) if frame.kind == Kind::Resume => response,
                                Some(_) => headers::text(StatusCode::NO_CONTENT, ""),
                                None => headers::text(StatusCode::CONFLICT, "The previous response is unavailable. The operation may have completed; check before submitting again.\n"),
                            };
                            running.insert(id, jobs.spawn(async move { send_response(response, id, sender).await }));
                        } else {
                            let navigation = frame.navigation == Some(true);
                            let limit = handler.peek(|node| ApiSettings::read(node).max_body).await;
                            // A request too large is the client's mistake, not a broken
                            // channel: it is answered so the page can say so, where a
                            // malformed frame closes the connection (§8.3).
                            let request = match frame.request(peer, host.clone(), session.clone(), limit) {
                                Ok(request) => request,
                                Err(ChannelError::BodyLimit) => {
                                    running.insert(id, jobs.spawn(async move {
                                        send_response(headers::text(StatusCode::PAYLOAD_TOO_LARGE,
                                            "413 Payload Too Large — request exceeds api.max_body; send a smaller request\n"), id, sender).await
                                    }));
                                    continue;
                                }
                                Err(error) => return Err(error),
                            };
                            let slot = if navigation { h.handoffs.reserve(&session) } else { None };
                            running.insert(id, jobs.spawn(async move {
                                if navigation && slot.is_none() {
                                    return send_response(headers::text(StatusCode::TOO_MANY_REQUESTS, "Too many pending page responses; finish another navigation before submitting.\n"), id, sender).await;
                                }
                                respond(h, request, id, sender, slot).await
                            }));
                        }
                    }
                    if crypto.receive.is_closed() { return Ok(()); }
                }
                Some(frame) = rx.recv() => {
                    if !running.contains_key(&frame.id) { continue; }
                    if !still_active(&handler, &session).await { return Err(ChannelError::Format); }
                    let ciphertext = crypto.send.seal(&frame.encode()?).map_err(|_| ChannelError::Format)?;
                    socket.send(Message::Binary(ciphertext.into())).await.map_err(|_| ChannelError::Format)?;
                    if frame.kind == Kind::End { running.remove(&frame.id); }
                    if crypto.send.is_closed() { return Ok(()); }
                }
                Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                    match result { Ok(Ok(())) => {}, Err(e) if e.is_cancelled() => {}, _ => return Err(ChannelError::Format) }
                }
            }
        }
    }.await;
    jobs.abort_all();
    let (code, reason) = match &outcome {
        Ok(()) => (1000, "session ended; reconnect".to_owned()),
        Err(error) => (error.close_code(), error.to_string()),
    };
    close(&mut socket, code, &reason).await;
}

/// Mark the session's device seen now; the node writes `last_seen_at` only when an hour
/// has passed (`spec/data-dictionary.md §3.2`). A failed write is the node's own
/// trouble, reported and never a reason to drop the channel.
async fn device_seen(handler: &Handler, session: &Session) {
    let device = session.device.clone();
    handler
        .with_node(move |node| {
            if let Err(error) = node.note_device_seen(device.as_str(), jiff::Timestamp::now()) {
                eprintln!("privatium: could not record last_seen_at: {error}");
            }
        })
        .await;
}

async fn respond(
    handler: Handler,
    request: Request,
    id: u64,
    tx: mpsc::Sender<Frame>,
    slot: Option<super::handoff::Reservation>,
) -> Result<(), ()> {
    let response = Box::pin(handler.handle(request)).await;
    if let Some(slot) = slot
        && !response.status().is_redirection()
    {
        let mut head = response_head(&response, id)?;
        head.handoff = Some(slot.publish(response)?);
        tx.send(head).await.map_err(|_| ())?;
        return tx.send(Frame::new(id, Kind::End)).await.map_err(|_| ());
    }
    send_response(response, id, tx).await
}

fn response_head(response: &Response, id: u64) -> Result<Frame, ()> {
    let mut head = Frame::new(id, Kind::Res);
    head.status = Some(response.status().as_u16());
    head.headers = Some(
        response
            .headers()
            .iter()
            .map(|(k, v)| v.to_str().map(|v| (k.to_string(), v.to_owned())))
            .collect::<Result<_, _>>()
            .map_err(|_| ())?,
    );
    Ok(head)
}

async fn send_response(response: Response, id: u64, tx: mpsc::Sender<Frame>) -> Result<(), ()> {
    tx.send(response_head(&response, id)?)
        .await
        .map_err(|_| ())?;
    let mut stream = response.into_body().into_data_stream();
    while let Some(bytes) = stream.next().await {
        let bytes = bytes.map_err(|_| ())?;
        for chunk in bytes.chunks(CHUNK) {
            let mut frame = Frame::new(id, Kind::Chunk);
            frame.payload = Bytes::copy_from_slice(chunk);
            tx.send(frame).await.map_err(|_| ())?;
        }
    }
    tx.send(Frame::new(id, Kind::End)).await.map_err(|_| ())
}

/// What the socket's task and a step running on a blocking thread share about one
/// pairing attempt. Locked for a moment at a time, and after the node lock when both
/// are held.
#[derive(Default)]
struct Pending {
    /// The device of a counted attempt the node has not yet audited an outcome for.
    /// Empty while a step holds it on a blocking thread.
    device: Option<String>,
    /// The socket's task has left the attempt; whoever holds `device` audits it.
    gone: bool,
}

/// One pairing attempt on `/ws/pair`. Each step that reads or writes the node runs on a
/// blocking thread through [`Attempt::step`], which keeps the record of whether the
/// attempt still needs an "abandoned" audit row in the same critical section as the
/// step's own write. Dropping the attempt, on any path, audits a counted attempt the
/// node has not audited itself, exactly once.
pub(crate) struct Attempt {
    handler: Handler,
    peer: Peer,
    state: Arc<Mutex<Pending>>,
}

/// The audit of an abandoned attempt, as a value: dropping it writes the row unless
/// [`Abandon::record`] already did. A job handed to a blocking thread that the runtime
/// discards unrun therefore still writes it.
struct Abandon {
    handler: Handler,
    peer: Peer,
    device: Option<String>,
}

impl Abandon {
    /// Write the row with the node already in hand.
    fn record(&mut self, node: &mut Node) {
        if let Some(device) = self.device.take()
            && node.pairing_abandon(&device, self.peer.0.ip()).is_err()
        {
            eprintln!("privatium: could not record an abandoned pairing attempt");
        }
    }

    /// Write the row away from the calling thread when a runtime is present, so a
    /// runtime thread never waits for the node lock; with no runtime, write it here.
    fn hand_off(self) -> Option<JoinHandle<()>> {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => Some(runtime.spawn_blocking(move || drop(self))),
            Err(_) => {
                drop(self);
                None
            }
        }
    }
}

impl Drop for Abandon {
    fn drop(&mut self) {
        if self.device.is_some() {
            let handler = self.handler.clone();
            self.record(&mut handler.lock());
        }
    }
}

/// One step's hold on the attempt's device while the step runs on a blocking thread.
struct Running {
    handler: Handler,
    peer: Peer,
    state: Arc<Mutex<Pending>>,
    device: Option<String>,
    settled: bool,
}

impl Running {
    /// Give the device back to the attempt, or audit it when the attempt has gone. The
    /// caller holds the node lock, so this and the step's write are one critical
    /// section.
    fn settle(&mut self, node: &mut Node) {
        self.settled = true;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.gone {
            drop(state);
            Abandon {
                handler: self.handler.clone(),
                peer: self.peer,
                device: self.device.take(),
            }
            .record(node);
        } else {
            state.device = self.device.take();
        }
    }
}

impl Drop for Running {
    /// A step the runtime discarded before it ran: nothing holds the node lock here.
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.gone {
            drop(state);
            drop(Abandon {
                handler: self.handler.clone(),
                peer: self.peer,
                device: self.device.take(),
            });
        } else {
            state.device = self.device.take();
        }
    }
}

impl Attempt {
    pub(crate) fn new(handler: Handler, peer: Peer) -> Self {
        Self {
            handler,
            peer,
            state: Arc::default(),
        }
    }

    /// Run one step of the exchange under the node lock on a blocking thread. `work`
    /// gets the node and the attempt's device: it sets the device when the node starts
    /// counting the attempt and clears it when the node has audited an outcome.
    ///
    /// The step finishes once started, whether or not the caller still waits. A caller
    /// dropped while it runs loses the returned value and nothing else: the device is
    /// as `work` left it, and when the attempt itself is dropped meanwhile the step
    /// audits a device still set before it releases the node lock.
    pub(crate) async fn step<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Node, &mut Option<String>) -> T + Send + 'static,
    ) -> T {
        let device = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .device
            .take();
        let mut running = Running {
            handler: self.handler.clone(),
            peer: self.peer,
            state: Arc::clone(&self.state),
            device,
            settled: false,
        };
        self.handler
            .with_node(move |node| {
                // A panic in `work` is held until the device is settled, so the node
                // lock is never taken again by this thread while it unwinds.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(node, &mut running.device)
                }));
                running.settle(node);
                match outcome {
                    Ok(value) => value,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            })
            .await
    }

    /// Leave the attempt: a device no step holds is audited as abandoned on a blocking
    /// thread, and the returned handle finishes when the row is written; a device a
    /// running step holds is audited by that step. Calling this again does nothing.
    pub(crate) fn release(&self) -> Option<JoinHandle<()>> {
        let device = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.gone = true;
            state.device.take()
        };
        device.and_then(|device| {
            Abandon {
                handler: self.handler.clone(),
                peer: self.peer,
                device: Some(device),
            }
            .hand_off()
        })
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Not awaited: `drop` cannot wait, and the blocking thread needs no one to.
        let _ = self.release();
    }
}

/// What the node made of the peer's sealed message, with a node's `admit` already
/// sealed when this node is the one admitting.
enum Finished {
    Device,
    Admit(AdmitPending, Vec<u8>),
    Join(Admission),
}

/// Drive the pairing messages with one bounded lifetime — six for a device, eight for a
/// node, in whichever direction §2.3.1 decided. A counted attempt whose peer disconnects
/// or falls silent is audited through the node as abandoned, including on task
/// cancellation; an outcome the node itself audited — a wrong code, a replaced code, a
/// closed window, a refused registration, a success — is not audited twice.
pub async fn serve_ws_pair(handler: Handler, peer: Peer, mut socket: WebSocket) {
    let attempt = Attempt::new(handler.clone(), peer);
    let source = peer.0.ip();
    let run = async {
        let now = jiff::Timestamp::now();
        let hello = handler.peek(move |node| node.pairing_hello(now)).await;
        socket
            .send(Message::Text(hello.into()))
            .await
            .map_err(|_| crate::pair::PairError::Format)?;
        if !handler.peek(move |node| node.pairing_open(now)).await {
            return Err(crate::pair::PairError::Closed.into());
        }
        let Message::Text(start) = receive(&mut socket)
            .await
            .map_err(|_| crate::pair::PairError::Format)?
        else {
            return Err(crate::pair::PairError::Format.into());
        };
        let (exchange, reply) = attempt
            .step(move |node, device| {
                let begun = node.pairing_begin(source, jiff::Timestamp::now(), &start)?;
                *device = Some(begun.0.device().to_owned());
                Ok::<_, crate::Error>(begun)
            })
            .await?;
        socket
            .send(Message::Text(reply.into()))
            .await
            .map_err(|_| crate::pair::PairError::Format)?;
        let Message::Text(confirm) = receive(&mut socket)
            .await
            .map_err(|_| crate::pair::PairError::Format)?
        else {
            return Err(crate::pair::PairError::Format.into());
        };
        let (sealed, bytes) = attempt
            .step(move |node, device| {
                let confirmed = node.pairing_confirm(exchange, &confirm, jiff::Timestamp::now());
                if confirmed.is_err() {
                    // The node audited the refusal, whichever it was.
                    *device = None;
                }
                confirmed
            })
            .await?;
        socket
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(|_| crate::pair::PairError::Format)?;
        let Message::Binary(bytes) = receive(&mut socket)
            .await
            .map_err(|_| crate::pair::PairError::Format)?
        else {
            return Err(crate::pair::PairError::Format.into());
        };
        // Every outcome of a registration is audited by the node itself. A node's
        // admission keeps the device until its row is written or its adoption done, so
        // a peer that leaves between its sealed message and `joined` is audited once.
        let finished = attempt
            .step(move |node, device| {
                match node.pairing_finish(sealed, &bytes, jiff::Timestamp::now()) {
                    Err(error) => {
                        *device = None;
                        Err(error)
                    }
                    Ok(PairOutcome::Device(_)) => {
                        *device = None;
                        Ok(Finished::Device)
                    }
                    Ok(PairOutcome::Admit(admission)) => {
                        let (pending, bytes) =
                            node.pairing_admit(admission, jiff::Timestamp::now())?;
                        Ok(Finished::Admit(pending, bytes))
                    }
                    Ok(PairOutcome::Join(admission)) => Ok(Finished::Join(admission)),
                }
            })
            .await?;
        match finished {
            Finished::Device => Ok("paired"),
            Finished::Admit(pending, bytes) => {
                socket
                    .send(Message::Binary(bytes.into()))
                    .await
                    .map_err(|_| crate::pair::PairError::Format)?;
                let Message::Binary(joined) = receive(&mut socket)
                    .await
                    .map_err(|_| crate::pair::PairError::Format)?
                else {
                    return Err(crate::pair::PairError::Format.into());
                };
                attempt
                    .step(move |node, device| {
                        let written =
                            node.pairing_admitted(pending, &joined, jiff::Timestamp::now());
                        *device = None;
                        written.map(|_| "admitted")
                    })
                    .await
            }
            Finished::Join(admission) => {
                let Message::Binary(admit) = receive(&mut socket)
                    .await
                    .map_err(|_| crate::pair::PairError::Format)?
                else {
                    return Err(crate::pair::PairError::Format.into());
                };
                let (_, bytes) = attempt
                    .step(move |node, device| {
                        let adopted = node.pairing_adopt(admission, &admit, jiff::Timestamp::now());
                        *device = None;
                        adopted
                    })
                    .await?;
                socket
                    .send(Message::Binary(bytes.into()))
                    .await
                    .map_err(|_| crate::pair::PairError::Format)?;
                Ok("joined")
            }
        }
    };
    let result: Result<crate::Result<&str>, _> =
        tokio::time::timeout(handler.timeouts.pairing, run).await;
    // An attempt that ended without an outcome is audited before the socket is closed.
    // A step still running when the time ran out audits it as that step ends.
    if let Some(audited) = attempt.release() {
        let _ = audited.await;
    }
    let (code, reason) = match result {
        Ok(Ok(outcome)) => (1000, outcome.to_owned()),
        Ok(Err(crate::Error::Pair(e))) => (e.close_code(), e.to_string()),
        Ok(Err(error @ (crate::Error::CertificateExpired | crate::Error::NodeRevoked))) => {
            (4403, error.to_string())
        }
        _ => (
            4400,
            "pairing could not finish; open pairing on the node and try again".to_owned(),
        ),
    };
    close(&mut socket, code, &reason).await;
}
