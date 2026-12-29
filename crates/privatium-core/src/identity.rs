// This file is part of Privatium
// crates/privatium-core/src/identity.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: Node and cluster keys, canonical membership certificates, startup renewal, and
//          purpose-separated CSRF and X25519 derivations (spec/protocol.md §2, §8).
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

use std::fmt;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroize as _;

use crate::{Error, Result, io_at};

/// Crockford Base32, lowercase.
///
/// `i`, `l`, `o`, and `u` are absent by design: the first three are visually ambiguous
/// with `1` and `0`, and dropping `u` keeps accidental profanity out of an identifier the
/// owner is expected to read off a screen.
const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// An Ed25519 private key is 32 bytes, and `identity/node.key` holds exactly those bytes
/// and nothing else — no PEM armour, no PKCS#8 wrapper.
const KEY_LEN: usize = 32;

/// A certificate has six short fields. Bound decoding before allocating from file input.
const MAX_CERT_BYTES: u64 = 4096;

/// `spec/protocol.md §2.1` takes the first 40 bits of the digest, which is 8 groups of 5.
const ID_CHARS: usize = 8;

/// The three files an admission replaces together (`spec/protocol.md §2.3`).
const CLUSTER_FILES: [&str; 3] = ["cluster.key", "cluster.pub", "node.cert"];

/// Where the replacement files are written before the swap is committed; discarded at
/// the next start if the commit never happened.
const ADOPT_STAGING: &str = "adopt.tmp";

/// The staging directory once renamed — the commit point of the swap. A start that finds
/// it moves what it still holds into place before reading anything.
const ADOPT_COMMITTED: &str = "adopt";

/// A certificate with fewer than this many days left is renewed (`§2.3.1`).
const RENEWAL_WINDOW: jiff::SignedDuration = jiff::SignedDuration::from_secs(90 * 86_400);

/// How far a certificate's `issued_at` may be ahead of the clock checking it
/// (`spec/protocol.md §2.3.2`): it is dated by the clock of the node that issued it, and
/// two computers' clocks never agree exactly.
const CLOCK_ALLOWANCE: jiff::SignedDuration = jiff::SignedDuration::from_secs(86_400);

/// A Node ID: the first 40 bits of `SHA-256(public_key)` rendered as 8 characters of
/// lowercase Crockford Base32 (`spec/protocol.md §2.1`).
///
/// This is also the `dev` field of every event this node writes and the filename of its
/// log files, which is why it is a type and not a `String`: `§4.1` requires `dev` to equal
/// the log filename, and the cheapest way to guarantee that is to have one value.
///
/// Other nodes' IDs are opaque (`§2.1`). Nothing here interprets one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(String);

impl NodeId {
    /// Accept an opaque peer ID only after checking its filename-safe protocol shape.
    pub(crate) fn from_peer(text: &str) -> Option<Self> {
        Self::is_valid(text).then(|| Self(text.into()))
    }
    /// Derive the Node ID of a public key.
    ///
    /// Pure and total: the same key yields the same ID on every platform and every run,
    /// which is what `test_spec_2_1_node_id_derivation` pins against a checked-in key.
    #[must_use]
    pub fn derive(public_key: &VerifyingKey) -> Self {
        let digest = Sha256::digest(public_key.as_bytes());

        // The first 40 bits, most significant first. Five bytes fit in a u64 with room to
        // spare, so the groups can be sliced out by shifting rather than by tracking a
        // bit cursor across a byte boundary.
        let mut bits: u64 = 0;
        for byte in &digest[..5] {
            bits = (bits << 8) | u64::from(*byte);
        }

        let mut id = String::with_capacity(ID_CHARS);
        for group in (0..ID_CHARS).rev() {
            let index = ((bits >> (group * 5)) & 0b1_1111) as usize;
            id.push(char::from(CROCKFORD[index]));
        }

        Self(id)
    }

    /// The Node ID of a public key given as its 32 raw bytes, which is what
    /// `identity/node.pub` holds, or `None` when the bytes are not an Ed25519 public key.
    ///
    /// For a program that talks to a running node and must check that the node answering
    /// is the one whose data folder it was given, without opening that folder's node.
    #[must_use]
    pub fn of_public_key_bytes(bytes: &[u8]) -> Option<Self> {
        let raw: [u8; KEY_LEN] = bytes.try_into().ok()?;
        VerifyingKey::from_bytes(&raw)
            .ok()
            .map(|key| Self::derive(&key))
    }

