// This file is part of Privatium
// crates/privatium/tests/cluster.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-29
// Summary: Nodes of one cluster over real sockets: admission as two child binaries (spec/cli.md §8,
//          spec/protocol.md §2.3.1) — `pair --node` on one and `pair --join` on the other, in
//          both directions, a wrong code and the usage error — and synchronization between
//          in-process nodes (spec/protocol.md §10), where a test needs to reach inside each
//          node as well as across the wire, including the reference apps under sync.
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

/// A join whose caller stops waiting while this node adopts the other node's cluster
/// still sends `joined`, so the other node writes this node's row and both agree.
///
/// The join is polled by hand and only while this test holds the joining node's lock,
/// so the step that adopts the cluster cannot end between the check and the poll: the
/// caller is dropped after the adoption and before anything else has been polled.
#[tokio::test]
async fn a_join_left_while_the_cluster_is_adopted_still_tells_the_other_node() {
    use std::future::Future as _;
    use std::task::{Context, Waker};

    const BOUND: Duration = Duration::from_secs(10);
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    let (code, cluster) = {
        let mut node = a.handler.node().lock().unwrap();
        let code = node.pair_node(Duration::from_secs(120)).unwrap();
        (
            code.words.join(" "),
            node.identity().cluster_id().to_string(),
        )
    };
    let url = a.origin();
    let code = privatium_core::pair::Code::parse(&code).unwrap();
    let mut join = Box::pin(b.handler.run_join(&url, code));
    let mut context = Context::from_waker(Waker::noop());
    let started = Instant::now();
    loop {
        assert!(started.elapsed() < BOUND, "the join never adopted");
        {
            let node = b.handler.node().lock().unwrap();
            if node.identity().cluster_id().to_string() == cluster {
                break;
            }
            assert!(
                join.as_mut().poll(&mut context).is_pending(),
                "the join ended before this node adopted the cluster"
            );
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    drop(join);
    let joiner = b.id();
    let started = Instant::now();
    loop {
        let rows: i64 = {
            let node = a.handler.node().lock().unwrap();
            node.store()
                .conn()
                .query_row(
                    "SELECT count(*) FROM sys_device WHERE id = ?1",
                    [&joiner],
                    |row| row.get(0),
                )
                .unwrap()
        };
        if rows == 1 {
            break;
        }
        assert!(
            started.elapsed() < BOUND,
            "the admitting node never wrote the row of the node that joined"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A code that does not match, typed into the join form against a real node, is the
/// code field's error: the page marks that field, ties the error to it, keeps the
/// address and never sends the code back. A wrong code is found by the joining node
/// itself, before it sends anything, so it arrives as a refused join and not as the
/// other node's refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_code_on_the_join_form_is_shown_beside_the_code_field() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    let shown = {
        let mut node = a.handler.node().lock().unwrap();
        node.pair_node(Duration::from_secs(120))
            .unwrap()
            .words
            .join(" ")
    };
    let wrong = std::iter::repeat_with(privatium_core::pair::Code::random)
        .map(|code| code.words().join(" "))
        .find(|words| *words != shown)
        .unwrap();
    let typed = format!("127.0.0.1:{}", a.port);
    let token = b.handler.csrf().token("/settings/join");
    let field = |text: &str| -> String {
        text.bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() {
                    (byte as char).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    };
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/settings/join")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(privatium_core::Body::from(format!(
            "url={}&code={}&_csrf={token}",
            field(&typed),
            field(&wrong)
        )))
        .unwrap();
    let (status, page) = owner_request(&b, request).await;
    assert_eq!(status, 400, "{page}");
    assert!(page.contains(&format!("value=\"{typed}\"")), "{page}");
    assert!(
        !page.contains(&wrong),
        "the code is never sent back: {page}"
    );
    assert!(
        page.contains("aria-invalid=\"true\" aria-describedby=\"join-code-error\""),
        "the code field is marked: {page}"
    );
    let error = page
        .split("id=\"join-code-error\"")
        .nth(1)
        .and_then(|rest| rest.split("</p>").next())
        .unwrap_or_else(|| panic!("no error beside the code field: {page}"));
    assert!(error.contains("did not match"), "{error}");
    assert!(!page.contains("join-url-error"), "{page}");
    assert!(!page.contains("id=\"join-error\""), "{page}");
}

/// `spec/protocol.md §10.2`, `§10.4`: a node with nobody looking at it still applies
/// what arrives, and a write on one machine reaches the other without anyone asking.
/// The system log crosses before any app, so a peer is known before its rows are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_sync_wakes_an_idle_drain_and_debounces_local_appends() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    {
        let mut node = a.handler.node().lock().unwrap();
        node.sys_log_mut()
            .batch(|batch| {
                for _ in 0..1000 {
                    batch.put(
                        "sys_audit",
                        &privatium_core::new_ulid(),
                        &serde_json::json!({
                            "at": privatium_core::log::now(),
                            "kind": "sync.measurement",
                            "severity": "info",
                            "detail": "{}"
                        }),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        node.refresh().unwrap();
    }
    a.append("initial", "after system audit batch");
    let mut wake = {
        let mut node = b.handler.node().lock().unwrap();
        node.start_sync().unwrap();
        node.sync_events().unwrap()
    };
    let handler = b.handler.clone();
    let drain = tokio::spawn(async move {
        while wake.changed().await.is_ok() {
            handler.drain_sync().await.unwrap();
        }
    });
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(15), async {
        while b.rows().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    eprintln!(
        "first app after 1000 system audit rows: {:?}",
        started.elapsed()
    );
    b.append("automatic", "local debounce");
    tokio::time::timeout(Duration::from_secs(15), async {
        while a.rows().len() != 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    b.pass().await;
    b.pass().await;
    {
        let node = b.handler.node().lock().unwrap();
        let (seen, unsynced): (i64, i64) = node
            .store()
            .conn()
            .query_row(
                "SELECT (SELECT count(*) FROM sys_audit
                         WHERE kind = 'sync.peer_seen' AND subject = ?),
                        unsynced_peers
                   FROM v_health WHERE app_id = '_sys'",
                [a.id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(seen, 1);
        assert_eq!(unsynced, 0);
    }
    drain.abort();
}

/// `spec/protocol.md §10.4`: writes that never pause for a second still leave the node.
/// A pass starts five seconds after the first of them at the latest, so a busy node's
/// rows reach its peers while the writing goes on, not only once it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_local_appends_that_never_settle_still_start_a_pass() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    a.append("initial", "before the burst");
    let mut wake = {
        let mut node = b.handler.node().lock().unwrap();
        node.start_sync().unwrap();
        node.sync_events().unwrap()
    };
    let handler = b.handler.clone();
    let drain = tokio::spawn(async move {
        while wake.changed().await.is_ok() {
            handler.drain_sync().await.unwrap();
        }
    });
    tokio::time::timeout(Duration::from_secs(15), async {
        while b.rows().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the pass at startup brings the first row");
    let writing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let writer = {
        let handler = b.handler.clone();
        let writing = writing.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while writing.load(std::sync::atomic::Ordering::Relaxed) {
                handler
                    .node()
                    .lock()
                    .unwrap()
                    .append(
                        common::APP,
                        privatium_core::Event::put(
                            "item",
                            format!("burst-{n:04}"),
                            serde_json::json!({"value":"burst"}),
                        ),
                    )
                    .unwrap();
                n += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
    };
    let arrived = tokio::time::timeout(Duration::from_secs(12), async {
        while a.rows().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    writing.store(false, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
    drain.abort();
    arrived.expect("rows written during the burst reach the peer while the burst goes on");
}

/// `spec/protocol.md §10.3`: a machine that was off is not a special case. What was
/// written while it was away reaches it from whichever node has it, and it comes back
/// holding the same bytes as everyone else — the ordinary catch-up path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_3_power_cut_desktop_catches_up_through_the_laptop() {
    let desktop = common::Fixture::new().await;
    let laptop = common::Fixture::new().await;
    let third = common::Fixture::new().await;
    let browser = laptop.pair_browser().await;
    // The established laptop admits the other two; its availability confers no role.
    desktop.join(&laptop).await;
    third.join(&laptop).await;
    assert!(desktop.pass().await.peers.iter().any(|p| p.completed));
    let root = desktop.stop().await;
    let mut phone = laptop.browser_connection(&browser).await;
    let body = br#"{"events":[{"op":"put","tbl":"item","d":{"value":"offline desktop"}}]}"#;
    assert_eq!(
        phone
            .request_type("POST", "/a/sync-test/api/events", body, "application/json")
            .await
            .0,
        200
    );
    drop(phone);
    third.pass().await;
    let desktop = common::Fixture::open(root).await;
    let started = Instant::now();
    let report = desktop.pass().await;
    assert!(report.peers.iter().any(|p| p.completed), "{report:?}");
    eprintln!("desktop catch-up and rebuild: {:?}", started.elapsed());
    assert_eq!(desktop.rows(), laptop.rows());
    assert_eq!(desktop.rows(), third.rows());
    assert_eq!(desktop.bytes(&laptop.id()), laptop.bytes(&laptop.id()));
}

/// `spec/protocol.md §10.3`: no node is the authoritative copy. Whichever order the
/// three of them start passes in, all three end with the same bytes in every log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_3_no_node_is_primary() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    let c = common::Fixture::new().await;
    b.join(&a).await;
    c.join(&a).await;
    a.append("a", "one");
    b.append("b", "two");
    c.append("c", "three");
    // Teach every node both addresses through the existing discovery facts.
    for source in [&a, &b, &c] {
        let mut node = source.handler.node().lock().unwrap();
        for key in ["discovery.mdns", "discovery.udp"] {
            node.sys_log_mut()
                .put("sys_setting", key, &serde_json::json!({"value":"false"}))
                .unwrap();
        }
        node.refresh().unwrap();
        node.serve_discovery().unwrap();
    }
    for source in [&a, &b, &c] {
        for target in [&a, &b, &c] {
            if source.port == target.port {
                continue;
            }
            let id = target.id();
            let mut node = source.handler.node().lock().unwrap();
            let cluster = node.identity().cluster_id().to_string();
            assert!(node.absorb_discovered(privatium_core::Discovered {
                id,
                cluster,
                name: "Synthetic peer".into(),
                addrs: vec!["127.0.0.1".parse().unwrap()],
                port: target.port,
                apps: vec![],
                pair: false,
                seen_at: jiff::Timestamp::now(),
                instance: String::new()
            }));
            node.refresh().unwrap();
        }
    }
    for source in [&c, &b, &a, &b, &c, &a] {
        source.pass().await;
    }
    for source in [&a, &b, &c] {
        assert_eq!(source.rows().len(), 3);
        for origin in [&a, &b, &c] {
            assert_eq!(source.bytes(&origin.id()), origin.bytes(&origin.id()));
        }
    }
}

/// `spec/protocol.md §10.4`: when the address that was working dies mid-pass, another
/// one is tried quickly rather than hung on, and the owner is told once. What crossed
/// the dead path was ciphertext, so losing it exposes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_4_killing_the_active_endpoint_fails_over_in_under_five_seconds() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    let proxy = common::Proxy::new(a.port).await;
    b.join_at(&a, proxy.port).await;
    {
        let mut node = b.handler.node().lock().unwrap();
        for key in ["discovery.mdns", "discovery.udp"] {
            node.sys_log_mut()
                .put("sys_setting", key, &serde_json::json!({"value":"false"}))
                .unwrap();
        }
        node.refresh().unwrap();
        node.serve_discovery().unwrap();
        node.start_sync().unwrap();
    }
    assert!(b.pass().await.peers[0].completed);
    let cluster = a
        .handler
        .node()
        .lock()
        .unwrap()
        .identity()
        .cluster_id()
        .to_string();
    {
        let node = b.handler.node().lock().unwrap();
        assert!(node.absorb_discovered(privatium_core::Discovered {
            id: a.id(),
            cluster,
            name: "Synthetic peer".into(),
            addrs: vec!["127.0.0.1".parse().unwrap()],
            port: a.port,
            apps: vec![],
            pair: false,
            seen_at: jiff::Timestamp::now(),
            instance: "synthetic-mdns".into()
        }));
    }
    a.append("secret-row", "synthetic-secret-marker-71ef");
    while tokio::time::timeout(Duration::from_millis(1), proxy.activity.notified())
        .await
        .is_ok()
    {}
    let handler = b.handler.clone();
    let running =
        tokio::task::spawn_blocking(move || handler.node().lock().unwrap().sync_now().unwrap());
    tokio::time::timeout(Duration::from_secs(3), proxy.activity.notified())
        .await
        .unwrap();
    let started = Instant::now();
    proxy.task.abort();
    let report = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert!(report.peers[0].completed, "{report:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.peers[0].url, a.origin());
    assert_eq!(a.rows(), b.rows());
    let node = b.handler.node().lock().unwrap();
    let detail: String = node
        .store()
        .conn()
        .query_row(
            "SELECT detail FROM sys_audit
              WHERE kind = 'endpoint.failover' ORDER BY \"at\" DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(detail.contains("from_kind") && detail.contains("to_kind"));
    assert!(!detail.contains("http"));
    assert!(
        !proxy
            .captured
            .lock()
            .unwrap()
            .windows(b"synthetic-secret-marker-71ef".len())
            .any(|bytes| bytes == b"synthetic-secret-marker-71ef")
    );
}

/// `spec/protocol.md §10.1`, `§10.3`: both machines were written to while neither could
/// reach the other. Sync is a union, so both sets of writes survive — nothing is
/// resolved away, and no line arrives twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_3_offline_edits_on_both_nodes_converge() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    a.append("one", "from-a");
    b.append("two", "from-b");
    let report = b.pass().await;
    assert!(report.peers.iter().any(|peer| peer.completed), "{report:?}");
    assert_eq!(a.rows(), b.rows());
    assert_eq!(a.rows().len(), 2);
    assert_eq!(a.bytes(&a.id()), b.bytes(&a.id()));
    assert_eq!(a.bytes(&b.id()), b.bytes(&b.id()));
}

/// `spec/protocol.md §9.2`, `§8.4`: the sync routes hand over whole logs, so only
/// another node of this cluster may ask. A paired browser and the owner's own standing
/// are refused; and a node, in return, may reach nothing but sync, health and manifest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_9_2_sync_routes_answer_a_node_session_alone() {
    let a = common::Fixture::new().await;
    let browser = a.pair_browser().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let mut node = a.node_connection(&b).await;
    let mut device = a.browser_connection(&browser).await;
    for path in [
        "/api/v1/sync/heads",
        "/api/v1/sync/pull",
        "/api/v1/sync/push",
    ] {
        let method = if path.ends_with("push") {
            "POST"
        } else {
            "GET"
        };
        assert_eq!(device.request(method, path, b"").await.0, 403);
        let owner = a
            .handler
            .handle(
                axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(owner.status(), 403);
    }
    assert_eq!(node.request("GET", "/api/v1/sync/heads", b"").await.0, 200);
    for path in [
        "/",
        "/settings",
        "/skills/privatium-lua.md",
        "/a/hello/",
        "/api/v1/pair",
    ] {
        assert_eq!(node.request("GET", path, b"").await.0, 403, "{path}");
    }
}

/// `spec/protocol.md §10.2`, `§2.3.1`: a log whose range a peer's bounded body cannot
/// hold is refused on its own. The apps after it still sync, and the pass is not
/// completed, so nothing renews on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_log_that_cannot_be_offered_does_not_stop_the_apps_after_it() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    for fixture in [&a, &b] {
        common::set_body_bound(fixture, 8 * 1024);
    }
    b.append("one", "synthetic");

    // A batch no page can offer, as a log written before the bound existed holds one.
    // Its slug sorts before the mounted app's, so the pass meets it first.
    let dev = b.id();
    let dir = b.root.path().join("data/blocked/log");
    std::fs::create_dir_all(&dir).unwrap();
    let ts = privatium_core::log::now();
    let lines: Vec<String> = (1..=10)
        .map(|seq| {
            let batch = if seq == 1 { ",\"batch\":10" } else { "" };
            let value = "x".repeat(1024);
            format!(
                "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"{ts}\",\"dev\":\"{dev}\",\"app\":\"blocked\"{batch},\"op\":\"put\",\"tbl\":\"item\",\"id\":\"wide-{seq}\",\"d\":{{\"value\":\"{value}\"}}}}"
            )
        })
        .collect();
    std::fs::write(
        dir.join(format!("{dev}.jsonl")),
        lines.join(
            "
",
        ) + "
",
    )
    .unwrap();

    let report = b.pass().await;
    let peer = &report.peers[0];
    assert!(!peer.completed, "{report:?}");
    assert!(
        peer.refusals
            .iter()
            .any(|reason| reason == "push range exceeds the peer request body bound"),
        "{report:?}"
    );
    // The app after the refused one crossed anyway.
    assert_eq!(a.rows(), vec![("one".to_owned(), "synthetic".to_owned())]);
    assert!(!a.root.path().join("data/blocked/log").exists());
}

/// Write `bytes` as this node's own log of an app named `blocked` that nothing mounts.
/// The slug sorts before the mounted app's, so a pass meets it first.
fn write_blocked_log(fixture: &common::Fixture, bytes: &[u8]) {
    let dir = fixture.root.path().join("data/blocked/log");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.jsonl", fixture.id())), bytes).unwrap();
}

/// One synthetic envelope line of the `blocked` app whose value is `width` bytes long.
fn blocked_line(dev: &str, seq: u64, width: usize) -> String {
    let ts = privatium_core::log::now();
    let value = "x".repeat(width);
    format!(
        "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"{ts}\",\"dev\":\"{dev}\",\"app\":\"blocked\",\"op\":\"put\",\"tbl\":\"item\",\"id\":\"wide-{seq}\",\"d\":{{\"value\":\"{value}\"}}}}\n"
    )
}

/// `spec/protocol.md §10.2`, `§2.3.1`: a log whose last line is longer than the bound is
/// refused on its own. Both nodes still say how far every log goes, the apps after it
/// still sync, and the pass is not completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_an_over_long_last_line_is_refused_for_its_log_alone() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    for fixture in [&a, &b] {
        common::set_body_bound(fixture, 8 * 1024);
    }
    b.append("one", "synthetic");
    let dev = b.id();
    write_blocked_log(
        &b,
        [blocked_line(&dev, 1, 16), blocked_line(&dev, 2, 16 * 1024)]
            .concat()
            .as_bytes(),
    );

    let report = b.pass().await;
    let peer = &report.peers[0];
    assert!(!peer.completed, "{report:?}");
    assert_eq!(
        peer.refusals,
        ["local log cannot form a bounded page"],
        "{report:?}"
    );
    assert_eq!(a.rows(), vec![("one".to_owned(), "synthetic".to_owned())]);
    assert!(!a.root.path().join("data/blocked/log").exists());

    // The node that holds the log still answers a peer that asks how far its logs go,
    // and refuses only the range it cannot offer.
    let mut client = b.node_connection(&a).await;
    let (status, _, body) = client.request("GET", "/api/v1/sync/heads", b"").await;
    assert_eq!(status, 200);
    let heads: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(heads["blocked"][&dev], 2);
    assert_eq!(heads[common::APP][&dev], 1);
    let pull = format!("/api/v1/sync/pull?app=blocked&dev={dev}&after=0");
    assert_eq!(client.request("GET", &pull, b"").await.0, 409);
}

/// `spec/protocol.md §10.2`, `§2.3.1`: a log this node cannot read to its head is left
/// out of what the node says it holds and is refused on its own. Here the file is one
/// unfinished line longer than the bound, which no later line can complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_log_whose_head_cannot_be_read_does_not_stop_the_other_logs() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    for fixture in [&a, &b] {
        common::set_body_bound(fixture, 8 * 1024);
    }
    b.append("one", "synthetic");
    let dev = b.id();
    write_blocked_log(&b, &vec![b'x'; 16 * 1024]);

    let report = b.pass().await;
    let peer = &report.peers[0];
    assert!(!peer.completed, "{report:?}");
    assert_eq!(
        peer.refusals,
        ["local log head could not be read"],
        "{report:?}"
    );
    assert_eq!(a.rows(), vec![("one".to_owned(), "synthetic".to_owned())]);

    let mut client = b.node_connection(&a).await;
    let (status, _, body) = client.request("GET", "/api/v1/sync/heads", b"").await;
    assert_eq!(status, 200);
    let heads: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(heads["blocked"], serde_json::json!({}));
    assert_eq!(heads[common::APP][&dev], 1);
    let (status, _, body) = client
        .request("GET", "/api/v1/sync/heads?app=blocked", b"")
        .await;
    assert_eq!((status, body.as_slice()), (200, b"{}".as_slice()));
}

/// A peer that pulls a long log page by page is served each page from where the page
/// before it ended, so a catch-up reads each page's own bytes rather than the whole log
/// up to it. Damaging a line the first page already sent shows whether it was read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_a_pulled_page_starts_where_the_page_before_it_ended() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    for fixture in [&a, &b] {
        common::set_body_bound(fixture, 8 * 1024);
    }
    let dev = b.id();
    let lines: Vec<String> = (1..=4)
        .map(|seq| blocked_line(&dev, seq, 3 * 1024))
        .collect();
    write_blocked_log(&b, lines.concat().as_bytes());
    let pull = |after: u64| format!("/api/v1/sync/pull?app=blocked&dev={dev}&after={after}");
    let mut client = b.node_connection(&a).await;
    let (status, headers, body) = client.request("GET", &pull(0), b"").await;
    assert_eq!(status, 200);
    let next: usize = headers["pv-next"].parse().unwrap();
    assert_eq!(next, 2);
    assert_eq!(body, lines[..next].concat().as_bytes());

    let path = b.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    let mut bytes = std::fs::read(&path).unwrap();
    let damaged = lines[0].replace(&dev, "zzzzzzzz");
    bytes[..damaged.len()].copy_from_slice(damaged.as_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let (status, headers, body) = client.request("GET", &pull(next as u64), b"").await;
    assert_eq!(status, 200);
    assert_eq!(headers["pv-next"], "4");
    assert_eq!(body, lines[next..].concat().as_bytes());
}

/// `spec/protocol.md §10.2`: a peer that holds more of this node's own log than this node
/// does, as after an older copy of `data/` was restored, gives the missing lines back
/// when this node's file is a byte prefix of the peer's copy. The other logs sync in the
/// same pass, and the pass completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_peer_ahead_on_this_nodes_own_log_gives_its_lines_back() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let dev = b.id();
    let lines: Vec<String> = (1..=3).map(|seq| blocked_line(&dev, seq, 16)).collect();
    write_blocked_log(&b, lines.concat().as_bytes());
    let report = b.pass().await;
    assert!(report.peers[0].completed, "{report:?}");
    let copy = a.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    assert_eq!(std::fs::read(&copy).unwrap(), lines.concat().as_bytes());

    // An older copy of the log takes the place of the newer one, as a restore does.
    write_blocked_log(&b, lines[0].as_bytes());
    b.append("one", "synthetic");

    let report = b.pass().await;
    let peer = &report.peers[0];
    assert!(peer.completed, "{report:?}");
    assert_eq!(a.rows(), vec![("one".to_owned(), "synthetic".to_owned())]);
    let own = b.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    assert_eq!(std::fs::read(&own).unwrap(), lines.concat().as_bytes());
    assert_eq!(std::fs::read(&copy).unwrap(), lines.concat().as_bytes());
}

/// Turn off both discovery mechanisms of a node, so that it learns addresses only from
/// the test.
fn quiet_discovery(fixture: &common::Fixture) {
    let mut node = fixture.handler.node().lock().unwrap();
    for key in ["discovery.mdns", "discovery.udp"] {
        node.sys_log_mut()
            .put("sys_setting", key, &serde_json::json!({"value":"false"}))
            .unwrap();
    }
    node.refresh().unwrap();
}

/// Start `source`'s discovery table and record `target`'s address in it, as discovery
/// would once it saw `target` on the network.
fn teach_address(source: &common::Fixture, target: &common::Fixture) {
    let id = target.id();
    let mut node = source.handler.node().lock().unwrap();
    node.serve_discovery().unwrap();
    let cluster = node.identity().cluster_id().to_string();
    assert!(node.absorb_discovered(privatium_core::Discovered {
        id,
        cluster,
        name: "Synthetic peer".into(),
        addrs: vec!["127.0.0.1".parse().unwrap()],
        port: target.port,
        apps: vec![],
        pair: false,
        seen_at: jiff::Timestamp::now(),
        instance: String::new()
    }));
}

/// Copy a folder and everything in it.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Node A writes `first`, syncs with B and is copied as a backup of `data/`; A then
/// writes `later`, which B receives. A stops, its `data/` is replaced by the backup with
/// `identity/` kept and `local/` removed, as `docs/backup-and-restore.md §3` describes
/// for an older backup. Returns B, A's root, A's ID and A's own log of the app as B
/// holds it.
async fn restored_from_an_older_backup(
    first: &[&str],
    later: &[&str],
) -> (
    common::Fixture,
    std::sync::Arc<tempfile::TempDir>,
    String,
    Vec<u8>,
) {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    a.join(&b).await;
    quiet_discovery(&a);
    quiet_discovery(&b);
    for id in first {
        a.append(id, "before the backup");
    }
    // The backup's registry holds B only once a pass has carried B's rows across.
    assert!(a.pass().await.peers[0].completed);
    let dev = a.id();
    let root = a.stop().await;
    let backup = tempfile::tempdir().unwrap();
    copy_tree(&root.path().join("data"), &backup.path().join("data"));

    let a = common::Fixture::open(root).await;
    for id in later {
        a.append(id, "after the backup");
    }
    assert!(a.pass().await.peers[0].completed);
    let root = a.stop().await;
    fs::remove_dir_all(root.path().join("data")).unwrap();
    copy_tree(&backup.path().join("data"), &root.path().join("data"));
    fs::remove_dir_all(root.path().join("local")).unwrap();
    let held_by_b = b.bytes(&dev);
    (b, root, dev, held_by_b)
}

/// One synthetic item of A's own log of the mounted app.
fn own_item(dev: &str, seq: u64, id: &str) -> String {
    let ts = privatium_core::log::now();
    format!(
        "{{\"seq\":{seq},\"lam\":{seq},\"ts\":\"{ts}\",\"dev\":\"{dev}\",\"app\":\"{}\",\"op\":\"put\",\"tbl\":\"item\",\"id\":\"{id}\",\"d\":{{\"value\":\"written elsewhere\"}}}}\n",
        common::APP
    )
}

/// `spec/protocol.md §4.1`, `§10.2`: a node restored from an older backup with its
/// `identity/` and without `local/` cannot be sure its own heads are everything it wrote.
/// It writes nothing of its own until a pass with an active member of its cluster has
/// brought back its later lines from that member, and then continues after them, so it
/// never issues a `seq` the member already holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_4_1_a_restored_node_pulls_its_own_later_lines_before_it_writes() {
    let (b, root, dev, held_by_b) = restored_from_an_older_backup(&["r1"], &["r2", "r3"]).await;
    let a = common::Fixture::open(root).await;
    {
        let mut node = a.handler.node().lock().unwrap();
        assert_eq!(
            node.own_log_hold(common::APP),
            Some(privatium_core::log::Hold::Unconfirmed)
        );
        assert_eq!(
            node.own_log_hold("_sys"),
            Some(privatium_core::log::Hold::Unconfirmed)
        );
        let refused = node
            .append(
                common::APP,
                privatium_core::Event::put("item", "early", serde_json::json!({"value":"x"})),
            )
            .unwrap_err();
        assert!(
            matches!(refused, privatium_core::Error::OwnLogHeld { .. }),
            "{refused}"
        );
    }
    assert_eq!(a.rows().len(), 1, "what the backup holds stays readable");
    // The app's page says so, and its data API refuses the write for now with a 503,
    // which a page's outbox keeps and sends again. Reads still answer.
    let (status, body) = owner_request(&a, api_put(common::APP)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("cannot save changes"), "{body}");
    let page = format!("/a/{}/", common::APP);
    let (status, html) = owner_request(&a, owner_get(&page, false)).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("id=\"pv-held\""), "{html}");
    let (_, launcher) = owner_request(&a, owner_get("/", false)).await;
    assert!(launcher.contains("id=\"pv-held\""), "{launcher}");
    let reads = format!("/a/{}/api/events?tbl=item", common::APP);
    assert_eq!(owner_request(&a, owner_get(&reads, false)).await.0, 200);

    teach_address(&a, &b);
    let report = a.pass().await;
    assert!(report.peers[0].completed, "{report:?}");
    {
        let node = a.handler.node().lock().unwrap();
        assert_eq!(node.own_log_hold(common::APP), None);
        assert_eq!(node.own_log_hold("_sys"), None);
    }
    assert_eq!(a.bytes(&dev), held_by_b, "A's later lines came back from B");
    let (_, html) = owner_request(&a, owner_get(&page, false)).await;
    assert!(!html.contains("id=\"pv-held\""), "{html}");

    a.append("r4", "after the restore");
    assert!(a.pass().await.peers[0].completed);
    assert_eq!(a.bytes(&dev), b.bytes(&dev));
    let seqs: Vec<u64> = String::from_utf8(a.bytes(&dev))
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
    assert_eq!(a.rows(), b.rows());
    let sys = format!("data/_sys/log/{dev}.jsonl");
    assert_eq!(
        fs::read(a.root.path().join(&sys)).unwrap(),
        fs::read(b.root.path().join(&sys)).unwrap(),
        "A's own system records were continued, not numbered again"
    );
}

