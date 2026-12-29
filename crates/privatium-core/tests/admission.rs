// This file is part of Privatium
// crates/privatium-core/tests/admission.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-28
// Summary: Node admission against spec/protocol.md §2.3–§2.3.4, §6.1 and §7.4.2: two nodes in one
//          process, each in its own data root, the eight messages driven as data through
//          Node::pairing_* on the window's side and Node::join_* on the dialer's, in both
//          directions; disposability, the swap, two clocks that disagree, the expired state,
//          re-admission, renewal at runtime, revocation, the cluster filter, and the
//          first-start question a join settles (spec/app-contract.md §9).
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

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::sys_row;
use privatium_core::discover::Discovered;
use privatium_core::identity::Identity;
use privatium_core::pair::handshake::Client;
use privatium_core::pair::join::JoinStep;
use privatium_core::pair::{Code, Joined, PairError, PairOutcome};
use privatium_core::{AppRoot, Error, Node, Standing, Welcome, sys};
use serde_json::{Value, json};

/// TEST-NET-1 (RFC 5737): never loopback, never a real peer.
fn source(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, last))
}

fn now() -> jiff::Timestamp {
    jiff::Timestamp::now()
}

/// A source address no earlier attempt in this process used, so the two-second rule of
/// `spec/protocol.md §7.5` never refuses a test's second exchange.
fn fresh_source() -> IpAddr {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    IpAddr::V4(Ipv4Addr::new(198, 51, (n >> 8) as u8, n as u8))
}

fn days(n: i64) -> jiff::SignedDuration {
    jiff::SignedDuration::from_secs(n * 86_400)
}

fn open(root: &tempfile::TempDir) -> Node {
    Node::open(root.path()).unwrap()
}

fn code_of(node: &Node) -> Code {
    node.pairing().unwrap().code()
}

/// A synthetic browser row, as pairing would have written it, so a node counts as having
/// paired something (`spec/protocol.md §2.3`).
fn pair_a_browser(node: &mut Node, id: &str) {
    node.sys_log_mut()
        .put(
            sys::DEVICE,
            id,
            &json!({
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

/// Back-date a node's certificate so that it expired `days_ago` days before `at`, as a
/// node offline past 180 days holds one; the identity reloads in the expired state.
fn expire_certificate(root: &tempfile::TempDir, at: jiff::Timestamp, days_ago: i64) {
    let node = open(root);
    let cert = node
        .identity()
        .sign_certificate(&node.identity().verifying_key(), at - days(180 + days_ago))
        .unwrap();
    let path = node.paths().identity_dir().join("node.cert");
    drop(node);
    fs::write(path, serde_json::to_vec(&cert).unwrap()).unwrap();
}

/// Record another node of `node`'s cluster, as sync brings its rows: a `sys_device` row
/// of kind node and a `sys_node` row whose certificate is valid until `until`. It is a
/// member whatever `until` is, and this node's own expired certificate then waits for
/// re-admission (`spec/protocol.md §2.3.1`).
fn add_member(node: &mut Node, id: &str, until: jiff::Timestamp) {
    let cluster = cluster_of(node);
    node.sys_log_mut()
        .put(
            sys::DEVICE,
            id,
            &json!({
                "kind": "node",
                "replica": true,
                "ed25519_pub": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "x25519_pub": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "paired_at": "2026-09-06T10:00:00.000Z",
                "paired_via": "lan",
            }),
        )
        .unwrap();
    node.sys_log_mut()
        .put(
            sys::NODE,
            id,
            &json!({
                "cluster_id": cluster,
                "cert_expires_at": privatium_core::log::format_ts(until),
            }),
        )
        .unwrap();
    node.refresh().unwrap();
}

/// The outcome of one exchange, as each side reports it.
#[derive(Debug)]
struct Exchanged {
    /// What the dialer's `join_apply` answered.
    client: Joined,
    /// What the window's side answered: the row written for the dialer, or the adoption.
    node_joined: bool,
    node_readmitted: bool,
}

/// Drive the whole admission as data (`spec/protocol.md §7.4.2`): `node` opened a window
/// for a node and `client` dials it at `url`. Both sides go through the same functions
/// the sockets call, so what the wire would carry is exactly what crosses here.
fn exchange(
    node: &mut Node,
    client: &mut Node,
    url: &str,
    when: jiff::Timestamp,
) -> Result<Exchanged, Error> {
    exchange_at(node, client, url, when, when)
}

/// [`exchange`] with a clock for each side: `node_when` is what the window's side reads
/// from its clock, `client_when` what the dialer reads from its own.
fn exchange_at(
    node: &mut Node,
    client: &mut Node,
    url: &str,
    node_when: jiff::Timestamp,
    client_when: jiff::Timestamp,
) -> Result<Exchanged, Error> {
    let hello = node.pairing_hello(node_when);
    let code = code_of(node);
    let (mut joining, start) = client.join_start_at(url, code, &hello, client_when)?;
    let (attempt, reply) = node.pairing_begin(fresh_source(), node_when, &start)?;
    let confirm = joining.reply(&reply)?;
    let (sealed, node_sealed) = node.pairing_confirm(attempt, &confirm, node_when)?;
    let (decided, client_sealed) = joining.finish(&node_sealed, client_when)?;
    let outcome = node.pairing_finish(sealed, &client_sealed, node_when)?;
    let step = decided.next(client_when)?;
    match (outcome, step) {
        (PairOutcome::Admit(admission), JoinStep::AwaitAdmit(mut awaiting)) => {
            let (pending, admit) = node.pairing_admit(admission, node_when)?;
            let applied = awaiting.verify(&admit, client_when)?;
            let joined = client.join_apply_at(applied, client_when)?;
            let message = awaiting.joined()?;
            let paired = node.pairing_admitted(pending, &message, node_when)?;
            assert_eq!(paired.device, client.id().as_str());
            Ok(Exchanged {
                client: joined,
                node_joined: false,
                node_readmitted: false,
            })
        }
        (PairOutcome::Join(admission), JoinStep::SendAdmit { bytes, pending }) => {
            let (node_side, message) = node.pairing_adopt(admission, &bytes, node_when)?;
            let applied = pending.admitted(&message)?;
            let joined = client.join_apply_at(applied, client_when)?;
            Ok(Exchanged {
                client: joined,
                node_joined: node_side.joined,
                node_readmitted: node_side.readmitted,
            })
        }
        (outcome, _) => panic!("the two sides disagree on the direction: {outcome:?}"),
    }
}

/// Open a window for a node on `node` and run the exchange from `client`.
fn admit(node: &mut Node, client: &mut Node, when: jiff::Timestamp) -> Result<Exchanged, Error> {
    node.pair_node_at(Duration::from_secs(120), when)?;
    exchange(node, client, "http://192.0.2.1:8420", when)
}

/// Every `sys_audit` row of one kind, after `_sys` is rematerialized from the log.
fn audit_rows(node: &mut Node, kind: &str) -> Vec<Value> {
    node.refresh().unwrap();
    common::audit_rows(node, kind)
}

fn cluster_of(node: &Node) -> String {
    node.identity().cluster_id().as_str().to_owned()
}

fn cluster_key(root: &tempfile::TempDir) -> Vec<u8> {
    fs::read(root.path().join("identity/cluster.key")).unwrap()
}

/// Every file under `path` is free of every secret.
fn check_absent(path: &Path, secrets: &[Vec<u8>]) {
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_absent(&path, secrets);
        } else if path.file_name().is_some_and(|name| name == "lock") {
            // `local/lock` is held by the node itself (spec/protocol.md §3.1).
            continue;
        } else {
            let bytes = fs::read(&path).unwrap();
            for secret in secrets {
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret),
                    "{} holds a cluster secret",
                    path.display()
                );
            }
        }
    }
}

fn device_columns(row: &Value) -> Vec<(&str, Value)> {
    [
        "kind",
        "replica",
        "ed25519_pub",
        "x25519_pub",
        "paired_at",
        "paired_via",
        "label",
        "user_agent",
    ]
    .into_iter()
    .map(|key| (key, row.get(key).cloned().unwrap_or(Value::Null)))
    .collect()
}

// ---------------------------------------------------------------------------------------
// §2.3.1 — admission in either direction
// ---------------------------------------------------------------------------------------

/// `spec/protocol.md §2.3.1`, `§7.4.2` — a fresh node dials an established one's window:
/// it receives the cluster key and a certificate for its own key, adopts the cluster,
/// the admitter writes its row and `node.admitted`, and the joiner remembers the
/// admitter as a peer hint.
#[test]
fn test_spec_2_3_1_a_node_is_admitted_by_pairing_and_receives_the_cluster_key_and_a_certificate() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    a.set_display_name("Desk").unwrap();
    let founded_by_b = cluster_of(&b);
    assert_ne!(cluster_of(&a), founded_by_b);

    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined, "the fresh node joined");
    assert!(!outcome.client.readmitted);
    assert_eq!(outcome.client.cluster_id, cluster_of(&a));
    assert_eq!(outcome.client.peer, a.id().as_str());
    assert_eq!(cluster_of(&b), cluster_of(&a));
    assert_eq!(cluster_key(&root_b), cluster_key(&root_a));
    assert_eq!(b.identity().certificate().cluster_id, cluster_of(&a));
    assert_eq!(b.identity().certificate().node_id, b.id().as_str());
    assert_eq!(b.standing(now()).unwrap(), Standing::Member);

    // The admitter's row for the joiner, and the alert.
    let row = sys_row(&a, "sys_device", b.id().as_str()).unwrap();
    assert_eq!(row["kind"], "node");
    assert_eq!(row["replica"], true);
    assert_eq!(row["paired_via"], "lan");
    assert_eq!(row["ed25519_pub"], b.identity().public_key_base64());
    assert_eq!(row["x25519_pub"], b.identity().x25519_public_base64());
    assert!(row.get("user_agent").is_none_or(Value::is_null));
    let admitted = audit_rows(&mut a, "node.admitted");
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0]["severity"], "alert");
    assert_eq!(admitted[0]["subject"], b.id().as_str());
    assert!(
        admitted[0]["detail"]
            .as_str()
            .unwrap()
            .contains("\"readmitted\":false")
    );
    assert_eq!(a.paired_node_count().unwrap(), 1);
    assert!(a.pairing().unwrap().consumed_by() == Some(b.id().as_str()));

    // The joiner: its sys_node amended, its own row re-asserted, the founded cluster's
    // row tombstoned, the hint written, and the admitter's public key held.
    let node_row = sys_row(&b, "sys_node", b.id().as_str()).unwrap();
    assert_eq!(node_row["cluster_id"], cluster_of(&a));
    assert_eq!(
        node_row["cert"],
        b.identity().certificate().to_base64().unwrap()
    );
    assert!(sys_row(&b, "sys_cluster", &founded_by_b).is_none());
    let hints = b.peer_hints();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].id, a.id().as_str());
    assert_eq!(hints[0].x25519_pub, a.identity().x25519_public_base64());
    assert_eq!(hints[0].url.as_deref(), Some("http://192.0.2.1:8420"));
    let state = fs::read_to_string(root_b.path().join("local/state.jsonl")).unwrap();
    assert!(state.contains("\"peers\""), "{state}");
    // The window is consumed as for any kind; a second dial finds it closed.
    assert!(!a.pairing_open(now()));
}