    /// The ID as it appears in `dev`, in a log filename, and in `sys_node.id`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `text` has the shape of a Node ID — eight lowercase Crockford Base32
    /// characters (`spec/protocol.md §2.1`). The check a route or a form applies to an
    /// ID it was handed before looking anything up by it.
    #[must_use]
    pub fn is_valid(text: &str) -> bool {
        text.len() == ID_CHARS && text.bytes().all(|b| CROCKFORD.contains(&b))
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// This node's signing identity and cluster membership (`spec/protocol.md §2.3`).
pub struct Identity {
    signing: SigningKey,
    id: NodeId,
    cluster: SigningKey,
    cluster_id: ClusterId,
    certificate: Certificate,
    renewed: bool,
    founded: bool,
    /// Whether this start generated `node.key`, so no line anywhere can carry this ID yet.
    generated: bool,
    /// Whether `node.cert` was missing beside a cluster key this start did not create.
    /// [`settle_certificate`](Self::settle_certificate) writes the one held meanwhile.
    certificate_missing: bool,
}

impl Identity {
    /// Load node and cluster identities using the current UTC clock.
    /// Requires exclusive ownership of `dir`; founds absent identities and renews valid
    /// certificates near expiry. Refuses malformed material and I/O failures; an expired
    /// certificate loads and is reported by [`is_expired`](Self::is_expired).
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        Self::load_or_create_at(dir, jiff::Timestamp::now())
    }

    /// Load or found an identity in `dir`, evaluating certificate validity at `now`.
    /// The caller must exclusively own the directory. Completes a swap a crash left half
    /// done (`spec/protocol.md §2.3`), writes keys and public files on first use, writes
    /// `node.pub` again when it does not match `node.key`, and renews a valid certificate with fewer than ninety days left. Refuses malformed
    /// keys, invalid certificates and filesystem failures; an expired certificate is
    /// kept, since re-admission needs a running node (`§2.3.1`). A `node.cert` missing
    /// beside a cluster key this start did not create is issued in memory and written by
    /// [`settle_certificate`](Self::settle_certificate), which `Node::open` calls once it
    /// has read the certificate this node recorded, so deleting the file renews nothing.
    pub fn load_or_create_at(dir: &Path, now: jiff::Timestamp) -> Result<Self> {
        complete_adoption(dir)?;
        let key_path = dir.join("node.key");

        let (signing, generated) = if key_path.try_exists().map_err(io_at(&key_path))? {
            (load_signing_key(&key_path)?, false)
        } else {
            let signing = SigningKey::generate(&mut rand::rng());
            write_private(&key_path, signing.as_bytes())?;
            (signing, true)
        };

        // `node.pub` is derived from the key, and a program that checks which node answers
        // on a port reads it instead of the key. A copy that does not match, such as one
        // left behind when `node.key` alone was replaced, as when the owner deletes it to
        // give a node a new key (spec/protocol.md §2.3.5), is written again from the key.
        let public_path = dir.join("node.pub");
        let public = signing.verifying_key();
        let stale = match read_bounded(&public_path, KEY_LEN as u64) {
            Ok(bytes) => bytes != public.as_bytes(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(io_at(&public_path)(error)),
        };
        if generated || stale {
            fs::write(&public_path, public.as_bytes()).map_err(io_at(&public_path))?;
        }

        let id = NodeId::derive(&signing.verifying_key());
        let cluster_path = dir.join("cluster.key");
        let mut founded = false;
        let cluster = if cluster_path.try_exists().map_err(io_at(&cluster_path))? {
            load_signing_key(&cluster_path)?
        } else {
            for file in ["cluster.pub", "node.cert"] {
                let path = dir.join(file);
                if path.try_exists().map_err(io_at(&path))? {
                    return Err(CertificateError::Identity.into());
                }
            }
            let cluster = SigningKey::generate(&mut rand::rng());
            write_private(&cluster_path, cluster.as_bytes())?;
            founded = true;
            cluster
        };
        let cluster_id = ClusterId::derive(&cluster.verifying_key());
        if cluster_id.as_str() == id.as_str() {
            return Err(CertificateError::Identity.into());
        }
        let cluster_public_path = dir.join("cluster.pub");
        let public = cluster.verifying_key();
        match read_bounded(&cluster_public_path, KEY_LEN as u64) {
            Ok(bytes) if bytes != public.as_bytes() => {
                return Err(CertificateError::Identity.into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::durable::write_synced(&cluster_public_path, public.as_bytes())
                    .map_err(io_at(&cluster_public_path))?;
            }
            Err(error) => return Err(io_at(&cluster_public_path)(error)),
        }
        let path = dir.join("node.cert");
        let mut certificate_missing = false;
        let (certificate, renewed, write) = match read_bounded(&path, MAX_CERT_BYTES) {
            Ok(bytes) => {
                let old = Certificate::from_json(&bytes)?;
                // Expiry alone does not refuse the node: it starts for its owner and is
                // re-admitted from there (spec/protocol.md §2.3.1). Anything else wrong
                // with the certificate still does.
                let expired = match old.verify(&public, now) {
                    Ok(()) => false,
                    Err(CertificateError::Expired) => true,
                    Err(error) => return Err(error.into()),
                };
                if old.node_id != id.as_str()
                    || old.node_pub != STANDARD.encode(signing.verifying_key().as_bytes())
                {
                    return Err(CertificateError::Identity.into());
                }
                if !expired && old.expires()?.duration_since(now) < RENEWAL_WINDOW {
                    (
                        Certificate::issue(&cluster, &signing.verifying_key(), now)?,
                        true,
                        true,
                    )
                } else {
                    (old, false, false)
                }
            }
            // Written now only for a cluster this start founded. Otherwise the node may
            // have recorded a certificate, expired or not, that it must keep (§2.3.1).
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                certificate_missing = !founded;
                (
                    Certificate::issue(&cluster, &signing.verifying_key(), now)?,
                    false,
                    founded,
                )
            }
            Err(error) => return Err(io_at(&path)(error)),
        };
        if write {
            write_certificate(dir, &certificate)?;
        }
        Ok(Self {
            signing,
            id,
            cluster,
            cluster_id,
            certificate,
            renewed,
            founded,
            generated,
            certificate_missing,
        })
    }

    /// Write the `node.cert` that load found missing (`spec/protocol.md §2.3.1`):
    /// `recorded`, the certificate this node's own `sys_node` row holds, when it verifies
    /// for this node under this cluster's key at `now`, expired or not; otherwise the one
    /// issued at load, as for a first start that stopped before writing the file. Does
    /// nothing when the file was not missing. An unusable record cannot be told from no
    /// record, which is acceptable because whoever can change both files can read the
    /// cluster key and sign any certificate.
    pub(crate) fn settle_certificate(
        &mut self,
        dir: &Path,
        recorded: Option<Certificate>,
        now: jiff::Timestamp,
    ) -> Result<()> {
        if !self.certificate_missing {
            return Ok(());
        }
        if let Some(recorded) = recorded.filter(|cert| {
            matches!(
                cert.verify(&self.cluster.verifying_key(), now),
                Ok(()) | Err(CertificateError::Expired)
            ) && cert.node_id == self.id.as_str()
                && cert.node_pub == STANDARD.encode(self.signing.verifying_key().as_bytes())
        }) {
            self.certificate = recorded;
        }
        write_certificate(dir, &self.certificate)?;
        self.certificate_missing = false;
        Ok(())
    }

    /// Whether `node.cert` was missing at load and has not been written since.
    pub(crate) fn certificate_missing(&self) -> bool {
        self.certificate_missing
    }

    /// Whether this start generated the node key: a node ID no log can hold a line of
    /// yet, on this disk or on any peer (`spec/protocol.md §4.1`).
    #[must_use]
    pub fn generated(&self) -> bool {
        self.generated
    }

    /// Whether this start generated the cluster key — the one case a node founds a
    /// cluster and writes its `sys_cluster` row (`spec/data-dictionary.md §3.1b`).
    #[must_use]
    pub fn founded(&self) -> bool {
        self.founded
    }

    /// Whether this node's certificate has expired at `now` (`spec/protocol.md §2.3.1`):
    /// the node then serves its owner alone until it is re-admitted.
    #[must_use]
    pub fn is_expired(&self, now: jiff::Timestamp) -> bool {
        self.certificate
            .expires()
            .is_ok_and(|expires| now >= expires)
    }

    /// Renew this node's own certificate at runtime when fewer than ninety days remain
    /// (`spec/protocol.md §2.3.1`), writing `node.cert` as startup does. `Ok(false)` when
    /// it is not due; refused with [`CertificateError::Expired`] at or after expiry, since
    /// possession of the cluster key does not permit self-renewal then. The one exception,
    /// a node with no other member, is `Node::renew_certificate_if_due`'s to judge.
    pub fn renew(&mut self, dir: &Path, now: jiff::Timestamp) -> Result<bool> {
        if self.is_expired(now) {
            return Err(CertificateError::Expired.into());
        }
        if self.certificate.expires()?.duration_since(now) >= RENEWAL_WINDOW {
            return Ok(false);
        }
        self.renew_alone(dir, now)?;
        Ok(true)
    }

    /// Issue and write this node's certificate at `now`, whatever its expiry.
    /// [`renew`](Self::renew) calls it when the certificate is due, and
    /// `Node::renew_certificate_if_due` calls it for an expired certificate only after
    /// checking that no other member of the cluster could re-admit this node
    /// (`spec/protocol.md §2.3.1`).
    pub(crate) fn renew_alone(&mut self, dir: &Path, now: jiff::Timestamp) -> Result<()> {
        let certificate = Certificate::issue(&self.cluster, &self.signing.verifying_key(), now)?;
        write_certificate(dir, &certificate)?;
        self.certificate = certificate;
        self.renewed = true;
        self.certificate_missing = false;
        Ok(())
    }

    /// Adopt the cluster an admitter handed this node (`spec/protocol.md §2.3.1`): its
    /// private key as the 32-byte seed and the certificate it issued for this node. The
    /// certificate is verified under that key and against this node's own key before a
    /// byte is written. The same cluster as now — re-admission — replaces `node.cert`
    /// alone; another cluster replaces the three files in the swap of `§2.3`, which a
    /// crash cannot leave half done. The in-memory identity changes only once the disk has.
    pub fn adopt(
        &mut self,
        dir: &Path,
        seed: &zeroize::Zeroizing<[u8; KEY_LEN]>,
        certificate: Certificate,
        now: jiff::Timestamp,
    ) -> Result<()> {
        let cluster = SigningKey::from_bytes(seed);
        let public = cluster.verifying_key();
        certificate.verify(&public, now)?;
        if certificate.node_id != self.id.as_str()
            || certificate.node_pub != STANDARD.encode(self.signing.verifying_key().as_bytes())
        {
            return Err(CertificateError::Identity.into());
        }
        let cluster_id = ClusterId::derive(&public);
        if cluster_id.as_str() == self.id.as_str() {
            return Err(CertificateError::Identity.into());
        }
        if cluster.as_bytes() == self.cluster.as_bytes() {
            write_certificate(dir, &certificate)?;
        } else {
            let staging = dir.join(ADOPT_STAGING);
            if staging.try_exists().map_err(io_at(&staging))? {
                fs::remove_dir_all(&staging).map_err(io_at(&staging))?;
            }
            crate::config::create_private_dir_all(&staging).map_err(io_at(&staging))?;
            write_private(&staging.join("cluster.key"), cluster.as_bytes())?;
            let public_path = staging.join("cluster.pub");
            crate::durable::write_synced(&public_path, public.as_bytes())
                .map_err(io_at(&public_path))?;
            let cert_path = staging.join("node.cert");
            crate::durable::write_synced(&cert_path, &serde_json::to_vec(&certificate)?)
                .map_err(io_at(&cert_path))?;
            crate::durable::sync_dir(&staging).map_err(io_at(&staging))?;
            // The commit point: one rename, after which a start completes the swap.
            let committed = dir.join(ADOPT_COMMITTED);
            fs::rename(&staging, &committed).map_err(io_at(&committed))?;
            crate::durable::sync_dir(dir).map_err(io_at(dir))?;
            complete_adoption(dir)?;
        }
        self.cluster = cluster;
        self.cluster_id = cluster_id;
        self.certificate = certificate;
        self.renewed = false;
        self.founded = false;
        self.certificate_missing = false;
        Ok(())
    }

    /// Sign `message` with this node's own key — the proof of possession a node gives
    /// at admission (`spec/protocol.md §7.4.2`).
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Signature {
        self.signing.sign(message)
    }

    /// The node key's seed, wiped on drop, for a clone that lives as long as a join.
    pub(crate) fn signing_bytes(&self) -> zeroize::Zeroizing<[u8; KEY_LEN]> {
        zeroize::Zeroizing::new(*self.signing.as_bytes())
    }

    /// The cluster private key as its 32-byte seed, wiped on drop. Read in exactly one
    /// place: the `admit` message a node seals for a node it admits
    /// (`spec/protocol.md §2.3.1`, `§2.3.3`). Nothing else has a reason to look.
    #[must_use]
    pub(crate) fn cluster_seed(&self) -> zeroize::Zeroizing<[u8; KEY_LEN]> {
        zeroize::Zeroizing::new(*self.cluster.as_bytes())
    }

    /// This node's ID.
    #[must_use]
    pub fn id(&self) -> &NodeId {
        &self.id
    }

    /// This node's public key.
    #[must_use]
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    /// The public key as base64, which is how `sys_node.pubkey` carries it
    /// (`spec/data-dictionary.md §3.1`).
    #[must_use]
    pub fn public_key_base64(&self) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(self.verifying_key().as_bytes())
    }

    /// The cluster's ID; no private material is exposed.
    #[must_use]
    pub fn cluster_id(&self) -> &ClusterId {
        &self.cluster_id
    }

    /// The cluster public key devices pin at pairing (`spec/protocol.md §2.3.2`).
    #[must_use]
    pub fn cluster_public(&self) -> VerifyingKey {
        self.cluster.verifying_key()
    }

    /// This node's current certificate, loaded or renewed at startup.
    #[must_use]
    pub fn certificate(&self) -> &Certificate {
        &self.certificate
    }

    /// Sign a certificate for `node_pub` at `now` without releasing the cluster key.
    /// Returns an error if the key is weak or the expiry is outside the timestamp range.
    /// This performs no admission, persistence, or network operation.
    pub fn sign_certificate(
        &self,
        node_pub: &VerifyingKey,
        now: jiff::Timestamp,
    ) -> Result<Certificate> {
        Ok(Certificate::issue(&self.cluster, node_pub, now)?)
    }

    /// Derive the X25519 static secret for sessions (`spec/protocol.md §8`).
    /// Never persisted; the returned secret and derivation buffer are wiped on drop.
    #[must_use]
    pub fn x25519_static(&self) -> x25519_dalek::StaticSecret {
        let hk = hkdf::Hkdf::<Sha256>::new(None, self.signing.as_bytes());
        let mut bytes = zeroize::Zeroizing::new([0u8; KEY_LEN]);
        // A single SHA-256 block is always within HKDF's 255-block output bound.
        assert!(hk.expand(b"privatium/x25519/v1", bytes.as_mut()).is_ok());
        x25519_dalek::StaticSecret::from(*bytes)
    }

    /// Base64 of the X25519 public key carried by `sys_device.x25519_pub`.
    #[must_use]
    pub fn x25519_public_base64(&self) -> String {
        STANDARD.encode(x25519_dalek::PublicKey::from(&self.x25519_static()).as_bytes())
    }

    /// Whether startup replaced an unexpired certificate inside its renewal window.
    pub(crate) fn renewed(&self) -> bool {
        self.renewed
    }
}

/// Cluster identity, derived like a Node ID but kept distinct in Rust (`spec/protocol.md §2.3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterId(NodeId);

impl ClusterId {
    /// Derive the cluster ID from its Ed25519 public key, with no side effects.
    #[must_use]
    pub fn derive(public: &VerifyingKey) -> Self {
        Self(NodeId::derive(public))
    }