/// `spec/protocol.md §4.1`: a restored node stopped before any pass still waits for one
/// at its next start. Once a completed pass with an active member has confirmed its own
/// heads, a restart takes its writes at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_4_1_a_log_a_pass_confirmed_is_not_held_again_after_a_restart() {
    let held = Some(privatium_core::log::Hold::Unconfirmed);
    let holds = |fixture: &common::Fixture| {
        let node = fixture.handler.node().lock().unwrap();
        (node.own_log_hold(common::APP), node.own_log_hold("_sys"))
    };
    let (b, root, dev, held_by_b) = restored_from_an_older_backup(&["r1"], &["r2"]).await;
    let a = common::Fixture::open(root).await;
    assert_eq!(holds(&a), (held, held));
    let root = a.stop().await;

    let a = common::Fixture::open(root).await;
    assert_eq!(
        holds(&a),
        (held, held),
        "a restart before any pass still waits"
    );
    teach_address(&a, &b);
    let report = a.pass().await;
    assert!(report.peers[0].completed, "{report:?}");
    assert_eq!(holds(&a), (None, None));
    assert_eq!(a.bytes(&dev), held_by_b, "A's later lines came back from B");
    let root = a.stop().await;

    let a = common::Fixture::open(root).await;
    assert_eq!(holds(&a), (None, None), "a confirmed log is not held again");
    a.append("r3", "after the restart");
    let seqs: Vec<u64> = String::from_utf8(a.bytes(&dev))
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(seqs, vec![1, 2, 3]);
}