/// `§2.3.1` — the established node admits the disposable one whichever dialed: the
/// fresh node dialing the established one, and the established one dialing the fresh
/// one, end the same way, with `admit` from the established side both times.
#[test]
fn test_spec_2_3_1_the_established_node_admits_the_disposable_one_whichever_dialed() {
    // The fresh node dials.
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined);
    assert!(!outcome.node_joined);
    assert_eq!(cluster_of(&b), cluster_of(&a));
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_some());
    assert_eq!(audit_rows(&mut a, "node.admitted").len(), 1);
    assert_eq!(audit_rows(&mut b, "node.admitted").len(), 0);

    // The established node dials the fresh one's window — the always-on case.
    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut established = open(&root_c);
    let mut fresh = open(&root_d);
    pair_a_browser(&mut established, "b3nn8t2q");
    let before = cluster_of(&established);
    let outcome = admit(&mut fresh, &mut established, now()).unwrap();
    assert!(!outcome.client.joined, "the dialer admitted");
    assert!(outcome.node_joined, "the window's node joined");
    assert_eq!(outcome.client.cluster_id, before);
    assert_eq!(cluster_of(&fresh), before);
    assert_eq!(cluster_key(&root_d), cluster_key(&root_c));
    // The admitter — the dialer this time — wrote the row and the alert; the joiner
    // remembered the admitter, without a URL since it was dialed.
    let row = sys_row(&established, "sys_device", fresh.id().as_str()).unwrap();
    assert_eq!(row["kind"], "node");
    assert_eq!(row["replica"], true);
    assert_eq!(audit_rows(&mut established, "node.admitted").len(), 1);
    assert_eq!(established.paired_node_count().unwrap(), 1);
    let hints = fresh.peer_hints();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].id, established.id().as_str());
    assert!(hints[0].url.is_none());
}

/// `spec/app-contract.md §9` — a node that joins another's cluster is not asked the
/// first-start question again, even after a restart, and an answer sent anyway loads no
/// seed: the owner's records arrive from the cluster, and example records written here
/// would be synced into them.
#[test]
fn test_spec_app_contract_9_joining_a_cluster_settles_the_first_start_question() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    common::write_lua_app(
        &b.paths().apps_dir(),
        "seeded",
        &[
            ("schema.sql", common::HELLO_DDL),
            (
                "sample/seed.jsonl",
                "{\"op\":\"put\",\"tbl\":\"profile\",\"id\":\"a\",\"d\":{\"display_name\":\"Ada\"}}\n",
            ),
        ],
    );
    b.load_apps(&[AppRoot::local(b.paths().apps_dir())])
        .unwrap();
    assert!(a.welcome_pending() && b.welcome_pending());

    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined);
    assert!(!b.welcome_pending(), "the node that joined is not asked");
    assert!(a.welcome_pending(), "the node it joined still is");
    let welcomed = b.answer_welcome(Welcome::FirstComputer).unwrap();
    assert!(!welcomed.answered);
    assert!(welcomed.seeded.is_empty());
    assert!(b.live_records("seeded").unwrap().is_empty());

    drop(b);
    assert!(!open(&root_b).welcome_pending(), "nor after a restart");
}

/// `§2.3.1` — two fresh nodes: the dialer joins the node whose owner opened the window.
/// Two established nodes are refused with 4403 naming rotation, one audited failure,
/// and neither identity changes.
#[test]
fn test_spec_2_3_1_two_fresh_nodes_join_toward_the_window_and_two_established_ones_are_refused() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    assert!(a.is_disposable().unwrap() && b.is_disposable().unwrap());
    let window_cluster = cluster_of(&a);
    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined);
    assert_eq!(cluster_of(&b), window_cluster);
    assert_eq!(cluster_of(&a), window_cluster);

    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut c = open(&root_c);
    let mut d = open(&root_d);
    pair_a_browser(&mut c, "b3nn8t2q");
    pair_a_browser(&mut d, "c4mm9t3r");
    let (before_c, before_d) = (cluster_of(&c), cluster_of(&d));
    let refused = admit(&mut c, &mut d, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::TwoClusters)),
        "{refused}"
    );
    assert_eq!(PairError::TwoClusters.close_code(), 4403);
    assert!(refused.to_string().contains("§2.3.5"));
    assert_eq!(cluster_of(&c), before_c);
    assert_eq!(cluster_of(&d), before_d);
    assert!(sys_row(&c, "sys_device", d.id().as_str()).is_none());
    let failed = audit_rows(&mut c, "pair.failed");
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]["detail"]
            .as_str()
            .unwrap()
            .contains("both nodes already belong")
    );
    assert!(audit_rows(&mut c, "node.admitted").is_empty());
}

/// `§7.4.2` — `admit` is sealed only after the joiner's signature verified: a missing
/// signature, one by another key and one over other bytes are each 4403, one audited
/// failure, and nothing sealed after them — on the node's side for the client's
/// message, and on the client's side for the node's.
#[test]
fn test_spec_2_3_1_admit_is_sent_only_after_the_joiners_signature_verifies() {
    use ed25519_dalek::Signer as _;
    use privatium_core::pair::handshake::verify_signature;

    // End to end: a client that declares the node kind and signs nothing — a browser's
    // client driven with `kind = "node"` — is refused at its sealed message with 4403,
    // one audited failure, nothing sealed after it, and the window still open.
    let root_a = tempfile::tempdir().unwrap();
    let mut a = open(&root_a);
    pair_a_browser(&mut a, "b3nn8t2q");
    a.pair_node_at(Duration::from_secs(120), now()).unwrap();
    let hello = a.pairing_hello(now());
    let (mut client, start) = Client::start(&hello, code_of(&a), "node").unwrap();
    let (attempt, reply) = a.pairing_begin(source(20), now(), &start).unwrap();
    let confirm = client.reply(&reply).unwrap();
    let (sealed, node_sealed) = a.pairing_confirm(attempt, &confirm, now()).unwrap();
    let (_, unsigned) = client.finish(&node_sealed, None, None, now()).unwrap();
    let refused = a.pairing_finish(sealed, &unsigned, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Signature)),
        "{refused}"
    );
    let failed = audit_rows(&mut a, "pair.failed");
    assert_eq!(failed.len(), 1);
    assert!(failed[0]["detail"].as_str().unwrap().contains("signature"));
    assert!(audit_rows(&mut a, "node.admitted").is_empty());
    assert!(
        a.pairing_open(now()),
        "a refused signature leaves the window open"
    );
    assert!(sys_row(&a, "sys_device", client_id(&start)).is_none());

    // The verifier both sides call, over every case: missing, by another key, over
    // other bytes, and a byte flipped.
    let signing = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
    let public = STANDARD.encode(signing.verifying_key().as_bytes());
    let transcript = b"pv/1 pake transcript".to_vec();
    let good = STANDARD.encode(signing.sign(&transcript).to_bytes());
    assert!(verify_signature(&public, &transcript, Some(&good)).is_ok());
    assert_eq!(
        verify_signature(&public, &transcript, None),
        Err(PairError::Signature)
    );
    let other = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
    let by_other = STANDARD.encode(other.sign(&transcript).to_bytes());
    assert_eq!(
        verify_signature(&public, &transcript, Some(&by_other)),
        Err(PairError::Signature)
    );
    assert_eq!(
        verify_signature(&public, b"other bytes", Some(&good)),
        Err(PairError::Signature)
    );
    let mut bad = STANDARD.decode(&good).unwrap();
    bad[9] ^= 1;
    assert_eq!(
        verify_signature(&public, &transcript, Some(&STANDARD.encode(bad))),
        Err(PairError::Signature)
    );
    assert_eq!(
        verify_signature(&public, &transcript, Some("not base64")),
        Err(PairError::Signature)
    );
    assert_eq!(PairError::Signature.close_code(), 4403);
}

/// The `dev` a client start message names.
fn client_id(start: &str) -> &str {
    let value: Value = serde_json::from_str(start).unwrap();
    let id = value["dev"].as_str().unwrap();
    // The ID is eight characters at a fixed place in the text; return a slice of the
    // original so the borrow is of `start`.
    let at = start.find(id).unwrap();
    &start[at..at + id.len()]
}

/// `§2.3` — disposability is judged from this node's own segments: a paired browser
/// makes a node non-disposable; a restored `_sys` full of other devices' rows does not;
/// a re-founded node is disposable again; an empty log is.
#[test]
fn test_spec_2_3_disposability_is_judged_from_this_nodes_own_segments() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    assert!(
        node.is_disposable().unwrap(),
        "a first start paired nothing"
    );
    pair_a_browser(&mut node, "b3nn8t2q");
    assert!(!node.is_disposable().unwrap(), "a paired browser counts");
    let id = node.id().as_str().to_owned();
    drop(node);

    // Rows another device wrote, restored into `data/_sys/log/` under that device's
    // name: pairings of some other node, which count for nothing here.
    let other = tempfile::tempdir().unwrap();
    let mut other_node = open(&other);
    pair_a_browser(&mut other_node, "c4mm9t3r");
    pair_a_browser(&mut other_node, "d5nn0t4s");
    let other_id = other_node.id().as_str().to_owned();
    drop(other_node);
    let fresh = tempfile::tempdir().unwrap();
    let fresh_node = open(&fresh);
    let log_dir = fresh_node.paths().app_log_dir("_sys");
    drop(fresh_node);
    fs::copy(
        other.path().join(format!("data/_sys/log/{other_id}.jsonl")),
        log_dir.join(format!("{other_id}.jsonl")),
    )
    .unwrap();
    let fresh_node = open(&fresh);
    assert!(
        sys_row(&fresh_node, "sys_device", "c4mm9t3r").is_some(),
        "the restored rows are in the cache"
    );
    assert!(
        fresh_node.is_disposable().unwrap(),
        "rows another device wrote count for nothing"
    );
    drop(fresh_node);

    // Re-founding (§2.3.5): delete the cluster files and start again — the node's own
    // `sys_node` event sets a new cluster, and the browser it paired before is behind
    // that boundary.
    for file in ["cluster.key", "cluster.pub", "node.cert"] {
        fs::remove_file(root.path().join("identity").join(file)).unwrap();
    }
    let node = open(&root);
    assert_eq!(node.id().as_str(), id);
    assert!(
        node.is_disposable().unwrap(),
        "a re-founded node is disposable again"
    );
    let mut node = node;
    pair_a_browser(&mut node, "e6pp1t5t");
    assert!(!node.is_disposable().unwrap());
}

/// `§2.3.3` — the cluster key goes to a node and never to a browser: a browser's sealed
/// message carries the public key alone and no `admit` follows it, while a node's
/// exchange carries the seed exactly once, sealed, and it lands in `identity/` alone.
#[test]
fn test_spec_2_3_3_the_cluster_key_goes_to_a_node_and_never_to_a_browser() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let key = cluster_key(&root_a);
    let key_b64 = STANDARD.encode(&key);

    // A browser: the six messages, and what it pins is the public key.
    a.pair_at(Duration::from_secs(120), now()).unwrap();
    let hello = a.pairing_hello(now());
    let (mut client, start) = Client::start(&hello, code_of(&a), "browser").unwrap();
    let (attempt, reply) = a.pairing_begin(source(1), now(), &start).unwrap();
    let confirm = client.reply(&reply).unwrap();
    let (sealed, node_sealed) = a.pairing_confirm(attempt, &confirm, now()).unwrap();
    let (pinned, client_sealed) = client
        .finish(&node_sealed, Some("Phone"), None, now())
        .unwrap();
    assert_eq!(pinned.cluster_pub, a.identity().cluster_public());
    let outcome = a.pairing_finish(sealed, &client_sealed, now()).unwrap();
    assert!(matches!(outcome, PairOutcome::Device(_)));
    for text in [&start, &reply, &confirm] {
        assert!(!text.contains(&key_b64));
    }
    a.close_pairing(now()).unwrap();

    // A node: the seed crosses once, under K_pair, and lands in identity/ alone.
    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined);
    assert_eq!(cluster_key(&root_b), key);
    let secrets = [key.clone(), key_b64.into_bytes()];
    for root in [&root_a, &root_b] {
        check_absent(&root.path().join("data"), &secrets);
        check_absent(&root.path().join("local"), &secrets);
    }
}

