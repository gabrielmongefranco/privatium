// This file is part of Privatium
// crates/privatium-core/tests/channel.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-05
// Last Modified: 2026-12-28
// Summary: LAN bootstrap isolation, channel framing and authenticated routing.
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

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use axum::body::to_bytes;
use privatium_core::http::assets;
use privatium_core::{AppRoot, Body, Handler, Node, Peer, Request};

fn handler(root: &tempfile::TempDir) -> Handler {
    let mut node = open_on_the_lan(root);
    let report = node
        .load_apps(&[AppRoot::bundled(common::repo_apps_dir())])
        .unwrap();
    Handler::new(node, report)
}

/// The address a device on the network uses for the node in these tests: a documentation
/// address, so the test lists it the way an owner lists a name under `allowed_hosts`.
const NODE_ADDRESS: &str = "192.0.2.1";

/// The node at `root`, answering to [`NODE_ADDRESS`] as well as to its own names.
fn open_on_the_lan(root: &tempfile::TempDir) -> Node {
    let mut node = Node::open(root.path()).unwrap();
    node.config_mut().node.allowed_hosts = vec![NODE_ADDRESS.into()];
    node
}

/// A request from a device on another machine that names the node as [`NODE_ADDRESS`].
fn lan(method: &str, path: &str, accept: &str) -> Request {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("host", format!("{NODE_ADDRESS}:8420"))
        .header("accept", accept)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(Peer("192.0.2.10:4000".parse().unwrap()));
    request
}

#[tokio::test]
async fn test_spec_8_3_1_bootstrap_uses_destination_app_permissions() {
    let root = tempfile::tempdir().unwrap();
    let apps = tempfile::tempdir().unwrap();
    let app = apps.path().join("synthetic");
    std::fs::create_dir_all(app.join("web")).unwrap();
    std::fs::write(app.join("app.toml"), "[app]\ntitle = \"Synthetic\"\nslug = \"synthetic\"\nversion = \"1.0.0\"\napi = 1\ntier = \"web\"\n[permissions]\nwasm = true\nremote = [\"https://example.invalid\"]\n").unwrap();
    std::fs::write(
        app.join("web/index.html"),
        "<!doctype html><title>Synthetic</title><h1>Synthetic</h1>",
    )
    .unwrap();
    let mut node = open_on_the_lan(&root);
    let report = node.load_apps(&[AppRoot::bundled(apps.path())]).unwrap();
    assert!(node.app("synthetic").is_some(), "{report:?}");
    let h = Handler::new(node, report);
    for path in ["/a/synthetic/", "/a/synthetic/post"] {
        let response = h.handle(lan("GET", path, "text/html")).await;
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap();
        assert!(csp.contains("'wasm-unsafe-eval'"), "{csp}");
        assert!(csp.contains("https://example.invalid"), "{csp}");
        assert!(!csp.contains("'unsafe-eval'"));
    }
    let response = h.handle(lan("GET", "/", "text/html")).await;
    assert!(
        !response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("wasm")
    );
}

#[tokio::test]
async fn test_spec_8_4_plain_http_on_the_lan_serves_only_the_bootstrap_set() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for path in [
        "/",
        "/settings",
        "/settings/apps",
        "/settings/data",
        "/settings/devices",
        "/skills/privatium-overview.md",
        "/skills/bundle.zip",
        "/a/hello/",
        "/a/animals/play",
        "/a/sketch",
        "/a/nope/",
        "/a/",
        "/nope",
        "/api/nope",
        "/a/hello/api/schema",
        "/a/hello/api/events",
        "/a/hello/api/stream",
        "/api/v1/pair",
        "/settings/devices/pairing",
    ] {
        assert_eq!(
            h.handle(lan("GET", path, "application/json"))
                .await
                .status(),
            403,
            "{path}"
        );
        let r = h.handle(lan("GET", path, "text/html")).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = to_bytes(r.into_body(), 65536).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(&assets::versioned("client.js")));
        assert_eq!(h.handle(lan("POST", path, "text/html")).await.status(), 403);
    }
    for path in [
        "/api/v1/health",
        "/api/v1/manifest",
        "/static/shell.css",
        "/static/htmx.min.js",
        &assets::versioned("shell.css"),
        &assets::versioned("client.js"),
        "/a/sketch/style.css",
        "/a/animals/static/animals.css",
    ] {
        assert_eq!(
            h.handle(lan("GET", path, "*/*")).await.status(),
            200,
            "{path}"
        );
    }
    for path in ["/ws", "/ws/pair"] {
        assert_eq!(h.handle(lan("GET", path, "*/*")).await.status(), 426);
    }
}