    /// Eight lowercase Crockford Base32 characters used in `sys_cluster.id`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for ClusterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Certificate refusal reasons; none includes the untrusted certificate's contents.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CertificateError {
    /// JSON, encodings, or certificate fields do not follow the protocol.
    #[error("cannot verify node certificate: invalid format; restore a valid identity copy")]
    Format,
    /// The cluster signature does not authenticate the certificate.
    #[error("cannot verify node certificate: invalid signature; restore a valid identity copy")]
    Signature,
    /// Certificate lifetime ended; possession of the key does not permit self-renewal.
    #[error(
        "node certificate expired; re-admit the node to its cluster with `privatium pair --join` (spec/protocol.md §2.3.1)"
    )]
    Expired,
    /// The certificate is bound to a different node or cluster key.
    #[error(
        "cannot verify node certificate: identity mismatch; restore the matching identity files"
    )]
    Identity,
    /// Dated more than a day ahead of the clock checking it (`spec/protocol.md §2.3.2`):
    /// the computer that issued it and this one disagree about the date and time.
    #[error(
        "cannot verify node certificate: it is dated more than a day ahead of this computer's clock, so the two computers disagree about the date and time; correct the clock that is wrong and try again"
    )]
    Clock,
}

/// Cluster-signed node membership (`spec/protocol.md §2.3.1`). All fields are public.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Certificate {
    /// Node ID derived from `node_pub`.
    pub node_id: String,
    /// Standard padded base64 of the node's Ed25519 public key.
    pub node_pub: String,
    /// Cluster ID derived from the signing cluster public key.
    pub cluster_id: String,
    /// RFC 3339 UTC issuance time, with exactly three fractional digits and `Z`.
    pub issued_at: String,
    /// Issuance plus exactly 180 days, in the same format.
    pub expires_at: String,
    /// Standard padded base64 of the Ed25519 signature over the five preceding fields.
    pub sig: String,
}