/// `§2.3.3` — the Phase 2 walk, again over both nodes' roots after admission: the key
/// is in no event, no snapshot and no backup export; the hint holds no secret; and
/// `Debug` of neither identity prints it.
#[test]
fn test_spec_2_3_3_cluster_private_key_is_absent_from_every_event_snapshot_and_backup() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    a.snapshot("_sys").unwrap();
    b.snapshot("_sys").unwrap();
    let key = cluster_key(&root_a);
    assert_eq!(cluster_key(&root_b), key);
    let secrets = [key.clone(), STANDARD.encode(&key).into_bytes()];
    for (root, node) in [(&root_a, &a), (&root_b, &b)] {
        check_absent(&node.paths().data_dir(), &secrets);
        check_absent(&root.path().join("local"), &secrets);
        let target = tempfile::tempdir().unwrap();
        let paths = privatium_core::Paths::rooted(target.path());
        privatium_core::backup::Plan::build(root.path(), &paths, None)
            .unwrap()
            .apply()
            .unwrap();
        check_absent(target.path(), &secrets);
        let debug = format!("{:?}", node.identity());
        assert!(!debug.contains(&STANDARD.encode(&key)));
        assert!(!debug.contains(&format!("{key:?}")));
    }
}

/// `§2.3.1`, `spec/data-dictionary.md §3.2` — the joiner and the admitter write the same
/// device facts: the two rows materialize to the same columns whichever wins; the
/// joiner's re-assertion outranks its bootstrap row; the folded `lam` is past the
/// admitter's.
#[test]
fn test_spec_2_3_1_the_joiner_and_the_admitter_write_the_same_device_facts() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    b.set_display_name("Laptop").unwrap();
    let admitter_lam_before = a.sys_log().lam();
    admit(&mut a, &mut b, now()).unwrap();

    let by_admitter = sys_row(&a, "sys_device", b.id().as_str()).unwrap();
    let by_joiner = sys_row(&b, "sys_device", b.id().as_str()).unwrap();
    assert_eq!(device_columns(&by_admitter), device_columns(&by_joiner));
    assert_eq!(by_joiner["label"], "Laptop");
    assert_eq!(by_joiner["replica"], true);
    assert!(by_joiner["paired_at"].is_string());

    // The joiner's own log: its re-assertion is later than its bootstrap row and past
    // the admitter's counter at admission.
    let lines: Vec<Value> = fs::read_to_string(b.paths().app_log("_sys", b.id()))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let own_rows: Vec<&Value> = lines
        .iter()
        .filter(|line| line["tbl"] == "sys_device" && line["id"] == b.id().as_str())
        .collect();
    assert!(own_rows.len() >= 2, "bootstrap row and re-assertion");
    let last = own_rows.last().unwrap();
    assert!(last["lam"].as_u64().unwrap() > admitter_lam_before);
    assert_eq!(last["d"]["paired_via"], "lan");
    assert!(b.sys_log().lam() > admitter_lam_before);
}

/// `§2.3.1` — a `joined` that never arrives writes no row and no success on the
/// admitter; the joiner holds the key and, still disposable, joins again against a new
/// window.
#[test]
fn test_spec_2_3_1_a_lost_joined_leaves_no_row_and_the_join_is_retried() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let when = now();
    a.pair_node_at(Duration::from_secs(120), when).unwrap();
    let hello = a.pairing_hello(when);
    let (mut joining, start) = b
        .join_start_at("http://192.0.2.1:8420", code_of(&a), &hello, when)
        .unwrap();
    let (attempt, reply) = a.pairing_begin(source(7), when, &start).unwrap();
    let confirm = joining.reply(&reply).unwrap();
    let (sealed, node_sealed) = a.pairing_confirm(attempt, &confirm, when).unwrap();
    let (decided, client_sealed) = joining.finish(&node_sealed, when).unwrap();
    let PairOutcome::Admit(admission) = a.pairing_finish(sealed, &client_sealed, when).unwrap()
    else {
        panic!("the established node admits");
    };
    let JoinStep::AwaitAdmit(mut awaiting) = decided.next(when).unwrap() else {
        panic!("the fresh node awaits admit");
    };
    let (pending, admit_message) = a.pairing_admit(admission, when).unwrap();
    let applied = awaiting.verify(&admit_message, when).unwrap();
    b.join_apply_at(applied, when).unwrap();
    // The connection is cut here: `joined` is never delivered.
    let refused = a.pairing_admitted(pending, &[0; 32], when).unwrap_err();
    assert!(matches!(refused, Error::Pair(PairError::Format)));
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_none());
    assert!(audit_rows(&mut a, "node.admitted").is_empty());
    assert_eq!(audit_rows(&mut a, "pair.failed").len(), 1);
    assert_eq!(cluster_of(&b), cluster_of(&a), "the joiner holds the key");
    assert!(b.is_disposable().unwrap(), "and is still disposable");
    assert!(
        !a.pairing_open(when),
        "the window was consumed at the sealed message"
    );

    // A second join against a new window succeeds and writes the row.
    let later = when + jiff::SignedDuration::from_secs(5);
    let outcome = admit(&mut a, &mut b, later).unwrap();
    assert!(outcome.client.joined);
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_some());
    assert_eq!(audit_rows(&mut a, "node.admitted").len(), 1);
}

/// The outcome of the window `node` holds and the reason it failed, as `GET
/// /api/v1/pair` reports them (`spec/protocol.md §9.2`).
fn window_outcome(
    node: &mut Node,
    when: jiff::Timestamp,
) -> (Option<&'static str>, Option<&'static str>) {
    let window = node.refresh_pairing(when).unwrap().unwrap();
    (window.outcome, window.failure)
}

/// One side of an admission stopped after both sealed messages: `node` owns the window
/// and has consumed it, and neither `admit` nor `joined` has crossed.
struct Midway {
    admission: privatium_core::pair::Admission,
    node_admits: bool,
    decided: privatium_core::pair::join::JoinExchange,
}

/// Open a window for a node on `node` and run the exchange from `client` up to and
/// including both sealed messages.
fn seal(node: &mut Node, client: &mut Node, when: jiff::Timestamp) -> Midway {
    node.pair_node_at(Duration::from_secs(120), when).unwrap();
    let hello = node.pairing_hello(when);
    let (mut joining, start) = client
        .join_start_at("http://192.0.2.1:8420", code_of(node), &hello, when)
        .unwrap();
    let (attempt, reply) = node.pairing_begin(fresh_source(), when, &start).unwrap();
    let confirm = joining.reply(&reply).unwrap();
    let (sealed, node_sealed) = node.pairing_confirm(attempt, &confirm, when).unwrap();
    let (decided, client_sealed) = joining.finish(&node_sealed, when).unwrap();
    let (admission, node_admits) = match node.pairing_finish(sealed, &client_sealed, when).unwrap()
    {
        PairOutcome::Admit(admission) => (admission, true),
        PairOutcome::Join(admission) => (admission, false),
        PairOutcome::Device(_) => panic!("a node window pairs no device"),
    };
    Midway {
        admission,
        node_admits,
        decided,
    }
}

/// `spec/protocol.md §9.2` — a window for a node is consumed at the client's sealed
/// message and reports `pending` from then until the admission ends: `admitted` once
/// this node wrote the other's row, `joined` once this node adopted the other's
/// cluster. A window nobody has used reports no outcome.
#[test]
fn test_spec_9_2_a_node_window_reports_pending_until_the_admission_ends() {
    // The window's node admits the dialer.
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let when = now();
    a.pair_node_at(Duration::from_secs(120), when).unwrap();
    assert_eq!(window_outcome(&mut a, when), (None, None));
    let sealed = seal(&mut a, &mut b, when);
    assert!(sealed.node_admits);
    assert_eq!(
        a.pairing().unwrap().consumed_by(),
        Some(b.id().as_str()),
        "consumed at the sealed message"
    );
    assert_eq!(window_outcome(&mut a, when), (Some("pending"), None));
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_none());
    let JoinStep::AwaitAdmit(mut awaiting) = sealed.decided.next(when).unwrap() else {
        panic!("the fresh node awaits admit");
    };
    let (pending, admit_message) = a.pairing_admit(sealed.admission, when).unwrap();
    assert_eq!(window_outcome(&mut a, when), (Some("pending"), None));
    let applied = awaiting.verify(&admit_message, when).unwrap();
    b.join_apply_at(applied, when).unwrap();
    let message = awaiting.joined().unwrap();
    a.pairing_admitted(pending, &message, when).unwrap();
    assert_eq!(window_outcome(&mut a, when), (Some("admitted"), None));
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_some());
    let answered = serde_json::to_value(a.refresh_pairing(when).unwrap().unwrap()).unwrap();
    assert_eq!(answered["outcome"], "admitted");
    assert!(answered.get("failure").is_none(), "{answered}");

    // The window's node is the one that joins.
    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut c = open(&root_c);
    let mut d = open(&root_d);
    pair_a_browser(&mut d, "b3nn8t2q");
    let when = now();
    let sealed = seal(&mut c, &mut d, when);
    assert!(!sealed.node_admits);
    assert_eq!(window_outcome(&mut c, when), (Some("pending"), None));
    let JoinStep::SendAdmit { bytes, pending } = sealed.decided.next(when).unwrap() else {
        panic!("the established node sends admit");
    };
    let (_, message) = c.pairing_adopt(sealed.admission, &bytes, when).unwrap();
    assert_eq!(window_outcome(&mut c, when), (Some("joined"), None));
    assert_eq!(cluster_of(&c), cluster_of(&d));
    let applied = pending.admitted(&message).unwrap();
    d.join_apply_at(applied, when).unwrap();
}