/// `spec/protocol.md §10.2`: when a peer holds a different line under one of this node's
/// own numbers, this node's file is not a prefix of the peer's copy. The log stays closed
/// to this node's writes, the owner is told once with a `log.diverged` row, the file is
/// left as it is, and no pass with that peer completes. Reading still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_peer_holding_another_line_under_this_nodes_seq_keeps_the_log_closed() {
    let (b, root, dev, _) = restored_from_an_older_backup(&["r1"], &["r2"]).await;
    // A different line under the number B already holds, as a node that wrote after an
    // older restore leaves behind.
    let own = root
        .path()
        .join(format!("data/{}/log/{dev}.jsonl", common::APP));
    let mut file = fs::OpenOptions::new().append(true).open(&own).unwrap();
    file.write_all(own_item(&dev, 2, "other").as_bytes())
        .unwrap();
    drop(file);
    let before = fs::read(&own).unwrap();

    let a = common::Fixture::open(root).await;
    teach_address(&a, &b);
    for _ in 0..2 {
        let report = a.pass().await;
        let peer = &report.peers[0];
        assert!(!peer.completed, "{report:?}");
        assert!(
            peer.refusals
                .iter()
                .any(|reason| reason == "this node's own log differs from the peer's copy"),
            "{report:?}"
        );
    }
    assert_eq!(
        fs::read(&own).unwrap(),
        before,
        "the own file is never changed"
    );
    {
        let mut node = a.handler.node().lock().unwrap();
        assert_eq!(
            node.own_log_hold(common::APP),
            Some(privatium_core::log::Hold::Diverged)
        );
        assert_eq!(node.own_log_hold("_sys"), None, "the other logs opened");
        let refused = node
            .append(
                common::APP,
                privatium_core::Event::put("item", "late", serde_json::json!({"value":"x"})),
            )
            .unwrap_err();
        assert!(
            matches!(
                refused,
                privatium_core::Error::OwnLogHeld {
                    hold: privatium_core::log::Hold::Diverged,
                    ..
                }
            ),
            "{refused}"
        );
        node.refresh().unwrap();
        let alerts: i64 = node
            .store()
            .conn()
            .query_row(
                "SELECT count(*) FROM sys_audit WHERE kind = 'log.diverged' AND subject = ?",
                [common::APP],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(alerts, 1);
    }
    assert_eq!(a.rows().len(), 2, "reads still work");
    let (status, body) = owner_request(&a, api_put(common::APP)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("do not match"), "{body}");
}