impl Certificate {
    /// Issue a certificate for `node` under the cluster key given as its seed — what a
    /// node admitting another signs when it is the client of the exchange and holds no
    /// `Identity` of the peer's (`spec/protocol.md §2.3.1`).
    pub(crate) fn issue_with(
        seed: &zeroize::Zeroizing<[u8; KEY_LEN]>,
        node: &VerifyingKey,
        now: jiff::Timestamp,
    ) -> std::result::Result<Self, CertificateError> {
        Self::issue(&SigningKey::from_bytes(seed), node, now)
    }

    fn issue(
        cluster: &SigningKey,
        node: &VerifyingKey,
        now: jiff::Timestamp,
    ) -> std::result::Result<Self, CertificateError> {
        if node.is_weak() {
            return Err(CertificateError::Identity);
        }
        let issued_at = crate::log::format_ts(now);
        let issued = parse_instant(&issued_at)?;
        let expires = issued
            .checked_add(jiff::SignedDuration::from_secs(180 * 86_400))
            .map_err(|_| CertificateError::Format)?;
        let mut cert = Self {
            node_id: NodeId::derive(node).to_string(),
            node_pub: STANDARD.encode(node.as_bytes()),
            cluster_id: ClusterId::derive(&cluster.verifying_key()).to_string(),
            issued_at,
            expires_at: crate::log::format_ts(expires),
            sig: String::new(),
        };
        cert.sig = STANDARD.encode(cluster.sign(&cert.signed_bytes()?).to_bytes());
        Ok(cert)
    }