#[tokio::test]
async fn test_spec_8_4_a_stranger_is_held_to_the_tier_the_app_is_served_as() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open_on_the_lan(&root);
    let app = node.paths().apps_dir().join("synthetic");
    std::fs::create_dir_all(app.join("web")).unwrap();
    let manifest = |tier: &str| {
        format!(
            "[app]\ntitle = \"Synthetic\"\nslug = \"synthetic\"\nversion = \"1.0.0\"\n\
             api = 1\ntier = \"{tier}\"\n"
        )
    };
    std::fs::write(app.join("app.toml"), manifest("web")).unwrap();
    std::fs::write(
        app.join("web/index.html"),
        "<!doctype html><title>Synthetic</title><p>code</p>",
    )
    .unwrap();
    let report = node
        .load_apps(&[AppRoot::local(node.paths().apps_dir())])
        .unwrap();
    assert!(node.app("synthetic").is_some(), "{report:?}");
    let h = Handler::new(node, report);
    assert_eq!(
        h.handle(lan("GET", "/a/synthetic/index.html", "*/*"))
            .await
            .status(),
        200
    );

    // The owner turns the app into a Tier 1 app on disk, and no request has read the
    // folder since. A stranger's request is let in on the tier the node last read, but
    // the route it reaches after the folder is read again is not one of §8.4's.
    std::fs::write(app.join("app.toml"), manifest("lua")).unwrap();
    std::fs::write(
        app.join("app.lua"),
        "local pv = require 'privatium'\n\
         pv.get('/rows', function() return 'handler ran' end)\n",
    )
    .unwrap();
    let response = h.handle(lan("GET", "/a/synthetic/rows", "*/*")).await;
    assert_eq!(response.status(), 403);
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    assert!(
        !String::from_utf8_lossy(&body).contains("handler ran"),
        "the handler ran for a stranger"
    );
    assert_eq!(
        h.handle(lan("GET", "/a/synthetic/rows", "*/*"))
            .await
            .status(),
        403
    );

    // The owner's own request still reaches the handler.
    let owner = axum::http::Request::builder()
        .uri("/a/synthetic/rows")
        .body(Body::empty())
        .unwrap();
    let response = h.handle(owner).await;
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("handler ran"));
}

#[tokio::test]
async fn test_spec_9_2_bootstrap_page_carries_no_app_data() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    let response = h
        .handle(lan("GET", "/a/hello/?q=%22%3E", "text/html"))
        .await;
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = String::from_utf8(
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("<noscript>"));
    assert!(html.contains("integrity=\"sha256-"));
    assert!(!html.contains("_csrf"));
    assert!(!html.contains("cache/"));
    assert!(!html.contains("identity/"));
    // The §7.7 notice, in the owner's words: someone on the network could change the
    // page and read the data, and nothing says the risk ends once a device is paired.
    assert!(
        html.contains("someone could change the pages you open and read your data"),
        "{html}"
    );
    assert!(
        html.contains("Use Privatium only on a network you trust"),
        "{html}"
    );
    assert!(!html.contains("first time"), "{html}");
    let findings = common::a11y::check(&html, common::a11y::Unit::Document);
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test]
async fn test_loopback_keeps_phase_1_semantics() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    let mut req = lan("GET", "/a/hello/", "text/html");
    req.headers_mut()
        .insert("host", "127.0.0.1:8420".parse().unwrap());
    req.extensions_mut()
        .insert(Peer("127.0.0.1:4000".parse().unwrap()));
    let html = String::from_utf8(
        to_bytes(h.handle(req).await.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("<h1>"));
    assert!(!html.contains("data-pv-bootstrap"));
}

#[tokio::test]
async fn test_spec_8_3_page_frame_scripts_carry_integrity() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for path in ["/", "/a/hello/", "/settings/devices"] {
        let req = axum::http::Request::builder()
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let html = String::from_utf8(
            to_bytes(h.handle(req).await.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("href=\"{}\"", assets::versioned("shell.css"))));
        assert!(html.contains(&format!("src=\"{}\"", assets::versioned("htmx.min.js"))));
        // The frame pins framework assets; the client hashes app assets received
        // through the authenticated channel (spec/protocol.md §8.3).
        for tag in html
            .split('<')
            .filter(|tag| tag.starts_with("script ") || tag.starts_with("link rel=\"stylesheet\""))
        {
            let tag = tag.split('>').next().unwrap();
            if !tag.contains("href=\"/static/") && !tag.contains("src=\"/static/") {
                continue;
            }
            assert!(tag.contains("integrity=\"sha256-"), "{tag}");
        }
    }
}