/// `spec/protocol.md §10.2`: a log found to differ from a peer's copy is found to differ
/// again after a restart, even when this node's own file is as long as the peer's copy,
/// so no recorded head makes the next start wait. The first pass with that peer after the
/// restart compares the peer's last line of this node's log with the file, closes the log
/// again, and sends the peer nothing of it, so a line written before that pass does not
/// spread.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_diverged_own_log_is_found_again_after_a_restart() {
    let (b, root, dev, held_by_b) = restored_from_an_older_backup(&["r1"], &["r2"]).await;
    let own = root
        .path()
        .join(format!("data/{}/log/{dev}.jsonl", common::APP));
    let mut file = fs::OpenOptions::new().append(true).open(&own).unwrap();
    file.write_all(own_item(&dev, 2, "other").as_bytes())
        .unwrap();
    drop(file);

    let a = common::Fixture::open(root).await;
    teach_address(&a, &b);
    assert!(!a.pass().await.peers[0].completed);
    let root = a.stop().await;

    let a = common::Fixture::open(root).await;
    teach_address(&a, &b);
    if a.handler
        .node()
        .lock()
        .unwrap()
        .own_log_hold(common::APP)
        .is_none()
    {
        a.append("written-before-the-pass", "after the restart");
    }
    let report = a.pass().await;
    let peer = &report.peers[0];
    assert!(!peer.completed, "{report:?}");
    assert!(
        peer.refusals
            .iter()
            .any(|reason| reason == "this node's own log differs from the peer's copy"),
        "{report:?}"
    );
    assert_eq!(
        a.handler.node().lock().unwrap().own_log_hold(common::APP),
        Some(privatium_core::log::Hold::Diverged)
    );
    assert_eq!(
        b.bytes(&dev),
        held_by_b,
        "the peer received nothing of the log"
    );
}