/// `spec/protocol.md §9.2` — an admission that does not finish is reported as `failed`
/// with the reason, and never as a success: a `joined` that does not arrive, a peer
/// that leaves after its sealed message, and an `admit` this node cannot verify. A
/// device other than the one that consumed the window changes nothing by leaving, an
/// admission that began in an earlier window does not touch the next one, and a new
/// window starts with no outcome.
#[test]
fn test_spec_9_2_a_failed_admission_is_reported_as_failed_and_never_as_a_success() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let when = now();

    // `joined` never arrives.
    let sealed = seal(&mut a, &mut b, when);
    let (pending, _) = a.pairing_admit(sealed.admission, when).unwrap();
    a.pairing_admitted(pending, &[0; 32], when).unwrap_err();
    let (outcome, failure) = window_outcome(&mut a, when);
    assert_eq!(outcome, Some("failed"));
    assert!(
        failure.is_some_and(|why| why.contains("did not confirm")),
        "{failure:?}"
    );
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_none());
    let answered = serde_json::to_value(a.refresh_pairing(when).unwrap().unwrap()).unwrap();
    assert_eq!(answered["outcome"], "failed");
    assert_eq!(answered["failure"], failure.unwrap());

    // A new window starts with no outcome; the peer leaves after its sealed message.
    let later = when + jiff::SignedDuration::from_secs(5);
    let sealed = seal(&mut a, &mut b, later);
    assert_eq!(window_outcome(&mut a, later), (Some("pending"), None));
    // Another attempt's device leaving is not this admission failing.
    let window = a.pairing().unwrap().id().to_owned();
    a.pairing_abandon("zzzzzzzz", &window, source(9)).unwrap();
    assert_eq!(window_outcome(&mut a, later), (Some("pending"), None));
    a.pairing_abandon(b.id().as_str(), &window, source(9))
        .unwrap();
    let (outcome, failure) = window_outcome(&mut a, later);
    assert_eq!(outcome, Some("failed"));
    assert!(failure.is_some());
    assert!(sys_row(&a, "sys_device", b.id().as_str()).is_none());
    drop(sealed);

    // An admission begun in a window the owner has since replaced fails without a word
    // on the new window.
    let later = later + jiff::SignedDuration::from_secs(5);
    let sealed = seal(&mut a, &mut b, later);
    let (pending, _) = a.pairing_admit(sealed.admission, later).unwrap();
    a.close_pairing(later).unwrap();
    a.pair_node_at(Duration::from_secs(120), later).unwrap();
    a.pairing_admitted(pending, &[0; 32], later).unwrap_err();
    assert_eq!(window_outcome(&mut a, later), (None, None));

    // This node is the one joining, and the `admit` it is sent does not open.
    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut c = open(&root_c);
    let mut d = open(&root_d);
    pair_a_browser(&mut d, "b3nn8t2q");
    let founded_by_c = cluster_of(&c);
    let when = now();
    let sealed = seal(&mut c, &mut d, when);
    c.pairing_adopt(sealed.admission, &[0; 48], when)
        .unwrap_err();
    let (outcome, failure) = window_outcome(&mut c, when);
    assert_eq!(outcome, Some("failed"));
    assert!(
        failure.is_some_and(|why| why.contains("could not verify")),
        "{failure:?}"
    );
    assert_eq!(cluster_of(&c), founded_by_c, "nothing was adopted");
}

/// `spec/data-dictionary.md §3.1b` — a joined node writes no `sys_cluster` row for the
/// cluster it joined and audits no founding; the founder's row is the founder's.
#[test]
fn test_spec_2_3_1_a_joined_node_writes_no_cluster_row_and_audits_no_founding() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    assert_eq!(
        audit_rows(&mut b, "cluster.created").len(),
        1,
        "founding is audited once"
    );
    admit(&mut a, &mut b, now()).unwrap();
    let joined = cluster_of(&a);
    let id_b = b.id().as_str().to_owned();
    drop(b);
    let mut b = open(&root_b);
    assert_eq!(cluster_of(&b), joined);
    assert!(
        sys_row(&b, "sys_cluster", &joined).is_none(),
        "the founder's row arrives by sync, not from the joiner"
    );
    assert_eq!(
        audit_rows(&mut b, "cluster.created").len(),
        1,
        "no second founding"
    );
    let lines = fs::read_to_string(b.paths().app_log("_sys", b.id())).unwrap();
    let cluster_puts = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["tbl"] == "sys_cluster" && line["op"] == "put")
        .count();
    assert_eq!(
        cluster_puts, 1,
        "the founded cluster's row alone, later tombstoned"
    );
    assert_eq!(
        sys_row(&b, "sys_node", &id_b).unwrap()["cluster_id"],
        joined
    );
    // Discovery facts read the cluster ID from identity/ meanwhile.
    assert_eq!(b.discovery_facts().unwrap().cluster, joined);
}

/// `§2.3` — a join interrupted mid-swap completes at the next start: with the three
/// files staged, with one, two and all three already moved into place, the node opens
/// with the joined cluster and never the founded one; an uncommitted staging directory
/// is discarded and the founded cluster kept.
#[test]
fn test_spec_2_3_a_join_interrupted_mid_swap_completes_at_the_next_start() {
    let other = tempfile::tempdir().unwrap();
    let other_identity = other.path().join("identity");
    fs::create_dir_all(&other_identity).unwrap();
    let other_node = Identity::load_or_create_at(&other_identity, now()).unwrap();
    let joined_cluster = other_node.cluster_id().as_str().to_owned();
    let joined_key = fs::read(other_identity.join("cluster.key")).unwrap();
    let joined_pub = fs::read(other_identity.join("cluster.pub")).unwrap();

    for moved in 0..=3usize {
        let root = tempfile::tempdir().unwrap();
        let node = open(&root);
        let founded = cluster_of(&node);
        let cert = other_node
            .sign_certificate(&node.identity().verifying_key(), now())
            .unwrap();
        let id = node.id().as_str().to_owned();
        drop(node);
        let identity = root.path().join("identity");
        let staged = identity.join("adopt");
        fs::create_dir(&staged).unwrap();
        let files: [(&str, Vec<u8>); 3] = [
            ("node.cert", serde_json::to_vec(&cert).unwrap()),
            ("cluster.pub", joined_pub.clone()),
            ("cluster.key", joined_key.clone()),
        ];
        for (n, (name, bytes)) in files.iter().enumerate() {
            // The renames happen in this order; the first `moved` are already done.
            if n < moved {
                fs::write(identity.join(name), bytes).unwrap();
            } else {
                fs::write(staged.join(name), bytes).unwrap();
            }
        }
        let node = open(&root);
        assert_eq!(node.id().as_str(), id);
        assert_eq!(cluster_of(&node), joined_cluster, "moved {moved}");
        assert_ne!(cluster_of(&node), founded);
        assert!(!staged.exists(), "the staging directory is gone");
        assert_eq!(fs::read(identity.join("cluster.key")).unwrap(), joined_key);
        assert!(node.identity().certificate() == &cert);
        assert!(!node.identity().founded());
    }

    // Uncommitted: `adopt.tmp/` is discarded and the founded cluster stays.
    let root = tempfile::tempdir().unwrap();
    let node = open(&root);
    let founded = cluster_of(&node);
    drop(node);
    let staging = root.path().join("identity/adopt.tmp");
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("cluster.key"), &joined_key).unwrap();
    let node = open(&root);
    assert_eq!(cluster_of(&node), founded);
    assert!(!staging.exists());
}

// ---------------------------------------------------------------------------------------
// §2.3.2 — two clocks that disagree
// ---------------------------------------------------------------------------------------

/// Replace the certificate of `root`'s node with one issued at `issued` under its own
/// cluster key, as a node whose clock read `issued` when it renewed holds.
fn certificate_issued_at(root: &tempfile::TempDir, issued: jiff::Timestamp) {
    let node = open(root);
    let cert = node
        .identity()
        .sign_certificate(&node.identity().verifying_key(), issued)
        .unwrap();
    let path = node.paths().identity_dir().join("node.cert");
    drop(node);
    fs::write(path, serde_json::to_vec(&cert).unwrap()).unwrap();
}

/// `§2.3.2` — a join succeeds when the admitter's clock is a few seconds ahead of the
/// joiner's. The certificate the admitter issues is dated by its own clock and checked
/// by the joiner's, whichever side dialed; and a window's node that renewed by a clock
/// ahead of the dialer's still starts and is still trusted by the dialer.
#[test]
fn test_spec_2_3_2_a_join_succeeds_when_the_admitters_clock_is_a_few_seconds_ahead() {
    let joiner_clock = now();
    let admitter_clock = joiner_clock + jiff::SignedDuration::from_secs(3);
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    pair_a_browser(&mut a, "b3nn8t2q");

    // The established admitter dials the fresh node's window.
    let mut b = open(&root_b);
    b.pair_node_at(Duration::from_secs(120), joiner_clock)
        .unwrap();
    let outcome = exchange_at(
        &mut b,
        &mut a,
        "http://192.0.2.1:8420",
        joiner_clock,
        admitter_clock,
    )
    .unwrap();
    assert!(outcome.node_joined, "the fresh node joined");
    assert_eq!(cluster_of(&b), cluster_of(&a));
    assert_eq!(
        b.identity().certificate().issued_at,
        privatium_core::log::format_ts(admitter_clock)
    );
    assert_eq!(b.standing(joiner_clock).unwrap(), Standing::Member);

    // The admitter renewed by its clock, opens the window, and a fresh node dials it.
    drop(a);
    certificate_issued_at(&root_a, admitter_clock);
    let mut a = open(&root_a);
    let root_c = tempfile::tempdir().unwrap();
    let mut c = open(&root_c);
    a.pair_node_at(Duration::from_secs(120), admitter_clock)
        .unwrap();
    let outcome = exchange_at(
        &mut a,
        &mut c,
        "http://192.0.2.1:8420",
        admitter_clock,
        joiner_clock,
    )
    .unwrap();
    assert!(outcome.client.joined, "the fresh node joined");
    assert_eq!(cluster_of(&c), cluster_of(&a));
    assert_eq!(c.standing(joiner_clock).unwrap(), Standing::Member);
}

/// `§2.3.2` — clocks more than a day apart refuse the join and say so: the dialer reads
/// the window's certificate as dated two days ahead, refuses it as a clock problem rather
/// than an invalid message, and adopts nothing.
#[test]
fn test_spec_2_3_2_a_join_between_clocks_two_days_apart_is_refused_as_a_clock_problem() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    pair_a_browser(&mut a, "b3nn8t2q");
    let mut b = open(&root_b);
    let founded = cluster_of(&b);
    a.pair_node_at(Duration::from_secs(120), now()).unwrap();
    let refused = exchange_at(
        &mut a,
        &mut b,
        "http://192.0.2.1:8420",
        now(),
        now() - days(2),
    )
    .unwrap_err();
    let message = refused.to_string();
    assert!(message.contains("date and time"), "{message}");
    assert!(!message.contains("invalid"), "{message}");
    assert_eq!(cluster_of(&b), founded);
}

// ---------------------------------------------------------------------------------------
// §2.3.1 — the expired state, re-admission, renewal at runtime
// ---------------------------------------------------------------------------------------

/// `§2.3.1` — an expired node with another member starts for its owner alone: it
/// opens, its standing says expired, `cert.expired` is written once across restarts, it
/// opens no window for devices and advertises `pair = 0`, and it refuses to admit anyone.
#[test]
fn test_spec_2_3_1_an_expired_node_starts_for_its_owner_and_refuses_every_channel() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    add_member(&mut node, "c4mm9t3r", now() + days(100));
    drop(node);
    expire_certificate(&root, now(), 1);
    let mut node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    assert!(node.identity().is_expired(now()));
    let expired = audit_rows(&mut node, "cert.expired");
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0]["severity"], "warn");
    assert_eq!(expired[0]["subject"], node.id().as_str());
    // The owner is served: a query, an append, the settings pages work as before.
    node.open_app("notes", "").unwrap();
    assert!(node.query("notes", "SELECT 1 AS one", &[]).is_ok());
    // No device window; a node window for re-admission, and `pair = 0` regardless.
    let refused = node.pair_at(Duration::from_secs(120), now()).unwrap_err();
    assert!(
        matches!(refused, Error::CertificateExpired { alone: false }),
        "{refused}"
    );
    node.pair_node_at(Duration::from_secs(120), now()).unwrap();
    assert!(node.pairing_open(now()));
    assert!(!node.discovery_facts().unwrap().pair(now()));
    // An expired node never admits: a fresh node dialing it is refused by the rule.
    let fresh_root = tempfile::tempdir().unwrap();
    let mut fresh = open(&fresh_root);
    let refused = exchange(&mut node, &mut fresh, "http://192.0.2.1:8420", now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::NoAdmitter(_))),
        "{refused}"
    );
    assert_ne!(cluster_of(&fresh), cluster_of(&node));
    drop(node);
    // Once, not once per start.
    let mut node = open(&root);
    assert_eq!(audit_rows(&mut node, "cert.expired").len(), 1);
    assert!(!node.identity().certificate().expires_at.is_empty());
}

