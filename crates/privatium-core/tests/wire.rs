// This file is part of Privatium
// crates/privatium-core/tests/wire.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: core::handle against spec/protocol.md §9 and ADR 0003 — every route reachable with no
//          listener, the headers of §9.3 on every response, nothing leaked unauthenticated
//          (§9.2), solo mode at `/` with the framework prefixes winning (§9.1), Tier 2 served
//          under its own CSP (spec/app-contract.md §5.4), the standard chrome inserted into
//          the documents an app owns at their three anchors unless the manifest declines it
//          (§5), the first-start question and the seed behind a POST on the launcher (§9),
//          and bodies that stream. Tier 1 routes are
//          tests/lua.rs.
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

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::net::SocketAddr;
use std::pin::Pin;

use axum::body::{HttpBody as _, to_bytes};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, HOST,
    IF_NONE_MATCH, LOCATION, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{Method, StatusCode};
use common::a11y::{self, Unit};
use common::{
    APP, event, hand_append, lua_manifest, repo_apps_dir, ts_offset_secs, write_app, write_web_app,
};
use privatium_core::app::Warning;
use privatium_core::http::apps as app_router;
use privatium_core::http::assets;
use privatium_core::{AppRoot, Body, Handler, LoadReport, Node, Peer, Request, Response};

/// `spec/protocol.md §9.3`, verbatim.
const DEFAULT_CSP: &str = "default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// A node with the three reference apps loaded as bundled, plus whatever `local` holds.
fn open(root: &tempfile::TempDir) -> (Node, LoadReport) {
    let mut node = Node::open(root.path()).unwrap();
    let roots = [
        AppRoot::local(node.paths().apps_dir()),
        AppRoot::bundled(repo_apps_dir()),
    ];
    let report = node.load_apps(&roots).unwrap();
    (node, report)
}

fn handler(root: &tempfile::TempDir) -> Handler {
    let (node, report) = open(root);
    Handler::new(node, report)
}

/// A solo node for `app`, with the reference apps available to it.
fn solo(root: &tempfile::TempDir, app: &str) -> Handler {
    fs::write(
        root.path().join("config.toml"),
        format!("[node]\nmode = \"solo\"\napp = \"{app}\"\n"),
    )
    .unwrap();
    handler(root)
}

fn request(method: Method, path: &str) -> Request {
    axum::http::Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

fn get(path: &str) -> Request {
    request(Method::GET, path)
}

fn with_host(mut request: Request, host: &str) -> Request {
    request.headers_mut().insert(HOST, host.parse().unwrap());
    request
}

fn with_peer(mut request: Request, addr: &str) -> Request {
    let addr: SocketAddr = addr.parse().unwrap();
    request.extensions_mut().insert(Peer(addr));
    request
}

async fn body_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn header<'a>(response: &'a Response, name: &axum::http::HeaderName) -> &'a str {
    response
        .headers()
        .get(name)
        .map(|v| v.to_str().unwrap())
        .unwrap_or_default()
}

/// The paths every test reaches for, with the status a fresh host-mode node answers.
const HOST_ROUTES: &[(&str, u16)] = &[
    ("/api/v1/sync/heads", 403),
    ("/api/v1/sync/pull", 403),
    ("/api/v1/sync/push", 403),
    ("/", 200),
    ("/settings", 200),
    ("/settings/apps", 200),
    ("/settings/data", 200),
    ("/settings/devices", 200),
    ("/api/v1/health", 200),
    ("/api/v1/manifest", 200),
    ("/skills/privatium-overview.md", 200),
    ("/skills/bundle.zip", 200),
    ("/static/shell.css", 200),
    ("/static/htmx.min.js", 200),
    ("/a/sketch/", 200),
    ("/a/sketch/style.css", 200),
    ("/a/hello/", 200),
    ("/a/animals/static/animals.css", 200),
    ("/a/animals/play", 404),
    ("/a/sketch", 308),
    ("/a/nope/", 404),
    ("/a/", 404),
    ("/nope", 404),
    ("/api/nope", 404),
    ("/skills/nope.md", 404),
    ("/static/pv.js", 200),
    ("/a/sketch/api/node", 200),
    ("/a/hello/api/schema", 200),
    ("/a/sketch/api/nope", 404),
    ("/settings/nope", 404),
];

// ---------------------------------------------------------------------------------------
// §9.1 — every prefix, through handle, with no socket
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §9.1`, ADR 0003 — every namespace answers through `handle`, an
/// unknown slug is a 404 and not a panic, and a Tier 1 view renders inside the
/// framework's page frame (`spec/lua-api.md §4.1`).
#[tokio::test]
async fn test_spec_9_1_every_prefix_reachable_through_handle() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    for (path, status) in HOST_ROUTES {
        let response = handler.handle(get(path)).await;
        assert_eq!(response.status().as_u16(), *status, "{path}");
    }
    let redirect = handler.handle(get("/a/sketch")).await;
    assert_eq!(header(&redirect, &LOCATION), "/a/sketch/");
    let tier1 = handler.handle(get("/a/hello/")).await;
    let text = body_of(tier1).await;
    assert!(text.starts_with("<!doctype html>"), "{text}");
    assert!(text.contains("<title>Hello — Privatium</title>"), "{text}");
    assert!(text.contains("We haven't met yet."), "{text}");
    assert!(text.contains("href=\"/a/hello/edit\""), "{text}");

    // HEAD answers like GET without a body; the wrong method says which would work.
    let head = handler.handle(request(Method::HEAD, "/settings")).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(&head, &CONTENT_TYPE), "text/html; charset=utf-8");
    assert!(body_of(head).await.is_empty());
    let post = handler.handle(request(Method::POST, "/")).await;
    assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header(&post, &axum::http::header::ALLOW), "GET, HEAD");
    let delete = handler
        .handle(request(Method::DELETE, "/api/v1/health"))
        .await;
    assert_eq!(delete.status(), StatusCode::METHOD_NOT_ALLOWED);
}

// ---------------------------------------------------------------------------------------
// §9.2 — unauthenticated endpoints leak nothing
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §9.2` — health is `{"v":1,"id":"..."}` only; the manifest is the ID,
/// the name, the app index and the pair flag with no counts, timestamps or content; and a
/// caller that is not this machine gets a 403 from every route that says nothing at all
/// (`docs/plans/phase-1.md §2.2`).
#[tokio::test]
async fn test_spec_9_2_unauthenticated_leaks_nothing() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let id = handler.node().lock().unwrap().id().as_str().to_owned();

    let health = handler.handle(get("/api/v1/health")).await;
    assert_eq!(header(&health, &CONTENT_TYPE), "application/json");
    let health: serde_json::Value = serde_json::from_str(&body_of(health).await).unwrap();
    assert_eq!(health, serde_json::json!({ "v": 1, "id": id }));

    let manifest = handler.handle(get("/api/v1/manifest")).await;
    let manifest: serde_json::Value = serde_json::from_str(&body_of(manifest).await).unwrap();
    let keys: BTreeSet<&str> = manifest
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        ["v", "id", "name", "apps", "pair"].into_iter().collect()
    );
    assert_eq!(manifest["v"], 1);
    assert_eq!(manifest["id"], id);
    // No display name is set, so the Node ID stands in for it.
    assert_eq!(manifest["name"], id);
    assert_eq!(manifest["pair"], false);
    let apps = manifest["apps"].as_array().unwrap();
    let slugs: Vec<&str> = apps.iter().map(|a| a["slug"].as_str().unwrap()).collect();
    assert_eq!(slugs, ["animals", "hello", "pantry", "sketch"]);
    for app in apps {
        let keys: BTreeSet<&str> = app
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            keys.is_subset(&["slug", "title", "icon"].into_iter().collect()),
            "{keys:?}"
        );
    }
    assert_eq!(apps[3]["title"], "Sketch");
    assert_eq!(apps[3]["icon"], "pencil-square");
    let text = manifest.to_string();
    for forbidden in ["count", "_at", "seq", "lam", "display_name", "profile"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }

    // Outside the bootstrap set, an unauthenticated peer that names the node by its mDNS
    // name sees a pairing refusal (§8.4).
    let mdns_name = format!("{id}.local:8420");
    for (path, _) in HOST_ROUTES {
        if path.starts_with("/static/")
            || matches!(
                *path,
                "/api/v1/health"
                    | "/api/v1/manifest"
                    | "/a/sketch/"
                    | "/a/sketch/style.css"
                    | "/a/animals/static/animals.css"
            )
        {
            continue;
        }
        let response = handler
            .handle(with_host(
                with_peer(get(path), "192.168.1.5:40000"),
                &mdns_name,
            ))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        let text = body_of(response).await;
        assert!(text.contains("pair this device"), "{path}: {text}");
        assert!(!text.contains(&id), "{path}: {text}");
        assert!(!text.contains("Sketch"), "{path}: {text}");
    }
    // Loopback with a Host that is not this machine — DNS rebinding — is refused too.
    let rebound = handler
        .handle(with_host(
            with_peer(get("/settings"), "127.0.0.1:40000"),
            "evil.example:8420",
        ))
        .await;
    assert_eq!(rebound.status(), StatusCode::FORBIDDEN);
    // Loopback with a loopback Host, or no peer at all (in-process), is this space.
    for request in [
        with_host(
            with_peer(get("/settings"), "127.0.0.1:40000"),
            "localhost:8420",
        ),
        with_peer(get("/settings"), "127.0.0.1:40000"),
        get("/settings"),
    ] {
        assert_eq!(handler.handle(request).await.status(), StatusCode::OK);
    }
}