#[tokio::test]
async fn test_spec_8_4_cross_site_bootstrap_and_forged_device_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for path in ["/", "/ws", "/ws/pair", "/api/v1/manifest"] {
        let mut req = lan("GET", path, "text/html");
        req.headers_mut()
            .insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert_eq!(h.handle(req).await.status(), 403);
    }
    let mut req = lan("GET", "/a/hello/api/events", "application/json");
    req.extensions_mut().insert(privatium_core::Device(
        h.node().lock().unwrap().id().clone(),
    ));
    assert_eq!(h.handle(req).await.status(), 403);
}

/// The request a browser on this machine sends, from the owner's own keyboard.
fn loopback(method: &str, path: &str, accept: &str) -> Request {
    let mut request = lan(method, path, accept);
    request
        .headers_mut()
        .insert("host", "127.0.0.1:8420".parse().unwrap());
    request
        .extensions_mut()
        .insert(Peer("127.0.0.1:4000".parse().unwrap()));
    request
}

/// `request` as a browser marks it when another site made it: `mode` and `dest` say how.
fn from_another_site(mut request: Request, mode: &str, dest: &str) -> Request {
    let headers = request.headers_mut();
    headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
    headers.insert("sec-fetch-mode", mode.parse().unwrap());
    headers.insert("sec-fetch-dest", dest.parse().unwrap());
    request
}

async fn text_of(response: privatium_core::Response) -> String {
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    String::from_utf8_lossy(&body).into_owned()
}

/// `spec/data-api.md §2.1` — a link followed from another site loads the page in the
/// browser window, where that site cannot read it: the owner's browser opens the page
/// itself, and another device gets the bootstrap page that opens its channel, for GET
/// and HEAD alike.
#[tokio::test]
async fn test_spec_data_2_1_a_link_from_another_site_opens_the_page() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for path in ["/", "/settings", "/a/hello/"] {
        let response = h
            .handle(from_another_site(
                loopback("GET", path, "text/html"),
                "navigate",
                "document",
            ))
            .await;
        assert_eq!(response.status(), 200, "{path}");
        let html = text_of(response).await;
        assert!(html.contains("<h1"), "{path}: {html}");
        assert!(!html.contains("data-pv-bootstrap"), "{path}: {html}");
    }
    let response = h
        .handle(from_another_site(
            loopback("HEAD", "/settings", "text/html"),
            "navigate",
            "document",
        ))
        .await;
    assert_eq!(response.status(), 200);

    let response = h
        .handle(from_another_site(
            lan("GET", "/a/hello/", "text/html"),
            "navigate",
            "document",
        ))
        .await;
    assert_eq!(response.status(), 200);
    let html = text_of(response).await;
    assert!(html.contains(&assets::versioned("client.js")), "{html}");
}

/// `spec/data-api.md §2.1` — a POST from another site is refused, a form that submits as
/// a navigation included, and nothing is appended. The same POST from the node's own
/// origin is accepted.
#[tokio::test]
async fn test_spec_data_2_1_a_cross_site_post_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    let append = || {
        let mut request = loopback("POST", "/a/sketch/api/events", "application/json");
        request
            .headers_mut()
            .insert("content-type", "application/json".parse().unwrap());
        *request.body_mut() =
            Body::from(r#"{"events":[{"op":"put","tbl":"stroke","d":{"width":3}}]}"#);
        request
    };
    assert_eq!(h.handle(append()).await.status(), 200);
    for (mode, dest) in [
        ("navigate", "document"),
        ("cors", "empty"),
        ("no-cors", "empty"),
    ] {
        let response = h.handle(from_another_site(append(), mode, dest)).await;
        assert_eq!(response.status(), 403, "{mode} {dest}");
    }
    for request in [
        loopback("POST", "/a/hello/", "text/html"),
        lan("POST", "/a/hello/", "text/html"),
    ] {
        let response = h
            .handle(from_another_site(request, "navigate", "document"))
            .await;
        assert_eq!(response.status(), 403);
    }
    let node = h.node().lock().unwrap();
    let log = node.paths().app_log("sketch", node.id());
    let lines = std::fs::read_to_string(log).unwrap();
    assert_eq!(lines.lines().count(), 1, "{lines}");
}