/// `§2.3.1`, row 30 — an expired node is re-admitted with its own key and no new row,
/// from either side; an unexpired registered key and a revoked one are refused.
#[test]
fn test_spec_2_3_1_an_expired_node_is_readmitted_with_its_own_key_and_no_new_row() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    // B pairs a phone of its own, so it is not disposable — and is still re-admitted.
    pair_a_browser(&mut b, "c4mm9t3r");
    let row_before = sys_row(&a, "sys_device", b.id().as_str()).unwrap();
    let id_b = b.id().as_str().to_owned();
    // A's registry says B's certificate expired: B's own row says so, since that is
    // what B wrote at admission and A holds after sync — here, written as sync would.
    let expired_at = privatium_core::log::format_ts(now() - days(1));
    let mut node_row_b = sys_row(&b, "sys_node", &id_b).unwrap();
    node_row_b["cert_expires_at"] = Value::String(expired_at.clone());
    a.sys_log_mut().put(sys::NODE, &id_b, &node_row_b).unwrap();
    a.refresh().unwrap();
    // B holds A's row after sync too, so A is a member and B waits for it.
    let node_row_a = sys_row(&a, "sys_node", a.id().as_str()).unwrap();
    b.sys_log_mut()
        .put(sys::NODE, a.id().as_str(), &node_row_a)
        .unwrap();
    drop(b);
    expire_certificate(&root_b, now(), 1);
    let mut b = open(&root_b);
    assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
    let cert_before = b.identity().certificate().clone();

    // The expired node dials the member's window.
    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined);
    assert!(outcome.client.readmitted);
    assert_eq!(b.standing(now()).unwrap(), Standing::Member);
    assert_ne!(b.identity().certificate(), &cert_before);
    assert_eq!(cluster_of(&b), cluster_of(&a));
    assert_eq!(
        device_columns(&sys_row(&a, "sys_device", &id_b).unwrap()),
        device_columns(&row_before),
        "no new row: the same facts as before"
    );
    let admitted = audit_rows(&mut a, "node.admitted");
    assert_eq!(admitted.len(), 2);
    assert!(
        admitted[1]["detail"]
            .as_str()
            .unwrap()
            .contains("\"readmitted\":true")
    );
    assert_eq!(
        audit_rows(&mut a, "cert.expired").len(),
        0,
        "the peer's expiry is B's own row"
    );

    // The other way round: the member dials the expired node's window.
    a.sys_log_mut().put(sys::NODE, &id_b, &node_row_b).unwrap();
    a.refresh().unwrap();
    drop(b);
    expire_certificate(&root_b, now(), 1);
    let mut b = open(&root_b);
    assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
    let outcome = admit(&mut b, &mut a, now()).unwrap();
    assert!(!outcome.client.joined, "the member admitted");
    assert!(outcome.node_joined && outcome.node_readmitted);
    assert_eq!(b.standing(now()).unwrap(), Standing::Member);
    assert_eq!(audit_rows(&mut a, "node.admitted").len(), 3);

    // A registered key whose certificate has not expired is refused; so is a revoked
    // one, even when its certificate has expired.
    let mut c = open(&tempfile::tempdir().unwrap());
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::TwoClusters)),
        "two members: {refused}"
    );
    let _ = &mut c;
    a.revoke_node(&id_b, Some("lost"), now()).unwrap();
    a.sys_log_mut().put(sys::NODE, &id_b, &node_row_b).unwrap();
    a.refresh().unwrap();
    drop(b);
    expire_certificate(&root_b, now(), 1);
    let mut b = open(&root_b);
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Revoked)),
        "{refused}"
    );
    assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
}

/// Two nodes, each established in a cluster of its own with one paired browser; the
/// second one's certificate has expired, and its cluster holds another member, so
/// it waits for re-admission rather than renewing alone. Returns both, reopened.
fn an_established_node_and_an_expired_one_of_another_cluster(
    root_a: &tempfile::TempDir,
    root_b: &tempfile::TempDir,
) -> (Node, Node) {
    let mut a = open(root_a);
    pair_a_browser(&mut a, "b3nn8t2q");
    let mut b = open(root_b);
    pair_a_browser(&mut b, "c4mm9t3r");
    add_member(&mut b, "d5pp7t4s", now() + days(100));
    drop(b);
    expire_certificate(root_b, now(), 1);
    let b = open(root_b);
    assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
    assert_ne!(cluster_of(&a), cluster_of(&b));
    (a, b)
}

/// `§2.3.1` — an expired node is re-admitted into its own cluster and no other: an
/// admitter whose registry does not hold its key refuses it with 4403 and one audited
/// failure, whichever side dialed, and neither node changes.
#[test]
fn test_spec_2_3_1_an_expired_node_of_another_cluster_is_refused_whichever_dialed() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, mut b) =
        an_established_node_and_an_expired_one_of_another_cluster(&root_a, &root_b);
    let (cluster_a, cluster_b) = (cluster_of(&a), cluster_of(&b));
    let (key_b, id_b) = (cluster_key(&root_b), b.id().as_str().to_owned());
    let unchanged = |a: &mut Node, b: &mut Node| {
        assert_eq!(cluster_of(a), cluster_a);
        assert_eq!(cluster_of(b), cluster_b);
        assert_eq!(cluster_key(&root_b), key_b);
        assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
        b.refresh().unwrap();
        assert!(sys_row(b, "sys_device", "c4mm9t3r").is_some());
        assert!(
            sys_row(b, "sys_cluster", &cluster_b).is_some(),
            "the cluster the expired node founded keeps its row"
        );
        assert!(sys_row(a, "sys_device", &id_b).is_none());
        assert!(audit_rows(a, "node.admitted").is_empty());
    };

    // The expired node dials the other cluster's window: the node refuses to admit it.
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    let Error::Pair(error @ PairError::NoAdmitter(_)) = &refused else {
        panic!("{refused}");
    };
    assert_eq!(error.close_code(), 4403);
    assert!(refused.to_string().contains("its own cluster"), "{refused}");
    let failed = audit_rows(&mut a, "pair.failed");
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]["detail"]
            .as_str()
            .unwrap()
            .contains("expired node of another cluster")
    );
    unchanged(&mut a, &mut b);

    // The other way round: the established node dials the expired node's window, and
    // refuses before it seals `admit`.
    let refused = admit(&mut b, &mut a, now()).unwrap_err();
    assert!(matches!(refused, Error::Join { .. }), "{refused}");
    assert!(refused.to_string().contains("its own cluster"), "{refused}");
    unchanged(&mut a, &mut b);
}

/// `§2.3.1` — the expired node makes the same check itself: when an admitter of another
/// cluster would admit it, because that cluster's registry still holds a row for its
/// key, it refuses the admission and keeps its key, its cluster and its rows.
#[test]
fn test_spec_2_3_1_an_expired_node_refuses_an_admission_into_another_cluster() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, mut b) =
        an_established_node_and_an_expired_one_of_another_cluster(&root_a, &root_b);
    let (cluster_a, cluster_b) = (cluster_of(&a), cluster_of(&b));
    let (key_b, id_b) = (cluster_key(&root_b), b.id().as_str().to_owned());
    let cert_b = b.identity().certificate().clone();
    // A's registry holds B as a member of A's cluster whose certificate expired, as it
    // would had B belonged to that cluster before it founded its own.
    let mut node_row_b = sys_row(&b, "sys_node", &id_b).unwrap();
    node_row_b["cluster_id"] = Value::String(cluster_a.clone());
    node_row_b["cert_expires_at"] = Value::String(privatium_core::log::format_ts(now() - days(1)));
    a.sys_log_mut().put(sys::NODE, &id_b, &node_row_b).unwrap();
    a.sys_log_mut()
        .put(
            sys::DEVICE,
            &id_b,
            &json!({
                "kind": "node",
                "replica": true,
                "ed25519_pub": b.identity().public_key_base64(),
                "x25519_pub": b.identity().x25519_public_base64(),
                "paired_at": "2026-09-06T10:00:00.000Z",
                "paired_via": "lan",
            }),
        )
        .unwrap();
    a.refresh().unwrap();
    let unchanged = |b: &mut Node| {
        assert_eq!(cluster_of(b), cluster_b);
        assert_eq!(cluster_key(&root_b), key_b);
        assert_eq!(b.identity().certificate(), &cert_b);
        assert_eq!(b.standing(now()).unwrap(), Standing::Expired);
        b.refresh().unwrap();
        assert!(sys_row(b, "sys_device", "c4mm9t3r").is_some());
        assert!(sys_row(b, "sys_cluster", &cluster_b).is_some());
    };

    // The expired node dials: message 5 names a cluster that is not its own, so it
    // refuses before it waits for `admit`.
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    assert!(matches!(refused, Error::Join { .. }), "{refused}");
    assert!(refused.to_string().contains("another cluster"), "{refused}");
    unchanged(&mut b);

    // The expired node is dialed: it refuses the `admit` it is sent, audits the
    // failure, and adopts nothing.
    let refused = admit(&mut b, &mut a, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Admit)),
        "{refused}"
    );
    let failed = audit_rows(&mut b, "pair.failed");
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]["detail"]
            .as_str()
            .unwrap()
            .contains("admission not verified")
    );
    unchanged(&mut b);
    assert!(audit_rows(&mut a, "node.admitted").is_empty());
}

/// `§2.3.1` — the certificate renews at runtime under ninety days and never at expiry
/// while another member is active: a fake clock at 89 days sees no renewal, at 91 days
/// a renewal with the `sys_node` amendment and `cert.renewed`, and past expiry a refusal.
#[test]
fn test_spec_2_3_1_certificate_renews_at_runtime_under_ninety_days_and_never_at_expiry() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    let issued: jiff::Timestamp = node.identity().certificate().issued_at.parse().unwrap();
    let before = node.identity().certificate().clone();
    let renewed_before = audit_rows(&mut node, "cert.renewed").len();
    assert!(!node.renew_certificate_if_due(issued + days(89)).unwrap());
    assert_eq!(node.identity().certificate(), &before);
    assert!(node.renew_certificate_if_due(issued + days(91)).unwrap());
    let after = node.identity().certificate().clone();
    assert_ne!(after, before);
    assert_eq!(
        after.issued_at,
        privatium_core::log::format_ts(issued + days(91))
    );
    assert_eq!(
        sys_row(&node, "sys_node", node.id().as_str()).unwrap()["cert"],
        after.to_base64().unwrap()
    );
    assert_eq!(
        audit_rows(&mut node, "cert.renewed").len(),
        renewed_before + 1
    );
    assert_eq!(
        serde_json::from_slice::<privatium_core::identity::Certificate>(
            &fs::read(node.paths().identity_dir().join("node.cert")).unwrap()
        )
        .unwrap(),
        after
    );
    add_member(&mut node, "c4mm9t3r", issued + days(400));
    let refused = node
        .renew_certificate_if_due(issued + days(91 + 180))
        .unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Certificate(privatium_core::identity::CertificateError::Expired)
        ),
        "{refused}"
    );
    assert_eq!(node.identity().certificate(), &after);
}

