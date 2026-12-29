// This file is part of Privatium
// crates/privatium/tests/adapter.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: The axum adapter against ADR 0003 and spec/cli.md §2: it binds every interface, it adds
//          nothing the core does not answer, it forwards the core's streamed body frames
//          verbatim, it never buffers a request body the core did not ask for, and it bounds the
//          connections it holds open and how long one may wait before it sends a request. Raw
//          TCP on the client side, so nothing here depends on an HTTP client.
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

// AGENTS.md, Style: unwrap() is permitted in tests, and a test that hides a failure
// behind `?` is worse than one that panics with a line number.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use privatium::adapter;
use privatium_core::{AppRoot, Body, Handler, Node, Peer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// The repository's `apps/`.
fn repo_apps_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("apps")
}

/// A node with the reference apps and one local Tier 2 app holding a 4 MiB file.
fn handler(root: &tempfile::TempDir) -> Arc<Handler> {
    let mut node = Node::open(root.path()).unwrap();
    let apps = node.paths().apps_dir();
    let big = apps.join("big");
    fs::create_dir_all(big.join("web")).unwrap();
    fs::write(
        big.join("app.toml"),
        "[app]\nslug = \"big\"\ntitle = \"Big\"\nversion = \"1.0.0\"\napi = 1\ntier = \"web\"\n",
    )
    .unwrap();
    fs::write(big.join("web").join("index.html"), "<p>big</p>").unwrap();
    fs::write(big.join("web").join("big.bin"), vec![b'x'; 4 * 1024 * 1024]).unwrap();
    let roots = [AppRoot::local(apps), AppRoot::bundled(repo_apps_dir())];
    let report = node.load_apps(&roots).unwrap();
    Arc::new(Handler::new(node, report))
}

/// Bind port 0, serve on a task, and hand back where.
async fn serve(handler: Arc<Handler>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = adapter::bind(0).await.unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));
    let task = tokio::spawn(async move {
        let _ = adapter::serve(listener, handler).await;
    });
    (addr, task)
}

/// [`serve`] with the given limits.
async fn serve_with(
    handler: Arc<Handler>,
    limits: adapter::Limits,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = adapter::bind(0).await.unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));
    let task = tokio::spawn(async move {
        let _ = adapter::serve_with(listener, handler, limits).await;
    });
    (addr, task)
}

/// Whether the server closes `stream` within `within` of the last byte it sent: a read
/// that ends or fails, rather than one that waits. Bytes that arrive first, such as an
/// answer, are read and skipped.
async fn closed_by_server(stream: &mut TcpStream, within: Duration) -> bool {
    let mut buffer = [0u8; 4096];
    loop {
        match tokio::time::timeout(within, stream.read(&mut buffer)).await {
            Err(_) => return false,
            Ok(Ok(0) | Err(_)) => return true,
            Ok(Ok(_)) => {}
        }
    }
}

/// A health request on a connection kept open, and the status of its answer.
async fn health_on(stream: &mut TcpStream, addr: SocketAddr) -> Option<u16> {
    let request = format!(
        "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
        addr.port()
    );
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buffer))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..split]).into_owned();
            let length: usize = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())?;
            if raw.len() >= split + 4 + length {
                return head.split(' ').nth(1)?.parse().ok();
            }
        }
    }
}

/// Connect until a health request is answered, for up to ten seconds: the place a closed
/// connection held is given back once the server has seen it close.
async fn answered_within_ten_seconds(addr: SocketAddr) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        if health_on(&mut stream, addr).await == Some(200) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A connection that sends no request, or stops partway through one, or keeps quiet after
/// its answer, is closed once the wait for a request runs out, so it cannot hold one of
/// the process's open files for as long as its sender likes.
#[tokio::test]
async fn test_a_connection_that_sends_no_request_is_closed() {
    let root = tempfile::tempdir().unwrap();
    let limits = adapter::Limits {
        request_wait: Duration::from_millis(500),
        ..adapter::Limits::STANDARD
    };
    let (addr, task) = serve_with(handler(&root), limits).await;

    let mut silent = TcpStream::connect(addr).await.unwrap();
    assert!(closed_by_server(&mut silent, Duration::from_secs(5)).await);

    let mut partial = TcpStream::connect(addr).await.unwrap();
    partial.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    assert!(closed_by_server(&mut partial, Duration::from_secs(5)).await);

    let mut kept = TcpStream::connect(addr).await.unwrap();
    assert_eq!(health_on(&mut kept, addr).await, Some(200));
    assert!(closed_by_server(&mut kept, Duration::from_secs(5)).await);
    task.abort();
}