    /// The canonical signed JSON bytes, in protocol key order, without `sig`.
    /// Returns a serialization error as `Format`; performs no I/O.
    pub fn signed_bytes(&self) -> std::result::Result<Vec<u8>, CertificateError> {
        #[derive(Serialize)]
        struct Message<'a> {
            node_id: &'a str,
            node_pub: &'a str,
            cluster_id: &'a str,
            issued_at: &'a str,
            expires_at: &'a str,
        }
        serde_json::to_vec(&Message {
            node_id: &self.node_id,
            node_pub: &self.node_pub,
            cluster_id: &self.cluster_id,
            issued_at: &self.issued_at,
            expires_at: &self.expires_at,
        })
        .map_err(|_| CertificateError::Format)
    }

    /// Verify signature, key-derived IDs, canonical encodings, and validity at `now`.
    /// Refuses malformed, unauthentic, or expired certificates, and one dated more than a
    /// day ahead of `now` as [`CertificateError::Clock`] (`spec/protocol.md §2.3.2`).
    /// No I/O.
    pub fn verify(
        &self,
        cluster_pub: &VerifyingKey,
        now: jiff::Timestamp,
    ) -> std::result::Result<(), CertificateError> {
        let signature = Signature::from_bytes(&decode::<64>(&self.sig)?);
        cluster_pub
            .verify_strict(&self.signed_bytes()?, &signature)
            .map_err(|_| CertificateError::Signature)?;
        let node_pub = VerifyingKey::from_bytes(&decode::<32>(&self.node_pub)?)
            .map_err(|_| CertificateError::Format)?;
        if node_pub.is_weak()
            || self.node_id != NodeId::derive(&node_pub).as_str()
            || self.cluster_id != ClusterId::derive(cluster_pub).as_str()
        {
            return Err(CertificateError::Identity);
        }
        let issued = parse_instant(&self.issued_at)?;
        let expires = self.expires()?;
        if expires.duration_since(issued) != jiff::SignedDuration::from_secs(180 * 86_400) {
            return Err(CertificateError::Format);
        }
        if issued.duration_since(now) > CLOCK_ALLOWANCE {
            return Err(CertificateError::Clock);
        }
        if now >= expires {
            return Err(CertificateError::Expired);
        }
        Ok(())
    }

    /// Encode the complete certificate for `sys_node.cert`. No private key is included.
    pub fn to_base64(&self) -> std::result::Result<String, CertificateError> {
        Ok(STANDARD.encode(serde_json::to_vec(self).map_err(|_| CertificateError::Format)?))
    }

    /// Decode a certificate from base64, refusing malformed or oversized input.
    /// Call `verify` before trusting any field; decoding alone authenticates nothing.
    pub fn from_base64(value: &str) -> std::result::Result<Self, CertificateError> {
        if value.len() > (MAX_CERT_BYTES as usize).div_ceil(3) * 4 {
            return Err(CertificateError::Format);
        }
        let bytes = STANDARD
            .decode(value)
            .map_err(|_| CertificateError::Format)?;
        Self::from_json(&bytes)
    }

    fn from_json(bytes: &[u8]) -> std::result::Result<Self, CertificateError> {
        if bytes.len() > MAX_CERT_BYTES as usize {
            return Err(CertificateError::Format);
        }
        serde_json::from_slice(bytes).map_err(|_| CertificateError::Format)
    }

    fn expires(&self) -> std::result::Result<jiff::Timestamp, CertificateError> {
        parse_instant(&self.expires_at)
    }
}