/// `§2.3.1` — a node whose `sys_node` table holds no other member renews its own
/// expired certificate, at start and at the daily check, since no member exists that
/// could re-admit it. It is a member again, says so in `cert.renewed`, and is never told
/// it expired. A node that finds itself revoked never renews this way.
#[test]
fn test_spec_2_3_1_an_expired_node_with_no_other_active_member_renews_its_own_certificate() {
    let root = tempfile::tempdir().unwrap();
    let node = open(&root);
    let renewed_before = common::audit_rows(&node, "cert.renewed").len();
    drop(node);

    // At start.
    expire_certificate(&root, now(), 1);
    let mut node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Member);
    assert!(!node.identity().is_expired(now()));
    assert!(node.renewed_alone());
    let cert = node.identity().certificate().clone();
    assert_eq!(
        sys_row(&node, "sys_node", node.id().as_str()).unwrap()["cert_expires_at"],
        cert.expires_at
    );
    assert_eq!(
        serde_json::from_slice::<privatium_core::identity::Certificate>(
            &fs::read(node.paths().identity_dir().join("node.cert")).unwrap()
        )
        .unwrap(),
        cert
    );
    // Replacing node.cert by hand is itself recorded as a renewal at start, so the count
    // is only known to have grown.
    assert!(audit_rows(&mut node, "cert.renewed").len() > renewed_before);
    assert!(audit_rows(&mut node, "cert.expired").is_empty());

    // At the daily check, with a clock past the renewed certificate's expiry. Nodes of
    // another cluster and revoked nodes do not count.
    let issued: jiff::Timestamp = cert.issued_at.parse().unwrap();
    let later = issued + days(181);
    add_member(&mut node, "e6pp1w5t", later + days(30));
    let mut revoked = sys_row(&node, "sys_device", "e6pp1w5t").unwrap();
    revoked["revoked_at"] = Value::String("2026-09-07T00:00:00.000Z".into());
    node.sys_log_mut()
        .put(sys::DEVICE, "e6pp1w5t", &revoked)
        .unwrap();
    add_member(&mut node, "f7qq2x6v", later + days(30));
    node.sys_log_mut()
        .put(
            sys::REVOCATION,
            "f7qq2x6v",
            &json!({ "revoked_at": "2026-09-07T00:00:00.000Z", "revoked_by": "as3nn9tm" }),
        )
        .unwrap();
    node.sys_log_mut()
        .put(
            sys::NODE,
            "g8rr3y7w",
            &json!({
                "cluster_id": "zzzzzzzz",
                "cert_expires_at": privatium_core::log::format_ts(later + days(30)),
            }),
        )
        .unwrap();
    node.refresh().unwrap();
    assert!(node.renew_certificate_if_due(later).unwrap());
    assert!(!node.identity().is_expired(later));
    assert_eq!(
        node.identity().certificate().issued_at,
        privatium_core::log::format_ts(later)
    );

    // A node named in sys_node_revocation is re-initialized, never renewed.
    drop(node);
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    let id = node.id().as_str().to_owned();
    node.sys_log_mut()
        .put(
            sys::REVOCATION,
            &id,
            &json!({ "revoked_at": "2026-09-07T00:00:00.000Z", "revoked_by": "c4mm9t3r" }),
        )
        .unwrap();
    drop(node);
    expire_certificate(&root, now(), 1);
    let mut node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Revoked);
    assert!(node.identity().is_expired(now()));
    assert!(!node.renewed_alone());
    let refused = node.renew_certificate_if_due(now()).unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Certificate(privatium_core::identity::CertificateError::Expired)
        ),
        "{refused}"
    );
}

/// `§2.3.1` — a node with another member still needs re-admission: its expired
/// certificate is not renewed at start or at the daily check, and its standing says
/// expired until a member re-admits it.
#[test]
fn test_spec_2_3_1_an_expired_node_with_another_active_member_still_needs_readmission() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    add_member(&mut node, "c4mm9t3r", now() + days(100));
    drop(node);
    expire_certificate(&root, now(), 1);
    let mut node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    assert!(!node.renewed_alone());
    let before = node.identity().certificate().clone();
    let refused = node.renew_certificate_if_due(now()).unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Certificate(privatium_core::identity::CertificateError::Expired)
        ),
        "{refused}"
    );
    assert_eq!(node.identity().certificate(), &before);
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    assert_eq!(audit_rows(&mut node, "cert.expired").len(), 1);
}

/// `§2.3.1` — another node's row counts as a member whatever expiry it records, since
/// that expiry stopped changing while this node was offline. An expired node whose only
/// peer row records a past expiry still waits for re-admission, at start and at the
/// daily check. Once the owner revokes that node, which an expired node can do, it
/// renews its own certificate at the next daily check or start.
#[test]
fn test_spec_2_3_1_an_expired_node_whose_peer_rows_record_past_expiries_still_waits() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    add_member(&mut node, "c4mm9t3r", now() - days(30));
    drop(node);
    expire_certificate(&root, now(), 10);
    let mut node = open(&root);
    assert!(!node.renewed_alone());
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    assert!(!node.renews_alone().unwrap());
    let refused = node.renew_certificate_if_due(now()).unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Certificate(privatium_core::identity::CertificateError::Expired)
        ),
        "{refused}"
    );

    // The owner revokes the node that is gone for good while this one serves them alone.
    node.revoke_node("c4mm9t3r", None, now()).unwrap();
    assert!(node.renews_alone().unwrap());
    assert!(node.renew_certificate_if_due(now()).unwrap());
    assert_eq!(node.standing(now()).unwrap(), Standing::Member);

    // The same revocation lets a restart renew too.
    drop(node);
    expire_certificate(&root, now(), 10);
    let node = open(&root);
    assert!(node.renewed_alone());
    assert_eq!(node.standing(now()).unwrap(), Standing::Member);
}

/// The refusal an expired node gives its owner names the way back that fits it:
/// re-admission, or revoking the other nodes, while its cluster records another node;
/// a restart, which renews the certificate, when no other node is left.
#[test]
fn the_expired_refusal_gives_the_owner_advice_that_fits_the_node() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    let issued: jiff::Timestamp = node.identity().certificate().issued_at.parse().unwrap();
    let later = issued + days(181);
    let alone = node
        .pair_at(Duration::from_secs(120), later)
        .unwrap_err()
        .to_string();
    assert!(alone.contains("restart Privatium"), "{alone}");
    assert!(!alone.contains("--join"), "{alone}");

    add_member(&mut node, "c4mm9t3r", later + days(30));
    let waiting = node
        .pair_at(Duration::from_secs(120), later)
        .unwrap_err()
        .to_string();
    assert!(waiting.contains("privatium pair --join"), "{waiting}");
    assert!(waiting.contains("revoke"), "{waiting}");
    assert!(!waiting.contains("restart Privatium"), "{waiting}");
}

/// `§2.3.1` — deleting `node.cert` renews nothing: the node puts back the certificate its
/// own `sys_node` row records, so an expired node with another member is still
/// expired after a restart, and an unexpired one keeps the certificate it had.
#[test]
fn test_spec_2_3_1_a_deleted_certificate_is_restored_from_the_record_and_never_renewed() {
    let root = tempfile::tempdir().unwrap();
    let node = open(&root);
    let path = node.paths().identity_dir().join("node.cert");
    let valid = node.identity().certificate().clone();
    drop(node);
    fs::remove_file(&path).unwrap();
    let node = open(&root);
    assert_eq!(node.identity().certificate(), &valid);
    assert_eq!(
        serde_json::from_slice::<privatium_core::identity::Certificate>(&fs::read(&path).unwrap())
            .unwrap(),
        valid
    );
    drop(node);

    let mut node = open(&root);
    add_member(&mut node, "c4mm9t3r", now() + days(100));
    drop(node);
    expire_certificate(&root, now(), 1);
    let node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    let expired = node.identity().certificate().clone();
    drop(node);
    fs::remove_file(&path).unwrap();
    let node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Expired);
    assert_eq!(node.identity().certificate(), &expired);
    assert_eq!(
        serde_json::from_slice::<privatium_core::identity::Certificate>(&fs::read(&path).unwrap())
            .unwrap(),
        expired
    );
}

// ---------------------------------------------------------------------------------------
// §2.3.4 — revocation of a node
// ---------------------------------------------------------------------------------------

/// `§2.3.4`, `spec/data-dictionary.md §3.1c` — revoking a node writes its device row
/// revoked, the revocation row and `node.revoked` (alert); the channel's lookup refuses
/// it; a device row that is not a node's is refused by name; twice writes nothing new.
#[test]
fn test_spec_2_3_4_revoking_a_node_writes_the_revocation_row_and_closes_its_channel() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    let id_b = b.id().as_str().to_owned();
    assert!(a.device_is_node(&id_b).unwrap());
    assert!(!a.device_is_node("b3nn8t2q").unwrap());
    let when = now();
    a.revoke_node(&id_b, Some("laptop sold"), when).unwrap();
    assert!(a.node_revoked(&id_b).unwrap());
    let revocation = sys_row(&a, "sys_node_revocation", &id_b).unwrap();
    assert_eq!(revocation["revoked_by"], a.id().as_str());
    assert_eq!(revocation["reason"], "laptop sold");
    assert_eq!(
        revocation["revoked_at"],
        privatium_core::log::format_ts(when)
    );
    let row = sys_row(&a, "sys_device", &id_b).unwrap();
    assert!(row["revoked_at"].is_string());
    let alerts = audit_rows(&mut a, "node.revoked");
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["severity"], "alert");
    assert_eq!(alerts[0]["subject"], id_b);
    assert_eq!(a.paired_node_count().unwrap(), 0);
    // Twice: nothing new.
    a.revoke_node(&id_b, None, when).unwrap();
    assert_eq!(audit_rows(&mut a, "node.revoked").len(), 1);
    // A browser is not a node.
    let refused = a.revoke_node("b3nn8t2q", None, when).unwrap_err();
    assert!(matches!(refused, Error::DeviceUnknown { .. }), "{refused}");
    assert!(sys_row(&a, "sys_node_revocation", "b3nn8t2q").is_none());
    // Its channel: the handshake's lookup answers revoked (the live close is the
    // broadcast the devices page sends, held by the channel tests).
    use privatium_core::session::handshake::Handshake;
    let refused = Handshake::node(
        a.identity(),
        |dev| {
            assert_eq!(dev, id_b);
            Some(privatium_core::session::handshake::DevicePins {
                x25519: Some(b.identity().x25519_public_base64()),
                revoked: a.node_revoked(dev).unwrap(),
                signed_by: None,
            })
        },
        &format!(
            "{{\"v\":1,\"dev\":\"{id_b}\",\"e\":\"{}\"}}",
            STANDARD.encode([9; 32])
        ),
    );
    assert!(refused.is_err());
}