/// `spec/protocol.md §4.1`, `§10.2`: a device's own `seq` may skip numbers, as after a
/// partial restore. When both nodes hold the same own log with such a gap, the pass
/// compares the peer's last line with the same line of the file and completes, though the
/// number just below the peer's head is not in either file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_4_1_an_own_log_with_a_seq_gap_matches_an_identical_peer_copy() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let dev = b.id();
    let log: String = [1, 2, 5]
        .into_iter()
        .map(|seq| blocked_line(&dev, seq, 16))
        .collect();
    write_blocked_log(&b, log.as_bytes());
    let copy = a.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, log.as_bytes()).unwrap();

    for _ in 0..2 {
        let report = b.pass().await;
        let peer = &report.peers[0];
        assert!(peer.completed, "{report:?}");
        assert!(peer.refusals.is_empty(), "{report:?}");
    }
    let own = b.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    assert_eq!(fs::read(&own).unwrap(), log.as_bytes());
    assert_eq!(fs::read(&copy).unwrap(), log.as_bytes());
}

/// `spec/protocol.md §4.1`, `§10.2`: a peer that holds another line under this node's
/// number past a `seq` gap is refused, though both copies agree before the gap and end at
/// the same number. The log stays closed and the file is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_a_peer_copy_that_differs_after_a_seq_gap_is_refused() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let dev = b.id();
    let before: String = [1, 2]
        .into_iter()
        .map(|seq| blocked_line(&dev, seq, 16))
        .collect();
    let log = before.clone() + &blocked_line(&dev, 5, 16);
    write_blocked_log(&b, log.as_bytes());
    let other = before + &blocked_line(&dev, 5, 24);
    let copy = a.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, other.as_bytes()).unwrap();

    let report = b.pass().await;
    let peer = &report.peers[0];
    assert!(!peer.completed, "{report:?}");
    assert!(
        peer.refusals
            .iter()
            .any(|reason| reason == "this node's own log differs from the peer's copy"),
        "{report:?}"
    );
    let own = b.root.path().join(format!("data/blocked/log/{dev}.jsonl"));
    assert_eq!(fs::read(&own).unwrap(), log.as_bytes());
    assert_eq!(fs::read(&copy).unwrap(), other.as_bytes());
}

/// `spec/protocol.md §4.1`, `§10.2`: a restored node holds its own log until a pass
/// confirms its head. When its own file skips a number and a peer holds the same file,
/// the pass confirms the log, opens it, and the next line follows the highest number.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_4_1_a_held_own_log_with_a_seq_gap_confirms_against_an_identical_copy() {
    let (b, root, dev, held_by_b) = restored_from_an_older_backup(&["r1"], &["r2"]).await;
    let log = [held_by_b, own_item(&dev, 5, "r5").into_bytes()].concat();
    let own = root
        .path()
        .join(format!("data/{}/log/{dev}.jsonl", common::APP));
    fs::write(&own, &log).unwrap();
    let copy = b
        .root
        .path()
        .join(format!("data/{}/log/{dev}.jsonl", common::APP));
    fs::write(&copy, &log).unwrap();

    let a = common::Fixture::open(root).await;
    assert_eq!(
        a.handler.node().lock().unwrap().own_log_hold(common::APP),
        Some(privatium_core::log::Hold::Unconfirmed)
    );
    teach_address(&a, &b);
    let report = a.pass().await;
    let peer = &report.peers[0];
    assert!(peer.completed, "{report:?}");
    assert!(peer.refusals.is_empty(), "{report:?}");
    assert_eq!(
        a.handler.node().lock().unwrap().own_log_hold(common::APP),
        None
    );
    assert_eq!(fs::read(&own).unwrap(), log);

    a.append("r6", "after the restore");
    let seqs: Vec<u64> = String::from_utf8(a.bytes(&dev))
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(seqs, vec![1, 2, 5, 6]);
}

/// A put of one synthetic item through `app`'s data API, as a page sends it.
fn api_put(app: &str) -> privatium_core::Request {
    let events = serde_json::json!({ "events": [{
        "op": "put", "tbl": "item", "id": privatium_core::new_ulid(),
        "d": { "value": "synthetic" }
    }] });
    axum::http::Request::builder()
        .method("POST")
        .uri(format!("/a/{app}/api/events"))
        .header("content-type", "application/json")
        .body(privatium_core::Body::from(events.to_string()))
        .unwrap()
}

/// `spec/protocol.md §2.3.2`: a phone pairs with the cluster, not with one machine.
/// The second node has never met it and refuses it until the first pass carries the
/// device's row across; after that the phone simply works, with no second pairing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_2_3_2_a_device_pinned_to_the_cluster_reaches_an_unmet_node() {
    let a = common::Fixture::new().await;
    let browser = a.pair_browser().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    b.refused(&browser.device).await;
    assert!(b.pass().await.peers[0].completed);
    let mut device = b.browser_connection(&browser).await;
    assert_eq!(device.request("GET", "/a/sync-test/", b"").await.0, 200);
}

/// `spec/protocol.md §8.3`, `§3`: right after admission neither node has the other's
/// row yet, so the address remembered at joining is what lets either side open the
/// first channel. Once a revocation arrives it outranks that memory, and a node nobody
/// admitted is refused whichever way it dials.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_8_3_either_side_can_start_the_first_pass_after_admission() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let mut inbound = b.node_connection(&a).await;
    assert_eq!(
        inbound.request("GET", "/api/v1/sync/heads", b"").await.0,
        200
    );
    let mut outbound = a.node_connection(&b).await;
    assert_eq!(
        outbound.request("GET", "/api/v1/sync/heads", b"").await.0,
        200
    );
    assert!(b.pass().await.peers[0].completed);
    b.refused("zzzzzzzz").await;
    let id = a.id();
    {
        let mut node = b.handler.node().lock().unwrap();
        node.sys_log_mut()
            .put(
                "sys_node_revocation",
                &id,
                &serde_json::json!({"revoked_at":privatium_core::log::now()}),
            )
            .unwrap();
        node.refresh().unwrap();
    }
    b.refused(&id).await;
    assert!(b.pass().await.peers.is_empty());
}

/// The label `device`'s `sys_device` row holds on `f`, and whether `f` lists the device
/// as active.
fn label_and_active(f: &common::Fixture, device: &str) -> (Option<String>, bool) {
    let node = f.handler.node().lock().unwrap();
    let conn = node.store().conn();
    let label = conn
        .query_row("SELECT label FROM sys_device WHERE id = ?", [device], |r| {
            r.get(0)
        })
        .unwrap();
    let active: i64 = conn
        .query_row(
            "SELECT count(*) FROM v_device_active WHERE id = ?",
            [device],
            |r| r.get(0),
        )
        .unwrap();
    (label, active > 0)
}