/// Past the number of connections this machine may hold open, a new one is closed at
/// once, and the place a closed connection held is given back.
#[tokio::test]
async fn test_connections_past_the_limit_are_closed_and_places_come_back() {
    let root = tempfile::tempdir().unwrap();
    let limits = adapter::Limits {
        this_machine: 2,
        ..adapter::Limits::STANDARD
    };
    let (addr, task) = serve_with(handler(&root), limits).await;

    let mut first = TcpStream::connect(addr).await.unwrap();
    let second = TcpStream::connect(addr).await.unwrap();
    // Both hold a place: the first is answered while the second waits.
    assert_eq!(health_on(&mut first, addr).await, Some(200));
    let mut third = TcpStream::connect(addr).await.unwrap();
    assert!(closed_by_server(&mut third, Duration::from_secs(5)).await);

    drop(second);
    assert!(answered_within_ten_seconds(addr).await);
    task.abort();
}

/// A connection upgraded to a WebSocket still holds its place, because it still holds an
/// open file, and gives it back when it closes.
#[tokio::test]
async fn test_an_open_websocket_keeps_its_place() {
    let root = tempfile::tempdir().unwrap();
    let limits = adapter::Limits {
        this_machine: 1,
        ..adapter::Limits::STANDARD
    };
    let (addr, task) = serve_with(handler(&root), limits).await;

    let mut socket = TcpStream::connect(addr).await.unwrap();
    let upgrade = format!(
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        addr.port()
    );
    socket.write_all(upgrade.as_bytes()).await.unwrap();
    let mut buffer = [0u8; 1024];
    let read = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    let answer = String::from_utf8_lossy(&buffer[..read]).into_owned();
    assert!(answer.starts_with("HTTP/1.1 101 "), "{answer}");

    let mut other = TcpStream::connect(addr).await.unwrap();
    assert!(closed_by_server(&mut other, Duration::from_secs(5)).await);

    drop(socket);
    assert!(answered_within_ten_seconds(addr).await);
    task.abort();
}

/// One request over a fresh connection, closed by the server: status line, headers, body.
async fn fetch(
    addr: SocketAddr,
    method: &str,
    path: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    parse(&raw)
}

fn parse(raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let body = raw[split + 4..].to_vec();
    (status, headers, body)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// `spec/cli.md §2` — both address families bind every interface on the same port.
#[tokio::test]
async fn test_adapter_binds_every_interface() {
    assert_eq!(adapter::BIND_IP, Ipv4Addr::UNSPECIFIED);
    let listener = adapter::bind(0).await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_unspecified(), "{addr}");
    assert_eq!(addr.ip(), Ipv4Addr::UNSPECIFIED);
    let announced = adapter::announce(addr);
    assert!(
        announced.contains(&format!(":{}/", addr.port())),
        "{announced}"
    );
    assert!(
        announced.contains("local browser at http://127.0.0.1:"),
        "{announced}"
    );
    // The port is the OS's here; a real start takes it from config and never from a --bind.
    assert_ne!(addr.port(), 0);
    if let Some(v6) = listener.ipv6_addr().unwrap() {
        assert!(v6.ip().is_unspecified());
        assert_eq!(v6.port(), addr.port());
        assert!(
            TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, v6.port()))
                .await
                .is_ok()
        );
    }
}