fn parse_instant(value: &str) -> std::result::Result<jiff::Timestamp, CertificateError> {
    let at = value.parse().map_err(|_| CertificateError::Format)?;
    if crate::log::format_ts(at) != value {
        return Err(CertificateError::Format);
    }
    Ok(at)
}

fn decode<const N: usize>(value: &str) -> std::result::Result<[u8; N], CertificateError> {
    if value.len() != N.div_ceil(3) * 4 {
        return Err(CertificateError::Format);
    }
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| CertificateError::Format)?;
    if STANDARD.encode(&bytes) != value {
        return Err(CertificateError::Format);
    }
    bytes.try_into().map_err(|_| CertificateError::Format)
}

/// Replace `node.cert` only after the new bytes are durable: a crash must leave a
/// complete certificate, whose expiry still governs renewal (spec/protocol.md §2.3.1).
fn write_certificate(dir: &Path, certificate: &Certificate) -> Result<()> {
    let path = dir.join("node.cert");
    let temp = dir.join("node.cert.tmp");
    crate::durable::write_synced(&temp, &serde_json::to_vec(certificate)?).map_err(io_at(&temp))?;
    fs::rename(&temp, &path).map_err(io_at(&path))?;
    crate::durable::sync_dir(dir).map_err(io_at(dir))?;
    Ok(())
}