/// `spec/data-dictionary.md §3.2b`, `spec/protocol.md §4.5`: a node that has not heard of
/// a revocation, and whose `_sys` counter ran ahead while it was apart, marks the device
/// seen and relabels it. Its puts outrank the revocation and win the `sys_device` row on
/// both nodes once they sync, yet the device stays revoked on both: neither lists it as
/// active nor opens a channel for it, and the node that wrote the stale puts writes no
/// further mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_3_2b_a_later_last_seen_or_label_write_from_another_node_leaves_the_device_revoked()
 {
    const LABEL: &str = "Relabeled while apart";
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    let browser = a.pair_browser().await;
    assert!(b.pass().await.peers[0].completed);
    let later = jiff::Timestamp::now()
        .checked_add(jiff::SignedDuration::from_hours(2))
        .unwrap();
    {
        let mut node = b.handler.node().lock().unwrap();
        node.sys_log_mut()
            .batch(|batch| {
                for _ in 0..20 {
                    batch.put(
                        "sys_audit",
                        &privatium_core::new_ulid(),
                        &serde_json::json!({
                            "at": privatium_core::log::now(),
                            "kind": "sync.peer_seen",
                            "severity": "info",
                            "detail": "{}"
                        }),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        node.refresh().unwrap();
        assert!(node.note_device_seen(&browser.device, later).unwrap());
        node.label_device(&browser.device, LABEL).unwrap();
    }
    a.handler
        .node()
        .lock()
        .unwrap()
        .revoke_device(&browser.device, None, jiff::Timestamp::now())
        .unwrap();
    assert!(b.pass().await.peers[0].completed);
    for node in [&a, &b] {
        assert_eq!(
            label_and_active(node, &browser.device),
            (Some(LABEL.to_owned()), false),
            "the later puts won the row and the device is still revoked"
        );
        node.refused(&browser.device).await;
    }
    let much_later = later
        .checked_add(jiff::SignedDuration::from_hours(2))
        .unwrap();
    assert!(
        !b.handler
            .node()
            .lock()
            .unwrap()
            .note_device_seen(&browser.device, much_later)
            .unwrap(),
        "a revoked device is not marked seen"
    );
}

/// `spec/protocol.md §10.1`: the whole of sync, across several apps at once — each side
/// says how far it has each device's log, sends what the other lacks and asks for what
/// it lacks. Both end with the same bytes and the same tables.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_1_heads_pull_and_push_are_a_set_union() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    for fixture in [&a, &b] {
        let mut node = fixture.handler.node().lock().unwrap();
        let id = node.id().to_string();
        for slug in ["first-app", "second-app"] {
            node.open_app(slug, common::DDL).unwrap();
            node.append(
                slug,
                privatium_core::Event::put("item", &id, serde_json::json!({"value":"synthetic"})),
            )
            .unwrap();
        }
    }
    a.append("a", "one");
    b.append("b", "two");
    assert!(b.pass().await.peers[0].completed);
    for slug in [common::APP, "first-app", "second-app"] {
        for dev in [a.id(), b.id()] {
            let relative = format!("data/{slug}/log/{dev}.jsonl");
            assert_eq!(
                fs::read(a.root.path().join(&relative)).unwrap(),
                fs::read(b.root.path().join(&relative)).unwrap()
            );
        }
    }
}

/// `spec/protocol.md §4.1`, `§10.2`: a page ends before a batch it cannot fit, never
/// inside one. A receiver that met half a batch would take it for a batch a crash left
/// short and skip it, so the two nodes would show different rows from the same bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_pull_keeps_batches_whole_and_defers_only_trailing_filler() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    a.append("before", "single");
    {
        let mut node = a.handler.node().lock().unwrap();
        node.append_batch(
            common::APP,
            (0..3)
                .map(|n| {
                    privatium_core::Event::put(
                        "item",
                        format!("batch-{n}"),
                        serde_json::json!({"value":"batch"}),
                    )
                })
                .collect(),
        )
        .unwrap();
    }
    let dev = a.id();
    let bytes = a.bytes(&dev);
    let pieces = bytes.split_inclusive(|b| *b == b'\n').collect::<Vec<_>>();
    let batch_len = pieces[1..].iter().map(|line| line.len()).sum::<usize>();
    {
        let mut node = a.handler.node().lock().unwrap();
        node.sys_log_mut()
            .put(
                "sys_setting",
                "api.max_body",
                &serde_json::json!({"value":batch_len.to_string()}),
            )
            .unwrap();
        node.refresh().unwrap();
    }
    let mut client = a.node_connection(&b).await;
    let path = format!("/api/v1/sync/pull?app={}&dev={dev}&after=0", common::APP);
    let (status, headers, first) = client.request("GET", &path, b"").await;
    assert_eq!(status, 200);
    assert_eq!(first, pieces[0]);
    assert_eq!(headers["pv-next"], "1");
    let (_, headers, second) = client
        .request("GET", &path.replace("after=0", "after=1"), b"")
        .await;
    assert_eq!(second, pieces[1..].concat());
    assert_eq!(headers["pv-next"], "4");
    let file = a
        .root
        .path()
        .join(format!("data/{}/log/{dev}.jsonl", common::APP));
    fs::write(&file, [bytes.clone(), b"not json\n".to_vec()].concat()).unwrap();
    let (_, _, tail) = client
        .request("GET", &path.replace("after=0", "after=4"), b"")
        .await;
    assert!(tail.is_empty());
    a.append("after", "next envelope");
    let (_, headers, tail) = client
        .request("GET", &path.replace("after=0", "after=4"), b"")
        .await;
    assert!(tail.starts_with(b"not json\n{"));
    assert_eq!(headers["pv-next"], "5");
}

/// `spec/protocol.md §10.2`: a range that does not continue the log is refused whole
/// and writes nothing — not even the lines before the bad one. The answer says where
/// the log actually stands, so the sender can ask again from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_push_refuses_invalid_ranges_atomically_over_the_channel() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    b.append("one", "synthetic");
    b.append("two", "synthetic");
    let bytes = b.bytes(&b.id());
    let mut client = a.node_connection(&b).await;
    let path = format!("/api/v1/sync/push?app={}&dev={}", common::APP, b.id());
    let wrong = String::from_utf8(bytes.clone())
        .unwrap()
        .replace("\"seq\":2", "\"seq\":3");
    let (status, _, body) = client.request("POST", &path, wrong.as_bytes()).await;
    assert_eq!(status, 409);
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["seq"], 3);
    assert_eq!(error["head"], 0);
    assert!(
        !a.root
            .path()
            .join(format!("data/{}/log/{}.jsonl", common::APP, b.id()))
            .exists()
    );
    assert_eq!(client.request("POST", &path, &bytes).await.0, 200);
    assert_eq!(a.bytes(&b.id()), bytes);
    assert_eq!(
        client
            .request_type("POST", &path, b"", "application/json")
            .await
            .0,
        415
    );
    for path in [
        "/api/v1/sync/pull?app=sync-test&dev=../x&after=0",
        "/api/v1/sync/pull?app=_lint&dev=aaaaaaaa&after=0",
        "/api/v1/sync/pull?app=sync-test&dev=aaaaaaaa",
        "/api/v1/sync/pull?app=sync-test&dev=aaaaaaaa&after=-1",
        "/api/v1/sync/heads?app=hello&app=other",
    ] {
        assert_eq!(client.request("GET", path, b"").await.0, 400, "{path}");
    }
    assert_eq!(
        client
            .request("GET", "/api/v1/sync/heads?app=absent", b"")
            .await
            .2,
        b"{}"
    );
    let own = format!("/api/v1/sync/push?app={}&dev={}", common::APP, a.id());
    assert_eq!(client.request("POST", &own, b"").await.0, 403);
    assert_eq!(
        client
            .request("POST", "/api/v1/sync/push?app=_lint&dev=aaaaaaaa", b"")
            .await
            .0,
        400
    );
    {
        let mut node = a.handler.node().lock().unwrap();
        node.sys_log_mut()
            .put(
                "sys_setting",
                "api.max_body",
                &serde_json::json!({"value":"512"}),
            )
            .unwrap();
        node.refresh().unwrap();
    }
    assert_eq!(client.request("POST", &path, &[b' '; 513]).await.0, 413);
}

/// `spec/protocol.md §4.1`, `§10.2`: every line of a batch a crash left short carries a
/// sequence and counts in what a node advertises, so those lines cross at once. A line
/// that is not an envelope has no sequence to travel on and waits for the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_spec_10_2_short_tail_heads_and_filler_converge_by_sequence() {
    let a = common::Fixture::new().await;
    let b = common::Fixture::new().await;
    b.join(&a).await;
    a.append("one", "synthetic");
    let id = a.id();
    let file = a
        .root
        .path()
        .join(format!("data/{}/log/{id}.jsonl", common::APP));
    let mut bytes = a.bytes(&id);
    let ts = privatium_core::log::now();
    for seq in [2, 3] {
        let mut line = serde_json::json!({
            "seq": seq, "lam": seq, "dev": id, "app": common::APP, "ts": ts,
            "op": "put", "tbl": "item", "id": format!("short-{seq}"),
            "d": {"value": "short"}
        });
        if seq == 2 {
            line["batch"] = serde_json::json!(3);
        }
        bytes.extend_from_slice(format!("{line}\n").as_bytes());
    }
    fs::write(&file, &bytes).unwrap();
    a.handler
        .node()
        .lock()
        .unwrap()
        .refresh_app(common::APP)
        .unwrap();
    assert!(b.pass().await.peers[0].completed);
    assert_eq!(a.bytes(&id), b.bytes(&id));
    assert_eq!(a.rows(), b.rows());
    assert_eq!(a.rows().len(), 1);
    let mut client = a.node_connection(&b).await;
    let (_, _, body) = client
        .request("GET", "/api/v1/sync/heads?app=sync-test", b"")
        .await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()[&id],
        3
    );
    bytes.extend_from_slice(b"not json\n");
    fs::write(&file, &bytes).unwrap();
    assert!(b.pass().await.peers[0].completed);
    assert!(!b.bytes(&id).ends_with(b"not json\n"));
    assert_eq!(a.rows(), b.rows());
    a.append("next", "after corruption");
    assert!(b.pass().await.peers[0].completed);
    assert_eq!(a.bytes(&id), b.bytes(&id));
    assert_eq!(a.rows(), b.rows());
}