/// `spec/protocol.md §4.5` — "An implementation that applies events one at a time instead
/// of replaying ... MUST give the same result as the replay."
///
/// Two nodes pair browsers, label them, revoke them and admit one another, and one then
/// revokes the other. On each, every `_sys` table, `pv_rank` and `pv_tombstone` are what
/// the full replay of the node's `_sys` log builds, what a rebuild of the same cache
/// builds, and what the next process to open the data folder finds. The admitting node
/// reads no segment but its own, so its tables are never rebuilt on the way.
#[test]
fn test_spec_4_5_sys_tables_after_pairing_labeling_revoking_and_admitting_equal_the_replay() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    let built_a = a.store().restore_record().cloned();

    pair_a_browser(&mut a, "b3nn8t2q");
    a.label_device("b3nn8t2q", "Kitchen tablet").unwrap();
    a.set_display_name("Desk").unwrap();
    admit(&mut a, &mut b, now()).unwrap();
    let id_b = b.id().as_str().to_owned();
    a.label_device(&id_b, "Laptop").unwrap();
    a.revoke_device("b3nn8t2q", Some("tablet lost"), now())
        .unwrap();
    pair_a_browser(&mut a, "c4pp9v3r");
    a.label_device("c4pp9v3r", "").unwrap();

    pair_a_browser(&mut b, "d5qq2w4s");
    b.label_device("d5qq2w4s", "Phone").unwrap();
    b.set_display_name("Laptop").unwrap();
    b.revoke_device("d5qq2w4s", None, now()).unwrap();

    a.revoke_node(&id_b, Some("laptop sold"), now()).unwrap();
    assert_eq!(
        a.store().restore_record().cloned(),
        built_a,
        "the admitting node's tables were brought up to date without a rebuild"
    );

    let mut held = Vec::new();
    for node in [&mut a, &mut b] {
        node.refresh().unwrap();
        let tables = common::sys_digests(node.store().conn());
        assert_eq!(
            tables,
            common::replayed_sys_digests(node),
            "the tables are the replay of the log"
        );
        node.store_mut()
            .materialize(&privatium_core::store::cutoff_now())
            .unwrap();
        assert_eq!(
            common::sys_digests(node.store().conn()),
            tables,
            "a rebuild of the same cache changes nothing"
        );
        held.push((tables, common::sys_lines(node).len()));
    }

    // The next process to open each data folder.
    a.close().unwrap();
    b.close().unwrap();
    for (root, (tables, lines)) in [&root_a, &root_b].into_iter().zip(held) {
        let node = open(root);
        assert_eq!(
            common::sys_lines(&node).len(),
            lines,
            "opening wrote nothing, so the tables compare like for like"
        );
        assert_eq!(common::sys_digests(node.store().conn()), tables);
    }
}

/// `§2.3.4` — a node refuses a peer named in its revocation table: on the client side
/// of a join, before anything is sent; on the node side, at the registry check.
#[test]
fn test_spec_2_3_4_a_node_refuses_a_peer_named_in_its_revocation_table() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    let id_a = a.id().as_str().to_owned();
    // B learns that A is revoked — by sync in the ordinary course; written here.
    b.sys_log_mut()
        .put(
            sys::REVOCATION,
            &id_a,
            &json!({ "revoked_at": "2026-09-07T00:00:00.000Z", "revoked_by": "as3nn9tm" }),
        )
        .unwrap();
    b.refresh().unwrap();
    assert!(b.node_revoked(&id_a).unwrap());
    // As the client: B dialing A refuses at A's hello, before its first message.
    a.pair_node_at(Duration::from_secs(120), now()).unwrap();
    let hello = a.pairing_hello(now());
    let refused = b
        .join_start_at("http://192.0.2.1:8420", code_of(&a), &hello, now())
        .unwrap_err();
    assert!(matches!(refused, Error::PeerRevoked { .. }), "{refused}");
    assert_eq!(a.refresh_pairing(now()).unwrap().unwrap().attempts, 0);
    a.close_pairing(now()).unwrap();
    // As the node: A dialing B's window is refused at the registry check, audited.
    pair_a_browser(&mut b, "c4mm9t3r");
    let refused = admit(&mut b, &mut a, now()).unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Pair(PairError::TwoClusters) | Error::Pair(PairError::Revoked)
        ),
        "{refused}"
    );
}

/// `§2.3.4` — a node that finds its own ID in `sys_node_revocation` stops: it opens
/// for its owner, its standing says revoked, it tells the owner once, it opens no
/// window of either kind and joins nothing.
#[test]
fn test_spec_2_3_4_a_node_that_finds_itself_revoked_stops_and_tells_the_owner() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    let id = node.id().as_str().to_owned();
    // The revocation reaches the node's log — by sync, or a restore; written here.
    node.sys_log_mut()
        .put(
            sys::REVOCATION,
            &id,
            &json!({ "revoked_at": "2026-09-07T00:00:00.000Z", "revoked_by": "as3nn9tm" }),
        )
        .unwrap();
    drop(node);
    let mut node = open(&root);
    assert_eq!(node.standing(now()).unwrap(), Standing::Revoked);
    let told = audit_rows(&mut node, "node.revoked");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["severity"], "alert");
    assert!(
        told[0]["detail"]
            .as_str()
            .unwrap()
            .contains("\"self\":true")
    );
    assert!(matches!(
        node.pair_at(Duration::from_secs(120), now()).unwrap_err(),
        Error::NodeRevoked
    ));
    assert!(matches!(
        node.pair_node_at(Duration::from_secs(120), now())
            .unwrap_err(),
        Error::NodeRevoked
    ));
    assert!(!node.discovery_facts().unwrap().pair(now()));
    let hello = format!(
        "{{\"v\":1,\"id\":\"as3nn9tm\",\"pub\":\"{}\",\"open\":true}}",
        STANDARD.encode(
            ed25519_dalek::SigningKey::from_bytes(&[2; 32])
                .verifying_key()
                .as_bytes()
        )
    );
    let refused = node
        .join_start_at(
            "http://192.0.2.1:8420",
            Code::parse(&format!(
                "{} {}",
                privatium_core::pair::WORDS[0],
                privatium_core::pair::WORDS[1]
            ))
            .unwrap(),
            &hello,
            now(),
        )
        .unwrap_err();
    assert!(matches!(refused, Error::NodeRevoked), "{refused}");
    drop(node);
    let mut node = open(&root);
    assert_eq!(audit_rows(&mut node, "node.revoked").len(), 1, "told once");
}

/// `§7.4.2`, `§2.3.4` — a revoked node's key cannot be admitted again: fresh or expired,
/// dialing or dialed.
#[test]
fn test_spec_7_4_2_a_revoked_nodes_key_cannot_be_admitted_again() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    let id_b = b.id().as_str().to_owned();
    a.revoke_node(&id_b, None, now()).unwrap();
    // B re-founds — a fresh cluster, disposable — and tries again with the same key.
    drop(b);
    for file in ["cluster.key", "cluster.pub", "node.cert"] {
        fs::remove_file(root_b.path().join("identity").join(file)).unwrap();
    }
    let mut b = open(&root_b);
    assert!(b.is_disposable().unwrap());
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Revoked)),
        "{refused}"
    );
    let failed = audit_rows(&mut a, "pair.failed");
    assert!(
        failed.last().unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("revoked")
    );
    assert_ne!(cluster_of(&b), cluster_of(&a));
    // Dialed by A, B's window: A is the dialer and refuses at its own registry check.
    let refused = admit(&mut b, &mut a, now()).unwrap_err();
    assert!(refused.to_string().contains("revoked"), "{refused}");
    assert_ne!(cluster_of(&b), cluster_of(&a));
}

// ---------------------------------------------------------------------------------------
// §2.3.5 — cluster rotation
// ---------------------------------------------------------------------------------------

/// Copy each node's own `_sys` log into the other's log folder, as a file syncer would,
/// so that each holds the rows the other wrote (`spec/protocol.md §10.5`).
fn sync_sys(a: &mut Node, b: &mut Node) {
    let from_a = fs::read(a.paths().app_log(sys::SLUG, a.id())).unwrap();
    let from_b = fs::read(b.paths().app_log(sys::SLUG, b.id())).unwrap();
    common::deliver_file(
        &b.paths().app_log_dir(sys::SLUG),
        &format!("{}.jsonl", a.id()),
        &from_a,
    );
    common::deliver_file(
        &a.paths().app_log_dir(sys::SLUG),
        &format!("{}.jsonl", b.id()),
        &from_b,
    );
    a.refresh().unwrap();
    b.refresh().unwrap();
}

/// Two nodes of one cluster, each holding the other's rows: A with a paired browser
/// admits B, and their `_sys` logs cross. Returns the old IDs of A and B.
fn two_synced_nodes(
    root_a: &tempfile::TempDir,
    root_b: &tempfile::TempDir,
) -> (Node, Node, String, String) {
    let mut a = open(root_a);
    let mut b = open(root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    admit(&mut a, &mut b, now()).unwrap();
    sync_sys(&mut a, &mut b);
    let (id_a, id_b) = (a.id().as_str().to_owned(), b.id().as_str().to_owned());
    assert!(sys_row(&a, "sys_node", &id_b).is_some());
    assert!(sys_row(&b, "sys_node", &id_a).is_some());
    assert!(sys_row(&b, "sys_device", "b3nn8t2q").is_some());
    (a, b, id_a, id_b)
}

/// `§2.3.5` — the rotation procedure, end to end with two synced nodes: each node is
/// stopped, its whole `identity/` folder deleted and started again, so it has a new key
/// and founds a cluster of its own. One opens a window for a node and the other joins it
/// as a new node, although both still hold the old cluster's rows. The old rows, the
/// two nodes' old IDs among them, are then revoked from the devices page.
#[test]
fn test_spec_2_3_5_rotation_gives_each_node_a_new_key_and_two_synced_nodes_join_again() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, b, old_a, old_b) = two_synced_nodes(&root_a, &root_b);
    let old_cluster = cluster_of(&a);
    drop((a, b));
    for root in [&root_a, &root_b] {
        fs::remove_dir_all(root.path().join("identity")).unwrap();
    }
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    assert_ne!(a.id().as_str(), old_a);
    assert_ne!(b.id().as_str(), old_b);
    assert_ne!(cluster_of(&a), old_cluster);
    assert_ne!(cluster_of(&a), cluster_of(&b));
    assert!(a.is_disposable().unwrap() && b.is_disposable().unwrap());
    // The old cluster's rows are still there, and do not stand in the way.
    assert!(sys_row(&a, "sys_device", &old_b).is_some());
    assert!(sys_row(&b, "sys_device", &old_a).is_some());

    let outcome = admit(&mut a, &mut b, now()).unwrap();
    assert!(outcome.client.joined && !outcome.client.readmitted);
    assert_eq!(cluster_of(&b), cluster_of(&a));
    assert_eq!(b.standing(now()).unwrap(), Standing::Member);
    assert_eq!(
        sys_row(&a, "sys_device", b.id().as_str()).unwrap()["kind"],
        "node"
    );

    // Every row the old cluster paired is revoked, the two old node IDs included.
    a.revoke_node(&old_a, Some("cluster rotated"), now())
        .unwrap();
    a.revoke_node(&old_b, Some("cluster rotated"), now())
        .unwrap();
    a.revoke_device("b3nn8t2q", Some("cluster rotated"), now())
        .unwrap();
    for id in [&old_a, &old_b] {
        assert!(a.node_revoked(id).unwrap(), "{id}");
    }
    assert!(sys_row(&a, "sys_device", "b3nn8t2q").unwrap()["revoked_at"].is_string());
    assert_eq!(a.standing(now()).unwrap(), Standing::Member);
}

/// `§2.3.5`, `§2.3.1` — a node re-founded with the key it had is refused as already
/// registered, from either side, and the refusal tells the owner what to do with a
/// node: delete its identity folder and join again. It never asks for a new device key.
#[test]
fn test_spec_2_3_5_a_node_refounded_with_its_old_key_is_told_to_join_with_a_new_one() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, b, _, _) = two_synced_nodes(&root_a, &root_b);
    drop((a, b));
    for root in [&root_a, &root_b] {
        for file in ["cluster.key", "cluster.pub", "node.cert"] {
            fs::remove_file(root.path().join("identity").join(file)).unwrap();
        }
    }
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    assert!(a.is_disposable().unwrap() && b.is_disposable().unwrap());

    // The window's side refuses the dialer's key at its registry check.
    let refused = admit(&mut a, &mut b, now()).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::NodeKnown)),
        "{refused}"
    );
    let message = refused.to_string();
    assert!(message.contains("identity folder"), "{message}");
    assert!(!message.contains("device key"), "{message}");
    assert!(
        message.len() <= 120,
        "a close reason carries it whole: {message}"
    );
    assert_ne!(cluster_of(&b), cluster_of(&a));

    // The dialer refuses the window's key when it is the side that admits.
    pair_a_browser(&mut a, "c4mm9t3r");
    let refused = admit(&mut b, &mut a, now()).unwrap_err();
    let message = refused.to_string();
    assert!(message.contains("identity folder"), "{message}");
    assert!(!message.contains("device key"), "{message}");
    assert_ne!(cluster_of(&b), cluster_of(&a));
}