/// `spec/data-api.md §2.1` — a link from another site to the data API is refused: by the
/// API itself for the owner, and before any bootstrap page for another device, whose
/// channel would otherwise load the API address for it. What is let through to a page is
/// never let through to the data.
#[tokio::test]
async fn test_spec_data_2_1_a_cross_site_navigation_to_the_data_api_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for path in [
        "/a/hello/api",
        "/a/hello/api/events",
        "/a/hello/api/node",
        "/a/sketch/api/schema",
        "/a/sketch/api/stream",
    ] {
        let response = h
            .handle(from_another_site(
                loopback("GET", path, "text/html"),
                "navigate",
                "document",
            ))
            .await;
        assert_eq!(response.status(), 403, "{path}");
        assert!(text_of(response).await.contains("data API"), "{path}");

        for method in ["GET", "HEAD"] {
            let response = h
                .handle(from_another_site(
                    lan(method, path, "text/html"),
                    "navigate",
                    "document",
                ))
                .await;
            assert_eq!(response.status(), 403, "lan {method} {path}");
        }
        // The same link followed from the node's own origin still gets the bootstrap page.
        let mut same_site = lan("GET", path, "text/html");
        same_site
            .headers_mut()
            .insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert_eq!(
            h.handle(same_site).await.status(),
            200,
            "same-origin {path}"
        );
    }
}

/// `spec/data-api.md §2.1` — from another site, only a navigation of the whole window is
/// let through: a fetch, a page inside a frame, a script or image load, and a navigation
/// that does not say it loads a document are refused, from this machine and from the
/// network alike.
#[tokio::test]
async fn test_spec_data_2_1_a_cross_site_fetch_to_a_page_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let h = handler(&root);
    for (mode, dest) in [
        ("cors", "empty"),
        ("cors", "document"),
        ("no-cors", "script"),
        ("no-cors", "image"),
        ("navigate", "iframe"),
        ("navigate", "frame"),
        ("navigate", "empty"),
    ] {
        for path in ["/settings", "/a/hello/"] {
            let response = h
                .handle(from_another_site(
                    loopback("GET", path, "text/html"),
                    mode,
                    dest,
                ))
                .await;
            assert_eq!(response.status(), 403, "{path} {mode} {dest}");
        }
        let response = h
            .handle(from_another_site(
                lan("GET", "/a/hello/", "text/html"),
                mode,
                dest,
            ))
            .await;
        assert_eq!(response.status(), 403, "lan {mode} {dest}");
    }
    let mut navigation = from_another_site(
        loopback("GET", "/settings", "text/html"),
        "navigate",
        "document",
    );
    navigation.headers_mut().remove("sec-fetch-dest");
    assert_eq!(h.handle(navigation).await.status(), 403, "no destination");
}

/// A request from a device on another machine (`192.0.2.10`) that names `host`, with the
/// `Origin` a page of that host sends. `None` sends no `Host` at all.
fn from_the_lan(path: &str, accept: &str, host: Option<&str>) -> Request {
    let mut request = lan("GET", path, accept);
    request.headers_mut().remove("host");
    if let Some(host) = host {
        let headers = request.headers_mut();
        headers.insert("host", host.parse().unwrap());
        headers.insert("origin", format!("http://{host}").parse().unwrap());
    }
    request
}

/// A handler whose `config.toml` lists `proxy.example.test` under `[node] allowed_hosts`.
fn handler_with_a_proxy_name(root: &tempfile::TempDir) -> Handler {
    let mut node = Node::open(root.path()).unwrap();
    node.config_mut().node.allowed_hosts = vec!["proxy.example.test".into()];
    let report = node
        .load_apps(&[AppRoot::bundled(common::repo_apps_dir())])
        .unwrap();
    Handler::new(node, report)
}