/// `spec/protocol.md §10.1`: the three reference apps on two nodes of one cluster. Hello's
/// profile, an animal taught in `animals` and a stroke drawn in `sketch` are written
/// through each app's own routes on the desktop and read through the same routes on the
/// laptop after one pass; a stroke drawn on the laptop goes back the other way in the next. Every log
/// of the three apps then holds the same bytes on both machines.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_reference_apps_converge_across_two_nodes() {
    let desktop = common::Fixture::with_reference_apps().await;
    let laptop = common::Fixture::with_reference_apps().await;
    laptop.join(&desktop).await;

    let named = owner_request(
        &desktop,
        owner_post(&desktop, "/a/hello/name", "display_name=Ada"),
    )
    .await;
    assert_eq!(named.0, 303, "{}", named.1);
    let answered = owner_request(
        &desktop,
        owner_post(&desktop, "/a/animals/answer", "choice=yes"),
    )
    .await;
    assert_eq!(answered.0, 303, "{}", answered.1);
    let taught = owner_request(
        &desktop,
        owner_post(
            &desktop,
            "/a/animals/teach",
            "animal=wombat&question=Does+it+dig%3F&answer=yes",
        ),
    )
    .await;
    assert_eq!(taught.0, 303, "{}", taught.1);
    let drawn = draw(&desktop).await;

    assert!(laptop.pass().await.peers.iter().any(|p| p.completed));

    let greeting = owner_request(&laptop, owner_get("/a/hello/", false)).await;
    assert!(greeting.1.contains("Ada"), "{}", greeting.1);
    let knowledge = owner_request(&laptop, owner_get("/a/animals/knowledge", false)).await;
    assert!(knowledge.1.contains("wombat"), "{}", knowledge.1);
    let history = owner_request(&laptop, owner_get("/a/animals/knowledge/history", true)).await;
    let first = history
        .1
        .find("<li>")
        .map(|at| &history.1[at..])
        .unwrap_or_default();
    assert!(first.starts_with("<li>Does it dig?</li>"), "{}", history.1);
    assert!(strokes(&laptop).await.contains(&drawn));

    // A pass sends as well as receives, so the laptop's next pass carries its stroke back;
    // the desktop never learned an address to dial the laptop at.
    let back = draw(&laptop).await;
    assert!(laptop.pass().await.peers.iter().any(|p| p.completed));
    let on_desktop = strokes(&desktop).await;
    assert!(on_desktop.contains(&drawn) && on_desktop.contains(&back));

    for app in ["hello", "animals", "sketch"] {
        for dev in [desktop.id(), laptop.id()] {
            // A node may hold an empty log of its own for an app it never wrote to; no
            // file and an empty one both mean no lines.
            let file = |f: &common::Fixture| {
                fs::read(
                    f.root
                        .path()
                        .join("data")
                        .join(app)
                        .join("log")
                        .join(format!("{dev}.jsonl")),
                )
                .unwrap_or_default()
            };
            assert_eq!(file(&desktop), file(&laptop), "{app} log of {dev}");
        }
    }
}

/// A form POST through `handle` with the mount's token, as the owner's own browser sends it.
fn owner_post(f: &common::Fixture, path: &str, fields: &str) -> privatium_core::Request {
    let mount = format!(
        "/a/{}/",
        path.trim_start_matches("/a/").split('/').next().unwrap()
    );
    let token = f.handler.csrf().token(&mount);
    axum::http::Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(privatium_core::Body::from(format!(
            "{fields}&_csrf={token}"
        )))
        .unwrap()
}

/// A GET through `handle`; `htmx` marks it as a fragment request.
fn owner_get(path: &str, htmx: bool) -> privatium_core::Request {
    let mut builder = axum::http::Request::builder().uri(path);
    if htmx {
        builder = builder.header("hx-request", "true");
    }
    builder.body(privatium_core::Body::empty()).unwrap()
}

/// Send `request` with the owner's own standing (`spec/protocol.md §8.4`): status and body.
async fn owner_request(f: &common::Fixture, request: privatium_core::Request) -> (u16, String) {
    let response = f.handler.handle(request).await;
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Draw one synthetic stroke through sketch's data API, as its page does; returns its ID.
async fn draw(f: &common::Fixture) -> String {
    let id = privatium_core::new_ulid();
    let events = serde_json::json!({ "events": [{
        "op": "put", "tbl": "stroke", "id": id,
        "d": { "points": [[10, 10], [40, 90]], "color": "#00274C", "width": 3 }
    }] });
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/a/sketch/api/events")
        .header("content-type", "application/json")
        .body(privatium_core::Body::from(events.to_string()))
        .unwrap();
    let (status, body) = owner_request(f, request).await;
    assert_eq!(status, 200, "{body}");
    id
}

/// The stroke IDs sketch's page would read back from `/api/events`.
async fn strokes(f: &common::Fixture) -> Vec<String> {
    let (status, body) =
        owner_request(f, owner_get("/a/sketch/api/events?tbl=stroke", false)).await;
    assert_eq!(status, 200, "{body}");
    body.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|event| event["id"].as_str().map(str::to_owned))
        .collect()
}

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_privatium");

/// A node run in the background with its output captured, killed on drop.
struct Running {
    child: Child,
    port: u16,
    dir: String,
    /// What the node wrote to its standard error, each line with the milliseconds since
    /// the node started, shown when the test fails.
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let text = self
                .stderr
                .lock()
                .map(|text| text.clone())
                .unwrap_or_default();
            eprintln!("--- standard error of the node in {} ---\n{text}", self.dir);
        }
    }
}