/// Finish a swap a crash interrupted (`spec/protocol.md §2.3`): a staging directory that
/// was never committed is discarded, and a committed one has whatever it still holds
/// moved into place. Runs before any identity file is read, so a node opens with the
/// cluster it joined and never with the one it discarded.
fn complete_adoption(dir: &Path) -> Result<()> {
    let staging = dir.join(ADOPT_STAGING);
    if staging.try_exists().map_err(io_at(&staging))? {
        fs::remove_dir_all(&staging).map_err(io_at(&staging))?;
    }
    let committed = dir.join(ADOPT_COMMITTED);
    if !committed.try_exists().map_err(io_at(&committed))? {
        return Ok(());
    }
    for file in CLUSTER_FILES {
        let from = committed.join(file);
        if from.try_exists().map_err(io_at(&from))? {
            let to = dir.join(file);
            fs::rename(&from, &to).map_err(io_at(&to))?;
        }
    }
    fs::remove_dir_all(&committed).map_err(io_at(&committed))?;
    crate::durable::sync_dir(dir).map_err(io_at(dir))?;
    Ok(())
}

/// Read at most `limit + 1` bytes of `path`, one more than any valid content, so an
/// oversized file shows as too long without being loaded whole.
fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    // Sized for the bound, so reading a private key never reallocates and leaves no
    // unwiped copy of it behind.
    let mut bytes = Vec::with_capacity(usize::try_from(limit.saturating_add(1)).unwrap_or(0));
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// z-base32 of a public key, without padding (`spec/data-dictionary.md §3.1b`).
pub(crate) fn pkarr_name(public: &VerifyingKey) -> String {
    const ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";
    let mut result = String::with_capacity(52);
    let mut bits = 0u16;
    let mut count = 0;
    for byte in public.as_bytes() {
        bits = (bits << 8) | u16::from(*byte);
        count += 8;
        while count >= 5 {
            count -= 5;
            result.push(char::from(ALPHABET[usize::from((bits >> count) & 31)]));
        }
    }
    if count != 0 {
        result.push(char::from(
            ALPHABET[usize::from((bits << (5 - count)) & 31)],
        ));
    }
    result
}

/// A key derived from the node key for one purpose, wiped on drop.
///
/// Only ever produced by [`Identity::csrf_key`]; the bytes are readable so the HMAC in
/// `http::csrf` can be keyed with them, and nothing else has a reason to look.
pub struct DerivedKey(zeroize::Zeroizing<[u8; KEY_LEN]>);

impl DerivedKey {
    /// The key bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl fmt::Debug for DerivedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DerivedKey(..)")
    }
}

/// `docs/plans/phase-1.md §2.2`: the HKDF `info` that names the CSRF purpose. A second
/// purpose gets a second string, never a reuse of this one.
const CSRF_INFO: &[u8] = b"privatium/csrf/v1";