// ---------------------------------------------------------------------------------------
// §6.1 — the cluster filter
// ---------------------------------------------------------------------------------------

/// `§6.1` — peers are the cluster's nodes and strangers are kept apart, by ID: a
/// stranger's record with another `cl`, an invalid `cl` (never kept), this node's own
/// registration, and an empty table.
#[test]
fn test_spec_6_1_peers_are_the_clusters_nodes_and_strangers_are_kept_apart_by_id() {
    let root = tempfile::tempdir().unwrap();
    let mut node = open(&root);
    assert!(node.peers().is_empty() && node.strangers().is_empty());
    assert!(!node.absorb_discovered(record("z9z9z9z9", "q4w8rt2n")));
    for key in ["discovery.mdns", "discovery.udp"] {
        node.sys_log_mut()
            .put(
                sys::SETTING,
                key,
                &json!({ "value": "false", "updated_at": privatium_core::log::now() }),
            )
            .unwrap();
    }
    node.refresh().unwrap();
    node.serve_discovery().unwrap();
    assert!(
        node.peers().is_empty() && node.strangers().is_empty(),
        "empty table"
    );
    let own = cluster_of(&node);
    assert!(node.absorb_discovered(record("k7m2q9xf", &own)));
    assert!(node.absorb_discovered(record("b3nn8t2q", &own)));
    assert!(node.absorb_discovered(record("z9z9z9z9", "q4w8rt2n")));
    assert!(node.absorb_discovered(record(node.id().as_str(), &own)));
    let peers = node.peers();
    assert_eq!(
        peers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["b3nn8t2q", "k7m2q9xf"]
    );
    let strangers = node.strangers();
    assert_eq!(
        strangers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["z9z9z9z9"]
    );
    assert_eq!(
        node.discovered().len(),
        4,
        "the table itself keeps every record"
    );
    // A record whose `cl` is not shaped as an ID is not a `pv/1` record and is refused
    // off the wire (`§6.1`), so it can never be a stranger either.
    let txt: std::collections::BTreeMap<String, String> = [
        ("v", "1"),
        ("id", "c4mm9t3r"),
        ("cl", "not-an-id"),
        ("p", "8420"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert!(
        privatium_core::discover::txt::read(
            &txt,
            vec![source(9)],
            8420,
            "x._privatium._tcp.local.",
            now()
        )
        .is_none()
    );
}

fn record(id: &str, cluster: &str) -> Discovered {
    Discovered {
        id: id.to_owned(),
        cluster: cluster.to_owned(),
        name: id.to_owned(),
        addrs: vec![source(9)],
        port: 8420,
        apps: vec![],
        pair: false,
        seen_at: now(),
        instance: format!("{id}._privatium._tcp.local."),
    }
}

/// A revocation row for `id`, as the owner's **Revoke** on another node writes it.
fn revoke_key(node: &mut Node, id: &str) {
    node.sys_log_mut()
        .put(
            sys::REVOCATION,
            id,
            &json!({ "revoked_at": "2026-09-06T10:00:00.000Z", "revoked_by": "zzzzzzzz" }),
        )
        .unwrap();
    node.refresh().unwrap();
}

/// `spec/protocol.md §2.3` — a node discards the cluster it founded only while it is
/// disposable, judged when it adopts and not only when the exchange began. A joiner that
/// paired something, or that joined another cluster, while the exchange ran adopts
/// nothing, sends no `joined`, and keeps its identity, whichever side owns the window.
#[test]
fn test_spec_2_3_a_joiner_that_changed_during_the_exchange_adopts_nothing() {
    // The dialer joins, and pairs a browser while the exchange runs.
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let founded_by_b = cluster_of(&b);
    let when = now();
    let midway = seal(&mut a, &mut b, when);
    assert!(midway.node_admits);
    let JoinStep::AwaitAdmit(mut awaiting) = midway.decided.next(when).unwrap() else {
        panic!("the window's node admits");
    };
    let (_pending, sealed_admit) = a.pairing_admit(midway.admission, when).unwrap();
    let applied = awaiting.verify(&sealed_admit, when).unwrap();
    pair_a_browser(&mut b, "c4pp9v3r");
    let refused = b.join_apply_at(applied, when).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Changed)),
        "{refused}"
    );
    assert_eq!(cluster_of(&b), founded_by_b, "nothing was adopted");
    assert_ne!(cluster_key(&root_b), cluster_key(&root_a));

    // The window's node joins, and pairs something while the exchange runs.
    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut c = open(&root_c);
    let mut d = open(&root_d);
    pair_a_browser(&mut d, "b3nn8t2q");
    let founded_by_c = cluster_of(&c);
    let when = now();
    let midway = seal(&mut c, &mut d, when);
    assert!(!midway.node_admits);
    let JoinStep::SendAdmit { bytes, .. } = midway.decided.next(when).unwrap() else {
        panic!("the dialer admits");
    };
    pair_a_browser(&mut c, "c4pp9v3r");
    let failed_before = audit_rows(&mut c, "pair.failed").len();
    let refused = c.pairing_adopt(midway.admission, &bytes, when).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Changed)),
        "{refused}"
    );
    assert_eq!(PairError::Changed.close_code(), 4403);
    assert_eq!(cluster_of(&c), founded_by_c, "nothing was adopted");
    assert_eq!(audit_rows(&mut c, "pair.failed").len(), failed_before + 1);
    let (outcome, failure) = window_outcome(&mut c, when);
    assert_eq!(outcome, Some("failed"));
    assert!(
        failure.is_some_and(|why| why.contains("changed")),
        "{failure:?}"
    );

    // The window's node joins another cluster first, from its own join form.
    let (root_e, root_f, root_g) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let mut e = open(&root_e);
    let mut f = open(&root_f);
    let mut g = open(&root_g);
    pair_a_browser(&mut f, "b3nn8t2q");
    pair_a_browser(&mut g, "b3nn8t2q");
    let when = now();
    let midway = seal(&mut e, &mut f, when);
    let JoinStep::SendAdmit { bytes, .. } = midway.decided.next(when).unwrap() else {
        panic!("the dialer admits");
    };
    let later = when + jiff::SignedDuration::from_secs(1);
    admit(&mut g, &mut e, later).unwrap();
    let joined_g = cluster_of(&e);
    assert_eq!(joined_g, cluster_of(&g));
    let refused = e
        .pairing_adopt(midway.admission, &bytes, later)
        .unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Changed)),
        "{refused}"
    );
    assert_eq!(
        cluster_of(&e),
        joined_g,
        "the second cluster was not adopted"
    );
}

/// `spec/protocol.md §2.3.1` — the admitter's registry check holds when it writes, not
/// only when the exchange began. When the joiner's key is revoked while the exchange
/// runs, the admitter writes no row and no `node.admitted`, whichever side owns the
/// window; the window's side also audits the refusal and reports the admission failed.
#[test]
fn test_spec_2_3_1_an_admitter_whose_registry_changed_during_the_exchange_writes_no_row() {
    // The window's node admits the dialer.
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let id_b = b.id().as_str().to_owned();
    let when = now();
    let midway = seal(&mut a, &mut b, when);
    let JoinStep::AwaitAdmit(mut awaiting) = midway.decided.next(when).unwrap() else {
        panic!("the window's node admits");
    };
    let (pending, sealed_admit) = a.pairing_admit(midway.admission, when).unwrap();
    let applied = awaiting.verify(&sealed_admit, when).unwrap();
    b.join_apply_at(applied, when).unwrap();
    let joined = awaiting.joined().unwrap();
    revoke_key(&mut a, &id_b);
    let failed_before = audit_rows(&mut a, "pair.failed").len();
    let refused = a.pairing_admitted(pending, &joined, when).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Changed)),
        "{refused}"
    );
    assert!(sys_row(&a, "sys_device", &id_b).is_none());
    assert!(audit_rows(&mut a, "node.admitted").is_empty());
    assert_eq!(audit_rows(&mut a, "pair.failed").len(), failed_before + 1);
    let (outcome, failure) = window_outcome(&mut a, when);
    assert_eq!(outcome, Some("failed"));
    assert!(
        failure.is_some_and(|why| why.contains("changed")),
        "{failure:?}"
    );

    // The dialer admits the window's node.
    let (root_c, root_d) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut c = open(&root_c);
    let mut d = open(&root_d);
    pair_a_browser(&mut d, "b3nn8t2q");
    let id_c = c.id().as_str().to_owned();
    let when = now();
    let midway = seal(&mut c, &mut d, when);
    let JoinStep::SendAdmit { bytes, pending } = midway.decided.next(when).unwrap() else {
        panic!("the dialer admits");
    };
    let (_, joined) = c.pairing_adopt(midway.admission, &bytes, when).unwrap();
    let applied = pending.admitted(&joined).unwrap();
    revoke_key(&mut d, &id_c);
    let refused = d.join_apply_at(applied, when).unwrap_err();
    assert!(
        matches!(refused, Error::Pair(PairError::Changed)),
        "{refused}"
    );
    assert!(sys_row(&d, "sys_device", &id_c).is_none());
    assert!(audit_rows(&mut d, "node.admitted").is_empty());
}

/// A joiner records its adoption in its registry as one batch right after the identity
/// swap: the tombstone of the cluster it founded, its amended `sys_node` row and its
/// amended `sys_device` row reach the `_sys` log together or not at all
/// (`spec/protocol.md §2.3`, `§4.1`).
#[test]
fn a_joiner_amends_its_registry_in_one_batch() {
    let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = open(&root_a);
    let mut b = open(&root_b);
    pair_a_browser(&mut a, "b3nn8t2q");
    let founded = cluster_of(&b);
    admit(&mut a, &mut b, now()).unwrap();
    let joined = cluster_of(&b);
    let id_b = b.id().as_str().to_owned();
    let lines: Vec<Value> = fs::read_to_string(b.paths().app_log("_sys", b.id()))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let first = lines
        .iter()
        .position(|line| line["tbl"] == "sys_cluster" && line["op"] == "del")
        .expect("the founded cluster is tombstoned");
    assert_eq!(lines[first]["id"], founded.as_str());
    assert_eq!(lines[first]["batch"], 3, "{}", lines[first]);
    let batch = &lines[first..first + 3];
    let seq = lines[first]["seq"].as_u64().unwrap();
    for (offset, line) in batch.iter().enumerate() {
        assert_eq!(line["ts"], lines[first]["ts"], "{line}");
        assert_eq!(line["seq"].as_u64(), Some(seq + offset as u64), "{line}");
    }
    assert!(
        batch.iter().any(|line| line["tbl"] == "sys_node"
            && line["id"] == id_b.as_str()
            && line["d"]["cluster_id"] == joined.as_str()),
        "{batch:?}"
    );
    assert!(
        batch.iter().any(|line| line["tbl"] == "sys_device"
            && line["id"] == id_b.as_str()
            && line["d"]["paired_via"] == "lan"),
        "{batch:?}"
    );
}