/// ADR 0003 — the adapter adds no route and rewrites no path: for every path, known or
/// not, the socket answers with exactly what `handle` answers in-process.
#[tokio::test]
async fn test_adapter_registers_no_routes_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let (addr, task) = serve(Arc::clone(&handler)).await;

    for (method, path) in [
        ("GET", "/"),
        ("GET", "/settings"),
        ("GET", "/settings/apps"),
        ("GET", "/api/v1/health"),
        ("GET", "/api/v1/manifest"),
        ("GET", "/skills/privatium-overview.md"),
        ("GET", "/static/shell.css"),
        ("GET", "/a/big/"),
        ("GET", "/a/sketch/style.css"),
        ("GET", "/a/hello/"),
        ("GET", "/a/sketch"),
        ("GET", "/nope"),
        ("GET", "/api/anything"),
        ("GET", "/a/nope/"),
        ("GET", "/settings/../etc/passwd"),
        ("POST", "/"),
        ("DELETE", "/api/v1/health"),
        ("GET", "/settings/apps/hello/seed"),
    ] {
        let (status, headers, body) = fetch(addr, method, path).await;
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("127.0.0.1:{}", addr.port()))
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(Peer(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
        let direct = handler.handle(request).await;
        assert_eq!(status, direct.status().as_u16(), "{method} {path}");
        for name in [
            "content-security-policy",
            "content-type",
            "cache-control",
            "x-content-type-options",
            "referrer-policy",
            "location",
            "allow",
        ] {
            let expected = direct
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned());
            assert_eq!(
                header(&headers, name).map(str::to_owned),
                expected,
                "{method} {path}: {name}"
            );
        }
        let expected = axum::body::to_bytes(direct.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, expected.to_vec(), "{method} {path}: body");
    }
    task.abort();
}

/// ADR 0003 — the core's body is a stream of frames and the adapter forwards them as they
/// come; a file larger than any one frame arrives whole and unchanged. The framing itself
/// is proved on the core (`tests/wire.rs`); this is the transport's half of it.
#[tokio::test]
async fn test_response_body_streams_without_buffering() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let (addr, task) = serve(handler).await;
    let (status, headers, body) = fetch(addr, "GET", "/a/big/big.bin").await;
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-length"), Some("4194304"));
    assert_eq!(body.len(), 4 * 1024 * 1024);
    assert!(body.iter().all(|b| *b == b'x'));
    task.abort();
}

/// ADR 0003 — a request body is a stream the core reads as far as it wants, and no further.
///
/// Two shapes. With a declared `Content-Length` past the form limit and `Expect:
/// 100-continue`, the core refuses on the headers alone: no `100 Continue` is ever sent,
/// the client sends no body, and the 413 arrives with nothing buffered. Without a declared
/// length — chunked — the core reads up to the limit and stops; the client observes the
/// server stop consuming long before the body is complete. (The 413 on that path is
/// written and then the connection closes with unread bytes behind it, which on Windows
/// resets the socket and drops the answer from the client's buffer, so only the stalled
/// write is asserted there.)
#[tokio::test]
async fn test_large_request_body_never_fully_buffered() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let (addr, task) = serve(handler).await;
    const TOTAL: usize = 64 * 1024 * 1024;

    // Declared length: refused before a byte of the body is asked for.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /settings/apps/hello/seed HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {TOTAL}\r\n\
         Expect: 100-continue\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    assert!(text.starts_with("HTTP/1.1 413 "), "answer: {text:?}");
    assert!(
        !text.contains("100 Continue"),
        "the body was asked for: {text:?}"
    );

    // Undeclared length: read to the limit, then not at all.
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let head = format!(
        "POST /settings/apps/hello/seed HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nTransfer-Encoding: chunked\r\n\r\n",
        addr.port()
    );
    writer.write_all(head.as_bytes()).await.unwrap();
    let response = tokio::spawn(async move {
        let mut raw = Vec::new();
        let _ = reader.read_to_end(&mut raw).await;
        raw
    });
    let payload = vec![b'a'; 64 * 1024];
    let chunk = [
        format!("{:x}\r\n", payload.len()).into_bytes(),
        payload,
        b"\r\n".to_vec(),
    ]
    .concat();
    let mut written = 0usize;
    while written < TOTAL {
        if response.is_finished() {
            break;
        }
        match tokio::time::timeout(Duration::from_millis(250), writer.write_all(&chunk)).await {
            Ok(Ok(())) => written += chunk.len(),
            // The server answered and closed; the kernel refuses the rest.
            Ok(Err(_)) => break,
            // The server stopped reading and the buffers are full — the same thing.
            Err(_) => break,
        }
    }
    drop(writer);
    let raw = tokio::time::timeout(Duration::from_secs(10), response)
        .await
        .unwrap()
        .unwrap();
    assert!(
        written < TOTAL / 4,
        "{written} of {TOTAL} bytes were accepted before the server stopped reading"
    );
    let text = String::from_utf8_lossy(&raw);
    if !text.is_empty() {
        assert!(text.starts_with("HTTP/1.1 413 "), "answer: {text:?}");
    }
    task.abort();
}