impl Identity {
    /// The CSRF key of `docs/plans/phase-1.md §2.2`:
    /// `HKDF-SHA256(ikm = node private key, info = "privatium/csrf/v1")`, no salt.
    ///
    /// Derived, never stored: `AGENTS.md` 5 keeps secrets out of `data/`, and
    /// `spec/protocol.md §3` gives `local/` exactly one file. This is a method here so the
    /// private key itself never leaves this module — callers get a purpose-bound key and
    /// nothing they could sign with.
    #[must_use]
    pub fn csrf_key(&self) -> DerivedKey {
        let hk = hkdf::Hkdf::<Sha256>::new(None, self.signing.as_bytes());
        let mut okm = zeroize::Zeroizing::new([0u8; KEY_LEN]);
        // `expand` fails only when the output is longer than 255 hash lengths; 32 bytes is
        // not, so the empty branch is unreachable rather than an error to report.
        if hk.expand(CSRF_INFO, okm.as_mut()).is_err() {
            okm.as_mut().fill(0);
        }
        DerivedKey(okm)
    }
}

impl fmt::Debug for Identity {
    /// Hand-written so that a `{:?}` of anything holding an `Identity` cannot print key
    /// material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Read a 32-byte private key, wiping every intermediate copy.
///
/// `SigningKey` zeroizes itself on drop; these buffers are ours, so they are wiped here.
fn load_signing_key(path: &Path) -> Result<SigningKey> {
    // Bounded, so a wrong file copied into `identity/` is refused without being read whole.
    let mut raw = read_bounded(path, KEY_LEN as u64).map_err(io_at(path))?;

    if raw.len() != KEY_LEN {
        // The read stops one byte past a key, so the message takes the length on disk.
        let found = fs::metadata(path)
            .ok()
            .and_then(|metadata| usize::try_from(metadata.len()).ok())
            .map_or(raw.len(), |length| length.max(raw.len()));
        raw.zeroize();
        return Err(Error::KeyLength {
            path: path.to_path_buf(),
            found,
        });
    }

    let mut bytes = [0u8; KEY_LEN];
    bytes.copy_from_slice(&raw);
    raw.zeroize();

    let signing = SigningKey::from_bytes(&bytes);
    bytes.zeroize();
    Ok(signing)
}

/// Write a private key such as `identity/node.key` with mode `0600`
/// (`spec/protocol.md §2.1`). The caller has checked that no key exists at `path`, and the
/// root's lock keeps any other process from creating one meanwhile.
///
/// The bytes go to `<name>.tmp` first and are flushed before the rename gives them the
/// key's name, so a power cut leaves either no key or a whole one, never an empty file
/// that every later start would refuse. A temporary file an earlier write left behind is
/// removed first; it never held a key that was used.
///
/// The file is for the owner's account alone before any byte is written to it
/// ([`owner_only::new_file_options`](crate::owner_only::new_file_options)): mode `0600`
/// on Unix, and on Windows, which has no modes, an access list for the owner's account
/// and SYSTEM that inherits nothing from the folder, which in a portable folder or on a
/// second drive may let every account read. `create_new` refuses to open through a link
/// planted at the temporary name.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let temp = path.with_file_name(name);
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_at(&temp)(error)),
    }

    let mut file = crate::owner_only::new_file_options()
        .open(&temp)
        .map_err(io_at(&temp))?;
    crate::owner_only::restrict(&file).map_err(io_at(&temp))?;
    file.write_all(bytes).map_err(io_at(&temp))?;
    file.sync_all().map_err(io_at(&temp))?;
    // Windows cannot rename a file that is still open.
    drop(file);
    fs::rename(&temp, path).map_err(io_at(path))?;
    // The key's *name* has to survive a power cut too, or a first run that flushed the
    // bytes can come back without a key and mint a second identity.
    if let Some(dir) = path.parent() {
        crate::durable::sync_dir(dir).map_err(io_at(dir))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A typo in the alphabet would not fail any other test — the ID would simply be
    /// wrong forever — so the table itself is checked.
    #[test]
    fn crockford_alphabet_excludes_ambiguous_letters() {
        assert_eq!(CROCKFORD.len(), 32);
        for ambiguous in [b'i', b'l', b'o', b'u'] {
            assert!(!CROCKFORD.contains(&ambiguous));
        }
    }

    /// The derivation reads 40 bits most-significant-first. Pinning both ends of the
    /// alphabet at once would catch a reversed or off-by-one shift.
    #[test]
    fn five_bit_groups_are_most_significant_first() {
        let bits: u64 = 0b11111_00000_00000_00000_00000_00000_00000_00001;
        let mut id = String::new();
        for group in (0..ID_CHARS).rev() {
            let index = ((bits >> (group * 5)) & 0b1_1111) as usize;
            id.push(char::from(CROCKFORD[index]));
        }
        assert_eq!(id, "z0000001");
    }
}