// ---------------------------------------------------------------------------------------
// §9.3 — headers on every response
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §9.3` — the CSP, `nosniff` and `no-referrer` on every response, the
/// shell's being the default verbatim; `no-store` on everything but the embedded assets
/// and the skill documents; the shell never relaxes the default for itself.
#[tokio::test]
async fn test_spec_9_3_headers_present() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let mut requests: Vec<Request> = HOST_ROUTES.iter().map(|(path, _)| get(path)).collect();
    requests.push(request(Method::POST, "/"));
    requests.push(request(Method::GET, "/settings/apps/hello/seed"));
    requests.push(with_peer(get("/"), "10.0.0.1:1"));
    for request in requests {
        let path = request.uri().path().to_owned();
        let response = handler.handle(request).await;
        assert_eq!(
            header(&response, &X_CONTENT_TYPE_OPTIONS),
            "nosniff",
            "{path}"
        );
        assert_eq!(header(&response, &REFERRER_POLICY), "no-referrer", "{path}");
        let csp = header(&response, &CONTENT_SECURITY_POLICY).to_owned();
        assert!(!csp.is_empty(), "{path}: no CSP");
        let cacheable = path.starts_with("/static/") || path.starts_with("/skills/");
        let cache = header(&response, &CACHE_CONTROL);
        if cacheable && response.status() == StatusCode::OK {
            assert_eq!(cache, "no-cache", "{path}");
        } else {
            assert_eq!(cache, "no-store", "{path}");
        }
        if !path.starts_with("/a/") {
            assert_eq!(csp, DEFAULT_CSP, "{path}");
        }
    }

    // The shell's own pages carry no inline script or style, which is what lets §9.3
    // apply to them exactly as written.
    for path in [
        "/",
        "/settings",
        "/settings/apps",
        "/settings/data",
        "/settings/devices",
    ] {
        let html = body_of(handler.handle(get(path)).await).await;
        assert!(!html.contains("<script>"), "{path}: inline script");
        assert!(!html.contains(" style=\""), "{path}: inline style");
        assert!(!html.contains(" onclick="), "{path}: inline handler");
        assert!(html.contains(&assets::versioned("htmx.min.js")), "{path}");
        assert!(html.contains(&assets::versioned("shell.css")), "{path}");
        assert!(html.contains("<html lang=\"en\">"), "{path}");
    }
}

/// `spec/app-contract.md §5.4` — an app response carries exactly
/// `App::csp().header_for(origin)`, rendered against the request's `Host`, and never the
/// load-time `header()`.
#[tokio::test]
async fn test_app_response_carries_header_for_origin() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let (expected_host, expected_default, load_time) = {
        let node = handler.node().lock().unwrap();
        let sketch = node.app("sketch").unwrap();
        (
            sketch.csp().header_for("http://localhost:9999"),
            sketch.csp().header_for("http://127.0.0.1:8420"),
            sketch.csp().header().to_owned(),
        )
    };
    let with = handler
        .handle(with_host(get("/a/sketch/"), "localhost:9999"))
        .await;
    assert_eq!(header(&with, &CONTENT_SECURITY_POLICY), expected_host);
    assert!(
        expected_host
            .contains("script-src http://localhost:9999/a/sketch/ http://localhost:9999/static/")
    );
    assert_ne!(expected_host, load_time);

    // No Host, or one that could not go into a header: the node's own loopback origin.
    let without = handler.handle(get("/a/sketch/")).await;
    assert_eq!(header(&without, &CONTENT_SECURITY_POLICY), expected_default);
    let injected = handler
        .handle(with_host(get("/a/sketch/"), "x; script-src *"))
        .await;
    assert_eq!(
        header(&injected, &CONTENT_SECURITY_POLICY),
        expected_default
    );

    // Every response beneath the mount, including a 404 and a Tier 1 page, and no-store.
    for path in ["/a/sketch/style.css", "/a/sketch/missing.js", "/a/hello/"] {
        let response = handler.handle(get(path)).await;
        let csp = header(&response, &CONTENT_SECURITY_POLICY).to_owned();
        assert!(
            csp.contains("script-src http://127.0.0.1:8420/a/"),
            "{path}: {csp}"
        );
        assert!(
            csp.contains("http://127.0.0.1:8420/static/"),
            "{path}: {csp}"
        );
        assert_eq!(header(&response, &CACHE_CONTROL), "no-store", "{path}");
    }
}

// ---------------------------------------------------------------------------------------
// §5 — Tier 2 served as-is
// ---------------------------------------------------------------------------------------

/// `spec/app-contract.md §5` — `web/index.html` at the mount point, everything under
/// `web/` as-is with its content type, and nothing outside `web/` however the path is
/// spelled. The body of a large file arrives in frames, not as one buffer.
#[tokio::test]
async fn test_tier2_index_at_mount_and_nothing_outside_web() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let web = repo_apps_dir().join("sketch").join("web");

    let index = handler.handle(get("/a/sketch/")).await;
    assert_eq!(index.status(), StatusCode::OK);
    assert!(header(&index, &CONTENT_TYPE).starts_with("text/html"));
    assert_eq!(
        body_of(index).await,
        fs::read_to_string(web.join("index.html")).unwrap()
    );
    let css = handler.handle(get("/a/sketch/style.css")).await;
    assert!(
        header(&css, &CONTENT_TYPE).starts_with("text/css"),
        "{}",
        header(&css, &CONTENT_TYPE)
    );
    assert_eq!(
        body_of(css).await,
        fs::read_to_string(web.join("style.css")).unwrap()
    );
    let js = handler.handle(get("/a/sketch/app.js")).await;
    assert!(header(&js, &CONTENT_TYPE).contains("javascript"));

    for outside in [
        "/a/sketch/app.toml",
        "/a/sketch/../app.toml",
        "/a/sketch/%2e%2e/app.toml",
        "/a/sketch/..%2fapp.toml",
        "/a/sketch/README.md",
        "/a/sketch/../../Cargo.toml",
    ] {
        let response = handler.handle(get(outside)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{outside}");
        let text = body_of(response).await;
        assert!(!text.contains("[app]"), "{outside} leaked the manifest");
        assert!(!text.contains("[workspace]"), "{outside}");
    }
}

/// `docs/security.md §7` — under a Tier 2 app's `web/`, a link whose real target lies
/// outside the app folder is a 404, whether it is the file asked for, a folder on the way
/// to it, or the folder whose `index.html` a trailing slash asks for. A link that stays
/// inside the folder is served, and the load names each link that does not.
#[cfg(unix)]
#[tokio::test]
async fn test_tier2_link_out_of_the_app_folder_is_not_served() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(
        outside.path().join("secret.txt"),
        "SYNTHETIC-OUTSIDE-LINE\n",
    )
    .unwrap();
    fs::write(
        outside.path().join("index.html"),
        "SYNTHETIC-OUTSIDE-INDEX\n",
    )
    .unwrap();
    let apps = privatium_core::Paths::rooted(root.path()).apps_dir();
    let dir = write_web_app(&apps, "webln", &[("web/page.txt", "inside page\n")]);
    symlink("../../../identity/node.key", dir.join("web/k.bin")).unwrap();
    symlink(outside.path(), dir.join("web/shared")).unwrap();
    symlink("page.txt", dir.join("web/alias.txt")).unwrap();

    let (node, report) = open(&root);
    let key = fs::read(node.paths().node_key()).unwrap();
    let named: Vec<&str> = report
        .warnings
        .iter()
        .filter_map(|warning| match warning {
            Warning::LinkOutsideApp { slug, file } if slug == "webln" => Some(file.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(named, ["web/k.bin", "web/shared"]);
    // A linked folder is named as a link, not as a file.
    let folder_warning = report
        .warnings
        .iter()
        .map(ToString::to_string)
        .find(|text| text.contains("web/shared"))
        .unwrap();
    assert!(
        folder_warning.contains("web/shared is a link that points outside the app folder"),
        "{folder_warning}"
    );
    assert!(
        !folder_warning.contains("a file outside"),
        "{folder_warning}"
    );
    let handler = Handler::new(node, report);

    let alias = handler.handle(get("/a/webln/alias.txt")).await;
    assert_eq!(alias.status(), StatusCode::OK);
    assert_eq!(body_of(alias).await, "inside page\n");
    for path in [
        "/a/webln/k.bin",
        "/a/webln/shared/secret.txt",
        "/a/webln/shared/",
        "/a/webln/shared/index.html",
    ] {
        let refused = handler.handle(get(path)).await;
        assert_eq!(refused.status(), StatusCode::NOT_FOUND, "{path}");
        let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
        assert!(
            !bytes.windows(key.len()).any(|w| w == key.as_slice()),
            "{path}"
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("SYNTHETIC-OUTSIDE"),
            "{path}"
        );
    }
}

/// ADR 0003 — `Response` bodies are streams. A 1 MiB file comes back as many frames of at
/// most 64 KiB, the first of them before the rest was read.
#[tokio::test]
async fn test_response_body_streams_without_buffering() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let big = vec![b'x'; 1024 * 1024];
    let dir = write_web_app(&apps, "big", &[]);
    fs::write(dir.join("web").join("big.bin"), &big).unwrap();
    let handler = handler(&root);

    let response = handler.handle(get("/a/big/big.bin")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut sizes = Vec::new();
    loop {
        let frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        match frame {
            None => break,
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    sizes.push(data.len());
                }
            }
            Some(Err(error)) => panic!("{error}"),
        }
    }
    assert_eq!(sizes.iter().sum::<usize>(), big.len());
    assert!(sizes.len() >= 16, "{} frames", sizes.len());
    assert!(sizes.iter().all(|s| *s <= 64 * 1024), "{sizes:?}");
}

// ---------------------------------------------------------------------------------------
// §9.1 — solo mode
// ---------------------------------------------------------------------------------------

/// `spec/app-contract.md §2.2`, `spec/protocol.md §9.1` — the solo app owns `/`, with no
/// `/a/<slug>/` prefix, and in solo mode `header_for` is the default policy because the
/// app is the origin.
#[tokio::test]
async fn test_solo_mode_mounts_at_root() {
    let root = tempfile::tempdir().unwrap();
    let handler = solo(&root, "sketch");
    let web = repo_apps_dir().join("sketch").join("web");

    let index = handler.handle(with_host(get("/"), "127.0.0.1:8420")).await;
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(
        body_of(index).await,
        fs::read_to_string(web.join("index.html")).unwrap()
    );
    let css = handler.handle(get("/style.css")).await;
    assert_eq!(css.status(), StatusCode::OK);
    assert_eq!(header(&css, &CONTENT_SECURITY_POLICY), DEFAULT_CSP);
    {
        let node = handler.node().lock().unwrap();
        let sketch = node.app("sketch").unwrap();
        assert_eq!(sketch.mount(), Some("/"));
        assert_eq!(
            sketch.csp().header_for("http://127.0.0.1:8420"),
            DEFAULT_CSP
        );
        assert!(node.app("hello").unwrap().mount().is_none());
    }
    // The manifest indexes the mounted app only.
    let manifest: serde_json::Value =
        serde_json::from_str(&body_of(handler.handle(get("/api/v1/manifest")).await).await)
            .unwrap();
    assert_eq!(manifest["apps"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["apps"][0]["slug"], "sketch");
}

/// `spec/app-contract.md §5.4`, `spec/protocol.md §9.3` — the solo app's
/// `permissions.cross_origin_isolated` is honoured, not merely accepted: every response
/// of the origin carries `Cross-Origin-Opener-Policy: same-origin` and
/// `Cross-Origin-Embedder-Policy: require-corp`, the framework's own routes included,
/// since both are document-level and the solo app owns the origin. Without the
/// permission neither header appears.
#[tokio::test]
async fn test_spec_app_contract_5_4_cross_origin_isolated_headers_in_solo_mode() {
    let manifest = format!(
        "{}\n[permissions]\ncross_origin_isolated = true\n",
        common::web_manifest("iso")
    );
    let root = tempfile::tempdir().unwrap();
    write_app(
        &root.path().join("apps"),
        "iso",
        Some(&manifest),
        &[("web/index.html", "<!doctype html><title>iso</title>\n")],
    );
    let handler = solo(&root, "iso");
    for path in [
        "/",
        "/api/node",
        "/api/v1/health",
        "/settings",
        "/static/pv.js",
        "/nope",
    ] {
        let response = handler.handle(get(path)).await;
        let headers = response.headers();
        assert_eq!(
            headers
                .get("cross-origin-opener-policy")
                .map(|v| v.to_str().unwrap()),
            Some("same-origin"),
            "{path}: {headers:?}"
        );
        assert_eq!(
            headers
                .get("cross-origin-embedder-policy")
                .map(|v| v.to_str().unwrap()),
            Some("require-corp"),
            "{path}"
        );
    }

    // The same app without the permission: nothing isolates.
    let plain = tempfile::tempdir().unwrap();
    write_web_app(&plain.path().join("apps"), "iso", &[]);
    let handler = solo(&plain, "iso");
    for path in ["/", "/api/node"] {
        let response = handler.handle(get(path)).await;
        assert!(
            response
                .headers()
                .get("cross-origin-opener-policy")
                .is_none(),
            "{path}"
        );
        assert!(
            response
                .headers()
                .get("cross-origin-embedder-policy")
                .is_none(),
            "{path}"
        );
    }
}

/// `spec/app-contract.md §2.2` — no launcher and no `/a/<slug>/` in solo mode; the shell's
/// own pages drop the launcher link.
#[tokio::test]
async fn test_launcher_absent_in_solo_mode() {
    let root = tempfile::tempdir().unwrap();
    let handler = solo(&root, "sketch");
    let index = body_of(handler.handle(get("/")).await).await;
    assert!(!index.contains("pv-launcher"), "{index}");
    assert!(
        !index.contains("pv-header"),
        "the shell leaked into the app: {index}"
    );
    // `/a/sketch/` is a path inside the solo app's `web/`, where nothing lives.
    let prefixed = handler.handle(get("/a/sketch/")).await;
    assert_eq!(prefixed.status(), StatusCode::NOT_FOUND);
    let settings = body_of(handler.handle(get("/settings")).await).await;
    assert!(!settings.contains("</svg> Apps</a>"), "{settings}");
    assert!(settings.contains("solo"), "{settings}");
}

/// `spec/protocol.md §9.1` — framework prefixes take precedence in solo mode, and each
/// shadowed route is a load-time warning naming the route and the prefix.
#[tokio::test]
async fn test_solo_mode_framework_prefix_wins() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    write_web_app(
        &apps,
        "solo",
        &[
            ("web/settings/index.html", "<p>the app's settings</p>"),
            ("web/static/x.js", "alert(1)"),
            ("web/api/v1/health", "{\"fake\":true}"),
            ("web/play/index.html", "<p>play</p>"),
        ],
    );
    let handler = solo(&root, "solo");

    let settings = handler.handle(get("/settings")).await;
    assert_eq!(settings.status(), StatusCode::OK);
    let text = body_of(settings).await;
    assert!(text.contains("Settings"), "{text}");
    assert!(!text.contains("the app's settings"), "{text}");
    assert_eq!(
        handler.handle(get("/static/x.js")).await.status(),
        StatusCode::NOT_FOUND
    );
    let health = body_of(handler.handle(get("/api/v1/health")).await).await;
    let health: serde_json::Value = serde_json::from_str(&health).unwrap();
    assert_eq!(health["v"], 1, "{health}");
    assert!(health.get("fake").is_none(), "{health}");
    // The app's own routes are its.
    assert_eq!(handler.handle(get("/")).await.status(), StatusCode::OK);
    assert_eq!(handler.handle(get("/play/")).await.status(), StatusCode::OK);

    let shadowed: Vec<(String, &str)> = handler
        .report()
        .warnings
        .iter()
        .filter_map(|w| match w {
            Warning::RouteShadowed {
                slug,
                route,
                prefix,
            } if slug == "solo" => Some((route.clone(), *prefix)),
            _ => None,
        })
        .collect();
    assert_eq!(
        shadowed,
        [
            ("/api".to_owned(), "/api"),
            ("/settings".to_owned(), "/settings"),
            ("/static".to_owned(), "/static"),
        ]
    );
    let text = handler.report().warnings[0].to_string();
    assert!(text.contains("shadowed by the framework prefix"), "{text}");
    // The settings page surfaces them.
    let apps_page = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(
        apps_page.contains("shadowed by the framework prefix /settings"),
        "{apps_page}"
    );
}

// ---------------------------------------------------------------------------------------
// The read path — `echo >>` and the seed
// ---------------------------------------------------------------------------------------

/// `apps/hello/README.md` — a line appended by hand is visible on the next request, with
/// no restart: `refresh_app` runs per request — a stat, then a rebuild when stale.
#[tokio::test]
async fn test_hand_appended_line_visible_without_restart() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let before = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(before.contains("<code>profile</code>: 0 rows"), "{before}");

    let (path, dev) = {
        let node = handler.node().lock().unwrap();
        (
            node.paths().app_log(APP, node.id()),
            node.id().as_str().to_owned(),
        )
    };
    let ts = ts_offset_secs(-1);
    hand_append(
        &path,
        &event(
            1,
            1,
            &ts,
            &dev,
            "profile",
            "a",
            Some(r#"{"display_name":"Someone Else"}"#),
        ),
        "\n",
    );

    let after = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(after.contains("<code>profile</code>: 1 row "), "{after}");
    assert!(!after.contains("<code>profile</code>: 0 rows"), "{after}");
}

/// The app the seed tests load beside the reference apps: two profiles in its seed.
fn write_seeded_app(root: &tempfile::TempDir) {
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    write_app(
        &apps,
        "seeded",
        Some(&lua_manifest("seeded")),
        &[
            ("app.lua", ""),
            (
                "schema.sql",
                "CREATE TABLE profile (id VARCHAR PRIMARY KEY, display_name VARCHAR);",
            ),
            (
                "sample/seed.jsonl",
                "{\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"a\",\"d\":{\"display_name\":\"Ada\"}}\n\
                 {\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"b\",\"d\":{\"display_name\":\"Grace\"}}\n",
            ),
        ],
    );
}

/// Lines in `slug`'s log of this node's own events; none when the file does not exist.
fn own_lines(handler: &Handler, slug: &str) -> usize {
    let node = handler.node().lock().unwrap();
    fs::read_to_string(node.paths().app_log(slug, node.id()))
        .unwrap_or_default()
        .lines()
        .count()
}

/// `spec/app-contract.md §9` — once the first-start question is settled, the launcher
/// offers example records for each loaded app with a seed and no record, and only a POST
/// carrying `csrf()` loads them; a GET does nothing, a POST without the token does
/// nothing, and a second POST is refused because the app now holds records. The settings
/// page offers nothing.
#[tokio::test]
async fn test_spec_app_contract_9_launcher_offers_example_records_and_only_a_post_loads_them() {
    let root = tempfile::tempdir().unwrap();
    write_seeded_app(&root);
    let handler = handler(&root);
    let action = "/settings/apps/seeded/seed";

    // While the first-start question waits, it is the only thing offered.
    let page = body_of(handler.handle(get("/")).await).await;
    assert!(!page.contains("Add example records"), "{page}");
    handler.node().lock().unwrap().dismiss_welcome().unwrap();

    let page = body_of(handler.handle(get("/")).await).await;
    assert!(page.contains(&format!("action=\"{action}\"")), "{page}");
    assert!(page.contains("name=\"_csrf\""), "{page}");
    assert!(page.contains("Add example records to seeded"), "{page}");
    // Of the reference apps animals and pantry ship a seed, so exactly three offers
    // appear — this app's and theirs — and nothing is offered for hello or sketch.
    assert_eq!(page.matches("Add example records to").count(), 3, "{page}");
    assert!(
        page.contains("action=\"/settings/apps/animals/seed\""),
        "{page}"
    );
    assert!(
        page.contains("action=\"/settings/apps/pantry/seed\""),
        "{page}"
    );
    assert!(!page.contains("/settings/apps/hello/seed"), "{page}");
    assert!(!page.contains("/settings/apps/sketch/seed"), "{page}");
    let settings = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(!settings.contains("/seed\""), "{settings}");

    // A GET is not the act.
    assert_eq!(
        handler.handle(get(action)).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(own_lines(&handler, "seeded"), 0);

    // A POST without the token is not the act either.
    let forbidden = handler.handle(post_form(action, "_csrf=nope".into())).await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    let other = handler.csrf().token("/settings/apps/other/seed");
    let forbidden = handler
        .handle(post_form(action, format!("_csrf={other}")))
        .await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(own_lines(&handler, "seeded"), 0);

    // The act, which lands on the app.
    let token = handler.csrf().token(action);
    let seeded = handler
        .handle(post_form(action, format!("_csrf={token}")))
        .await;
    assert_eq!(seeded.status(), StatusCode::SEE_OTHER);
    assert_eq!(header(&seeded, &LOCATION), "/a/seeded/");
    let log = {
        let node = handler.node().lock().unwrap();
        node.paths().app_log("seeded", node.id())
    };
    let lines: Vec<serde_json::Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["d"]["display_name"], "Ada");
    let settings = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(
        settings.contains("<code>profile</code>: 2 rows"),
        "{settings}"
    );
    // This app's offer is gone; animals' and pantry's, which hold no records, remain.
    let page = body_of(handler.handle(get("/")).await).await;
    assert!(!page.contains(&format!("action=\"{action}\"")), "{page}");
    assert_eq!(page.matches("Add example records to").count(), 2, "{page}");

    // Never over existing records: the launcher again, saying why.
    let refused = handler
        .handle(post_form(action, format!("_csrf={token}")))
        .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let text = body_of(refused).await;
    assert!(text.contains("already holds 2 record"), "{text}");
    assert!(text.contains("<h2>Apps</h2>"), "{text}");
    assert_eq!(own_lines(&handler, "seeded"), 2);
}

/// `spec/app-contract.md §9` — a node's first start asks its owner once, on the launcher,
/// and loads no seed until they answer. "This is my first Privatium computer" loads the
/// seed of every app that ships one and returns to the launcher, which then asks nothing
/// and offers nothing. The answer survives a restart, and sending it again loads nothing.
#[tokio::test]
async fn test_spec_app_contract_9_first_computer_answer_loads_every_seed_once() {
    let root = tempfile::tempdir().unwrap();
    write_seeded_app(&root);
    let handler = handler(&root);
    let action = "/settings/welcome";

    let page = body_of(handler.handle(get("/")).await).await;
    assert!(page.contains("Welcome to Privatium"), "{page}");
    assert!(page.contains(&format!("action=\"{action}\"")), "{page}");
    assert!(page.contains("value=\"first\""), "{page}");
    assert!(page.contains("value=\"adding\""), "{page}");
    for slug in ["seeded", "animals", "pantry"] {
        assert_eq!(own_lines(&handler, slug), 0, "{slug} loaded on its own");
    }

    let token = handler.csrf().token(action);
    let answered = handler
        .handle(post_form(action, format!("_csrf={token}&answer=first")))
        .await;
    assert_eq!(answered.status(), StatusCode::SEE_OTHER);
    assert_eq!(header(&answered, &LOCATION), "/");
    assert_eq!(own_lines(&handler, "seeded"), 2);
    assert_eq!(own_lines(&handler, "animals"), 7);
    assert_eq!(own_lines(&handler, "pantry"), 22);
    assert_eq!(own_lines(&handler, "hello"), 0);
    assert_eq!(own_lines(&handler, "sketch"), 0);

    let page = body_of(handler.handle(get("/")).await).await;
    assert!(!page.contains("Welcome to Privatium"), "{page}");
    assert!(!page.contains("Add example records"), "{page}");

    // A second answer, as a form sent twice would be, changes nothing.
    let again = handler
        .handle(post_form(action, format!("_csrf={token}&answer=first")))
        .await;
    assert_eq!(again.status(), StatusCode::SEE_OTHER);
    assert_eq!(own_lines(&handler, "seeded"), 2);

    drop(handler);
    let handler = self::handler(&root);
    assert!(!handler.node().lock().unwrap().welcome_pending());
    let page = body_of(handler.handle(get("/")).await).await;
    assert!(!page.contains("Welcome to Privatium"), "{page}");
}

/// `spec/app-contract.md §9` — "I already use Privatium on another computer" loads
/// nothing and leads to the form that joins the other computer's space. The launcher then
/// offers example records app by app instead of asking again.
#[tokio::test]
async fn test_spec_app_contract_9_adding_a_computer_loads_nothing() {
    let root = tempfile::tempdir().unwrap();
    write_seeded_app(&root);
    let handler = handler(&root);
    let action = "/settings/welcome";
    let token = handler.csrf().token(action);

    let answered = handler
        .handle(post_form(action, format!("_csrf={token}&answer=adding")))
        .await;
    assert_eq!(answered.status(), StatusCode::SEE_OTHER);
    assert_eq!(header(&answered, &LOCATION), "/settings#join");
    for slug in ["seeded", "animals", "pantry"] {
        assert_eq!(own_lines(&handler, slug), 0, "{slug}");
    }
    let settings = body_of(handler.handle(get("/settings")).await).await;
    assert!(settings.contains("<form id=\"join\""), "{settings}");

    let page = body_of(handler.handle(get("/")).await).await;
    assert!(!page.contains("Welcome to Privatium"), "{page}");
    assert_eq!(page.matches("Add example records to").count(), 3, "{page}");

    // "first" after "adding" is an answer to a settled question.
    let late = handler
        .handle(post_form(action, format!("_csrf={token}&answer=first")))
        .await;
    assert_eq!(late.status(), StatusCode::SEE_OTHER);
    assert_eq!(own_lines(&handler, "animals"), 0);
}

/// `spec/app-contract.md §9` — the answer is a POST behind `csrf()` with one of two
/// values. A GET, a missing or foreign token and an unknown answer each change nothing,
/// and the question still waits.
#[tokio::test]
async fn test_spec_app_contract_9_welcome_refuses_a_get_a_bad_token_and_an_unknown_answer() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let action = "/settings/welcome";

    assert_eq!(
        handler.handle(get(action)).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let refused = handler
        .handle(post_form(action, "answer=first".into()))
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let other = handler.csrf().token("/settings/apps/animals/seed");
    let refused = handler
        .handle(post_form(action, format!("_csrf={other}&answer=first")))
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let token = handler.csrf().token(action);
    for body in [
        format!("_csrf={token}"),
        format!("_csrf={token}&answer=maybe"),
        format!("_csrf={token}&answer=%3Cb%3Efirst"),
    ] {
        let refused = handler.handle(post_form(action, body)).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    }
    assert!(handler.node().lock().unwrap().welcome_pending());
    assert_eq!(own_lines(&handler, "animals"), 0);
    assert_eq!(own_lines(&handler, "pantry"), 0);
}

// ---------------------------------------------------------------------------------------
// Clear data (spec/protocol.md §4.6)
// ---------------------------------------------------------------------------------------

/// The path of the page that confirms **Clear data** for the app `write_cleared` makes.
const CLEAR: &str = "/settings/apps/cleared/clear";

/// A handler with a `cleared` app titled as `lua_manifest` titles it, holding two
/// records, and the path of this node's log for it.
fn write_cleared(root: &tempfile::TempDir) -> (Handler, std::path::PathBuf) {
    write_cleared_with(root, &lua_manifest("cleared"))
}

/// The same app under the manifest given.
fn write_cleared_with(root: &tempfile::TempDir, manifest: &str) -> (Handler, std::path::PathBuf) {
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    write_app(
        &apps,
        "cleared",
        Some(manifest),
        &[
            ("app.lua", ""),
            (
                "schema.sql",
                "CREATE TABLE profile (id VARCHAR PRIMARY KEY, display_name VARCHAR);",
            ),
        ],
    );
    let handler = handler(root);
    let log = {
        let mut node = handler.node().lock().unwrap();
        for id in ["a", "b"] {
            node.append(
                "cleared",
                privatium_core::Event::put(
                    "profile",
                    id,
                    serde_json::json!({ "display_name": "Example" }),
                ),
            )
            .unwrap();
        }
        node.paths().app_log("cleared", node.id())
    };
    (handler, log)
}

/// The title the owner has to type for `cleared`.
fn cleared_title(handler: &Handler) -> String {
    let node = handler.node().lock().unwrap();
    node.app("cleared").unwrap().manifest().app.title.clone()
}

fn post_form(path: &str, body: String) -> Request {
    axum::http::Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

/// **Clear data** is a page, not a browser confirm box: it says what will happen, links
/// the backup, and asks for the app's name in a labeled field. The right name deletes
/// the records with tombstones and says so; no earlier line of the log changes.
#[tokio::test]
async fn test_settings_clear_data_needs_the_typed_app_name() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let title = cleared_title(&handler);

    // The apps page links the page and no longer asks through a script.
    let apps = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(apps.contains(&format!("href=\"{CLEAR}\"")), "{apps}");
    assert!(!apps.contains("hx-confirm"), "{apps}");

    let response = handler.handle(get(CLEAR)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body_of(response).await;
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:#?}");
    assert!(page.contains("<dt>Records</dt><dd>2</dd>"), "{page}");
    assert!(page.contains("<label for=\"clear-name\">"), "{page}");
    assert!(page.contains("id=\"clear-name\" name=\"name\""), "{page}");
    assert!(
        page.contains("aria-describedby=\"clear-name-help\""),
        "{page}"
    );
    assert!(!page.contains("aria-invalid"), "{page}");
    assert!(page.contains("/settings/apps/cleared/backup.zip"), "{page}");
    assert!(page.contains("stay in the history files"), "{page}");
    // The backup is a copy to read, and the page says it cannot undo clearing here.
    assert!(
        page.contains("It cannot undo <strong>Clear data</strong> on this computer."),
        "{page}"
    );
    assert!(!page.contains("Save a copy first"), "{page}");
    assert!(page.contains(&format!("action=\"{CLEAR}\"")), "{page}");
    assert!(page.contains("name=\"_csrf\""), "{page}");
    // Reading the page deletes nothing.
    let before = fs::read(&log).unwrap();
    assert_eq!(before.iter().filter(|b| **b == b'\n').count(), 2);

    let token = handler.csrf().token(CLEAR);
    let name = title.replace(' ', "+");
    let done = handler
        .handle(post_form(CLEAR, format!("_csrf={token}&name={name}")))
        .await;
    assert_eq!(done.status(), StatusCode::OK);
    let text = body_of(done).await;
    assert!(text.contains("2 records were deleted from"), "{text}");
    assert!(text.contains("<code>profile</code>: 0 rows"), "{text}");
    assert!(a11y::check(&text, Unit::Document).is_empty());

    let after = fs::read(&log).unwrap();
    assert!(after.starts_with(&before), "an earlier line changed");
    let added: Vec<serde_json::Value> = std::str::from_utf8(&after[before.len()..])
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(added.len(), 2);
    assert!(added.iter().all(|line| line["op"] == "del"));
    assert_eq!(added[0]["seq"], 3);

    // With no records left the page says so and offers no form.
    let empty = body_of(handler.handle(get(CLEAR)).await).await;
    assert!(empty.contains("there is nothing to clear"), "{empty}");
    assert!(!empty.contains("<form method=\"post\""), "{empty}");
    assert!(a11y::check(&empty, Unit::Document).is_empty());
}

/// A title may start or end with spaces, and a browser does not show them. The name
/// the owner reads on the page is accepted.
#[tokio::test]
async fn test_settings_clear_data_accepts_the_shown_name_of_a_title_with_outer_spaces() {
    let root = tempfile::tempdir().unwrap();
    let manifest =
        lua_manifest("cleared").replace("title = \"cleared\"", "title = \" Cleared app \"");
    let (handler, log) = write_cleared_with(&root, &manifest);
    assert_eq!(cleared_title(&handler), " Cleared app ");

    let token = handler.csrf().token(CLEAR);
    let done = handler
        .handle(post_form(CLEAR, format!("_csrf={token}&name=Cleared+app")))
        .await;
    assert_eq!(done.status(), StatusCode::OK);
    let lines = fs::read(&log)
        .unwrap()
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    assert_eq!(lines, 4, "two records and two delete events");
}

/// Both **Backup data** buttons, on the apps page and on the Clear data page, are described
/// by a note that says the file is plain text, so the warning is read with the button and
/// does not depend on its color or icon.
#[tokio::test]
async fn test_settings_backup_data_is_described_by_a_plain_text_warning() {
    let root = tempfile::tempdir().unwrap();
    let (handler, _log) = write_cleared(&root);
    for path in ["/settings/apps", CLEAR] {
        let page = body_of(handler.handle(get(path)).await).await;
        let findings = a11y::check(&page, Unit::Document);
        assert!(findings.is_empty(), "{path}: {findings:#?}");
        assert!(
            page.contains(
                "href=\"/settings/apps/cleared/backup.zip\" class=\"pv-btn\" \
                 aria-describedby=\"backup-note-cleared\""
            ),
            "{path}: {page}"
        );
        let note = page
            .split("id=\"backup-note-cleared\"")
            .nth(1)
            .and_then(|rest| rest.split("</p>").next())
            .unwrap_or_else(|| panic!("{path}: no note: {page}"));
        assert!(
            note.contains("plain text, with no password"),
            "{path}: {note}"
        );
        assert!(
            note.contains("Anyone who opens the file can read"),
            "{path}: {note}"
        );
        assert!(
            note.contains("docs/backup-and-restore.md#the-backup-data-button"),
            "{path}: {note}"
        );
        assert_eq!(
            page.matches("id=\"backup-note-cleared\"").count(),
            1,
            "{path}"
        );
    }
}

/// An app that did not load still has its files, and that is when the owner most needs a
/// copy. **Backup data** is offered for it and downloads the same history file. An app
/// with no data folder has nothing to save, so it has no button and its address is 404.
#[tokio::test]
async fn test_settings_backup_data_saves_an_app_that_did_not_load() {
    let root = tempfile::tempdir().unwrap();
    let (first, log) = write_cleared(&root);
    let history = fs::read(&log).unwrap();
    let apps = first.node().lock().unwrap().paths().apps_dir();
    drop(first);

    // The manifest no longer parses, so the app is listed but not loaded. A second folder
    // that never loaded has a row on the page and no data.
    fs::write(apps.join("cleared").join("app.toml"), "not toml at all [").unwrap();
    write_app(&apps, "nodata", Some("not toml at all ["), &[]);
    let handler = handler(&root);
    assert!(handler.node().lock().unwrap().app("cleared").is_none());

    let page = body_of(handler.handle(get("/settings/apps")).await).await;
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:#?}");
    assert!(page.contains("Not loaded at startup"), "{page}");
    assert!(
        page.contains("href=\"/settings/apps/cleared/backup.zip\""),
        "{page}"
    );
    assert!(page.contains("id=\"backup-note-cleared\""), "{page}");
    assert!(page.contains("id=\"app-nodata\""), "{page}");
    assert!(!page.contains("/settings/apps/nodata/backup.zip"), "{page}");
    // Clearing writes to the app, so it stays unavailable until the app loads.
    assert!(!page.contains("/settings/apps/cleared/clear"), "{page}");

    let response = handler
        .handle(get("/settings/apps/cleared/backup.zip"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, &axum::http::header::CONTENT_DISPOSITION),
        "attachment; filename=\"cleared-backup.zip\""
    );
    let zip = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    // The zip stores files uncompressed, so the history file is in it byte for byte.
    assert!(
        zip.windows(history.len()).any(|window| window == history),
        "the history file is in the zip"
    );

    let none = handler
        .handle(get("/settings/apps/nodata/backup.zip"))
        .await;
    assert_eq!(none.status(), StatusCode::NOT_FOUND);
    let none = body_of(none).await;
    assert!(none.contains("has no saved data"), "{none}");
    // A name that is not an app's, such as the node's own records, is never zipped.
    for path in [
        "/settings/apps/_sys/backup.zip",
        "/settings/apps/..%2F..%2Fidentity/backup.zip",
        "/settings/apps/never-installed/backup.zip",
    ] {
        let status = handler.handle(get(path)).await.status();
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// A name that does not match deletes nothing. The page comes back with 422 and the
/// reason beside the field, tied to it for a screen reader.
#[tokio::test]
async fn test_settings_clear_data_refuses_a_wrong_name_and_keeps_every_record() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let before = fs::read(&log).unwrap();
    let token = handler.csrf().token(CLEAR);

    for body in [
        format!("_csrf={token}&name=something+else"),
        format!("_csrf={token}&name="),
        format!("_csrf={token}"),
        format!("_csrf={token}&name=cleared%3Cscript%3E"),
    ] {
        let refused = handler.handle(post_form(CLEAR, body)).await;
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let page = body_of(refused).await;
        let findings = a11y::check(&page, Unit::Document);
        assert!(findings.is_empty(), "{findings:#?}");
        assert!(page.contains("aria-invalid=\"true\""), "{page}");
        assert!(
            page.contains("aria-describedby=\"clear-name-help clear-name-error\""),
            "{page}"
        );
        assert!(page.contains("id=\"clear-name-error\""), "{page}");
        assert!(page.contains("Nothing was deleted"), "{page}");
        assert!(!page.contains("<script>"), "{page}");
        assert_eq!(fs::read(&log).unwrap(), before);
    }
    let apps = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(apps.contains("<code>profile</code>: 2 rows"), "{apps}");
}

/// The post is the owner's act behind `csrf()`: without the token, or with a token
/// issued for another form, nothing is deleted even when the name is right. An app that
/// is not loaded has no page.
#[tokio::test]
async fn test_settings_clear_data_refuses_a_missing_csrf_token() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let name = cleared_title(&handler).replace(' ', "+");
    let before = fs::read(&log).unwrap();
    let other = handler.csrf().token("/settings/apps/other/clear");

    for body in [
        format!("name={name}"),
        format!("_csrf=nope&name={name}"),
        format!("_csrf={other}&name={name}"),
    ] {
        let refused = handler.handle(post_form(CLEAR, body)).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(fs::read(&log).unwrap(), before);
    }
    assert_eq!(
        handler
            .handle(request(Method::DELETE, CLEAR))
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        handler
            .handle(get("/settings/apps/nowhere/clear"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------------------
// An incomplete line at the end of a log file (spec/protocol.md §3.1, §4.1)
// ---------------------------------------------------------------------------------------

/// The page that confirms setting aside the incomplete line for `cleared`.
const SET_ASIDE: &str = "/settings/apps/cleared/incomplete-line";

/// The same page for Privatium's own records.
const SET_ASIDE_SYS: &str = "/settings/incomplete-line";

/// What a write cut short leaves at the end of a file.
const TORN: &str = r#"{"seq":3,"lam":3,"ts":"2026-12-"#;

/// `write_cleared`'s handler again after the app's log was cut in the middle of a third
/// line and the node restarted, with that log's path.
fn torn_cleared(root: &tempfile::TempDir) -> (Handler, std::path::PathBuf) {
    let (handler, log) = write_cleared(root);
    drop(handler);
    hand_append(&log, TORN, "");
    (self::handler(root), log)
}

/// The apps page tells everyone that the app saves nothing new, and offers the owner a
/// page that says what setting the line aside does before anything moves. The post
/// moves only the bytes after the last newline, says where they went, and the app takes
/// writes again.
#[tokio::test]
async fn test_settings_set_aside_moves_the_incomplete_line_of_an_app() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = torn_cleared(&root);
    let before = fs::read(&log).unwrap();
    let whole = before.iter().rposition(|b| *b == b'\n').unwrap() + 1;

    let apps = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(apps.contains("ends in an incomplete line"), "{apps}");
    assert!(apps.contains(&format!("href=\"{SET_ASIDE}\"")), "{apps}");
    assert!(a11y::check(&apps, Unit::Document).is_empty());

    let response = handler.handle(get(SET_ASIDE)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body_of(response).await;
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:#?}");
    assert!(page.contains(&format!("{} bytes", TORN.len())), "{page}");
    assert!(page.contains("Every whole line stays as it is"), "{page}");
    assert!(page.contains(&format!("action=\"{SET_ASIDE}\"")), "{page}");
    assert!(page.contains("name=\"_csrf\""), "{page}");
    assert_eq!(
        fs::read(&log).unwrap(),
        before,
        "reading the page moves nothing"
    );

    let token = handler.csrf().token(SET_ASIDE);
    let done = handler
        .handle(post_form(SET_ASIDE, format!("_csrf={token}")))
        .await;
    assert_eq!(done.status(), StatusCode::OK);
    let text = body_of(done).await;
    assert!(text.contains("moved the incomplete line"), "{text}");
    assert!(!text.contains("ends in an incomplete line"), "{text}");
    assert!(a11y::check(&text, Unit::Document).is_empty());
    assert_eq!(fs::read(&log).unwrap(), before[..whole]);

    let mut node = handler.node().lock().unwrap();
    let appended = node
        .append(
            "cleared",
            privatium_core::Event::put(
                "profile",
                "c",
                serde_json::json!({ "display_name": "Example" }),
            ),
        )
        .unwrap();
    assert_eq!(appended.seq, 3);
}

/// The post is the owner's act behind `csrf()`: without the token, or with a token
/// issued for another form, nothing moves.
#[tokio::test]
async fn test_settings_set_aside_refuses_a_missing_csrf_token() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = torn_cleared(&root);
    let before = fs::read(&log).unwrap();
    let other = handler.csrf().token("/settings/apps/cleared/clear");

    for body in [
        String::new(),
        "_csrf=nope".to_owned(),
        format!("_csrf={other}"),
    ] {
        let refused = handler.handle(post_form(SET_ASIDE, body)).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(fs::read(&log).unwrap(), before);
    }
    let sys_token = handler.csrf().token(SET_ASIDE_SYS);
    let refused = handler
        .handle(post_form(SET_ASIDE, format!("_csrf={sys_token}")))
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(fs::read(&log).unwrap(), before);
    assert_eq!(
        handler
            .handle(request(Method::DELETE, SET_ASIDE))
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

/// Privatium's own records: the Space page shows the alert, which cannot be written to
/// the audit table while its log takes no append, and the same act sets the line aside.
#[tokio::test]
async fn test_settings_set_aside_moves_the_incomplete_line_of_the_space() {
    let root = tempfile::tempdir().unwrap();
    let sys_log = {
        let node = Node::open(root.path()).unwrap();
        node.paths().app_log("_sys", node.id())
    };
    hand_append(&sys_log, TORN, "");
    let before = fs::read(&sys_log).unwrap();
    let whole = before.iter().rposition(|b| *b == b'\n').unwrap() + 1;
    let handler = handler(&root);

    let space = body_of(handler.handle(get("/settings")).await).await;
    assert!(
        space.contains("Privatium's own history file on this computer ends in an incomplete line"),
        "{space}"
    );
    assert!(
        space.contains(&format!("href=\"{SET_ASIDE_SYS}\"")),
        "{space}"
    );
    assert!(a11y::check(&space, Unit::Document).is_empty());
    let page = body_of(handler.handle(get(SET_ASIDE_SYS)).await).await;
    assert!(a11y::check(&page, Unit::Document).is_empty(), "{page}");
    assert!(
        page.contains(&format!("action=\"{SET_ASIDE_SYS}\"")),
        "{page}"
    );

    let token = handler.csrf().token(SET_ASIDE_SYS);
    let done = handler
        .handle(post_form(SET_ASIDE_SYS, format!("_csrf={token}")))
        .await;
    assert_eq!(done.status(), StatusCode::OK);
    let text = body_of(done).await;
    assert!(text.contains("moved the incomplete line"), "{text}");
    assert!(!text.contains("ends in an incomplete line"), "{text}");
    assert_eq!(fs::read(&sys_log).unwrap(), before[..whole]);
}

/// An app served without another device's log file that cannot be read says so on its
/// card, names the file and what to do, and the warning goes once the file reads again
/// (`spec/protocol.md §10.5`). File modes are how the test makes the file unreadable.
#[cfg(unix)]
#[tokio::test]
async fn test_settings_apps_names_a_log_file_of_another_device_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    drop(handler);
    let peer = log.with_file_name("k7m2q9xf.jsonl");
    hand_append(
        &peer,
        r#"{"seq":1,"lam":1,"ts":"2026-01-01T00:00:00.000Z","dev":"k7m2q9xf","app":"cleared","op":"put","tbl":"profile","id":"p","d":{"display_name":"Example"}}"#,
        "\n",
    );
    fs::set_permissions(&peer, fs::Permissions::from_mode(0o000)).unwrap();
    // An administrator account reads a file whatever its mode says, and then there is
    // nothing here to check.
    if fs::File::open(&peer).is_ok() {
        return;
    }
    let handler = self::handler(&root);
    let apps = body_of(handler.handle(get("/settings/apps")).await).await;
    fs::set_permissions(&peer, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(apps.contains("Some records of"), "{apps}");
    assert!(apps.contains("<code>k7m2q9xf.jsonl</code>"), "{apps}");
    assert!(apps.contains("file sync program"), "{apps}");
    assert!(a11y::check(&apps, Unit::Document).is_empty());

    hand_append(
        &peer,
        r#"{"seq":2,"lam":2,"ts":"2026-01-01T00:00:01.000Z","dev":"k7m2q9xf","app":"cleared","op":"put","tbl":"profile","id":"q","d":{"display_name":"Example"}}"#,
        "\n",
    );
    let apps = body_of(handler.handle(get("/settings/apps")).await).await;
    assert!(!apps.contains("Some records of"), "{apps}");
}

// ---------------------------------------------------------------------------------------
// Backup data
// ---------------------------------------------------------------------------------------

/// The download for the app `write_cleared` makes.
const BACKUP: &str = "/settings/apps/cleared/backup.zip";

/// Every file under `dir`, keyed by its path below `dir` with `/` between the parts.
fn files_below(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        dir: &std::path::Path,
        prefix: &str,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, "", &mut out);
    out
}

/// What **Backup data** must answer when it could not make a complete file: the Apps
/// page with a warning that names `path` and says no file was made, and nothing that a
/// browser would save as a download.
#[cfg(unix)]
async fn assert_no_backup_was_made(handler: &Handler, path: &std::path::Path) {
    let response = handler.handle(get(BACKUP)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        response.headers().get(CONTENT_DISPOSITION).is_none(),
        "an incomplete backup must not download"
    );
    assert!(header(&response, &CONTENT_TYPE).starts_with("text/html"));
    let page = body_of(response).await;
    assert!(page.contains("pv-notice-warn"), "{page}");
    assert!(page.contains(&path.display().to_string()), "{page}");
    assert!(page.contains("did not make a backup file"), "{page}");
    assert!(page.contains("choose Backup data again"), "{page}");
    assert!(page.contains(BACKUP), "the Apps page: {page}");
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:#?}");

    let head = handler.handle(request(Method::HEAD, BACKUP)).await;
    assert_eq!(head.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(head.headers().get(CONTENT_DISPOSITION).is_none());
}

/// **Backup data** downloads a zip that holds every file under the app's folder in
/// `data/`, byte for byte, below a folder named after the app, so the zip file unzips to
/// `<slug>/log/...`, the layout `privatium restore` reads.
#[tokio::test]
async fn test_backup_data_holds_every_file_of_the_app() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let app_data = log.parent().unwrap().parent().unwrap().to_path_buf();
    fs::create_dir_all(app_data.join("snap").join("deep")).unwrap();
    fs::write(app_data.join("snap").join("deep").join("extra.txt"), "kept").unwrap();

    let response = handler.handle(get(BACKUP)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, &CONTENT_TYPE), "application/zip");
    assert_eq!(
        header(&response, &CONTENT_DISPOSITION),
        "attachment; filename=\"cleared-backup.zip\""
    );
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let zipped: std::collections::BTreeMap<String, Vec<u8>> =
        privatium_core::zip::entries(&bytes, privatium_core::zip::Limits::BACKUP)
            .unwrap()
            .into_iter()
            .collect();
    let on_disk: std::collections::BTreeMap<String, Vec<u8>> = files_below(&app_data)
        .into_iter()
        .map(|(name, data)| (format!("cleared/{name}"), data))
        .collect();
    assert!(
        on_disk.contains_key("cleared/snap/deep/extra.txt"),
        "{:?}",
        on_disk.keys()
    );
    assert!(on_disk.keys().any(|name| name.starts_with("cleared/log/")));
    assert_eq!(zipped, on_disk);
}

/// The zip file is sent as a stream, in pieces, with its whole length declared first, so
/// the node never holds it in memory and a browser can tell a download that was cut
/// short from a whole one. A `HEAD` request declares the same length and sends nothing.
#[tokio::test]
async fn test_backup_data_is_sent_in_pieces_with_its_length_declared() {
    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let app_data = log.parent().unwrap().parent().unwrap().to_path_buf();
    fs::create_dir_all(app_data.join("snap")).unwrap();
    let large = b"Synthetic snapshot row.\n".repeat(20_000);
    fs::write(app_data.join("snap").join("large.csv"), &large).unwrap();

    let response = handler.handle(get(BACKUP)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let declared: usize = header(&response, &axum::http::header::CONTENT_LENGTH)
        .parse()
        .unwrap();
    let mut body = response.into_body();
    let mut pieces = 0usize;
    let mut bytes = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        if let Ok(data) = frame.unwrap().into_data() {
            pieces += 1;
            bytes.extend_from_slice(&data);
        }
    }
    assert_eq!(bytes.len(), declared);
    assert!(pieces > 1, "the zip file came in one piece");
    let zipped = privatium_core::zip::entries(&bytes, privatium_core::zip::Limits::BACKUP).unwrap();
    assert!(
        zipped
            .iter()
            .any(|(name, data)| name == "cleared/snap/large.csv" && *data == large)
    );

    let head = handler.handle(request(Method::HEAD, BACKUP)).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        header(&head, &axum::http::header::CONTENT_LENGTH),
        declared.to_string()
    );
    assert!(
        to_bytes(head.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A file that cannot be read is not left out of the zip in silence: no file downloads,
/// and the page names the file and says what to do.
#[cfg(unix)]
#[tokio::test]
async fn test_backup_data_makes_no_file_when_a_file_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let app_data = log.parent().unwrap().parent().unwrap().to_path_buf();
    fs::create_dir_all(app_data.join("snap")).unwrap();
    let locked = app_data.join("snap").join("keep-me.txt");
    fs::write(&locked, "kept").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&locked).is_ok() {
        eprintln!("skipped: this user reads a file whatever its mode says");
        return;
    }

    assert_no_backup_was_made(&handler, &locked).await;

    // Once the file can be read again, the same button makes the whole backup.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    let response = handler.handle(get(BACKUP)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let zipped = privatium_core::zip::entries(&bytes, privatium_core::zip::Limits::BACKUP).unwrap();
    assert!(
        zipped
            .iter()
            .any(|(name, data)| name == "cleared/snap/keep-me.txt" && data == b"kept"),
        "{:?}",
        zipped.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
}

/// A folder that cannot be listed stops the backup in the same way as a file that
/// cannot be read.
#[cfg(unix)]
#[tokio::test]
async fn test_backup_data_makes_no_file_when_a_folder_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let app_data = log.parent().unwrap().parent().unwrap().to_path_buf();
    let locked = app_data.join("snap").join("closed");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("inside.txt"), "kept").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&locked).is_ok() {
        eprintln!("skipped: this user lists a folder whatever its mode says");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }

    assert_no_backup_was_made(&handler, &locked).await;

    // The temporary folder can only be removed once this one can be listed again.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
}

/// A symbolic link is neither followed nor left out in silence. Following it could put a
/// file from outside the app's folder into the download, and leaving it out would make
/// a backup that looks whole and is not.
#[cfg(unix)]
#[tokio::test]
async fn test_backup_data_refuses_a_link_instead_of_following_or_skipping_it() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (handler, log) = write_cleared(&root);
    let app_data = log.parent().unwrap().parent().unwrap().to_path_buf();
    fs::create_dir_all(app_data.join("snap")).unwrap();
    let target = outside.path().join("elsewhere.txt");
    fs::write(&target, "outside-the-app-folder").unwrap();
    let link = app_data.join("snap").join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert_no_backup_was_made(&handler, &link).await;
    let page = body_of(handler.handle(get(BACKUP)).await).await;
    assert!(page.contains("neither a file nor a folder"), "{page}");
    assert!(!page.contains("outside-the-app-folder"), "{page}");
}

/// An app this node does not have gets the not-found page, as before, and no download.
#[tokio::test]
async fn test_backup_data_answers_an_unknown_app_with_not_found() {
    let root = tempfile::tempdir().unwrap();
    let (handler, _log) = write_cleared(&root);
    let response = handler
        .handle(get("/settings/apps/nowhere/backup.zip"))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.headers().get(CONTENT_DISPOSITION).is_none());
}

// ---------------------------------------------------------------------------------------
// The shell
// ---------------------------------------------------------------------------------------

/// `spec/data-dictionary.md §3.4` — an app whose folder is gone stays in the launcher as
/// unavailable, with the reason, rather than pretending it is gone.
#[tokio::test]
async fn test_launcher_shows_a_missing_folder_as_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let dir = write_web_app(&apps, "gone", &[]);
    {
        let (node, _) = open(&root);
        assert!(node.app("gone").is_some());
    }
    fs::remove_dir_all(&dir).unwrap();
    let handler = handler(&root);
    assert!(handler.report().missing.contains(&"gone".to_owned()));

    let launcher = body_of(handler.handle(get("/")).await).await;
    assert!(launcher.contains("pv-launcher"), "{launcher}");
    assert!(launcher.contains("href=\"/a/sketch/\""), "{launcher}");
    assert!(
        launcher.contains("gone — unavailable: folder missing"),
        "{launcher}"
    );
    assert!(!launcher.contains("href=\"/a/gone/\""), "{launcher}");
    assert_eq!(
        handler.handle(get("/a/gone/")).await.status(),
        StatusCode::NOT_FOUND
    );
    // Icons are inlined SVG with the attributes docs/icons.md requires, never a font.
    assert!(launcher.contains("<svg class=\"pv-icon\""), "{launcher}");
    assert!(launcher.contains("focusable=\"false\""));
    assert!(
        !launcher.contains("bi-"),
        "a vendored class leaked: {launcher}"
    );
}

/// The four settings pages: identity, the installed apps with their warnings and
/// errors, the data directory with backup instructions, and this space's own device row
/// beside the offer to pair another.
#[tokio::test]
async fn test_settings_pages_render_the_node() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    // A permission widening and an icon the set lacks, both surfaced on the apps page.
    write_app(
        &apps,
        "wide",
        Some(&format!(
            "{}icon = \"no-such-icon\"\n[permissions]\nsql = true\n",
            lua_manifest("wide")
        )),
        &[("app.lua", "")],
    );
    // A broken folder, refused loudly.
    write_app(&apps, "broken", Some("not toml at all ["), &[]);
    let handler = handler(&root);
    let (id, data_dir) = {
        let node = handler.node().lock().unwrap();
        (
            node.id().as_str().to_owned(),
            node.paths().data_dir().display().to_string(),
        )
    };

    let node_page = body_of(handler.handle(get("/settings")).await).await;
    assert!(node_page.contains(&id), "{node_page}");
    assert!(node_page.contains("pv/1"), "{node_page}");
    assert!(node_page.contains(">host<"), "{node_page}");
    assert!(node_page.contains("No alerts"), "{node_page}");

    let apps_page = body_of(handler.handle(get("/settings/apps")).await).await;
    for expected in [
        "id=\"app-hello\"",
        "id=\"app-sketch\"",
        "href=\"/a/sketch/\"",
        "ad-hoc read-only SQL",
        "not in the vendored Bootstrap Icons set",
        "Not loaded at startup",
        "<code>broken</code>",
        "web (web app)",
        "no schema.sql — the event log is the store",
    ] {
        assert!(apps_page.contains(expected), "{expected}\n{apps_page}");
    }

    let data_page = body_of(handler.handle(get("/settings/data")).await).await;
    assert!(
        data_page.contains(&privatium_core::icons::escape(&data_dir)),
        "{data_page}"
    );
    assert!(data_page.contains(">Backup and Restore</a>"), "{data_page}");

    let devices = body_of(handler.handle(get("/settings/devices")).await).await;
    assert!(devices.contains(&id), "{devices}");
    assert!(devices.contains("this space"), "{devices}");
    assert!(devices.contains("Pair a device"), "{devices}");
}

/// The Backup section of the Data page names the `data` folder and shows where it is as
/// text with a copy button, never as a `file:` link, which a browser does not follow from
/// a page served over HTTP. It states the two rules that keep two programs from writing
/// one log, and links to the part of the backup guide that explains them.
#[tokio::test]
async fn test_settings_data_page_names_the_data_folder_and_the_two_copy_rules() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let data_dir = {
        let node = handler.node().lock().unwrap();
        node.paths().data_dir().display().to_string()
    };

    let page = body_of(handler.handle(get("/settings/data")).await).await;
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:#?}");
    let backup = page
        .split("<h3>Backup</h3>")
        .nth(1)
        .unwrap_or_else(|| panic!("no Backup section: {page}"));

    assert!(!page.contains("href=\"file:"), "{page}");
    assert!(
        backup.contains("copy the <code>data</code> folder"),
        "{backup}"
    );
    assert!(!backup.contains("the folder above"), "{backup}");
    assert!(
        backup.contains(&format!(
            "<code id=\"data-folder-path\">{}</code>",
            privatium_core::icons::escape(&data_dir)
        )),
        "{backup}"
    );
    // The button is a real button that starts hidden: chrome.js shows it only where the
    // browser can copy, so the page never offers a control that does nothing.
    assert!(
        backup.contains(
            "<button type=\"button\" class=\"pv-btn\" data-pv-copy=\"data-folder-path\" hidden>"
        ),
        "{backup}"
    );
    assert!(backup.contains("Copy folder path</button>"), "{backup}");

    assert!(backup.contains("joined into one cluster"), "{backup}");
    assert!(
        backup.contains("Never run Privatium on a second computer from a copy"),
        "{backup}"
    );
    assert!(backup.contains("<code>identity</code>"), "{backup}");
    assert!(
        backup.contains("docs/backup-and-restore.md#2-choosing-a-method"),
        "{backup}"
    );
}

/// `spec/protocol.md §8.4` — a request from this machine's own interface address is the
/// owner's, exactly as loopback is: a browser opened on the node's LAN address from the
/// node's own keyboard sees the settings page and no pairing screen. The `Host` rule
/// still holds — a name that is not this machine's is refused — and a peer on another
/// machine still gets the bootstrap set alone.
#[tokio::test]
async fn test_spec_8_4_a_request_from_this_machines_own_address_is_the_owner() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let own: Vec<std::net::IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| interface.ip())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .collect();
    let page = |peer: std::net::IpAddr, host: &str| {
        let mut request = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/settings")
            .header("host", host)
            .header("accept", "text/html")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(Peer(SocketAddr::new(peer, 4000)));
        request
    };
    for ip in &own {
        let host = match ip {
            std::net::IpAddr::V4(v4) => format!("{v4}:8420"),
            std::net::IpAddr::V6(v6) => format!("[{v6}]:8420"),
        };
        let response = handler.handle(page(*ip, &host)).await;
        assert_eq!(response.status(), StatusCode::OK, "{ip}");
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            body.contains("<h2>Settings</h2>"),
            "{ip}: the page, not the bootstrap"
        );
        assert!(!body.contains("id=\"pv-pair\""), "{ip}");
        // The same address with a Host that is not this machine's: DNS rebinding.
        let rebound = handler.handle(page(*ip, "attacker.example:8420")).await;
        assert_eq!(rebound.status(), StatusCode::FORBIDDEN, "{ip}");
        let named = handler.handle(page(*ip, "localhost:8420")).await;
        assert_eq!(
            named.status(),
            StatusCode::OK,
            "{ip}: loopback names are this machine"
        );
    }
    // A peer that is not this machine — TEST-NET-1 — gets the bootstrap when its Host
    // names the node, here by the node's mDNS name.
    let id = handler.node().lock().unwrap().id().as_str().to_owned();
    let stranger = handler
        .handle(page(
            "192.0.2.10".parse().unwrap(),
            &format!("{id}.local:8420"),
        ))
        .await;
    let body = String::from_utf8(
        to_bytes(stranger.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        body.contains("id=\"pv-pair\""),
        "a stranger gets the bootstrap"
    );
    assert!(!body.contains("<h2>Settings</h2>"));
    assert!(
        privatium_core::http::auth::is_this_machine("127.0.0.1".parse().unwrap())
            && !privatium_core::http::auth::is_this_machine("192.0.2.10".parse().unwrap())
    );
    assert!(privatium_core::http::auth::host_names_this_machine(
        "localhost:8420"
    ));
    assert!(privatium_core::http::auth::host_names_this_machine("[::1]"));
    assert!(!privatium_core::http::auth::host_names_this_machine(
        "192.0.2.10:8420"
    ));
    assert!(!privatium_core::http::auth::host_names_this_machine(
        "attacker.example"
    ));
}

/// `spec/protocol.md §8.4` — a proxy or tunnel on the node's own computer connects from
/// loopback for whoever reached it, so a request from this machine that carries a header
/// such a program adds is refused, whatever `Host` it names, and the refusal says why.
/// The same request without the header is the owner's, and a peer on another machine
/// that sends the header still gets the bootstrap set it would get without it.
#[tokio::test]
async fn test_spec_8_4_a_request_through_a_proxy_on_this_machine_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let through = |name: &str, host: &str| {
        let mut request = with_host(with_peer(get("/settings"), "127.0.0.1:40000"), host);
        request.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            "192.0.2.10".parse().unwrap(),
        );
        request
    };
    for name in [
        "Forwarded",
        "Via",
        "X-Forwarded-For",
        "X-Forwarded-Host",
        "X-Forwarded-Proto",
        "X-Real-IP",
        "CF-Connecting-IP",
    ] {
        for host in ["127.0.0.1:8420", "localhost:8420", "notes.example.org"] {
            let response = handler.handle(through(name, host)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name} {host}");
            let text = body_of(response).await;
            assert!(text.contains("proxy or tunnel"), "{name} {host}: {text}");
            assert!(!text.contains("<h2>Settings</h2>"), "{name} {host}");
        }
    }
    let direct = handler
        .handle(with_host(
            with_peer(get("/settings"), "127.0.0.1:40000"),
            "127.0.0.1:8420",
        ))
        .await;
    assert_eq!(direct.status(), StatusCode::OK);
    assert!(body_of(direct).await.contains("<h2>Settings</h2>"));

    let id = handler.node().lock().unwrap().id().as_str().to_owned();
    let mut stranger = with_host(
        with_peer(get("/settings"), "192.0.2.10:40000"),
        &format!("{id}.local:8420"),
    );
    stranger
        .headers_mut()
        .insert("accept", "text/html".parse().unwrap());
    stranger
        .headers_mut()
        .insert("x-forwarded-for", "198.51.100.7".parse().unwrap());
    let response = handler.handle(stranger).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_of(response).await.contains("id=\"pv-pair\""));
}

/// `spec/protocol.md §9.3`: an embedded asset carries a strong ETag and answers 304 to a
/// matching `If-None-Match` on its fixed path, and the content-addressed path the
/// framework's own pages use is fresh for a day. A prefix that is not this build's is
/// not an asset at all.
#[tokio::test]
async fn test_spec_9_3_assets_revalidate_by_etag_and_the_addressed_path_caches_for_a_day() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);

    let fixed = handler.handle(get("/static/pv.js")).await;
    assert_eq!(fixed.status(), StatusCode::OK);
    assert_eq!(header(&fixed, &CACHE_CONTROL), "no-cache");
    let etag = header(&fixed, &ETAG).to_owned();
    assert_eq!(
        etag,
        format!("\"{}\"", assets::integrity("pv.js")),
        "the ETag is the integrity hash in quotes"
    );

    for value in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
        "*".into(),
    ] {
        let mut request = get("/static/pv.js");
        request
            .headers_mut()
            .insert(IF_NONE_MATCH, value.parse().unwrap());
        let response = handler.handle(request).await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{value}");
        assert_eq!(header(&response, &ETAG), etag, "{value}");
        assert_eq!(header(&response, &CACHE_CONTROL), "no-cache", "{value}");
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty(),
            "{value}"
        );
    }
    let mut stale = get("/static/pv.js");
    stale
        .headers_mut()
        .insert(IF_NONE_MATCH, "\"sha256-stale\"".parse().unwrap());
    assert_eq!(handler.handle(stale).await.status(), StatusCode::OK);

    let addressed = handler.handle(get(&assets::versioned("pv.js"))).await;
    assert_eq!(addressed.status(), StatusCode::OK);
    assert_eq!(
        header(&addressed, &CACHE_CONTROL),
        "public, max-age=86400, immutable"
    );
    assert_eq!(header(&addressed, &ETAG), etag);
    assert_eq!(
        header(&addressed, &CONTENT_TYPE),
        header(&fixed, &CONTENT_TYPE)
    );
    let logo = handler
        .handle(get(&assets::versioned("privatium-logo-light.svg")))
        .await;
    assert_eq!(logo.status(), StatusCode::OK);
    assert_eq!(
        header(&logo, &CACHE_CONTROL),
        "public, max-age=86400, immutable"
    );

    // The skill documents and the bundle revalidate the same way.
    for path in ["/skills/privatium-overview.md", "/skills/bundle.zip"] {
        let first = handler.handle(get(path)).await;
        assert_eq!(first.status(), StatusCode::OK, "{path}");
        assert_eq!(header(&first, &CACHE_CONTROL), "no-cache", "{path}");
        let tag = header(&first, &ETAG).to_owned();
        assert!(tag.starts_with("\"sha256-"), "{path}: {tag}");
        let mut again = get(path);
        again
            .headers_mut()
            .insert(IF_NONE_MATCH, tag.parse().unwrap());
        let response = handler.handle(again).await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(header(&response, &ETAG), tag, "{path}");
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    // Another build's prefix is refused, never answered from this build's bytes.
    let other = handler.handle(get("/static/0123456789abcdef/pv.js")).await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    assert_eq!(header(&other, &CACHE_CONTROL), "no-store");

    // The framework's own pages name assets under this build's prefix with integrity.
    let launcher = body_of(handler.handle(get("/")).await).await;
    assert!(
        launcher.contains(&format!("href=\"{}\"", assets::versioned("shell.css"))),
        "{launcher}"
    );
    assert!(
        launcher.contains(&format!(
            "src=\"{}\"",
            assets::versioned("privatium-logo-light.svg")
        )),
        "{launcher}"
    );
}

// ---------------------------------------------------------------------------------------
// spec/lua-api.md §4.1, spec/app-contract.md §3 — the standard chrome around a view
// ---------------------------------------------------------------------------------------

/// `spec/lua-api.md §4.1` — the frame's header is three zones: the brand linking to `/`,
/// the app's title with its icon linking to the mount, and the controls; the title is a
/// paragraph so the view keeps the one `<h1>`; the body names the mount; the head loads
/// both stylesheets and the chrome script at addressed paths with their hashes. The
/// shell's own pages keep the brand as their `<h1>` and show no title zone.
#[tokio::test]
async fn test_spec_4_1_frame_renders_three_zones_and_the_title_links_to_the_mount() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    let page = body_of(handler.handle(get("/a/hello/")).await).await;
    assert!(page.contains("<title>Hello — Privatium</title>"), "{page}");
    assert!(
        page.contains("<body data-pv-mount=\"/a/hello/\" hx-headers="),
        "{page}"
    );
    let header = page
        .split("<header class=\"pv-header\">")
        .nth(1)
        .and_then(|rest| rest.split("</header>").next())
        .unwrap();
    let brand = header.find("<p class=\"pv-brand\"><a href=\"/\">").unwrap();
    let title = header
        .find("<p class=\"pv-app-title\"><a href=\"/a/hello/\">")
        .unwrap();
    let controls = header
        .find("<nav class=\"pv-controls\" aria-label=\"Framework\">")
        .unwrap();
    assert!(brand < title && title < controls, "{header}");
    let title_zone = &header[title..controls];
    assert!(
        title_zone.contains("<svg"),
        "the manifest's icon: {title_zone}"
    );
    assert!(
        title_zone.contains("<span>Hello</span></a></p>"),
        "{title_zone}"
    );
    assert!(
        !title_zone.contains("<h"),
        "the title is not a heading: {title_zone}"
    );
    assert!(
        header.contains("<picture><source media=\"(max-width: 30rem)\""),
        "{header}"
    );
    assert!(header.contains("<a href=\"/\">"), "{header}");
    assert!(header.contains("Apps</a>"), "{header}");
    for asset in ["chrome.css", "shell.css", "chrome.js"] {
        assert!(
            page.contains(&format!(
                "\"{}\" integrity=\"{}\"",
                assets::versioned(asset),
                assets::integrity(asset)
            )),
            "{asset}: {page}"
        );
    }
    assert!(
        page.contains("<p id=\"pv-status\" class=\"pv-status\" role=\"status\"></p>"),
        "{page}"
    );
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");

    let launcher = body_of(handler.handle(get("/")).await).await;
    assert!(
        launcher.contains("<h1 class=\"pv-brand\"><a href=\"/\">"),
        "{launcher}"
    );
    assert!(!launcher.contains("pv-app-title"), "{launcher}");
    assert!(!launcher.contains("data-pv-mount"), "{launcher}");
    assert!(
        launcher.contains("<p id=\"pv-status\" class=\"pv-status\" role=\"status\"></p>"),
        "{launcher}"
    );
}

/// `spec/lua-api.md §4.1`, `spec/app-contract.md §3` — the one menu lists the manifest's
/// `[[ui.menu]]` items, then what the view added with `menu()`, then a rule, then the
/// framework's four pages in order; the launcher is not among them, because the header
/// carries the Apps link beside the menu. Paths resolve through `url()`.
#[tokio::test]
async fn test_spec_4_1_menu_lists_app_items_then_a_separator_then_system_pages_without_apps() {
    let root = tempfile::tempdir().unwrap();
    let apps = root.path().join("apps");
    write_app(
        &apps,
        "menued",
        Some(&format!(
            "{}[[ui.menu]]\nlabel = \"Setup\"\npath = \"/setup\"\nicon = \"gear\"\n\
             [[ui.menu]]\nlabel = \" About \"\npath = \"/about?x=1\"\n",
            lua_manifest("menued")
        )),
        &[
            (
                "app.lua",
                "local pv = require 'privatium'\npv.get('/', function() return pv.render('index') end)\n\
                 pv.get('/plain', function() return pv.render('plain') end)\n",
            ),
            (
                "views/index.lsp",
                "<? menu('Print list', '/print') ?><h1>Home</h1>",
            ),
            ("views/plain.lsp", "<h1>Plain</h1>"),
        ],
    );
    let handler = handler(&root);
    let page = body_of(handler.handle(get("/a/menued/")).await).await;
    let menu = page
        .split("<ul id=\"pv-app-menu\" class=\"pv-menu-app\">")
        .nth(1)
        .and_then(|rest| rest.split("</details>").next())
        .unwrap();
    let positions: Vec<usize> = [
        "<li><a href=\"/a/menued/setup\"><svg",
        "Setup</a></li>",
        "<li><a href=\"/a/menued/about?x=1\">About</a></li>",
        "<li><a href=\"/a/menued/print\">Print list</a></li></ul>",
        "<hr class=\"pv-menu-rule\">",
        "<ul class=\"pv-menu-system\"><li><a href=\"/settings\">Space settings</a></li>",
        "<li><a href=\"/settings/apps\">App settings</a></li>",
        "<li><a href=\"/settings/data\">Data settings</a></li>",
        "<li><a href=\"/settings/devices\">Devices</a></li></ul>",
    ]
    .iter()
    .map(|needle| {
        menu.find(needle)
            .unwrap_or_else(|| panic!("{needle}\n{menu}"))
    })
    .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{menu}");
    assert!(
        !menu.contains("href=\"/\""),
        "no Apps entry in the menu: {menu}"
    );
    assert_eq!(
        page.matches("Apps</a>").count(),
        1,
        "the header's Apps link alone"
    );
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");

    // The page item belongs to its page.
    let plain = body_of(handler.handle(get("/a/menued/plain")).await).await;
    assert!(plain.contains("About</a></li></ul>"), "{plain}");
    assert!(!plain.contains("Print list"), "{plain}");
    // The launcher has the slot, empty, so a script may still fill it.
    let launcher = body_of(handler.handle(get("/")).await).await;
    assert!(
        launcher.contains("<ul id=\"pv-app-menu\" class=\"pv-menu-app\"></ul>"),
        "{launcher}"
    );
}

/// `spec/lua-api.md §4.1` — in solo mode there is no launcher: the bar has no Apps link,
/// the title links to `/`, and the menu holds the framework's pages alone. The rule
/// between the two lists is present but hidden by the stylesheet while the app's list
/// is empty, so an item a script appends later shows it without a page change.
#[tokio::test]
async fn test_spec_4_1_solo_mode_frame_has_no_apps_link_and_no_separator_without_app_items() {
    let root = tempfile::tempdir().unwrap();
    let handler = solo(&root, "hello");
    let page = body_of(handler.handle(get("/")).await).await;
    assert!(
        page.contains("<body data-pv-mount=\"/\" hx-headers="),
        "{page}"
    );
    assert!(
        page.contains("<p class=\"pv-app-title\"><a href=\"/\">"),
        "{page}"
    );
    assert!(!page.contains("Apps</a>"), "{page}");
    assert!(
        page.contains(
            "<ul id=\"pv-app-menu\" class=\"pv-menu-app\"></ul>\n<hr class=\"pv-menu-rule\">\n<ul class=\"pv-menu-system\">"
        ),
        "{page}"
    );
    assert_eq!(page.matches("<li><a href=\"/settings").count(), 4, "{page}");
    let css = std::str::from_utf8(assets::get("chrome.css").unwrap().bytes).unwrap();
    assert!(
        css.contains("#pv-app-menu:empty + .pv-menu-rule { display: none; }"),
        "the rule hides itself while the app's list is empty"
    );
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");
}

/// `spec/app-contract.md §3` — `ui.styles` and `ui.scripts` load in the frame's head on
/// every page, the scripts deferred, each with the hash of the file as it is on disk, so
/// an edit is served with its new hash on the next request; a fragment request gets no
/// head at all.
#[tokio::test]
async fn test_spec_3_ui_scripts_and_styles_load_in_the_frame_head_with_defer_and_integrity() {
    let root = tempfile::tempdir().unwrap();
    let apps = root.path().join("apps");
    let dir = write_app(
        &apps,
        "assetful",
        Some(&format!(
            "{}[ui]\nscripts = [\"static/app.js\"]\nstyles = [\"static/app.css\"]\n",
            lua_manifest("assetful")
        )),
        &[
            (
                "app.lua",
                "local pv = require 'privatium'\npv.get('/', function() return pv.render('index') end)\n",
            ),
            ("views/index.lsp", "<h1>Home</h1>"),
            ("static/app.js", "console.log('one');\n"),
            ("static/app.css", "h1 { margin: 0; }\n"),
        ],
    );
    let handler = handler(&root);
    let page = body_of(handler.handle(get("/a/assetful/")).await).await;
    let head = page.split("</head>").next().unwrap();
    let css_hash = assets::integrity_of(b"h1 { margin: 0; }\n");
    let js_hash = assets::integrity_of(b"console.log('one');\n");
    assert!(
        head.contains(&format!(
            "<link rel=\"stylesheet\" href=\"/a/assetful/static/app.css\" integrity=\"{css_hash}\">"
        )),
        "{head}"
    );
    assert!(
        head.contains(&format!(
            "<script src=\"/a/assetful/static/app.js\" integrity=\"{js_hash}\" defer></script>"
        )),
        "{head}"
    );
    assert!(
        head.find("shell.css").unwrap() < head.find("static/app.css").unwrap(),
        "the app's sheet comes after the framework's, so its rules win: {head}"
    );

    // Edited on disk: the next page names the new bytes.
    fs::write(dir.join("static/app.js"), "console.log('two');\n").unwrap();
    let again = body_of(handler.handle(get("/a/assetful/")).await).await;
    assert!(
        again.contains(&assets::integrity_of(b"console.log('two');\n")),
        "{again}"
    );
    assert!(!again.contains(&js_hash), "{again}");

    // A fragment is the view alone.
    let mut fragment = get("/a/assetful/");
    fragment
        .headers_mut()
        .insert("hx-request", "true".parse().unwrap());
    let fragment = body_of(handler.handle(fragment).await).await;
    assert_eq!(fragment.trim(), "<h1>Home</h1>");
}

/// `spec/protocol.md §9.3` — the chrome's stylesheet, script and the brand mark are
/// embedded assets like the rest: an `ETag` at the fixed path, a day's cache at the
/// addressed one, and the frame names the addressed paths.
#[tokio::test]
async fn test_spec_9_3_chrome_assets_are_addressable_by_build_and_carry_an_etag() {
    let root = tempfile::tempdir().unwrap();
    let handler = handler(&root);
    for (name, kind) in [
        ("chrome.css", "text/css"),
        ("chrome.js", "text/javascript"),
        ("privatium-mark-white.svg", "image/svg+xml"),
    ] {
        let fixed = handler.handle(get(&format!("/static/{name}"))).await;
        assert_eq!(fixed.status(), StatusCode::OK, "{name}");
        assert!(header(&fixed, &CONTENT_TYPE).starts_with(kind), "{name}");
        assert_eq!(header(&fixed, &CACHE_CONTROL), "no-cache", "{name}");
        assert_eq!(
            header(&fixed, &ETAG),
            format!("\"{}\"", assets::integrity(name)),
            "{name}"
        );
        let addressed = handler.handle(get(&assets::versioned(name))).await;
        assert_eq!(addressed.status(), StatusCode::OK, "{name}");
        assert_eq!(
            header(&addressed, &CACHE_CONTROL),
            "public, max-age=86400, immutable",
            "{name}"
        );
    }
    let page = body_of(handler.handle(get("/a/hello/")).await).await;
    for name in ["chrome.css", "chrome.js", "privatium-mark-white.svg"] {
        assert!(page.contains(&assets::versioned(name)), "{name}: {page}");
        assert!(
            !page.contains(&format!("\"/static/{name}\"")),
            "{name}: {page}"
        );
    }
}

/// `spec/app-contract.md §5` — a Tier 2 document is served with the standard chrome at
/// its three anchors: the chrome stylesheet and script before `</head>`, the skip link and
/// the three-zone header after the opening `<body>`, the footer with the status slot
/// before `</body>`. The header carries the app's title and its `[[ui.menu]]` items, and
/// nothing else in the document changes. Other files under `web/` stream as they are.
#[tokio::test]
async fn test_spec_5_standard_chrome_is_inserted_at_the_three_anchors_of_a_web_document() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let document = "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
                    <title>Wears</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n</head>\n\
                    <body class=\"own\" data-x=\"1\">\n<main id=\"main\"><h1>Wears</h1></main>\n\
                    <script type=\"module\" src=\"app.js\"></script>\n</body>\n</html>\n";
    write_app(
        &apps,
        "wears",
        Some(
            "[app]\nslug = \"wears\"\ntitle = \"Wears & Co\"\nversion = \"1.0.0\"\napi = 1\n\
             tier = \"web\"\nicon = \"box-seam\"\n[[ui.menu]]\nlabel = \"Print list\"\n\
             path = \"/print\"\nicon = \"printer\"\n",
        ),
        &[
            ("web/index.html", document),
            ("web/style.css", "main { color: black; }\n"),
            ("web/app.js", "export const x = 1;\n"),
        ],
    );
    let (node, report) = open(&root);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let handler = Handler::new(node, report);

    let response = handler.handle(get("/a/wears/")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(header(&response, &CONTENT_TYPE).starts_with("text/html"));
    assert_eq!(header(&response, &axum::http::header::ETAG), "");
    assert_eq!(header(&response, &axum::http::header::LAST_MODIFIED), "");
    let page = body_of(response).await;
    // Before </head>: the chrome's own two assets, addressed and hashed, and nothing else
    // of the frame's — no shell stylesheet, no htmx.
    let head = page.split("</head>").next().unwrap();
    for asset in ["chrome.css", "chrome.js"] {
        assert!(
            head.contains(&format!(
                "\"{}\" integrity=\"{}\"",
                assets::versioned(asset),
                assets::integrity(asset)
            )),
            "{asset}: {head}"
        );
    }
    assert!(!head.contains("shell.css"), "{head}");
    assert!(!head.contains("htmx"), "{head}");
    assert!(
        head.contains("<link rel=\"stylesheet\" href=\"style.css\">"),
        "{head}"
    );
    // After <body …>: the body tag is the app's own, then the skip link and the header.
    let body_at = page.find("<body class=\"own\" data-x=\"1\">").unwrap();
    let after_body = &page[body_at..];
    let skip = after_body
        .find("<a class=\"pv-skip\" href=\"#main\">")
        .unwrap();
    let header_at = after_body.find("<header class=\"pv-header\">").unwrap();
    let main_at = after_body.find("<main id=\"main\">").unwrap();
    assert!(skip < header_at && header_at < main_at, "{after_body}");
    let header_html = &after_body[header_at..after_body.find("</header>").unwrap()];
    assert!(
        header_html.contains("<p class=\"pv-brand\"><a href=\"/\">"),
        "{header_html}"
    );
    assert!(
        header_html.contains("<p class=\"pv-app-title\"><a href=\"/a/wears/\">"),
        "{header_html}"
    );
    assert!(
        header_html.contains("<span>Wears &amp; Co</span></a></p>"),
        "{header_html}"
    );
    assert!(header_html.contains("Apps</a>"), "{header_html}");
    assert!(
        header_html.contains("<li><a href=\"/a/wears/print\">"),
        "the manifest's menu item: {header_html}"
    );
    assert!(header_html.contains("Print list</a></li>"), "{header_html}");
    assert!(
        header_html.contains("<hr class=\"pv-menu-rule\">"),
        "{header_html}"
    );
    assert!(
        !header_html.contains("<h1"),
        "the app keeps the page's h1: {header_html}"
    );
    // Before the last </body>: the footer with the status slot, after the app's script.
    let footer_at = page.find("<footer class=\"pv-footer\">").unwrap();
    let script_at = page
        .find("<script type=\"module\" src=\"app.js\">")
        .unwrap();
    let body_end = page.rfind("</body>").unwrap();
    assert!(script_at < footer_at && footer_at < body_end, "{page}");
    assert!(
        page.contains("<p id=\"pv-status\" class=\"pv-status\" role=\"status\"></p>"),
        "{page}"
    );
    assert_eq!(page.matches("<h1>").count(), 1, "{page}");
    assert!(page.ends_with("</body>\n</html>\n"), "{page}");
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");
    // The declared Content-Length is the inserted document's, not the file's.
    let response = handler.handle(get("/a/wears/")).await;
    let declared: usize = header(&response, &axum::http::header::CONTENT_LENGTH)
        .parse()
        .unwrap();
    assert_eq!(declared, body_of(response).await.len());
    // Everything else under web/ is the file.
    for (file, text) in [
        ("style.css", "main { color: black; }\n"),
        ("app.js", "export const x = 1;\n"),
    ] {
        let response = handler.handle(get(&format!("/a/wears/{file}"))).await;
        assert_eq!(body_of(response).await, text, "{file}");
    }
    // A HEAD answers with the file's length and no body, as ServeDir does; the chrome is
    // for a GET alone.
    let head = handler.handle(request(Method::HEAD, "/a/wears/")).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(body_of(head).await, "");
}

/// `spec/app-contract.md §5` — `[ui] chrome = "none"` serves the document byte for byte,
/// with no chrome asset and no slot; `apps/sketch` is the reference for it.
#[tokio::test]
async fn test_spec_5_chrome_none_serves_the_document_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let document = "<!doctype html>\n<html lang=\"en\">\n<head><title>Bare</title></head>\n\
                    <body>\n<main id=\"main\"><h1>Bare</h1></main>\n</body>\n</html>\n";
    write_app(
        &apps,
        "bare",
        Some(&format!(
            "{}[ui]\nchrome = \"none\"\n",
            common::web_manifest("bare")
        )),
        &[("web/index.html", document)],
    );
    let (node, report) = open(&root);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let handler = Handler::new(node, report);
    let response = handler.handle(get("/a/bare/")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_of(response).await, document);

    let sketch = body_of(handler.handle(get("/a/sketch/")).await).await;
    assert_eq!(
        sketch,
        fs::read_to_string(repo_apps_dir().join("sketch/web/index.html")).unwrap()
    );
    assert!(!sketch.contains("pv-header"), "{sketch}");
    assert!(!sketch.contains("chrome.js"), "{sketch}");
}

/// `spec/app-contract.md §5` — a document without one of the three anchors is served as
/// it was written, and the load report carries a warning naming the file and the tag, so
/// the owner reads why the bar is missing. Every HTML file under `web/` is checked.
#[tokio::test]
async fn test_spec_5_a_document_without_an_anchor_is_served_untouched_with_a_load_warning() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    // No </head>: the HTML5 shorthand the reference apps once used.
    let index = "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
                 <title>Headless</title>\n<body>\n<main id=\"main\"><h1>Headless</h1></main>\n\
                 </body>\n</html>\n";
    // No </body>.
    let help = "<!doctype html>\n<html lang=\"en\">\n<head><title>Help</title></head>\n\
                <body>\n<main id=\"main\"><h1>Help</h1></main>\n</html>\n";
    write_app(
        &apps,
        "headless",
        Some(&common::web_manifest("headless")),
        &[("web/index.html", index), ("web/docs/help.html", help)],
    );
    let (node, report) = open(&root);
    let anchors: Vec<(String, &str)> = report
        .warnings
        .iter()
        .filter_map(|warning| match warning {
            Warning::ChromeAnchorMissing { slug, file, anchor } if slug == "headless" => {
                Some((file.clone(), *anchor))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        anchors,
        vec![
            ("web/docs/help.html".to_owned(), "</body>"),
            ("web/index.html".to_owned(), "</head>"),
        ],
        "{:?}",
        report.warnings
    );
    let text = report.warnings[0].to_string();
    assert!(
        text.contains("headless: web/docs/help.html has no </body>"),
        "{text}"
    );
    assert!(text.contains("chrome = \"none\""), "{text}");
    assert!(text.contains("§5"), "{text}");
    assert_eq!(report.warnings[0].label(), "Load warning");
    assert!(report.loaded.contains(&"headless".to_owned()), "{report:?}");

    let handler = Handler::new(node, report);
    assert_eq!(
        body_of(handler.handle(get("/a/headless/")).await).await,
        index
    );
    assert_eq!(
        body_of(handler.handle(get("/a/headless/docs/help.html")).await).await,
        help
    );
}

/// `spec/lua-api.md §4.1`, `spec/app-contract.md §5` — a Tier 1 view that owns its
/// document with `layout()` receives the chrome at the document's anchors, like a Tier 2
/// document; the body's own attributes are kept, and a fragment answering htmx is served
/// as it is. The manifest's `chrome = "none"` turns it off for the layout too, while a
/// framed view keeps the frame regardless.
#[tokio::test]
async fn test_spec_4_1_a_layout_owned_lua_document_receives_the_chrome() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let app_lua = "local pv = require 'privatium'\n\
                   pv.get('/', function() return pv.render('index', {}) end)\n\
                   pv.get('/framed', function() return pv.render('framed', {}) end)\n";
    let base = "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
                <title>Owned</title>\n</head>\n<body class=\"mine\">\n\
                <main id=\"main\"><?= content ?></main>\n</body>\n</html>\n";
    let views: [(&str, &str); 3] = [
        ("views/index.lsp", "<? layout('base') ?>\n<h1>Owned</h1>\n"),
        ("views/base.lsp", base),
        ("views/framed.lsp", "<h1>Framed</h1>\n"),
    ];
    let mut files = vec![("app.lua", app_lua)];
    files.extend(views);
    write_app(&apps, "owned", Some(&lua_manifest("owned")), &files);
    let mut declined = vec![("app.lua", app_lua)];
    declined.extend(views);
    write_app(
        &apps,
        "declined",
        Some(&format!(
            "{}[ui]\nchrome = \"none\"\n",
            lua_manifest("declined")
        )),
        &declined,
    );
    let handler = handler(&root);

    let page = body_of(handler.handle(get("/a/owned/")).await).await;
    assert!(
        page.contains("<body class=\"mine\">\n<a class=\"pv-skip\""),
        "{page}"
    );
    assert!(
        page.contains("<p class=\"pv-app-title\"><a href=\"/a/owned/\">"),
        "{page}"
    );
    assert!(
        page.contains("<main id=\"main\">\n<h1>Owned</h1>"),
        "{page}"
    );
    assert!(page.contains("<footer class=\"pv-footer\">"), "{page}");
    assert!(page.contains(&assets::versioned("chrome.js")), "{page}");
    assert!(
        !page.contains("shell.css"),
        "the layout's document is not the frame: {page}"
    );
    assert!(!page.contains("hx-headers"), "{page}");
    assert_eq!(page.matches("<h1>").count(), 1, "{page}");
    let findings = a11y::check(&page, Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");

    // A fragment: the view alone, nothing inserted.
    let mut fragment = get("/a/owned/framed");
    fragment
        .headers_mut()
        .insert("hx-request", "true".parse().unwrap());
    let fragment = body_of(handler.handle(fragment).await).await;
    assert_eq!(fragment.trim(), "<h1>Framed</h1>");

    // Declined: the layout's document exactly as the template wrote it …
    let bare = body_of(handler.handle(get("/a/declined/")).await).await;
    assert!(!bare.contains("pv-header"), "{bare}");
    assert!(!bare.contains("chrome.js"), "{bare}");
    assert!(
        bare.contains("<main id=\"main\">\n<h1>Owned</h1>"),
        "{bare}"
    );
    // … while the framed view still has the frame, since the key is about owned documents.
    let framed = body_of(handler.handle(get("/a/declined/framed")).await).await;
    assert!(framed.contains("<header class=\"pv-header\">"), "{framed}");
    assert!(framed.contains("hx-headers"), "{framed}");
}

/// `spec/app-contract.md §5`, `spec/protocol.md §9.3` — an inserted document is served
/// under the app's own policy and the other app headers, exactly as the untouched file
/// would be: the chrome's assets are same-origin, so no permission widens for them.
#[tokio::test]
async fn test_spec_5_inserted_chrome_keeps_the_apps_own_policy_headers() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let document = "<!doctype html>\n<html lang=\"en\">\n<head><title>Policy</title></head>\n\
                    <body>\n<main id=\"main\"><h1>Policy</h1></main>\n</body>\n</html>\n";
    write_app(
        &apps,
        "policy",
        Some(&format!(
            "{}[permissions]\nremote = [\"https://cdn.example\"]\n",
            common::web_manifest("policy")
        )),
        &[("web/index.html", document)],
    );
    let handler = handler(&root);
    let response = handler.handle(get("/a/policy/")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let csp = header(&response, &CONTENT_SECURITY_POLICY);
    let script_src = csp
        .split(';')
        .find(|directive| directive.trim().starts_with("script-src"))
        .unwrap();
    assert!(script_src.contains("https://cdn.example"), "{csp}");
    assert!(
        script_src.contains("/static/"),
        "the chrome's script is admitted by the app's own policy: {csp}"
    );
    assert!(
        csp.contains("connect-src 'self' https://cdn.example"),
        "{csp}"
    );
    assert_eq!(header(&response, &CACHE_CONTROL), "no-store");
    assert_eq!(header(&response, &X_CONTENT_TYPE_OPTIONS), "nosniff");
    assert_eq!(header(&response, &REFERRER_POLICY), "no-referrer");
    assert_eq!(header(&response, &CONTENT_TYPE), "text/html; charset=utf-8");
    let page = body_of(response).await;
    assert!(page.contains("<header class=\"pv-header\">"), "{page}");
    assert!(!page.contains("<style"), "nothing inline: {page}");
    assert!(
        !page.contains("src=\"http") && !page.contains("<link rel=\"stylesheet\" href=\"http"),
        "nothing loaded cross-origin: {page}"
    );
}

/// The anchor rule itself: case does not matter, the first `<body` that is a tag wins —
/// not one inside an attribute value or a comment-free prefix like `<bodyguard>` — the
/// last `</body>` is the one used, and each missing tag is named.
#[test]
fn test_spec_5_chrome_anchors_match_tags_case_insensitively_and_name_the_missing_one() {
    let (head, body, end) = app_router::chrome_anchors(
        "<HTML><HEAD></HEAD><BODYGUARD/><Body  class=x>hi</BODY></HTML>",
    )
    .unwrap();
    assert_eq!(head, "<HTML><HEAD>".len());
    assert_eq!(body, "<HTML><HEAD></HEAD><BODYGUARD/><Body  class=x>".len());
    assert_eq!(
        end,
        "<HTML><HEAD></HEAD><BODYGUARD/><Body  class=x>hi".len()
    );
    assert_eq!(
        app_router::chrome_anchors("<head></head><body>x</body>"),
        Ok((6, 19, 20))
    );
    assert_eq!(app_router::chrome_anchors("<body>x</body>"), Err("</head>"));
    assert_eq!(
        app_router::chrome_anchors("<head></head>x</body>"),
        Err("<body>")
    );
    assert_eq!(
        app_router::chrome_anchors("<head></head><body>x"),
        Err("</body>")
    );
    // A </body> before the <body> tag is not a close of it.
    assert_eq!(
        app_router::chrome_anchors("<head></head></body><body>x"),
        Err("</body>")
    );
    // A tag named inside a comment is not an anchor: a header comment that says where the
    // chrome goes must not receive it, and a comment alone supplies no anchor.
    let commented = "<!-- before </head>, after <body>, before </body> --><html><head>\
                     </head><body><!-- </body> -->x</body><!-- <body> </body> --></html>";
    let (head, body, end) = app_router::chrome_anchors(commented).unwrap();
    assert_eq!(&commented[head..head + 7], "</head>");
    assert!(
        commented[..body].ends_with("</head><body>"),
        "{}",
        &commented[..body]
    );
    assert!(commented[..end].ends_with("<!-- </body> -->x"));
    assert_eq!(
        app_router::chrome_anchors("<!-- <head></head><body></body> -->"),
        Err("</head>")
    );
    assert_eq!(
        app_router::chrome_anchors("<head></head><body>x<!-- </body> never closed"),
        Err("</body>")
    );
    // A comment holding characters of more than one byte is blanked whole.
    assert_eq!(
        app_router::chrome_anchors("<!-- café — </head> --><head></head><body>é</body>"),
        Ok((32, 45, 47))
    );
}

/// `request` with htmx's headers: `HX-Request`, and `HX-Boosted` when `boosted`.
fn htmx(mut request: Request, boosted: bool) -> Request {
    request
        .headers_mut()
        .insert("hx-request", "true".parse().unwrap());
    if boosted {
        request
            .headers_mut()
            .insert("hx-boosted", "true".parse().unwrap());
    }
    request
}

/// `spec/lua-api.md §4.1`, `spec/protocol.md §8.3.1`: under `navigation = "swap"` the frame
/// names its mount on the body, boosts its main region and sends the menu's app list out of
/// band with every page; a boosted request is answered with the whole page, so the swap has
/// a main region to take, while a plain htmx request still gets the fragment. An app that
/// navigates by page renders neither attribute.
#[tokio::test]
async fn test_spec_4_1_swap_navigation_marks_main_boosted_and_the_body_with_its_mount() {
    let root = tempfile::tempdir().unwrap();
    let apps = Node::open(root.path()).unwrap().paths().apps_dir();
    let app_lua = "local pv = require 'privatium'\n\
                   pv.get('/', function() return pv.render('index', {}) end)\n\
                   pv.get('/next', function(req)\n\
                     return pv.render(req.is_htmx and '_part' or 'next', {})\n\
                   end)\n";
    let files: [(&str, &str); 4] = [
        ("app.lua", app_lua),
        (
            "views/index.lsp",
            "<h1>First</h1>\n<a href=\"<?= url('/next') ?>\">Next</a>\n",
        ),
        (
            "views/next.lsp",
            "<? menu('Here only', '/next') ?>\n<h1>Next</h1>\n",
        ),
        ("views/_part.lsp", "<p>Part</p>\n"),
    ];
    let swap = format!(
        "{}[ui]\nnavigation = \"swap\"\n\n[[ui.menu]]\nlabel = \"Everywhere\"\npath = \"/\"\n",
        lua_manifest("swapper")
    );
    write_app(&apps, "swapper", Some(&swap), &files);
    write_app(&apps, "paged", Some(&lua_manifest("paged")), &files);
    let handler = handler(&root);

    let page = body_of(handler.handle(get("/a/swapper/")).await).await;
    assert!(
        page.contains("<body data-pv-mount=\"/a/swapper/\" hx-headers="),
        "{page}"
    );
    assert!(
        page.contains("<main id=\"main\" hx-boost=\"true\">\n<h1>First</h1>"),
        "{page}"
    );
    assert!(
        page.contains(
            "<ul id=\"pv-app-menu\" class=\"pv-menu-app\" hx-swap-oob=\"true\"><li><a href=\"/a/swapper/\">Everywhere</a></li></ul>"
        ),
        "{page}"
    );
    assert!(
        page.contains("\"historyCacheSize\":0,\"refreshOnHistoryMiss\":true"),
        "no page is copied into browser storage: {page}"
    );
    assert_eq!(page.matches("hx-boost").count(), 1, "{page}");

    // A boosted request is a navigation: the whole page, the page's own menu item with it.
    let next = body_of(handler.handle(htmx(get("/a/swapper/next"), true)).await).await;
    assert!(next.starts_with("<!doctype html>"), "{next}");
    assert!(
        next.contains("<main id=\"main\" hx-boost=\"true\">\n\n<h1>Next</h1>"),
        "{next}"
    );
    assert!(
        next.contains("<title>swapper — Privatium</title>"),
        "{next}"
    );
    assert!(
        next.contains("Everywhere</a></li><li><a href=\"/a/swapper/next\">Here only</a></li></ul>"),
        "the menu follows the page: {next}"
    );
    // A request htmx makes for a fragment still gets the fragment alone.
    let part = body_of(handler.handle(htmx(get("/a/swapper/next"), false)).await).await;
    assert_eq!(part.trim(), "<p>Part</p>");

    // Page navigation, the default, renders neither the boost nor the out-of-band menu.
    let paged = body_of(handler.handle(get("/a/paged/")).await).await;
    assert!(
        paged.contains("<main id=\"main\">\n<h1>First</h1>"),
        "{paged}"
    );
    assert!(!paged.contains("hx-boost"), "{paged}");
    assert!(!paged.contains("hx-swap-oob"), "{paged}");
    assert!(
        paged.contains("<body data-pv-mount=\"/a/paged/\""),
        "every frame names its mount: {paged}"
    );
}