/// `spec/protocol.md §8.4` — a web page whose own name an attacker pointed at this node
/// (DNS rebinding) sends a `Host` and an `Origin` that both name the attacker's domain.
/// From another machine, every route of the bootstrap set refuses it before any upgrade,
/// and so does a request with no `Host`. The refusal says how the owner adds a name.
#[tokio::test]
async fn test_spec_8_4_a_host_that_does_not_name_this_node_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let h = handler_with_a_proxy_name(&root);
    for host in [
        Some("attacker.example:8420"),
        Some("attacker.example"),
        Some("proxy.example.test.attacker.example"),
        Some("local:8420"),
        None,
    ] {
        for (path, accept) in [
            ("/ws", "*/*"),
            ("/ws/pair", "*/*"),
            ("/", "text/html"),
            ("/a/hello/", "text/html"),
            ("/api/v1/manifest", "application/json"),
            ("/api/v1/health", "application/json"),
            ("/static/shell.css", "*/*"),
        ] {
            let response = h.handle(from_the_lan(path, accept, host)).await;
            assert_eq!(response.status(), 403, "{host:?} {path}");
            let text = text_of(response).await;
            assert!(
                text.contains("allowed_hosts") && text.contains("config.toml"),
                "{host:?} {path}: {text}"
            );
            assert!(!text.contains("client.js"), "{host:?} {path}: {text}");
        }
    }
}

/// `spec/protocol.md §8.4` — from another machine, the bootstrap set answers a `Host` that
/// names this node: a loopback name, one of its interface addresses with or without the
/// port, the host name of its mDNS record, or a name listed in `[node] allowed_hosts`.
#[tokio::test]
async fn test_spec_8_4_a_host_that_names_this_node_gets_the_bootstrap_set() {
    let root = tempfile::tempdir().unwrap();
    let h = handler_with_a_proxy_name(&root);
    let id = h.node().lock().unwrap().id().as_str().to_owned();
    let mut hosts = vec![
        "127.0.0.1".to_owned(),
        "127.0.0.1:8420".to_owned(),
        "localhost:8420".to_owned(),
        format!("{id}.local"),
        format!("{id}.local:8420"),
        format!("{}.LOCAL.:8420", id.to_ascii_uppercase()),
        "proxy.example.test".to_owned(),
        "proxy.example.test:443".to_owned(),
        "Proxy.Example.Test.".to_owned(),
    ];
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = interface.ip();
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        let (bare, with_port) = match ip {
            std::net::IpAddr::V4(v4) => (v4.to_string(), format!("{v4}:8420")),
            std::net::IpAddr::V6(v6) => (format!("[{v6}]"), format!("[{v6}]:8420")),
        };
        hosts.push(bare);
        hosts.push(with_port);
    }
    for host in &hosts {
        let page = h
            .handle(from_the_lan("/a/hello/", "text/html", Some(host)))
            .await;
        assert_eq!(page.status(), 200, "{host}");
        let html = text_of(page).await;
        assert!(html.contains(&assets::versioned("client.js")), "{host}");
        let manifest = h
            .handle(from_the_lan(
                "/api/v1/manifest",
                "application/json",
                Some(host),
            ))
            .await;
        assert_eq!(manifest.status(), 200, "{host}");
        for path in ["/ws", "/ws/pair"] {
            // 426 is the upgrade itself answering: a request handed to `handle` carries
            // no socket to upgrade. The Host rule answers 403 before it gets there.
            let response = h.handle(from_the_lan(path, "*/*", Some(host))).await;
            assert_eq!(response.status(), 426, "{host} {path}");
        }
    }
}

/// `spec/protocol.md §8.4` — the rule for other machines leaves this machine alone: a
/// loopback request naming this machine is still the owner's, a call made in-process is
/// too, and a loopback request naming another domain is refused as before, with the
/// owner's refusal rather than the one about `allowed_hosts`.
#[tokio::test]
async fn test_spec_8_4_the_host_rule_for_other_machines_leaves_this_machine_alone() {
    let root = tempfile::tempdir().unwrap();
    let h = handler_with_a_proxy_name(&root);
    let html = text_of(h.handle(loopback("GET", "/settings", "text/html")).await).await;
    assert!(html.contains("<h2>Settings</h2>"), "{html}");
    let in_process = axum::http::Request::builder()
        .uri("/settings")
        .header("accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let html = text_of(h.handle(in_process).await).await;
    assert!(html.contains("<h2>Settings</h2>"), "{html}");
    let mut rebound = loopback("GET", "/settings", "text/html");
    rebound
        .headers_mut()
        .insert("host", "attacker.example:8420".parse().unwrap());
    let response = h.handle(rebound).await;
    assert_eq!(response.status(), 403);
    assert!(!text_of(response).await.contains("allowed_hosts"));
}