impl Running {
    /// Start a node over `root` on a port `config.toml` names, so `privatium pair` and
    /// the node agree on it, with discovery off.
    fn start(root: &tempfile::TempDir, name: &str) -> Self {
        let port = free_port();
        let dir = root.path().join(name).to_string_lossy().into_owned();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            Path::new(&dir).join("config.toml"),
            format!("[node]\nport = {port}\n"),
        )
        .unwrap();
        let mut child = Command::new(BIN)
            .args(["--data-dir", &dir, "--no-discovery"])
            .env("PRIVATIUM_TEST_NO_CHECKOUT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let started = Instant::now();
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).unwrap();
            assert_ne!(read, 0, "the node exited before announcing");
            if line.contains("privatium: listening on http://") {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "no announce line"
            );
        }
        std::thread::spawn(move || {
            let mut sink = String::new();
            let _ = reader.read_to_string(&mut sink);
        });
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        {
            let pipe = child.stderr.take().unwrap();
            let stderr = std::sync::Arc::clone(&stderr);
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let at = started.elapsed().as_millis();
                    if let Ok(mut text) = stderr.lock() {
                        text.push_str(&format!("[{at:>6} ms] {line}\n"));
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(200));
        Self {
            child,
            port,
            dir,
            stderr,
        }
    }

    fn id(&self) -> String {
        let (status, body) = http(self.port, "GET", "/api/v1/health", "");
        assert_eq!(status, 200, "{body}");
        let health: serde_json::Value = serde_json::from_str(&body).unwrap();
        health["id"].as_str().unwrap().to_owned()
    }

    fn cluster_pub(&self) -> Vec<u8> {
        fs::read(Path::new(&self.dir).join("identity/cluster.pub")).unwrap()
    }

    fn identity_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(Path::new(&self.dir).join("identity"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    fs::read(&path).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    /// The URL another node dials.
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Run `pair --node` against this node in the background, and the words of the
    /// window it opened once it is open.
    fn open_node_window(&self) -> (Child, Vec<String>) {
        let pair = Command::new(BIN)
            .args(["--data-dir", &self.dir, "pair", "--node", "--timeout", "60"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let words = loop {
            let (status, body) = http(self.port, "GET", "/api/v1/pair", "");
            assert_eq!(status, 200);
            // A window a browser consumed earlier is still reported until it is
            // retired; the one `pair --node` opened is for a node and not consumed.
            let window: serde_json::Value = serde_json::from_str(&body).unwrap();
            if window["node"] == true && window.get("consumed_by").is_none() {
                break window["words"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|w| w.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>();
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "pair --node never opened a window"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        (pair, words)
    }

    /// Run `pair --join <url>` on this node with `code` on standard input; exit code,
    /// stdout, stderr.
    fn join(&self, url: &str, code: &str) -> (Option<i32>, String, String) {
        let mut join = Command::new(BIN)
            .args(["--data-dir", &self.dir, "pair", "--join", url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        join.stdin
            .take()
            .unwrap()
            .write_all(format!("{code}\n").as_bytes())
            .unwrap();
        let output = join.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One HTTP/1.1 exchange with a node on loopback, by hand.
fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAccept: text/html\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (
        status,
        String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
    )
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next message on `socket`, waiting at most 10 s. `step` names the message in a
/// failure.
async fn next(socket: &mut Ws, step: &str) -> tokio_tungstenite::tungstenite::Message {
    use futures_util::StreamExt as _;
    tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .unwrap_or_else(|_| panic!("no {step} within 10 s"))
        .unwrap_or_else(|| panic!("the socket closed before the {step}"))
        .unwrap()
}

/// Pair a synthetic browser with the node on `port` over a real `/ws/pair` socket, so
/// the node has paired something and is no longer disposable.
fn pair_a_browser(port: u16) -> String {
    use futures_util::SinkExt as _;
    use privatium_core::pair::{Code, handshake::Client};
    use tokio_tungstenite::tungstenite::Message;
    let (status, body) = http(port, "POST", "/api/v1/pair", "{\"ttl\":60}");
    assert_eq!(status, 200, "{body}");
    let window: serde_json::Value = serde_json::from_str(&body).unwrap();
    let words: Vec<&str> = window["words"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    let code = Code::parse(&words.join(" ")).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws/pair"))
                .await
                .unwrap();
        let hello = next(&mut socket, "hello").await.into_text().unwrap();
        let (mut client, start) = Client::start(&hello, code, "browser").unwrap();
        socket.send(Message::Text(start.into())).await.unwrap();
        let reply = next(&mut socket, "reply").await.into_text().unwrap();
        let confirm = client.reply(&reply).unwrap();
        socket.send(Message::Text(confirm.into())).await.unwrap();
        let sealed = next(&mut socket, "sealed message").await.into_data();
        let (paired, finish) = client
            .finish(
                &sealed,
                Some("Synthetic phone"),
                None,
                jiff::Timestamp::now(),
            )
            .unwrap();
        socket.send(Message::Binary(finish.into())).await.unwrap();
        let _ = next(&mut socket, "last message").await;
        paired.device
    })
}

/// `spec/cli.md §8`, `spec/protocol.md §2.3.1` — `pair --node` on the established node,
/// the code on the other's standard input: the fresh node joins, both commands exit 0
/// naming the cluster and the peer, the fresh node's `identity/` carries the cluster,
/// and the devices page on the established node lists it.
#[test]
fn test_spec_cli_8_pair_join_admits_this_node() {
    let root = tempfile::tempdir().unwrap();
    let a = Running::start(&root, "a");
    let b = Running::start(&root, "b");
    pair_a_browser(a.port);
    assert_ne!(a.cluster_pub(), b.cluster_pub());
    let (pair, words) = a.open_node_window();
    let (code, out, err) = b.join(&a.url(), &words.join(" "));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(
        out.contains("this space joined cluster") && out.contains(&a.id()),
        "{out}"
    );
    let output = pair.wait_with_output().unwrap();
    let pair_out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{pair_out}");
    assert!(pair_out.contains("privatium pair --join"), "{pair_out}");
    assert!(
        pair_out.contains(&format!("admitted space {}", b.id())),
        "{pair_out}"
    );
    assert_eq!(b.cluster_pub(), a.cluster_pub());
    let (status, page) = http(a.port, "GET", "/settings/devices", "");
    assert_eq!(status, 200);
    assert!(page.contains(&b.id()), "{page}");
    let (_, page) = http(b.port, "GET", "/settings", "");
    assert!(page.contains("Cluster ID"), "{page}");
}

/// `§2.3.1`, Phase 3b's direction — the fresh node opens the window and the established
/// node dials it: the dialed node joins the dialer's cluster.
#[test]
fn test_spec_cli_8_pair_join_from_the_established_node_admits_the_dialed_one() {
    let root = tempfile::tempdir().unwrap();
    let established = Running::start(&root, "home");
    let fresh = Running::start(&root, "vps");
    pair_a_browser(established.port);
    let before = established.cluster_pub();
    let (pair, words) = fresh.open_node_window();
    let (code, out, err) = established.join(&fresh.url(), &words.join(" "));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(
        out.contains("admitted space") && out.contains(&fresh.id()),
        "{out}"
    );
    let output = pair.wait_with_output().unwrap();
    let pair_out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{pair_out}");
    // The window's own node is the one that joined, and the command says so.
    assert!(
        pair_out.contains(&format!(
            "this space joined the cluster of space {}",
            established.id()
        )),
        "{pair_out}"
    );
    assert!(!pair_out.contains("admitted space"), "{pair_out}");
    assert_eq!(
        established.cluster_pub(),
        before,
        "the established node kept its cluster"
    );
    assert_eq!(fresh.cluster_pub(), before, "the dialed node joined it");
    let (_, page) = http(established.port, "GET", "/settings/devices", "");
    assert!(page.contains(&fresh.id()), "{page}");
}

/// `spec/cli.md §8`, `spec/protocol.md §9.2` — a node that sends its sealed message and
/// then goes away has consumed the window and was not admitted: `pair --node` says the
/// admission did not finish and what to do next, exits 1, and names no success.
#[test]
fn test_spec_cli_8_pair_node_reports_an_admission_that_did_not_finish() {
    use futures_util::SinkExt as _;
    use privatium_core::pair::Code;
    use tokio_tungstenite::tungstenite::Message;
    let root = tempfile::tempdir().unwrap();
    let a = Running::start(&root, "a");
    pair_a_browser(a.port);
    let (pair, words) = a.open_node_window();
    let code = Code::parse(&words.join(" ")).unwrap();
    let joiner_root = tempfile::tempdir().unwrap();
    let mut joiner = privatium_core::Node::open(joiner_root.path()).unwrap();
    let joiner_id = joiner.id().as_str().to_owned();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/ws/pair", a.port))
                .await
                .unwrap();
        let hello = next(&mut socket, "hello").await.into_text().unwrap();
        let now = jiff::Timestamp::now();
        let (mut joining, start) = joiner.join_start_at(&a.url(), code, &hello, now).unwrap();
        socket.send(Message::Text(start.into())).await.unwrap();
        let reply = next(&mut socket, "reply").await.into_text().unwrap();
        let confirm = joining.reply(&reply).unwrap();
        socket.send(Message::Text(confirm.into())).await.unwrap();
        let sealed = next(&mut socket, "sealed message").await.into_data();
        let (_decided, finish) = joining.finish(&sealed, jiff::Timestamp::now()).unwrap();
        socket.send(Message::Binary(finish.into())).await.unwrap();
        // The node answers with `admit`; this side leaves without sending `joined`.
        let _ = next(&mut socket, "admit").await;
        drop(socket);
    });
    let output = pair.wait_with_output().unwrap();
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(output.status.code(), Some(1), "{out}\n{err}");
    assert!(!out.contains("admitted space"), "{out}");
    assert!(err.contains("did not finish"), "{err}");
    assert!(err.contains(&joiner_id), "{err}");
    assert!(
        err.contains("Run this command again"),
        "the next step: {err}"
    );
    let (_, page) = http(a.port, "GET", "/settings/devices", "");
    assert!(!page.contains(&joiner_id), "nothing was admitted: {page}");
}

/// `§8` — a wrong code exits 1 by name and leaves this node's identity untouched; the
/// window on the other node stays open for another try.
#[test]
fn test_spec_cli_8_pair_join_with_a_wrong_code_exits_1_without_writing_identity() {
    let root = tempfile::tempdir().unwrap();
    let a = Running::start(&root, "a");
    let b = Running::start(&root, "b");
    let (pair, words) = a.open_node_window();
    let before = b.identity_files();
    let wrong: Vec<String> = words
        .iter()
        .map(|word| {
            let at = privatium_core::pair::WORDS
                .iter()
                .position(|w| w == word)
                .unwrap();
            privatium_core::pair::WORDS[(at + 1) % privatium_core::pair::WORDS.len()].to_owned()
        })
        .collect();
    let (code, out, err) = b.join(&a.url(), &wrong.join(" "));
    assert_eq!(code, Some(1), "{out}\n{err}");
    assert!(
        err.contains("did not match") || err.contains("refused"),
        "{err}"
    );
    assert_eq!(b.identity_files(), before);
    assert_ne!(a.cluster_pub(), b.cluster_pub());
    let (_, body) = http(a.port, "GET", "/api/v1/pair", "");
    assert_ne!(body.trim(), "null", "the window is still open");
    // Something that is not a code at all is refused before anything is dialed.
    let (code, _, err) = b.join(&a.url(), "not a code");
    assert_eq!(code, Some(1));
    assert!(!err.contains("refused"), "{err}");
    drop(pair);
}

/// `§8` — `--join` with `--node` or `--open` is a usage error, exit 2.
#[test]
fn test_spec_cli_8_pair_node_and_join_together_are_a_usage_error() {
    for args in [
        ["pair", "--node", "--join", "http://127.0.0.1:8420"],
        ["pair", "--open", "--join", "http://127.0.0.1:8420"],
    ] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("--join"), "{err}");
    }
}
