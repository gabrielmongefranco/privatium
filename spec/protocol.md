<!--
This file is part of Privatium
spec/protocol.md
Author(s): Gabriel Mongefranco
Created: 2026-08-28
Last Modified: 2026-12-28
Summary: NORMATIVE. Wire formats, event log, discovery, pairing, session crypto, sync.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Privatium Protocol Specification — `pv/1`

**Status:** Draft 0.1. A build that does not yet satisfy every item of §13 identifies
itself with a qualified protocol string, such as `pv/1 (partial: phase 2)`
(`spec/cli.md §1`).
**Protocol identifier:** `pv/1`

The key words MUST, MUST NOT, REQUIRED, SHALL, SHALL NOT, SHOULD, SHOULD NOT, RECOMMENDED,
MAY, and OPTIONAL are to be interpreted as described in BCP 14 (RFC 2119, RFC 8174) when,
and only when, they appear in all capitals.

---

## 1. Terminology

| Term | Definition |
|---|---|
| **Node** | One installation of the Privatium server. Owns an identity keypair. |
| **Device** | Anything that has paired with a node: a browser, a phone, another node. |
| **Owner** | The single human who controls a node. `pv/1` has no concept of multiple owners. |
| **Cluster** | The set of nodes belonging to one owner, sharing a cluster keypair (§2.3). |
| **Replica** | A client holding the full log set and materializing locally. Nodes always; native mobile optionally; browsers never. |
| **App** | A folder conforming to `spec/app-contract.md`, mounted at a slug. |
| **Slug** | An app's identifier. `^[a-z][a-z0-9-]{1,30}$`. |
| **Event** | One line of JSONL. The atom of state. |
| **Log** | `data/<slug>/log/<device-id>.jsonl`. Append-only, single-writer. |
| **Replay** | Reconstructing tables from events. |
| **Snapshot** | A materialized, immutable copy of app tables at a watermark. Cache only. |

### 1.1 Reserved slugs

`_sys`, `api`, `a`, `ws`, `static`, `health`, `pair`, `well-known`, `settings`, `skills`.
Implementations MUST reject an app folder using any of these. The last two are reserved
because they are framework route prefixes (§9.1), not because of the mount path.

---

## 2. Identity

### 2.1 Node identity

On first run a node MUST generate an Ed25519 keypair.

- Private key: `identity/node.key`, mode `0600`. MUST NOT appear in `data/`, in any log,
  in any backup export, or in any snapshot.
- Public key: `identity/node.pub`.
- **Node ID**: the first 40 bits of `SHA-256(public_key)`, encoded as 8 characters of
  Crockford Base32 (lowercase). Example: `k7m2q9xf`.

Node IDs are the `dev` value in events and the filename of that node's log files. They
MUST be treated as opaque by all other nodes.

### 2.2 Device identity

Every paired device — including browsers — MUST have its own Ed25519 keypair and its own
Node ID computed the same way. A browser generates its keypair during pairing and stores
it under the page origin, in the form §7.6 requires.

A browser that loses its keypair MUST re-pair. Implementations MUST NOT provide a recovery
path that bypasses pairing.

### 2.3 Cluster identity

A **cluster** is the set of nodes belonging to one owner. Without it, a device would have to
pair separately with every node — tedious with two machines and unworkable with a household.

- The first node generates an Ed25519 **cluster keypair**.
- **Cluster ID**: first 40 bits of `SHA-256(cluster_public_key)`, 8 characters of Crockford
  Base32. Distinct from any Node ID.
- Every node holds the cluster private key. See §2.3.3 for the trade-off.

A node generates its cluster keypair **on its first start**, before anything can pair
with it, so that the first device to pair pins a cluster key (§2.3.2) and a second node
admitted later needs no re-pairing. A node that is afterwards admitted to another cluster
(§2.3.1) discards the one it founded — permitted only while it is **disposable** — and
tombstones only that empty cluster's own `sys_cluster` row
(`spec/data-dictionary.md §3.1b`).

A node is disposable while it has paired nothing and admitted nobody since it entered
its current cluster, judged from its **own** `_sys` log segments alone: no `sys_device`
`put` for another ID after the event that last set its own `sys_node.cluster_id`. Rows
another device wrote — restored or synced in — count for nothing, which is what lets a
node rebuilt from a backup join with its data restored, and a re-founded node (§2.3.5)
join again.

**Discarding the founded cluster** replaces `identity/cluster.key`, `cluster.pub` and
`node.cert` together, in a swap a crash cannot leave half done: the three new files are
written and flushed into a staging directory beside them, `identity/adopt.tmp/`, which
is then renamed to `identity/adopt/` — the one moment the swap is committed — and from
there each file is renamed into place and the directory removed. A node that starts and
finds `identity/adopt/` MUST complete the swap before it reads any identity file, MUST
discard an `identity/adopt.tmp/` it finds, and MUST NOT found a cluster while either
exists.

A node has exactly one current cluster, selected by its verified `identity/` keys and
node certificate. The replicated registry can contain records of other clusters after a
restore or sync. Implementations MUST preserve those records and MUST NOT tombstone a
cluster merely because its private key is absent locally. A restored registry row MUST
NOT select this node's identity or establish cluster trust; the keys, certificate,
pairing and admission rules still apply. Startup MUST append any corrections needed to
this node's public identity fields and its current cluster's `pubkey` and `pkarr_name`
from the verified identity, preserving owner-set and unknown fields (§4.2).

#### 2.3.1 Admitting a node

A new node joins by pairing with an existing node using the ordinary §7 flow with
`kind = "node"`. The owner opens a pairing window **for a node** on one machine (§7.1)
and, on the other, gives the running node that machine's URL and the code
(`spec/cli.md §8`, `POST /api/v1/join` in §9.2); physical presence at both is the
authorization, exactly as for a phone. Either machine may be the one dialed: a laptop on
a LAN can dial the desktop or be dialed by it, while a machine behind a router can dial
an always-on node and cannot be dialed by it, so which of the two nodes is **admitted**
is decided by the exchange, not by which one dialed (§7.4.2).

The side that admits is the **established** one; the side admitted is the **joiner**.
After both sealed messages of §7.4.2 each side holds the other's `disposable` (§2.3) and
`expired` flags and decides the direction by one rule, in this order:

1. Both expired: refused. An expired node never admits.
2. Exactly one side expired: that side is the joiner and the other must be established
   — not disposable — or the exchange is refused. The established side then applies the
   re-admission check below.
3. Neither expired: a disposable dialer joins the node whose owner opened the window,
   even when that node is disposable too; a disposable node whose dialer is established
   joins the dialer; two established nodes are refused — two clusters are never merged,
   and the owner rotates (§2.3.5) instead.

The admitter then sends, sealed under `K_pair` and only after the joiner's signature has
verified and its key has passed the registry check (§7.4.2):

1. The cluster private key.
2. A **node certificate**: `{node_id, node_pub, cluster_id, issued_at, expires_at, sig}`
   where `sig` is the cluster key's Ed25519 signature over the other fields.
3. The instant it will record as the joiner's `paired_at`, and its own `_sys` Lamport
   counter, which the joiner folds as §4.3 folds a received counter so that everything
   it writes from here is causally after its admission.

The joiner adopts the cluster — the swap of §2.3, the `sys_node` and `sys_device`
amendments of `spec/data-dictionary.md §3.1b` and `§3.2` — **before** it answers
`joined`, and the admitter writes the joiner's `sys_device` row and `node.admitted` only
on receiving `joined`. An `admit` that draws no `joined` writes no row: the joiner, still
disposable, is joined again against a new window. The joiner writes no `sys_cluster` row
for the cluster it joined; that row is the founder's and arrives by sync.

Each side reads its own flags, its cluster and its registry's word on the other when the
exchange begins, and checks them again just before it writes. A joiner that has changed
clusters since then, or that is not being re-admitted and has paired a device or
admitted a node since then, adopts nothing and sends no `joined`. An admitter that has changed clusters, or whose registry now says something
else about the joiner, such as a revocation, writes no row. The side that owns the window
audits either refusal as one failure and closes with 4403 (§7.4.2).

`expires_at` MUST be `issued_at + 180 days`. A running node renews its own certificate at
start, once a day and after every completed sync (below), so a node in use never expires,
whether or not it has another node to sync with. A node offline longer than 180 days MUST
be re-admitted, unless no other member of its cluster exists (below).

The signed message is the JSON object `{"node_id","node_pub","cluster_id","issued_at",
"expires_at"}` with the keys in that order, no whitespace, UTF-8 — `node_pub` in base64,
the two instants spelled as §4.1 spells `ts`. `sig` is the base64 Ed25519 signature over
those bytes, and the certificate is that object with `sig` added; `sys_node.cert` holds it
base64-encoded (`spec/data-dictionary.md §3.1`). Every node holds the cluster key, so a
node renews its own **unexpired** certificate whenever fewer than ninety days remain —
at start, once a day while it runs, and after every **completed** sync: heads exchanged
for every app, every range this node asked for arrived whole, and every range it offered
accepted. A refusal is not a completion: a 409 means the peer's head moved, so the pass
stops and the next trigger starts from fresh heads (§10.2). A pass that stopped early
renews nothing. At or after `expires_at`, it MUST refuse self-renewal and require
re-admission instead, with one exception. A node whose `sys_node` table holds no other
member of its cluster MUST renew its own expired certificate, at start and at the daily
check, because no member exists that could re-admit it. Another node's row is a member
while its `cluster_id` is this node's cluster, it is not revoked as a device
(`spec/data-dictionary.md §3.2b`) and `sys_node_revocation` does not name it, whatever
its `cert_expires_at` says. That expiry stopped changing while this node was offline, so
it says nothing about whether the other node still runs: a node MUST NOT count another
node's row out because of it. A node whose own ID is in `sys_node_revocation` never
renews this way (§2.3.4).
Deleting `node.cert` renews nothing either: a node that finds it missing beside a cluster
key it did not create at this start MUST put back the certificate its own `sys_node` row
records for its current cluster, expired or not, and issues a new one only when there is
no such record, as after a first start that stopped before writing the file.

**The expired state.** A node whose own certificate has expired still starts, for its
owner alone: it answers loopback and in-process callers as the owner (§8.4), presents no
certificate on `/ws` — every non-loopback handshake is refused with close code 4403 —
opens no channel to a peer, opens no pairing window for devices, advertises with
`pair = 0`, records `cert.expired` once (`spec/data-dictionary.md §3.10`) and says so on
its settings page. For a node with another member, the way out is re-admission: the
node is joined to its own cluster again, from either side as reachability allows, and
keeps its key, its row and its cluster. When the other members are gone for good, the
owner revokes them (§2.3.4), which an expired node MUST allow, and the node then has no
other member and renews its own certificate at its next daily check or start. Its
settings page says both. A node with no other member renews its own certificate, as
above, and its settings page says so.

**Re-admission.** An admitter that finds the joiner's key already in `sys_device`,
active, with `kind = 'node'`, its `sys_node.cluster_id` the admitter's own cluster and
its `sys_node.cert_expires_at` at or before now, re-admits it: no disposability check
and no new row — the reply carries a fresh certificate and the cluster key the node
already holds, `node.admitted` says so, and the joiner replaces `node.cert` alone. A
registered key whose certificate has not expired, whose device is revoked
(`spec/data-dictionary.md §3.2b`), or whose ID is in `sys_node_revocation`, is refused
with 4403 as §7.4.2 says, and the refusal tells the owner to give the joining node a new
key; a node that wants another cluster re-founds with a new key first (§2.3.5).

An expired joiner whose key the admitter's registry does not hold belongs to another
cluster. The admitter MUST refuse it with 4403 and one audited failure, on whichever
side it admits, and MUST NOT run an ordinary admission for it. An expired joiner MUST
make the same check from its own side: it accepts an `admit` only when the cluster key
in it is the key of the cluster it is already in, and it adopts nothing otherwise.

#### 2.3.2 What devices pin

A device pairing with any node pins the **cluster public key**, not the node key.

On every subsequent connection a node presents its node certificate. The client MUST verify
the signature against the pinned cluster key and MUST reject an expired certificate. A
client that has never met a node before therefore still trusts it, provided the cluster
admitted it.

This is what makes §10.4 work: pair a phone once, and it reaches the desktop, the laptop,
and any future node without further ceremony.

A cluster-key mismatch is handled identically to a node-key mismatch (§8.1): full-screen
refusal, no override.

A certificate is dated by the clock of the node that issued it, and two computers' clocks
never agree exactly. Every verifier, whether a device at a connection, a node checking a
peer at pairing or admission, or a node reading its own `node.cert` at start, MUST accept
a certificate whose `issued_at` is up to 24 hours later than its own clock, and MUST
refuse one dated further ahead. That refusal MUST say that the two computers disagree
about the date and time, not that the certificate or the identity files are invalid. The
date is checked only once the signature has verified, so a forged certificate is refused
as forged and never reported as a clock problem. Expiry is decided by `expires_at` alone,
which stays exactly `issued_at + 180 days` (§2.3.1).

#### 2.3.3 Trade-off, stated plainly

Distributing the cluster private key to every node means **compromising any one node
compromises the cluster**. The alternative — a single signing node — would mean node
admission fails whenever that machine is off, which defeats the purpose.

For a single owner whose nodes are all machines they physically control, distribution is
correct. Implementations MUST NOT distribute the cluster key to non-node devices: phones,
tablets, and browsers receive the public key only.

#### 2.3.4 Revoking a node

Revocation writes a `sys_node_revocation` event, which replicates, beside the revoked
node's `sys_device` row marked revoked and its `sys_device_revocation` row, as for any
device (`spec/data-dictionary.md §3.1c`, `§3.2`, `§3.2b`). A
replica — a node, or a native client holding the logs — that has synced since the
revocation refuses that node: it opens no channel to it, admits none from it, and
refuses its certificate however fresh. A browser holds the cluster public key alone and
never syncs, so it is covered by the certificate lifetime below and nothing else.

A node that finds its own ID in `sys_node_revocation` stops syncing, refuses every
channel, records `node.revoked` about itself (`spec/data-dictionary.md §3.10`) and
tells its owner on its settings page. Its key is never admitted again — a registered
key is refused at pairing (§7.4.2) — and it is re-initialized instead (§2.4).

There is no CRL and no online check. The gap is bounded by the 180-day certificate lifetime:
a revoked node stays trusted by a device that never syncs, for at most that long. One case
has no bound: a revoked node that has not heard of its revocation and finds no other
member in its own `sys_node` table renews its own certificate (§2.3.1). An owner who needs
a hard cut MUST rotate the cluster (§2.3.5).

#### 2.3.5 Cluster rotation

Generating a new cluster keypair and re-admitting the good nodes invalidates every
outstanding certificate. All devices must re-pair. This is the nuclear option and the only
one available in `pv/1`.

It is a procedure, not a command. On each good node, stop it, delete its whole
`identity/` folder, and start it again. The folder holds `node.key` as well as
`cluster.key`, `cluster.pub` and `node.cert`, so each node starts with a new node key,
and so a new Node ID, founds a cluster of its own and is disposable (§2.3). The new key
is needed because every node still holds the others' old rows, and a registered key
whose certificate has not expired is refused at admission (§2.3.1). Open a window for a
node on one of them and join every other to it (§2.3.1); each joins as a new node. Then,
from the devices page, revoke every device row the old cluster had paired, the good
nodes' old IDs included: a `sys_device` row's keys are accepted by every node that holds
the row, whatever cluster it was paired into, and a `pv/1` node cannot tell an old
cluster's row from a new one by itself. Devices then pair again.

### 2.4 Key rotation

Node key rotation is not specified in `pv/1`. A node whose key is compromised MUST be
re-initialized and re-admitted. Cluster rotation is §2.3.5.

---

## 3. Storage layout

All paths are relative to the node's data root, which MUST be
`$XDG_DATA_HOME/privatium` on Linux (falling back to `~/.local/share/privatium`), the
platform equivalent elsewhere, or an owner-selected directory — named on the command
line, a `privatium-data` folder the owner created beside the executable, or one obtained
through the platform's file-chooser portal (`spec/cli.md §1`). An implementation MUST NOT
write beside its executable except into such a folder the owner made.

```
<data-root>/
├── identity/
│   ├── node.key                 Ed25519 private key, 0600, NEVER synced
│   ├── node.pub
│   ├── cluster.key              Ed25519 cluster private key, 0600, NODES ONLY
│   ├── cluster.pub
│   └── node.cert                this node's cluster-signed certificate
├── config.toml                  node configuration
├── apps/                        owner-installed app folders
│   └── <slug>/
├── data/                        ← THE ONLY THING THAT MUST BE BACKED UP
│   ├── _sys/
│   │   ├── log/<device-id>.jsonl
│   │   └── snap/
│   └── <slug>/
│       ├── log/<device-id>.jsonl
│       └── snap/<snapshot-id>/
├── local/                       node-local state, NEVER synced, NOT required for restore
│   ├── lock                     held exclusively by the process that has this root open (§3.1)
│   ├── port                     the port the running node bound (spec/cli.md §2), while it runs
│   └── state.jsonl              per-app counters, the peer hints of spec/data-dictionary.md §3.7,
│                                and the first-start question of spec/app-contract.md §9
└── cache/                       fully disposable
    ├── <slug>.sqlite
    └── ...
```

### 3.1 Rules

- A node MUST append only to `data/<slug>/log/<its-own-node-id>.jsonl`.
- A node MUST hold an exclusive lock on `local/lock` for as long as it has the root open,
  and MUST refuse to open a root whose lock another process holds: two processes on one
  root would both mint `seq` for the same log (§4.1). The lock is advisory — every writer
  goes through the node — and is released when its holder exits, so a crash leaves nothing
  stale behind.
- A node MUST NOT modify, truncate, reorder, or delete any line of any log file, including
  its own. There is one exception, and nothing else is one: on the owner's confirmed
  request, a node MAY move the bytes after the last newline of its own log file, which
  are an unfinished line and not a line of the log, into a side file beside it (§4.1). A
  node MUST NOT do this on its own, and MUST NOT move or change any byte before that
  newline.
- A node that finds its own log file replaced by one it did not write — shorter than what
  it wrote, gone, or holding other bytes where its last lines were — MUST NOT append to that
  file again until it next opens the app's log, and MUST tell the owner with a `log.replaced` audit row
  (`spec/data-dictionary.md §3.10`). The usual cause is a second computer running a copy
  of this node's data root under the same ID, with a file syncer between them (§10.5).
- A node MUST treat `local/` and `cache/` as excluded from sync and from backup.
- Deleting `cache/` and every `snap/` directory MUST result in zero data loss.

### 3.2 Log rotation

A node MAY roll its own log at a size threshold, producing
`log/<device-id>.<n>.jsonl` with `n` starting at `2`. Rolled files are still append-only
and still immutable. Readers MUST treat `log/<device-id>*.jsonl` as one logical stream
ordered by `seq`. Only those two names are segments: any other entry in `log/` — a file
syncer's temporary file or conflict copy, an editor's backup, a directory — is not part of
any stream, and readers MUST ignore it.

---

## 4. The event

### 4.1 Envelope

One JSON object per line. UTF-8. No trailing whitespace. `\n` terminated (`0x0A`, never
`\r\n`). Object keys SHOULD be emitted in the order below for greppability, but readers
MUST NOT depend on key order.

```json
{"seq":1041,"lam":8830,"ts":"2026-08-28T14:03:11.412Z","dev":"k7m2q9xf","app":"hello","op":"put","tbl":"profile","id":"01J9YQ2W7C8XKF3M0N5RTVB6ZP","d":{"display_name":"Gabriel"}}
```

| Field | Type | Req | Definition |
|---|---|---|---|
| `seq` | integer | ✔ | Per-device, per-app monotonic counter. Starts at 1. A **writer** MUST emit it gapless. |
| `lam` | integer | ✔ | Lamport counter. See §4.3. |
| `ts` | string | ✔ | RFC 3339 UTC with millisecond precision and a literal `Z`. |
| `dev` | string | ✔ | Node ID of the writer. MUST equal the log filename. |
| `app` | string | ✔ | App slug. MUST equal the containing directory. |
| `op` | string | ✔ | `put` or `del`. |
| `tbl` | string | ✔ | Table name within the app. |
| `id` | string | ✔ | Row key. Unique within `(app, tbl)` and stable across amendments to the same row. A ULID unless the table defines its own key — see below. |
| `batch` | integer | first of a batch | On the first line of a batch of two or more events, how many lines the batch has. Absent on every other line — see *Batches* below. |
| `d` | object | put | Column values. MUST be absent when `op` is `del`. |

A **reader** MUST NOT reject, reorder, or repair a `seq` gap it finds in a local log file.
Gap rejection belongs to sync (§10.2), where the missing range can actually be requested; a
reader that refuses to materialize a locally edited log turns a curiosity into an outage.

**A writer MUST NOT issue a `seq` it has issued before.** A peer that holds a writer's
line 12 refuses a second line 12 and every line after it (§10.2), so a writer that starts
again at 1 can never sync that app again. A node therefore records the highest `seq` it
has issued for each app outside `data/`, in `local/state.jsonl` (§3), and when its own
log file holds less than that record — the file was deleted, or an older copy was
restored over it — it continues after the recorded number and says so on its error
stream. The gap this leaves in its own file is the gap the paragraph above tells a reader
to accept. Every line a writer issues takes a `lam` at least as high as its `seq` (§4.3),
so a recorded number above the app's Lamport counter was never issued. A node MUST NOT
continue after such a number: it continues after its own file, says so on its error
stream, and records the number it now holds in place of the impossible one.

**A head this node cannot be sure of.** A node cannot be sure that its own head in a log
is the highest `seq` it has issued there when `local/state.jsonl` holds no record of the
log, when the record is higher than its own file, or when the record is a number no
writer could issue (above). The usual cause is a restore: `data/` copied back from a
backup, with or without `identity/`, and `local/` not copied (§3.1). A node in that state
MUST NOT append to the log until it has completed a pass (§2.3.1, §10.1) with at least
one other node that is an active member of its cluster. In that pass a peer that
holds more of this node's own log serves the missing lines, and this node receives them
into its own file under §10.2's prefix rule. The node then continues after the highest
`seq` and `lam` it holds. Whether to wait is decided by §2.3.1's count of members,
whatever another node's recorded `cert_expires_at` says, since those values stopped
changing while this node's data was away; an owner whose other nodes are gone for good
revokes them, and the node stops waiting at its next start. A node whose `sys_node` table holds no
other member of its cluster has no peer to learn its lines from, and MUST NOT wait. It
continues as the
paragraph above says, which is safe only when its `data/` is the newest copy
(`docs/backup-and-restore.md`). A node key generated at this start has issued nothing,
so a node with a new identity never waits.

A node that waits MUST record in `local/state.jsonl` that the log waits, before it records
any heads its scan recovered, and MUST clear that record only when a completed pass
confirms the log. Otherwise a node stopped before its first pass finds recorded heads
that match its files at its next start, and appends under numbers a peer may already
hold. At every start, and whenever an app is loaded again, a log whose record says it
waits waits again, whatever its recorded heads say, unless the node has no other member
to ask, in which case it does not wait and the record is cleared.

While a log waits, every read of it works as usual, and every write of this node's to it
MUST be refused with a message that says why and what to do; the data API answers 503
(`spec/data-api.md §2`), and the app's page says so too. Rows a node writes about itself,
such as audit rows, MAY be kept in memory and appended when the log opens.

This protects the numbering, not the lost lines. A peer that already holds them gives
them back as above. A peer that never received them cannot get them from this node, and
refuses the node's later lines until another peer supplies the missing range. A node
that has lost both its own log file and `local/state.jsonl` gets its lines back from a
peer of its cluster, or from the newest copy of `data/`. An older copy continues the
numbering safely only when a peer holds the rest, or under a new identity
(`docs/backup-and-restore.md`).

**On `id`.** A ULID is the default, and is what the framework mints when a caller supplies
no key. It is not the only legal value. `sys_node` and `sys_device` are keyed by Node ID
(`spec/data-dictionary.md §3.1`, `§3.2`), and `spec/lua-api.md §3.3` lets a server-side
caller pass its own key — `apps/animals` uses the constant `'cursor'` for a singleton row.
Events accepted over the HTTP data API remain restricted to ULIDs (`spec/data-api.md §2`),
because a browser client is not trusted to choose row keys.

Two writers that choose the same `id` for the same `(app, tbl)` converge on one row under
§4.5. For a deliberately shared singleton that is the intent; anywhere else it is a silent
cross-device merge, which is why minting is the default. `id` plays no part in sync itself:
§10.1 is a set union over `(dev, seq)`, and §10.6 depends only on a retry carrying the *same*
`id`, not on its shape.

**Batches.** Several events written as one act — `pv.batch` (`spec/lua-api.md §3.3`), a
data API append (`spec/data-api.md §2`) — share one `ts`, take contiguous `seq` and `lam`,
and reach the file in one write. The first line of a batch of `n ≥ 2` events carries
`"batch": n`; no other line carries the key. A reader that finds, after such a header,
fewer than `n` consecutive lines with that `ts` and a `seq` one past the previous — the
segment ended, a line with another `ts` came first, a new header began — has a batch that
reached the disk short, which a crash between the write and the disk leaves. A reader MUST
NOT materialize or serve the lines of such a batch to an app, MUST NOT remove them, and MUST
continue past them; the writer continues after them with the next `seq`, and the node
records the batch once in `sys_audit` as `batch.incomplete` (`spec/data-dictionary.md
§3.10`). A single event, a tombstone on its own, and a line appended by hand are batches of
one and carry no marker: nothing about a line a person writes changes. Sync copies short
batches byte for byte (§10.2). Every line of a short batch carries a `seq`, counts in
heads, and is copied immediately; every reader skips the batch by this same rule.

**What one append may write.** A batch reaches a peer whole or not at all and a line
reaches it whole (§10.2), so a writer MUST refuse an append whose bytes — one line, or a
batch's lines together, newlines included — exceed `api.max_body`, before writing any of
them. Bytes past that bound could never leave the node that wrote them: no page could
offer them and no peer's request body could hold them. The caller splits the batch or
stores less in one row.

**A failed append.** A writer whose write or flush fails MUST NOT append again until it
has re-read its own file: the failed line may be on disk in whole or in part, and the
next `seq` is whatever the file now ends with. A file that then ends mid-line stays
closed to writes until the owner resolves it — §3.1 forbids the writer to truncate.

**Its own file ending mid-line.** A node that opens an app's log, `_sys` included, and
finds its own file ending in the middle of a line, as a power cut, a crash or a full disk
during an append leaves it, MUST still open the log. It recovers `seq` and `lam` from the
whole lines, materializes and serves them, and MUST NOT append to that file while the
line is unfinished. It MUST tell the owner what happened and what to do: with a
`log.unfinished` alert (`spec/data-dictionary.md §3.10`) for an app, and, for `_sys`,
whose file takes no row, on its error stream and on its settings page. A refused write
says the same. While `_sys` is closed this way, the node writes none of the rows it would
record about itself, such as audit rows, until it is resolved.

The owner resolves it in one of two ways. They can finish the line, for example by
restoring the file from a backup that holds it whole (`spec/cli.md §7`). Or they can
confirm, on the settings page, that the node moves the bytes after the last newline into
a side file beside the log, named `<device-id>.jsonl.<UTC time>.incomplete`. That name is
not a segment's (§3.2), so no reader takes the side file for part of a log. This move is
the one exception to §3.1, and the confirmation needs the owner's standing and the form's
token, as every owner act does. The node then reads the log again and takes appends.

### 4.2 Forward compatibility

Readers MUST accept and **preserve** unknown top-level fields and unknown keys inside `d`.
When a node re-emits or forwards an event during sync it MUST transmit the original line
byte-for-byte. Implementations MUST NOT normalize, re-serialize, or "clean" events.

This is the mechanism by which a `pv/1` node and a `pv/2` node can share a log without
either losing information.

### 4.3 Lamport clock

Each node maintains one Lamport counter per app.

- On write: `lam = max(lam_local, lam_max_seen) + 1`.
- On receiving events during sync: `lam_local = max(lam_local, max(received.lam))`.
- On admission (§2.3.1) the joiner folds the admitter's `_sys` counter the same way,
  before it writes anything as a member.

`lam` establishes causal order. `ts` is for humans and for last-write-wins tie-breaking
only.

### 4.4 Clock hygiene

A node MUST reject on ingest any event whose `ts` is more than 24 hours in the future
relative to its own clock, and MUST record the rejection in `sys_audit`. A sync receiver
MUST store that line byte for byte; rejection applies to materialization and app delivery,
not storage or forwarding. It audits `event.rejected` once across drains and restarts.
A node SHOULD warn
the owner when its own clock appears to have moved backwards more than 60 seconds.

### 4.5 Replay and merge

To materialize table `T` of app `A`:

1. Read every event where `app = A` and `tbl = T` from every log file under
   `data/A/log/`, skipping the lines of a batch that reached the disk short (§4.1).
2. Group by `id`.
3. Within each group, order by `(lam, ts, dev)` ascending. `dev` is a deterministic
   lexicographic tie-break and carries no meaning.
4. Take the last event in each group. If its `op` is `del`, the row does not exist.
   Otherwise the row is its `d`.

Materialization projects only the columns named in `schema.sql`. This does not conflict with
§4.2: preservation is a property of the log file, which is never rewritten. Keys in `d` that
no column matches are simply not projected, and are still there the next time the log is
read. Implementations MUST NOT attempt to round-trip unknown keys through the query
engine.

Last-write-wins is at **row** granularity, not field granularity. An app that requires
field-level merge MUST model each field as its own row.

An implementation that applies events one at a time instead of replaying — as they are
appended or as they arrive from another device — MUST give the same result as the replay.
It MUST compare each event's `(lam, ts, dev)` against the current winner of its row and
apply the event only when it ranks later, for a `del` as for a `put`. An event this node
has just written needs no comparison, because §4.3 gives it the highest `lam` the app has
seen. An event left out under §4.4 for being too far ahead MUST be applied once the clock
brings it inside the horizon, because a replay at that moment would include it.

### 4.6 Deletion

`op: "del"` writes a tombstone. Tombstones are permanent; they are never garbage
collected in `pv/1`.

**An `id` the framework minted MUST NOT be reused as the key of a different row.** Once a
ULID has identified one row it identifies that row forever, deleted or not. Reusing it
would merge two unrelated histories under §4.5 — silently, and across devices, since a
tombstone written on one node and a `put` written on another converge on a single row.
Implementations MUST reject a client-supplied `id` naming a tombstoned row; §9.2's data
API is the surface where this applies, because it is the only one that accepts an `id`
from something untrusted, and it already restricts `id` to ULIDs
(`spec/data-api.md §2`).

This does **not** forbid deleting and re-asserting a *caller-chosen* key. `sys_node` and
`sys_device` are keyed by Node ID, and `apps/animals` deletes its `'cursor'` singleton at
the end of a round and writes it again at the start of the next — both blessed by §4.1.
Such a key names one logical row for the life of the app, so re-asserting it is an
amendment rather than a reuse, and §4.5 gives the expected answer with no special case.
Server-side callers choose their own keys and are trusted to mean it.

Materialization does not enforce any of this. A replay follows §4.5 over whatever survives
§4.4's clock hygiene — the only filter a reader is required to apply. §4.1's mercy for a
`seq` gap is the same principle: a reader materializes what it finds rather than judging
it. The constraint is on writers.

Implementations MUST NOT offer a "hard delete" that rewrites logs. The supported way to
destroy data irrecoverably is to destroy the `data/` directory.

**Clearing an app.** An implementation MAY offer the owner one act that deletes every
row of an app. That act MUST be a tombstone for each row whose winning event (§4.5) is a
`put`, appended through the node's own log like any other write. It MUST NOT remove or
rewrite a log file, the node's own or another device's (§3.1), and it MUST NOT reset
`seq` (§4.1). The interface MUST tell the owner, before they confirm, that the earlier
events stay in the log files until the `data/` directory is destroyed, and that the rows
disappear from every paired node and device.

A clear covers the rows the node knows when it runs. A row written on a device that has
not synced since is not deleted and appears when that device syncs. A batch of
tombstones is bounded like any other append (§4.1), so a large app is cleared in several
batches; if one fails, the batches already written stand and the act can be repeated.

---

## 5. Snapshots

Snapshots are a read-path optimization. They carry no authority.

### 5.1 Layout

```
data/<slug>/snap/<snapshot-id>/
├── MANIFEST.json
├── schema.sql          CREATE TABLE statements with the storage types
├── <table>.sqlite      one SQLite database holding that table
└── <table>.csv
```

`<snapshot-id>` MUST be `<ISO-year>-W<week>-<dev>-<hi_lam>`, e.g. `2026-W35-k7m2q9xf-8830`.
The high-water `lam` in the name means the read predicate is derivable from a directory
listing alone. `<week>` is two digits, zero-padded, as ISO 8601 spells it — `W05`,
never `W5`.

`<table>` is the table's name, which is a plain identifier (`spec/app-contract.md §4.5`),
so every file sits directly inside the snapshot folder. An implementation MUST NOT write
or read a file for a table name that is not a single path component, whether the name
comes from a schema or from a `MANIFEST.json`: it refuses to write the snapshot, and it
treats a snapshot whose manifest holds such a name as unreadable.

`<table>.csv` is RFC 4180. Its header row names `id` and then the declared columns in
order, and each record ends with LF. A NULL is an empty field with no quotes, and an empty
string is `""`. Owners open these files in a spreadsheet, so two more rules apply, and
`csv_format` 2 in `MANIFEST.json` (§5.2) names them:

1. Each CSV file MUST start with the UTF-8 byte order mark, the bytes `EF BB BF`. Without
   it, Excel on Windows reads the file in the system code page and shows non-ASCII text
   wrongly.
2. A cell of a text or JSON column whose value starts with `=`, `+`, `-`, `@`, a tab, a
   carriage return or a single quote (`'`) MUST be written with one single quote in front.
   A spreadsheet runs a cell that starts with one of the first six as a formula, and the
   quote makes it read the cell as text. A value that already starts with a single quote
   gets one too, so that removing exactly one quote on reading gives back the value. The
   text and JSON columns are `id` and every declared column that is not a `DECIMAL` (or
   `NUMERIC`), an integer type or `BOOLEAN`. That covers every type that
   `spec/data-dictionary.md §2` stores as `TEXT` apart from `DECIMAL`, and any type it does
   not list, since such a column is stored as text that nothing checks. A `DECIMAL`,
   integer or `BOOLEAN` cell MUST NOT get the quote, because a negative number starts with
   `-` and must stay a number.

### 5.2 MANIFEST.json

```json
{
  "v": 1,
  "snapshot_id": "2026-W35-k7m2q9xf-8830",
  "app": "hello",
  "created": "2026-08-30T03:00:00.000Z",
  "hi_lam": 8830,
  "hi_seq": {"k7m2q9xf": 1041, "b3nn8t2q": 87},
  "engine": "sqlite 3.53.2",
  "csv_format": 2,
  "tables": [
    {"name":"profile","rows":1,
     "sqlite_sha256":"...","csv_sha256":"..."}
  ]
}
```

`engine` is the string `sqlite ` followed by the engine's own reported version. The value
above is illustrative: it names whichever engine wrote the `.sqlite` files, and a reader
MUST NOT expect a particular version.

`csv_format` says how the CSV files are written. A writer MUST write `2`, the format §5.1
describes. Format `1` is RFC 4180 with no byte order mark and no added quotes. A manifest
without `csv_format` was written before the key existed, and a reader MUST treat it as `1`.

`hi_lam` is the highest `lam` among the events the snapshot's files hold, and `hi_seq` is the
highest `seq` per device among those same events. The marks MUST NOT cover an event the
files leave out. An event that §4.4 holds back for its `ts` is left out, so while the log
holds such an event a snapshot MUST hold only the events whose `lam` is below the lowest
`lam` held back. Every later event then stays in the log tail (§5.3), and the held-back
event joins the tail when the clock reaches it.

### 5.3 Read precedence

An implementation MUST attempt, in order, and MUST record which tier succeeded:

| Tier | Source | Condition to proceed to next tier |
|---|---|---|
| 1 | `<table>.sqlite` + log tail | file unreadable or SHA mismatch |
| 2 | CSV + `schema.sql` + log tail | CSV unreadable or SHA mismatch |
| 3 | Full log replay from `lam` 0 | (terminal) |

Tier 2 MUST create tables from `schema.sql` before loading CSV. Implementations MUST NOT
use CSV type inference: every value is typed from the declared column
(`spec/data-dictionary.md §2.1`).

Tier 2 reads the CSV files by the manifest's `csv_format` (§5.2). For `2`, it MUST skip
the byte order mark at the start of each file and MUST remove exactly one leading single
quote from each cell of a text or JSON column (§5.1) that has one, so that every loaded
value is byte for byte the value that was written. For `1`, or a manifest without the key,
it MUST load every cell exactly as stored. For any other value it MUST NOT read the CSV
files, and it treats tier 2 as unreadable.

**The log tail.** For a snapshot with high-water marks `hi_lam` and `hi_seq`, the log tail is
every event that survives §4.4 and has `lam > hi_lam`. A snapshot **applies** to a log only
when all three hold:

1. The events its `hi_seq` did not cover — `seq > hi_seq[dev]`, or a `dev` absent from
   `hi_seq` — are exactly the events with `lam > hi_lam`. An event the snapshot never saw
   whose `lam` is not above `hi_lam` is §4.1's cross-device case: the snapshot's rows carry
   no `(lam, ts, dev)` to compare it against, so no tier but the replay can place it.
2. The log holds every event `hi_seq` claims — `max(seq) ≥ hi_seq[dev]` for every `dev`
   listed. A snapshot carries no authority and MUST NOT resurrect an event the log has lost.
3. The snapshot's `schema.sql` matches the app's current declared types
   (`spec/app-contract.md §4.5`: a changed `schema.sql` rematerializes from the logs).

A snapshot that does not apply is skipped for tiers 1 and 2 and the replay is used. That is
the expected outcome, not a failure of the snapshot; falling through to tier 3
*unexpectedly* (`spec/cli.md §7`) means a snapshot that applied could not be read. The tier
used is node-local state — a fact about this node's cache — and is never an event; a tier 2
and an unexpected tier 3 are additionally recorded in `sys_audit` as `restore.tier2` and
`restore.tier3` (`spec/data-dictionary.md §3.10`).

### 5.4 Retention

- Default retention: 365 days, configurable.
- The pruner MUST NOT delete the oldest surviving snapshot for an app.
- The pruner MUST assert that snapshot retention does not exceed log retention. Because
  `pv/1` never deletes logs, this assertion always passes; it exists so that a future log
  compaction feature cannot silently cause data loss.

---

## 6. Discovery

### 6.1 DNS-SD / mDNS

Service type: `_privatium._tcp.local.`
Per-app subtype: `_<slug>._sub._privatium._tcp.local.`

A node MUST advertise the parent type and SHOULD advertise one subtype per enabled app
whose slug is ≤ 15 characters. Slugs longer than 15 characters MUST NOT be advertised as
subtypes (DNS label constraint) and this MUST be surfaced as a warning at app load.

**Host name:** the Node ID followed by `.local.`, such as `k7m2q9xf.local.`. A device on
another machine may use it as `Host` (§8.4).

**Instance name:** the owner-set display name — `sys_node.display_name`, set on the node's
settings page, the Node ID while none is set (§9.2) — ≤ 63 bytes UTF-8. Collision handling
is the mDNS stack's responsibility; implementations MUST NOT invent their own suffixing.

**TXT record keys:**

| Key | Example | Meaning |
|---|---|---|
| `v` | `1` | Protocol major version |
| `id` | `k7m2q9xf` | Node ID — the stable identifier, use this, not the name |
| `cl` | `q4w8rt2n` | Cluster ID. A client browsing for its own cluster filters on this. |
| `nm` | `Gabriel's Node` | Display name |
| `apps` | `hello,animals` | Comma-separated enabled slugs |
| `build` | `official` | `official` \| `custom` \| `fork:<name>` |
| `pair` | `0` | `1` when pairing mode is currently open |
| `p` | `8420` | HTTP port (also in SRV; TXT copy is for cheap filtering) |

Total TXT SHOULD stay under 1300 bytes so the record fits one packet. If `apps` would
exceed the budget it MUST be truncated and terminated with `,…`.

Clients MUST key discovered nodes on `id`, never on instance name. A record comes off
the network and is judged before it is kept: one whose `id`, or whose `cl` when present,
is not shaped as an ID (§2.1) is not a `pv/1` record and MUST be ignored; `nm` is read
to at most the 63 bytes an instance name may hold; and `apps` keeps slugs (§1.1) and the
truncation marker alone, to a bound the implementation states. The list of nodes seen
MUST be bounded, so a flood of invented records cannot grow it without limit.

A client that has paired MUST filter discovery results by `cl` matching its pinned cluster.
On a LAN carrying several households' nodes this is what keeps the list to your own machines
without any per-node pairing.

A node browsing is a client here: its **peers** are the records whose `cl` is its own
cluster and whose `id` is not its own, and it offers a sync pass (§10) to those and to
no other. The rest are strangers — kept by `id`, shown apart from the peers on its
settings page so an owner can see them, and never contacted.

### 6.2 pkarr — remote discovery on the mainline DHT

mDNS ends at the broadcast domain. For a client that is not on the LAN, a node publishes its
current addresses as **pkarr** records: DNS resource records signed by an Ed25519 key and
stored on the BitTorrent mainline DHT using BEP44 mutable items.

The public key *is* the name. There is no registrar, no account, no domain, and no payment.

#### 6.2.1 What is published

A node SHOULD publish a signed packet under its **node** keypair containing:

| Record | Value |
|---|---|
| `_pv.addr` | Space-separated `IP:port` list — IPv4 and IPv6 |
| `_pv.cl` | Cluster ID |
| `_pv.v` | Protocol major version |
| `_pv.relay` | Relay URL, when one is configured |

The packet MUST stay under the DHT's 1000-byte mutable-item limit. pkarr is a discovery
layer; it MUST NOT be used to carry application data of any kind.

#### 6.2.2 Republishing

DHT records are dropped after a few hours. A publishing node MUST republish on a timer, and
SHOULD republish immediately on any address change.

A consequence worth designing around: **a node that sleeps disappears within hours.** This is
correct behaviour — it prevents stale addresses — but it means a laptop is not a dependable
discovery target. An always-on node (`docs/deployment.md §2`) is.

#### 6.2.3 Privacy

Anyone holding a node's public key can resolve its current address. This is **exactly the
exposure of dynamic DNS**, where anyone holding the hostname can do the same. BEP44 targets
derive from the public key, so the keyspace is not enumerable, and records expire rather than
accumulating.

Two things implementations MUST get right:

- pkarr uses **BEP44 mutable items, not BEP5 infohash announcements.** A node is not
  announcing as a peer for any content and MUST NOT be made to do so.
- Publishing is OPTIONAL and MUST be individually disableable. A node reachable only on the
  LAN has no reason to publish, and some owners will not want to.

Implementations MAY publish under a key derived per-period from the cluster key — for example
`HMAC(cluster_key, date)` — so that an observer who learns the key once cannot track the node
indefinitely. Cluster members compute the same derivation. This is an enhancement over
plain pkarr, not part of it.

#### 6.2.4 When the DHT is unavailable

Mainline DHT traffic is UDP to many peers and resembles BitTorrent to deep packet
inspection. Corporate, campus, and hotel networks frequently block or throttle it.

Implementations MUST therefore treat pkarr as one discovery service among several and MUST
NOT depend on it alone. Running several concurrently is REQUIRED behaviour, not an
optimisation (§6.5).

### 6.3 DNS discovery

The same pkarr signed packets MAY be published to an HTTP pkarr relay that serves them over
ordinary DNS. This resolves in environments where the DHT is blocked, because it is a normal
DNS query on port 53.

- Default resolver origin is the library's public server.
- An owner MAY point this at their own pkarr relay — for example one running on their
  always-on node (`docs/deployment.md §2`).
- Records are identical in both channels; only the transport differs.

### 6.4 UDP broadcast fallback

For networks with multicast filtered or AP client isolation enabled.

- Probe: UDP broadcast to `255.255.255.255:52525`, payload the 8 ASCII bytes `PVDISCO1`
  followed by a 4-byte random nonce.
- Response: unicast UDP to the source, payload `PVDISCO1` + the same nonce + a JSON object
  with the same key set as the TXT record.
- Nodes MUST rate-limit responses to 1 per source IP per second, and SHOULD bound the
  answers sent in any second across every source and the number of sources remembered
  — a probe is twelve bytes from an address nobody verified and an answer is a kilobyte,
  so a flood of invented private addresses would otherwise make the responder an
  amplifier. A source already known keeps its answer a second while strangers are
  refused.
- Nodes MUST NOT respond to a probe arriving from outside RFC 1918 / RFC 4193 space,
  link-local space, or loopback.

### 6.5 Running discovery services concurrently

A node MUST run every configured discovery mechanism **at the same time**, not in a fallback
chain. They fail in different environments and none dominates:

| Mechanism | Reaches | Fails when |
|---|---|---|
| mDNS (§6.1) | same broadcast domain | different subnet, multicast filtered, AP isolation |
| UDP broadcast (§6.4) | same subnet | multicast and broadcast both filtered |
| pkarr / DHT (§6.2) | anywhere | DHT blocked by DPI; node asleep |
| DNS (§6.3) | anywhere | resolver unreachable |
| Static / DDNS | anywhere | address changed and DDNS not updated |

Results merge into the endpoint candidate list (§10.4) and are ordered there by last success.
A client MUST NOT wait for a slow mechanism before trying a fast one; mDNS typically answers
in milliseconds while a DHT lookup takes seconds.

### 6.6 Default ports

| Purpose | Port | Notes |
|---|---|---|
| HTTP | 8420 | Configurable. MUST be ≥ 1024. |
| UDP discovery | 52525 | Fixed in `pv/1`. |
| Peer transport (QUIC/UDP) | ephemeral | Chosen by the transport layer; not fixed |
| DHT | ephemeral | Outbound only; no inbound rule required |

---

## 7. Pairing

### 7.0 Three separate properties

Discussions of pairing routinely conflate three distinct guarantees. They are separate, they
are provided by different mechanisms, and one of them is not provided at all on one path.
Implementations MUST NOT treat them as interchangeable.

| # | Property | Question it answers | Mechanism |
|---|---|---|---|
| **1** | **Program authenticity** | Is the code I am running the real client? | App store signature, notarization, or a CA chain |
| **2** | **Device authentication** | Is this device permitted to talk to this cluster? | PAKE on first contact, pinned keys thereafter (§7.4, §8) |
| **3** | **Transport security** | Is this channel confidential and tamper-evident? | The session key derived by §8 |

Coverage by client:

| Client | 1. Program | 2. Device | 3. Transport |
|---|---|---|---|
| Native desktop / mobile | ✔ signed package | ✔ | ✔ pinned keys |
| Browser or PWA over TLS | ✔ CA chain | ✔ | ✔ TLS + session |
| **Browser over plain HTTP on LAN** | **✘ — see §7.7** | ✔ | ✔ session key |

On plain HTTP, program authenticity is absent on every load, including after pairing
(§7.7). Device authentication and transport encryption protect a genuine client; a
replacement client can steal its stored keys and act as that device.

#### Property 2 is not a separate login step

A password-authenticated key exchange performs authentication and key agreement as **one
operation**. Deriving a usable key *is* the proof that both sides held the code:

```
code (16 bits) ──▶ SPAKE2 (§7.4.1) ──▶ strong session key
                          │
                          └── produces nothing at all if either side had the wrong code
```

Implementations MUST NOT run a PAKE to establish a channel and then transmit the code as a
bearer credential to "log in." That is strictly weaker: it puts the code on the wire, makes
it replayable, and discards the property the PAKE was chosen for.

#### Effect on an untrusted device on the LAN

Discovery is public. Anyone on the network can see that a node exists (§6), and that is
inherent to mDNS. What they cannot do is get any application data:

1. They reach the node and receive the client.
2. Pairing mode is closed unless the owner opened it (§7.1), so the handshake is refused
   outright.
3. With pairing mode open, they face 16 bits, a 120-second window, rate limiting, and
   at most 15 attempts before the window closes (§7.5), which is roughly 1 in 4,400.
   A window for a node allows 5, roughly 1 in 13,000. Every attempt writes a replicated
   `sys_audit` event visible on every device the owner owns.

A guest on the Wi-Fi is a **passive** adversary, so property 1 is irrelevant to them.
Property 2 is what excludes them, and it does so on every path including plain HTTP.

### 7.1 Requirements

Pairing MUST NOT be possible unless the owner has explicitly opened pairing mode on the
node (a button press, a CLI flag, or first-run). Physical presence is the authorization.

*First-run* means a node whose `sys_device` holds no row but its own. `privatium --open`
on such a node opens one window as it starts and prints the code beside the QR code, and
never does so again once any device is paired (`spec/cli.md §2`); after that, pairing
opens only through `privatium pair` or the settings page. A QR code encodes the node's
URL and never the code: the code is on the screen, for the person standing there.

A window is opened **for devices** or **for a node** (`spec/data-dictionary.md §3.3`,
`privatium pair --node`, the devices page's *Admit a node*, `"node": true` in `POST
/api/v1/pair`). A window for devices answers `kind` `browser`, `desktop` and `mobile`
and refuses `node`; a window for a node answers `kind = "node"` alone; either refusal is
close code 4403 (§7.4.2). A window opened for a phone can therefore never hand out the
cluster key. One window is open at a time, of one kind; opening another while one is
open returns the open one, whichever kind was asked, and the object §9.2 answers with
says which kind it is.

### 7.2 The code

The pairing secret is **16 bits** of CSPRNG output. It is rendered two ways, both of which
MUST be displayed simultaneously and both of which MUST be accepted as input:

| Rendering | Encoding | Example |
|---|---|---|
| Emoji | 4 symbols from the 16-glyph set (§7.3), big-endian nibbles | 🦊 🍕 ⚡️ 🎲 |
| Words | 2 words from the 256-word list, big-endian bytes | `amber otter` |

Both encode the identical 16-bit integer. Word input MUST be case-insensitive and MUST
ignore spaces, hyphens, and punctuation.

The 256-word list is `spec/pairing-words.txt`, one word per line, index order normative;
changing it is a breaking protocol change, exactly as for the glyph set (§7.3). It was
drawn once from the EFF Short Wordlist 2.0 (CC BY 3.0 US, attributed in `NOTICE`): the
words of four to six letters, in alphabetical order, the first 256 — three words unsuited
to saying aloud skipped on review, the next taking their places. Every word is distinct in its
first three letters and at edit distance three from every other, so a screen-reader user
can abbreviate and a typo is caught rather than mis-decoded.

Implementations MUST NOT allow the owner to choose the code. It is always node-generated.

### 7.3 Glyph set

Index order is normative. Changing it changes the wire meaning of a code.

| # | Glyph | Codepoints | Label |
|---|---|---|---|
| 0 | 🦄 | U+1F984 | Unicorn |
| 1 | 🎧 | U+1F3A7 | Headphones |
| 2 | 🍕 | U+1F355 | Pizza |
| 3 | 🛸 | U+1F6F8 | UFO |
| 4 | 🎸 | U+1F3B8 | Guitar |
| 5 | 🍄 | U+1F344 | Mushroom |
| 6 | 💎 | U+1F48E | Diamond |
| 7 | 🦊 | U+1F98A | Fox |
| 8 | ⚡️ | U+26A1 U+FE0F | Lightning |
| 9 | 🌶️ | U+1F336 U+FE0F | Hot Pepper |
| 10 | 🦩 | U+1F9A9 | Flamingo |
| 11 | 🎨 | U+1F3A8 | Artist Palette |
| 12 | 🍍 | U+1F34D | Pineapple |
| 13 | 🍁 | U+1F341 | Maple Leaf |
| 14 | 🎲 | U+1F3B2 | Game Die |
| 15 | 🍓 | U+1F353 | Strawberry |

Rendering rules:

- Index 8 and 9 carry U+FE0F. Implementations MUST NOT apply Unicode normalization or any
  transformation that could strip a variation selector. Store as bytes.
- The label MUST be shown beneath every glyph on both the node display and the input pad.
  This is what makes cross-vendor rendering differences a non-issue.
- No ZWJ sequences, no skin-tone modifiers, no flags. Do not add any.
- Index 10 (🦩, Emoji 12.0, 2019) has the narrowest device support. If tofu is reported it
  is the designated replacement candidate; replacing it is a **breaking protocol change**.

### 7.4 Handshake

Transport: WebSocket at `/ws/pair`, or an equivalent framed channel on native transports.

1. Client connects. Node responds with its protocol version and Node ID.
2. Both sides run a balanced PAKE keyed on the 16-bit code. **`pv/1` uses SPAKE2 as
   RFC 9382 specifies it, over edwards25519, with the `M` and `N` that RFC gives for
   edwards25519** — one PAKE, because two implementations have to agree on it to pair.
   An earlier draft allowed CPace beside it; it is not permitted. Augmented variants
   (SPAKE2+, RFC 9383) MUST NOT be used: the code is ephemeral and single-use, so there
   is no verifier to protect and augmentation buys nothing. §7.4.1 fixes the parameters.
3. On success both sides hold a shared secret `K_pair`.
4. Over `K_pair`, each side sends its Ed25519 public key and X25519 public key. The
   transcript MUST bind the node's static public key.
5. Both sides persist the other's static keys. The node writes a `sys_device` event.
   The client pins the cluster public key (§2.3.2, §7.6) and keeps the node's
   certificate.
6. The code is marked consumed. It MUST NOT be reusable.

#### 7.4.1 SPAKE2 parameters

The ciphersuite is SPAKE2 over edwards25519 with SHA-256, HKDF-SHA256 and HMAC-SHA256,
following RFC 9382 §3 with the choices below. Every one of them is wire meaning.

- The client is `A` and the node is `B`. `A` is the byte string `"pv/1 device "`
  followed by the client's Ed25519 public key in base64; `B` is `"pv/1 node "` followed
  by the node's Ed25519 public key in base64. Both static keys are in the transcript,
  which is how step 4's binding is met.
- `w` is `HKDF-SHA256(ikm = the code as two bytes, big-endian; salt = empty; info =
  "pv/1 pake w")`, 64 bytes of output read as a little-endian integer — as RFC 8032
  reads a scalar — and reduced modulo the order of the prime-order subgroup. A
  memory-hard function adds nothing to sixteen bits (`spec/data-dictionary.md §3.3`).
- `pA = w·M + x·G` and `pB = w·N + y·G`, with `x` and `y` fresh CSPRNG scalars; `K` is
  computed with the cofactor, as RFC 9382 §3.2 computes it.
- In the transcript `TT` (RFC 9382 §3.3, eight-byte little-endian lengths), `pA`, `pB`
  and `K` are the 32-byte point encodings of RFC 8032 and `w` is the 32-byte
  little-endian scalar.
- `Ke ‖ Ka = SHA-256(TT)`, sixteen bytes each. `KcA ‖ KcB = HKDF-SHA256(salt = empty,
  ikm = Ka, info = "ConfirmationKeys")`, sixteen bytes each. `cA = HMAC-SHA256(KcA, TT)`
  and `cB = HMAC-SHA256(KcB, TT)`. `K_pair` is `Ke`.

#### 7.4.2 Messages on `/ws/pair`

JSON text frames until `K_pair` exists, then the binary frames of §8.3 keyed by
`HKDF-Expand(HKDF-Extract(salt = "pv/1 pair", ikm = K_pair), info = "pv/1 c2s" |
"pv/1 s2c", 32)`, with §8.3's counters from zero.

```
node   → {"v":1,"id":"k7m2q9xf","pub":"<node Ed25519, base64>","open":true}
client → {"v":1,"dev":"b3nn8t2q","pub":"<client Ed25519, base64>","kind":"browser","pA":"<base64>"}
node   → {"pB":"<base64>","cB":"<base64>"}
client → {"cA":"<base64>"}
node   → sealed {"x25519":"<base64>","cert":"<base64>","cluster_id":"q4w8rt2n","cluster_pub":"<base64>"}
client → sealed {"x25519":"<base64>","label":"Pixel 9","ua":"<user agent, or absent>","signed_sessions":true}
```

- `open: false` is followed by close code 4404: pairing is closed (§7.1).
- `kind` is `browser`, `desktop`, `mobile` or `node` (`spec/data-dictionary.md §3.2`).
  A `kind` the open window was not opened for is refused with close code 4403 before
  the attempt is counted (§7.1).
- `dev` MUST be the Node ID §2.1 derives from `pub`; a mismatch is close code 4400.
- `signed_sessions` is optional. A client sends `true` to declare that it will sign the
  confirm of every session it opens (§8.3), and it MUST send `true` only when it holds
  its private keys in a form that scripts in the page cannot read (§7.6). The node
  records `true` in the device's `sys_device` row. An absent field means `false`. The
  node ignores the field from a client of `kind` `node`.
- The client verifies `cB` before sending `cA`; a `cB` that does not verify is the
  wrong code, and the client says so and closes without sending `cA`. The node verifies
  `cA` before it sends anything sealed; a `cA` that does not verify is audited as a
  failure and closed with 4401, and one that cannot be read is a failure in the same
  way, closed with 4400. Either can be the fifth failure that replaces the code (§7.5).
- An attempt (§7.5) is counted when the node accepts a `pA`, before it answers: the
  answer already tells the client whether its code matched, so a client that never sends
  `cA` has still spent a guess. A code whose five attempts are spent is replaced before
  the refusal, so 4429 names a code that no longer exists. When that code was the last
  the window may issue (§7.5), the window closes instead: that refusal is still 4429,
  and every later connection is refused with 4404. A connection refused before its `pA`
  is accepted — pairing closed, the two-second rule, a malformed message, another
  pairing operation running (§7.5) — is not an attempt and writes no `sys_audit` row,
  which keeps a stranger's connections out of a replicated table; a client that goes
  away after `pA` without a `cA` is a failed attempt, and the transport reports it as
  one.
- An accepted `pA` is an attempt against that code and that window and no other. A `cA`
  that arrives after five failures replaced the code is refused with 4429, and one that
  arrives after another device consumed the window, after the window expired, after the
  owner closed it, or after the window closed for attempts (§7.5) is refused with 4404,
  whatever window is open by then — in each case before the message is read and before
  anything is sealed; a sealed message that arrives after the window closed is refused
  the same way, before it is opened, and writes no row. Each such refusal is audited as
  one failed attempt. A client that goes away after its window closed is audited the
  same way, and neither counts against a window opened since.
- A node SHOULD bound the time a handshake may take and close a peer that falls silent,
  counting nothing and writing no audit row for it: the exchange is machine-paced, since
  the person has already typed the code when the socket opens. The reference node
  allows thirty seconds from its hello to the client's sealed message.
- The node writes the `sys_device` row from the client's sealed message — `kind`,
  `replica` (`false` for a browser), both public keys, `paired_at`, `paired_via`,
  `user_agent`, `label` — then marks the code consumed and closes the window. A device
  key already in `sys_device`, active or revoked, is refused with 4403: a key is never
  registered twice, and a device that lost its pairing generates a new one (§7.6).
- Once the row is written the node closes the socket with code 1000. That close is the
  client's only sign that it is paired, because a refusal can still follow its sealed
  message. The reference client stores its pairing (§7.6) only on code 1000 and keeps
  nothing of an attempt that ends any other way.

The code, either rendering of it, and `w` appear in no message. An implementation MUST
be able to show that from a transcript.

**A node as the client** (`kind = "node"`, §2.3.1). Messages 1–4 are unchanged: the
dialer's `dev` is its Node ID, its `pub` its node Ed25519 key, and its `x25519` the
static §8 derives. What is added, for this kind alone and never for a browser:

```
node   → sealed {"x25519":…,"cert":…,"cluster_id":…,"cluster_pub":…,
                 "sig":"<base64>","disposable":true,"expired":false}
client → sealed {"x25519":"<base64>","label":"<sys_node.display_name, or absent>",
                 "sig":"<base64>","disposable":false,"expired":false}
admitter → sealed {"cluster_key":"<base64 of the 32-byte Ed25519 seed>","cert":"<the
                   joiner's certificate, base64>","paired_at":"<RFC 3339 UTC>","lam":<integer>}
joiner   → sealed {"joined":true}
```

- `sig` is the sender's Ed25519 signature over the PAKE transcript `TT` of §7.4.1, by
  the key its `pub` named — the hello's for the node, the client start's for the client.
  Each side verifies the other's before it reads anything else in the message; a
  missing or failing signature is close code 4403 and one audited failure, and nothing
  is sealed after it. This is proof of possession: the certificate about to be issued
  names that key, and the `sys_device` row about to be written is keyed by it.
- `disposable` and `expired` are the sender's own state (§2.3, §2.3.1), and the two
  pairs decide the direction by §2.3.1's rule. The client's message carries no `ua`.
- The window is consumed at the client's sealed message, as for every kind; the
  admitter's `admit` and the joiner's `joined` follow on the same frames, counters
  continuing. The node's registry check — a registered key refused unless it is
  re-admission (§2.3.1) — is made after the client's message is read and before
  anything is sealed for it, on whichever side admits. Refusals after message 6 are
  close code 4403, one audited failure each, naming the reason; a peer that falls
  silent is dropped by the same bound as before and audited as abandoned.
- `joined` is sent only after the joiner has verified `admit` — the certificate under
  the public half of `cluster_key`, that half against the `cluster_pub` it was sent when
  the node admits, and against its own cluster's key when the joiner is expired
  (§2.3.1), `cert.node_id` its own — and adopted the cluster. The admitter closes
  with code 1000 once it has written the row.

The cluster private key crosses a network here and nowhere else, under `K_pair`, to a
peer that has proven its key and passed the registry check (§2.3.3).

### 7.5 Constraints

- Code TTL: 120 seconds. MUST be enforced node-side.
- Maximum attempts per code: 5. On exhaustion the code is destroyed and, while the
  window may issue another, a new one is issued.
- Maximum codes per window: 3 for a window for devices, 1 for a window for a node. When
  the last code is exhausted the node MUST close the window and MUST NOT issue another
  code. Nothing pairs until the owner opens a new window (§7.1). A device window
  therefore accepts at most 15 attempts and a node window at most 5, whatever number of
  source addresses the attempts come from. A node window gets the smaller number
  because admission hands over the cluster private key (§2.3.1).
- Failed attempts MUST be rate-limited to no more than 1 per 2 seconds per source. A
  source is an IPv4 address, or the /64 prefix of an IPv6 address: one machine usually
  holds a whole /64, so a limit per IPv6 address would limit nothing. An IPv4-mapped
  IPv6 address (`::ffff:a.b.c.d`) is counted as its IPv4 address.
- A window that closes for attempts MUST produce one `sys_audit` event of kind
  `pair.expired` with `"reason": "attempts"` in its detail, and MUST NOT name a code.
  The node SHOULD tell the owner why the window closed. The reference node answers
  `GET /api/v1/pair` (§9.2) with `"closed": "attempts"` until the window's own expiry.
- Every pairing attempt, success or failure, MUST produce a `sys_audit` event. An
  attempt is a `pA` the node accepted (§7.4.2).
- A node MUST run at most one pairing operation at a time: a join it dials (§2.3.1), or
  an exchange on `/ws/pair` from the moment it would accept the `pA` until the exchange
  ends, whatever the window's kind. Two that overlapped would each act on what the node
  was when it began, such as its cluster or whether it may still join another. While one
  runs, a `pA` on any other connection is refused with close code 4429 before it is
  accepted, so it is not an attempt and writes no `sys_audit` row, and a join the owner
  asks for is refused before anything is dialed. Both refusals say that the node is busy
  with another pairing. A peer cannot keep the node busy without spending attempts,
  because the operation begins only with a `pA` the node accepts.

### 7.6 Persistence and re-pairing

After a successful pairing a client stores its own long-term keypair and the pinned cluster
public key, and uses them on every subsequent connection with no code and no prompt. This is
the smart-television model: pair once, trusted thereafter.

- Browsers MUST store these under the page origin (§2.2). On a secure context that
  offers Ed25519 and X25519 through `crypto.subtle`, a browser client SHOULD create both
  private keys as non-extractable keys, keep them in IndexedDB, and declare
  `signed_sessions` when it pairs (§7.4.2). Everywhere else the private keys are stored
  as bytes, in `localStorage` or IndexedDB, where any script in the page can read them.
  The reference client does both: key objects in IndexedDB when the browser offers
  them, and one `localStorage` entry otherwise. Its `localStorage` entry holds the
  public keys and the pinned node and cluster keys in both cases.
- A non-extractable key cannot be copied out of the browser, but any script that runs
  in the page can still ask the browser to use it. The X25519 key agreement returns the
  static shared secret `ss` of §8 to such a script, and with `ss` alone a session can be
  opened from another machine. This is why a client that holds non-extractable keys
  MUST also sign each session (§8.3): the signature covers a value the node chose for
  that one connection, so it cannot be made in advance or used again.
- Native clients MUST use platform secure storage — Keychain, Keystore, or the OS keyring.
- A client that loses this material MUST re-pair. Implementations MUST NOT provide a recovery
  path that bypasses pairing.
- Each device is its own `sys_device` row and is revocable independently. A laptop browser
  and a phone browser are two devices.

**Browser storage is per-origin.** A device paired at `http://192.168.1.5:8420` has no
credential at `https://node.example.com` and must pair again. This is the strongest everyday
argument for exposing one resolvable name across every path (§10.8).

### 7.7 Program authenticity on the plain-HTTP path

Every load over plain HTTP can expose the client to replacement by an active on-path
attacker, including after pairing. The bootstrap document, its integrity metadata and
the JavaScript that checks the pinned keys all arrive over that same unauthenticated
transport. Replacement JavaScript runs under the page origin and can read the stored
device keys, impersonate the device and read its data. Pairing need not be open.
Implementations MUST state this exposure and MUST NOT limit it to first pairing.

With genuine client code running, the PAKE authenticates pairing, the pinned keys
authenticate subsequent sessions, and the encrypted channel protects application data
from passive interception. A substituted node is refused (§8.1). This does not establish
the authenticity of the code performing those checks. An integrity hash delivered in a
replaceable bootstrap document cannot authenticate that document or its client.

Every page, fragment and API call travels inside the channel (§8.3). The genuine client
pins scripts and stylesheets it re-creates to bytes obtained through that channel.
A module imported by a script carries no such integrity; this applies to framework
modules as well as app modules. These protections do not close bootstrap replacement
on any visit. Implementations MUST NOT claim the plain-HTTP client is equivalent to an
installed SSH client whose executable is already trusted.

The no-domain, no-account plain-HTTP path remains supported. Independently authenticated
client delivery, such as a signed native client or an authenticated transport on every
visit, closes the bootstrap gap; using it only for initial pairing does not protect a
later plain-HTTP visit.

An implementation SHOULD show this notice on its plain-HTTP pairing screen and on the
page where paired devices are managed, in words written for the owner rather than for a
security reader: **“Use Privatium only on a network you trust, such as your home Wi-Fi.
Your data travels between your devices without anyone being able to listen in. But on a
network you share with strangers, someone could change the pages you open and read your
data.”** The notice MUST say that someone on the network could change the page and read
the owner's data, and MUST NOT present the risk as one that ends once a device is paired.
It need not say "every visit" in so many words; the wording above does not.

A paired device loads a bootstrap document on every full-page navigation (§8.3.1) and
replaces it with the page it asked for. The bootstrap MUST NOT present the disclosure, or
any other text of its own, as an interstitial on each of those navigations; a pairing
screen the bootstrap carries MAY show it, since that screen appears only when the device
holds no pairing. Until the requested page arrives or the pairing screen is needed, the
bootstrap SHOULD show nothing, so moving between pages looks like moving between pages.

### 7.8 No verification string

`pv/1` deliberately has **no** short-authentication-string confirmation step. The PAKE
authenticates both parties; an attacker without the code cannot complete the handshake, so
a SAS adds no security. Implementations MUST NOT add one. (Against the one attack a PAKE
cannot stop — the substituted client of §7.7 — a SAS is also useless, because the attacker's
client renders whatever it likes.)

---

## 8. Session cryptography

After pairing, every session uses the pinned static keys. No code is involved.

```
ss     = X25519(my_static_priv, their_static_pub)
salt   = SHA-256(sorted(node_id, device_id) || "pv/1 session")
prk    = HKDF-Extract(salt, ss || X25519(my_eph_priv, their_eph_pub))
k_c2s  = HKDF-Expand(prk, "pv/1 c2s", 32)
k_s2c  = HKDF-Expand(prk, "pv/1 s2c", 32)
AEAD   = ChaCha20-Poly1305, 96-bit nonce = 32-bit direction tag || 64-bit counter
```

- This is structurally Noise_KK. Implementations MAY use a Noise library instead of the
  above and MUST document which.
- ChaCha20-Poly1305 is REQUIRED rather than AES-GCM because browser clients have no
  hardware AES available through pure-JS implementations.
- Nonce counters MUST NOT repeat under a key. Rekey or reconnect before exhaustion.
- Browser clients MUST use audited pure-JS implementations for every step a plain-HTTP
  origin performs. `crypto.subtle` is unavailable on plain-HTTP origins, so pairing and
  the session MUST work without it. A browser client on a secure context uses
  `crypto.subtle` only for operations with its own two long-term private keys (§7.6).
- `crypto.getRandomValues` IS available on insecure origins and MUST be the CSPRNG source.

A node's X25519 static key is derived from its node key and never stored:
`HKDF-SHA256(ikm = node private key, salt = none, info = "privatium/x25519/v1")` — the
derivation its CSRF key already uses, with its own `info` string, so `identity/` holds no
file for it (§3). A device generates an X25519 keypair beside its Ed25519 one and stores
both (§7.6).

### 8.1 Pinned key mismatch

If a peer presents a static public key that differs from the pinned value, the client MUST
refuse the connection, MUST display a full-screen non-dismissible warning naming the node
and both key fingerprints, and MUST require explicit re-pairing to proceed. It MUST NOT
offer a "continue anyway" affordance.

### 8.2 Transport exemptions

When the transport already provides authenticated encryption bound to the peer's identity
— Tailscale, TLS from a trusted CA, or a Tor onion service — the session layer MAY be
skipped. Implementations MUST NOT skip it on plain HTTP under any circumstances. On plain
HTTP the session layer is the channel of §8.3, and §8.4 says what may travel outside it.

### 8.3 The channel — `/ws`

On plain HTTP the session layer is a WebSocket at `/ws` carrying encrypted frames, and
every request a paired client makes travels inside it. The channel is an adapter over the
one request/response interface every route answers (`docs/decisions/0003`); it defines no
route of its own.

**Handshake.** Two JSON text frames, then binary frames only:

```
client → {"v":1,"dev":"b3nn8t2q","e":"<client X25519 ephemeral, base64>"}
node   → {"v":1,"id":"k7m2q9xf","e":"<node X25519 ephemeral, base64>","cert":"<node certificate, base64>"}
client → sealed, c2s, counter 0: {"confirm":"<hex SHA-256 over the two text frames' bytes, in order>","sig":"<base64; signed sessions only>"}
```

The static keys are the X25519 keys exchanged at pairing (§7.4); both sides derive the
keys above. The node MUST close with code 4403 on a `dev` that is not an active,
unrevoked `sys_device` row with an X25519 key — its own row included, since a node never
pairs with itself — and on a confirm that does not open, before it answers a hello in
the first case. A device is revoked when its row carries `revoked_at`, or when
`sys_device_revocation` or `sys_node_revocation` names it
(`spec/data-dictionary.md §3.2b`). A later put of the row that lacks `revoked_at`, from a
node that had not heard of the revocation, does not make it unrevoked. The node MUST
apply the same test again before it answers each request on an open channel, so a
revocation that reaches it by sync refuses the device's next request. The exception is
a node peer remembered at admission: while no `sys_device` row for its ID exists, its
pinned X25519 key in the local peer hint MAY admit a node session. Any existing row
supersedes the hint, including a malformed, non-node, or revoked row;
`sys_node_revocation` and `sys_device_revocation` MUST override both sources.
A node SHOULD bound the time the handshake may take and close a peer
that falls silent; the reference node allows ten seconds. A node SHOULD also bound how
many sockets may be in the handshake at one time, in total and from one source address,
because a socket can send a frame as large as a request (below) before the node knows
who sent it. A socket past the bound is closed with code 4429 before its hello is read,
and its client MAY open a new connection later. The reference node allows 32 in total,
and 8 from one address that is not its own machine; a session that is open counts
toward neither. It refuses a hello or a confirm longer than 8192 bytes. The client MUST verify `cert`
against its pinned cluster public key before it sends the confirm, and MUST treat a
failure as §8.1. The session is the connection: no cookie carries it, and a new
connection is a new handshake.

**Signed sessions.** A device that declared `signed_sessions` at pairing (§7.4.2) MUST
add `sig` to its confirm: the Ed25519 signature, made with its device key and encoded
as padded base64, over the UTF-8 bytes of `pv/1 confirm ` (with the trailing space)
followed by the 64 hexadecimal characters of `confirm`. The node's hello carries a fresh
ephemeral key and the node's ID, so a signature fits one connection to one node. When
the device's `sys_device` row holds `signed_sessions = true`, the node MUST close with
code 4403 if `sig` is absent, is not a 64-byte signature, or does not verify under the
row's `ed25519_pub`. For any other device the node does not verify `sig`. A node built
before this field existed ignores both the declaration and the signature, so the
refusal holds only on nodes that implement it; an owner who relies on it updates every
node in the cluster. A pairing made without the declaration keeps working unsigned, and
the device gains the protection only by pairing again with new keys.

**Frames.** One AEAD ciphertext per WebSocket binary message. The nonce is the 4-byte
big-endian direction tag — `1` client to node, `2` node to client — followed by the
8-byte big-endian counter, from zero, incremented per frame in that direction. No
associated data. A side whose counter reaches 2³² MUST close the connection rather than
continue or rekey in place.

**Plaintext.** `[u32 big-endian length of json][json][payload]`. `json` carries `id`,
chosen by the client and unique for the life of the connection, and `kind`:

| `kind` | Direction | `json` also carries | `payload` |
|---|---|---|---|
| `req` | c2s | `method`, `path` with its query, `headers` | the whole body, at most `api.max_body` |
| `res` | s2c | `status`, `headers` | none |
| `chunk` | s2c | — | a piece of the body, in order |
| `end` | s2c | — | none |
| `cancel` | c2s | — | none; the node abandons that response |

A node closes the connection on a message larger than `api.max_body` plus 65556 bytes,
the most a head and the framing around it can add, and answers a `req` that fits but
whose body is larger than `api.max_body` with 413. A browser therefore refuses a request
whose body is larger than `api.max_body` before it sends it, and answers that request
with a 413 of its own, so the connection and the other requests on it go on. It learns the
value as `max_body` from the `/api/node` of the app the request is for
(`spec/data-api.md §4`). A `req` whose head and body together are at most 65536 bytes
always reaches the node whatever its `api.max_body`, so a browser that does not know the
value yet MAY send it and leave the 413 to the node.

A `req` is answered by one `res`, zero or more `chunk`s and one `end`. Answers to
different ids MAY interleave, which is what lets a stream (`spec/data-api.md §3`) share a
connection with a page. A `chunk` from the client — a streamed request body — is reserved
and refused in `pv/1`. The node treats a decoded request as authenticated as `dev`,
applies the token rule of `spec/lua-api.md §4.1` unchanged, and does not apply the
cross-site refusal of `spec/data-api.md §2.1`, which no channel request can carry.

**Integrity.** A document the node sends through the channel MUST carry `integrity` on
every external script and stylesheet the framework itself names. A client MUST set
`integrity` on every same-origin external script and stylesheet element it re-creates,
computed from bytes it received through the channel. An explicitly permitted remote
resource MUST instead have an integrity value supplied by the authenticated document;
without one the client MUST refuse to render it. Inline scripts remain subject to the
app's declared CSP permissions (`spec/app-contract.md §5.4`). Imported modules retain
the limitation of §7.7.

#### 8.3.1 Full-page response handoff

A browser MUST create a fresh bootstrap document for full-page navigation, using the
destination app's declared CSP. Ordinary GET navigation then fetches the requested page
through a fresh channel. HTMX fragments and data API calls do not replace the document.
Replacing HTML in the previous document cannot reset its CSP or module map.

An in-document page swap (`spec/lua-api.md §4.1`, `navigation = "swap"`) is a fragment
request under this rule, because it never leaves the app whose policy and modules the
document already has. A boosted request is in scope only when its URL is on the document's
origin, beneath the mount the frame names in `data-pv-mount` (`/a/<slug>/` in host mode,
`/` in solo mode), outside every framework prefix of §9.1 (`/settings`, `/api`, `/skills`,
`/static`, `/ws`), and outside the mount's own `api/` and `static/`, which are the data
API and the app's files rather than pages. A client MUST treat any other boosted request,
and any boosted request not made from inside the frame's boosted main region, as
full-page navigation: a fresh document under the destination's own policy. One function
in the framework's `chrome.js` holds the rule; it is applied by the frame on plain HTTPS
and loopback, and by the channel client before it bridges a request. A request in scope
travels over the channel like any HTMX request, GET or not. When the client follows a
redirect for a boosted request it sends `HX-Boosted` along with `HX-Request`, so the
destination answers with its whole page; the handoff below stays for requests out of
scope.

For an already-produced full-page response, a client MAY request a handoff:

| Frame | Additional fields | Meaning |
|---|---|---|
| `req` | `navigation: true` | A non-GET, non-HEAD request whose full-page response may need a fresh document |
| `res` | `handoff: "<ULID>"` | Original status and headers; body retained on this node, followed by `end` on this request id |
| `resume` | `handoff: "<ULID>"` | A new request id; attach to the retained response and receive ordinary `res`, `chunk`, `end` frames |
| `release` | `handoff: "<ULID>"` | A new request id; discard a retained response and receive 204 `res`, `end` |

`resume` and `release` carry no payload or other optional fields. A handoff reference is
a canonical ULID, not an authentication credential. It MUST travel only inside the
encrypted channel or per-tab browser storage, never in a URL, log or error. The browser
MUST NOT store the form body or rendered response for this handoff. It MUST remove the
reference before attachment and MUST NOT repeat the original request automatically.

The node MUST reserve capacity before dispatching a navigation request. Capacity is
32 retained or reserved responses per node and 4 per authenticated device; exhaustion
answers 429 without dispatching the request. The original request goes through `handle`
exactly once. A redirect needs no handoff: the client follows it as ordinary navigation.
Other responses are retained as streaming bodies in RAM, without polling or copying
the body into a disk cache or a growing buffer. They expire 120 seconds after the
response becomes available. Expiry, release and node shutdown MUST drop the body.

Attachment MUST require a newly authenticated, active device with the same device ID,
static key and node identity as the originating session. It MUST consume the reference
atomically and MUST NOT execute `handle` again. A wrong caller MUST NOT consume another
device's response. Missing, expired or consumed references answer 409, explaining that
the original operation may have completed and must be checked before resubmission.
Losing a response MUST NOT roll back or remove an appended event. No event deduplication
table or acknowledgement log is introduced.

The destination bootstrap's CSP MUST use the app's existing permissions, without
widening the framework default. The authenticated response policy may further restrict
it. The response's scripts and styles follow §8.3's integrity rules before execution.

### 8.4 What plain HTTP serves

An authenticated node session MUST be confined to the three sync routes of §9.2,
`/api/v1/health`, and `/api/v1/manifest`. Every other request from that session MUST
answer 403, including app routes, settings, skills, pairing, and joining. A node
session cannot become owner standing.

To a peer that is not loopback and holds no session, a node on plain HTTP MUST answer
only:

- the **bootstrap document** — the client script, a `<noscript>` explanation, the path
  that was asked for, and no application data, §9.2 applying to it — for a `GET` or
  `HEAD` whose `Accept` names `text/html`;
- `/static/*`, and a mounted app's `static/` and `web/` files, which are code and carry
  no application data;
- `/api/v1/health` and `/api/v1/manifest`;
- `/ws/pair` and `/ws`.

Everything else is 403. A request from **this machine** — a loopback peer, or a peer
address that is one of the node's own interface addresses — whose `Host`, when present,
names this machine the same way, and a call made in-process, are the node's owner and
see every route with no session. The `Host` rule is what defeats a browser resolving an
attacker's name to this machine: such a request connects from here and names the
attacker's domain. A transport §8.2 exempts serves as it did before the channel existed.
A node in the expired or revoked state (§2.3.1, §2.3.4) answers its owner this way and
nobody else.

A peer that is not this machine and holds no session gets even the bootstrap set only
when its `Host` names this node. A node MUST answer 403 to such a request, before any
upgrade of `/ws` or `/ws/pair`, unless its `Host` is one of these, each with or without
a port:

- a loopback name or address, as for the owner above;
- one of the node's own interface addresses;
- the host name of the node's mDNS record, its Node ID followed by `.local` (§6.1);
- a name the owner lists under `[node] allowed_hosts` in `config.toml`
  (`spec/cli.md §2`). An entry without a port matches every port.

Letter case and a final dot do not count, and a request with no `Host` is refused. The
refusal MUST say that the address is not one this node answers to, and that the owner
can add the name to `allowed_hosts`. This rule is what defeats DNS rebinding from
another machine. A web page whose own name an attacker pointed at the node sends that
name as `Host`, and its `Origin` names the same host, so the `Origin` rule below lets it
through.

A browser names the page that opens a WebSocket in the `Origin` header. A node MUST
answer 403 to an upgrade of `/ws/pair` or `/ws` whose `Origin`, when present, is anything
other than `http://` or `https://` followed by exactly the request's `Host`. A page sends
the `https` form when a proxy that holds a certificate serves the node under that host.
Such a proxy has to run on another machine, pass `Host` through unchanged, and have its
name listed under `[node] allowed_hosts`. The paragraphs above refuse a request that
connects from this machine and names another host, and one from another machine that
names a host this node does not answer to.

A proxy, tunnel or port forward on the node's own machine connects from loopback for
whoever reached it, so its requests would otherwise pass for the owner's. A request from
this machine MUST answer 403, whatever its `Host`, when it carries a header such a
program adds. Those headers are `Forwarded`, `Via`, `X-Forwarded-For`,
`X-Forwarded-Host`, `X-Forwarded-Proto`, `X-Real-IP` and `CF-Connecting-IP`. The refusal
MUST say that the proxy has to run on another machine.

The node can recognize such a program only by those headers. One that adds none of them
lets any visitor take owner standing. If it rewrites `Host` to this machine's name, as an
nginx `proxy_pass` does by default, every request it carries is the owner's. If it passes
`Host` through, as port forwards such as `ssh -R` and `socat` and tunnels in TCP mode do,
a visitor gets it by sending this machine's name as `Host`. While owner standing rests on
the peer address and `Host`, a node cannot tell such a program from the owner's own
browser, so the documentation tells owners never to run one on the node's machine.

---

## 9. HTTP interface

### 9.1 Route namespaces

The framework reserves six prefixes and hands everything else to apps.

| Prefix | Owner | Notes |
|---|---|---|
| `/` | framework | Shell and app launcher in host mode. **In solo mode this is the app's root.** |
| `/settings` | framework | Node settings, devices, apps, backup |
| `/api/v1/*` | framework | §9.2 |
| `/skills/*` | framework | Skill bundles for assistants (`spec/cli.md §6`) |
| `/static/*` | framework | Shell assets and `pv.js` |
| `/ws` | framework | The pairing handshake and the channel (§7.4, §8.3); the reserved slug `ws` (§1.1) covers the mount |
| `/a/<slug>/**` | **the app** | Everything beneath a mount point |

**The framework does not define an app's routes.** A Tier 1 app registers its own with
`pv.get`, `pv.post`, and so on (`spec/lua-api.md §3.1`); a Tier 2 app serves its `web/`
directory and defines its own paths. Beneath `/a/<slug>/` only `api/` is reserved, for the
data API (`spec/data-api.md`), and it is resolved before a Tier 1 route table or a Tier 2
`web/` is consulted. In solo mode the mount is `/`, so `/api/…` is the solo app's data API
too; `/api/v1/*` (§9.2) stays the framework's.

**Framework prefixes take precedence in both modes.** In host mode this never arises, since
apps live under `/a/<slug>/`. In solo mode the app owns `/`, so an app route matching a
reserved prefix — `pv.get('/settings')`, say — is shadowed. Implementations MUST resolve in
favour of the framework and MUST warn at load, naming the route and the prefix. It is a
warning rather than a refusal because the same app is legal in host mode. A Tier 2 app's
routes are the paths under `web/`, so what is shadowed there is a top-level entry named
after a prefix — `web/settings/`, `web/static/` — and the warning names it the same way.

`/static/*` is the one prefix with a fall-through. The framework answers from its own
embedded assets, and in solo mode a name it does not have is served from the mounted Tier 1
app's `static/` (`spec/lua-api.md §2`) — `url('/static/app.css')` has to reach the app's
stylesheet when the mount is `/`. The framework's names still win, since they are tried
first; a Tier 2 app's `web/static/` is shadowed as above.

An earlier draft listed fixed `/v/<view>`, `/f/<form>`, and `/x/<action>` routes. Those
belonged to a declarative tier that was removed (`spec/app-contract.md §1`), and
implementations MUST NOT reintroduce them.

In solo mode the mount prefix is absent and the app owns `/` directly, which is why every
internal link MUST go through `url()` or `pv.url()` rather than a literal path.

The result of `url(path)` MUST stay on the node, whatever `path` holds. Both functions drop
the slashes, backslashes, spaces and control characters at the start of `path`, because a
browser reads `\` as `/` and ignores a tab or a newline, so in solo mode
`url('\\other.example')` would otherwise be `//other.example`, another site. An app can
then pass a value from a request, such as a page to return to, through `url()` without
sending the browser to another site.

### 9.2 API routes

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/v1/health` | none | Liveness. Returns `{"v":1,"id":"..."}` only. |
| GET | `/api/v1/manifest` | none | Node ID, display name, app index, `pair` flag (below). No data. |
| POST | `/api/v1/pair` | owner | Open a pairing window: `{"ttl": seconds, "node": false}` in, both optional; the code in both renderings, the URL, `expires_at` and `node` out (§7.1, `spec/cli.md §8`) |
| GET | `/api/v1/pair` | owner | The open window, the same object — or `null`. A window that closed for attempts carries `"closed": "attempts"` until its expiry (§7.5), and its `emoji`, `labels` and `words` hold empty strings. A consumed window carries `consumed_by`, `consumed_at` and `outcome`: `paired` for a device; for a node `pending` from the client's sealed message until the admission ends (§7.4.2), then `admitted` when this node admitted the other, `joined` when this node joined the other's cluster, or `failed` with `failure`, one sentence saying why. A surface that follows the window MUST NOT report a success while `outcome` is `pending` or `failed` |
| POST | `/api/v1/join` | owner | Join a cluster: `{"url": "http://host:port", "code": "<two words, or four labels>"}` in; the outcome — the cluster ID, the peer, which side joined — out, or the refusal by name (§2.3.1, `spec/cli.md §8`). Read as `application/json`, bounded as `/api/v1/pair`'s body is; the code never appears in a URL, a log or an error |
| GET | `/ws/pair` | code | Pairing handshake |
| GET | `/ws` | session | Encrypted application channel |
| GET | `/api/v1/sync/heads?app=` | node session | `{dev: seq}` for one app, or `{slug: {dev: seq}}` without `app` |
| GET | `/api/v1/sync/pull?app=&dev=&after=` | node session | Raw NDJSON page with `pv-next` and `pv-head` headers (§10.2) |
| POST | `/api/v1/sync/push?app=&dev=` | node session | Bounded raw NDJSON body; new head or atomic refusal (§10.2) |

`owner` is the node's own standing of §8.4 — a request from this machine or an
in-process call — the only caller that may open pairing or join a cluster; a session is
refused whatever its device. A sync route requires an active node session; a paired
browser, native device session, or owner without a node session MUST receive 403.

Unauthenticated endpoints MUST expose no application data of any kind. `/api/v1/manifest`
returns app slugs and titles because discovery requires them; it MUST NOT return row
counts, timestamps of last activity, or any app content.

The manifest is one JSON object:

```json
{"v":1,"id":"k7m2q9xf","name":"Study","apps":[{"slug":"hello","title":"Hello","icon":"chat-heart"}],"pair":false}
```

- `name` is `sys_node.display_name` (`spec/data-dictionary.md §3.1`); while the owner has
  set none it is the Node ID, so a client always has something to show.
- `apps` lists the apps a device could open — those with a mount in the node's current
  mode — as `slug`, `title` and `icon` (the `app.toml` icon name, absent when none). In
  solo mode that is the one app.
- `pair` is whether the node is accepting a pairing at this moment (§7.1: pairing requires
  explicit owner action). A build without pairing reports `false`.

### 9.3 Headers

- `Cache-Control: no-store` on every response containing app data — which is every
  response except the framework's own embedded assets under `/static/*` and the skill
  documents under `/skills/*`, neither of which carries any. App responses, the shell's
  pages, and `/api/v1/*` all carry it.
- An embedded asset at its fixed path, `/static/pv.js` say, and each skill document and
  the bundle under `/skills/*`, carry `Cache-Control: no-cache` and a strong `ETag`, and a
  request whose `If-None-Match` names that tag is answered `304` with no body. The same asset is also served under a content-addressed
  prefix, `/static/<build>/<name>`, where `<build>` identifies this build's asset set and
  changes whenever any asset does; that path carries `Cache-Control: public,
  max-age=86400, immutable`. The framework's own pages, the bootstrap included, MUST name
  the assets they load under the content-addressed prefix, so a browser keeps them for a
  day and a new build is never served a cached copy that fails its integrity hash. Apps
  keep the fixed paths this specification gives them. A prefix that is not this build's
  is not a framework asset and falls through as `§9.1` describes.
- `Content-Security-Policy: default-src 'self'; script-src 'self'; object-src 'none';
  base-uri 'none'; form-action 'self'; frame-ancestors 'none'` — as written, on every
  response the framework itself renders, which is why the shell keeps its scripts and
  styles in files under `/static/` and inlines nothing. An app response carries the
  app's own policy (`spec/app-contract.md §5.4`): this one with `script-src` scoped to the
  app's path, widened only by its `[permissions]`, and never relaxed for anything else.
- `X-Content-Type-Options: nosniff`
- `Referrer-Policy: no-referrer`

All four are on every response, including refusals and errors.

In solo mode, when the app at `/` declares `permissions.cross_origin_isolated`
(`spec/app-contract.md §5.4`), every response of the origin — the framework's own
included, since both headers are document-level and the solo app owns the origin — also
carries `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy:
require-corp`. Never in host mode, where the loader refuses the permission.

---

## 10. Sync

### 10.1 Model

Sync is a set union over `(app, dev, seq)` identities. There is no conflict resolution step; conflict
is impossible because logs are single-writer and append-only.

```
A → B  GET /api/v1/sync/heads?app=hello
B → A  {"k7m2q9xf": 1041, "b3nn8t2q": 87}
A      for each dev where A.head[dev] > B.head[dev]:
A → B    POST /api/v1/sync/push?app=hello&dev=<dev>  (seq > B.head[dev])
A      for each dev where B.head[dev] > A.head[dev]:
A → B    GET /api/v1/sync/pull?app=hello&dev=<dev>&after=<A.head[dev]>
```

`heads` without `app` MUST include every valid slug under `data/`, mounted or not,
including `_sys`. A filtered unknown app answers `{}`; unseen devices are omitted.
A pass exchanges the union of both app lists, `_sys` first. Requests and responses
travel inside the encrypted channel of §8.3, using its existing frames.

For A's own device the pass differs. Where B holds more of A's own log than A does, or
where A's writer for that log waits for a pass (§4.1), A pulls B's copy from `after=0`
and compares it with its own file before anything else in that log (§10.2). Otherwise,
the first time A's running node meets B's copy of A's own log in an app, A pulls B's
last line of it and compares it with the same line of its own file, writing nothing.
When the two differ, A pushes nothing of that log to B.

### 10.2 Requirements

- A receiver MUST validate the whole range before writing any of it. On envelope lines,
  `dev` and `app` match the destination, the envelope parses, and `seq` is exactly
  `head + 1`. Lines without a `seq` pass through in position and count toward the line
  bound: `api.max_body` bytes, newline included. Validate app and device names before
  constructing a path; `_sys` is the only reserved slug allowed.
- A receiver MUST refuse a gap, duplicate, or reversal rather than append out of order.
  A refused push answers 409 with `seq` naming the first offending envelope and `head`
  the unchanged durable head, nothing written. The next pass requests the missing range
  from fresh heads. A 409 does not complete a pass.
- The sync receiver is the ONLY component that appends another device's lines to
  `data/<app>/log/<origin-dev>.jsonl`. It MUST refuse its own device's file, with one
  exception. While this node's writer for a log is closed, it MAY receive its own lines
  that a peer holds, from a page it pulled itself, and only when its own file is a byte
  prefix of the peer's copy from the first line on. It writes only the part past its
  file's end, validated as any origin's range is. Only the origin produces those lines;
  the receiver produces none of its own. A new slug creates its log directory without
  mounting an app. A push of this node's own file is always refused (403, below).
- A pass that finds a peer holding more of this node's own log than this node does,
  as after an older `data/` was restored, closes this node's writer for that log first
  and then compares the two as above. When the peer's copy differs from this node's own
  file, because it holds another line under one of this node's `(dev, seq)` or because
  the file is not a prefix of the copy, the node MUST NOT append to that log for as long
  as it runs. It MUST NOT change its own file (§3.1). It records the peer's head as a
  number it has issued (§4.1). A later start finds the same difference: it waits for a
  pass when that head is above its own file, and otherwise its first pass with the peer
  compares the peer's last line of the log (§10.1) before it pushes anything of that
  log. It MUST tell the owner what happened and what to do, which is to restore the
  newest backup or to start with a new identity and join: on its error stream, on the
  app's page, and once with a `log.diverged` audit row
  (`spec/data-dictionary.md §3.10`). For `_sys`'s own log the row cannot be written. The
  pass with that peer MUST carry on with the remaining apps and devices, and MUST NOT
  complete. A pass with another peer MUST still compare that peer's copy the same way,
  and refuses the log only when that copy differs too.
- A receiver MUST NOT re-serialize, normalize, or remove anything. It copies the segment
  as the origin holds it, short batches included (§4.1). Each short-batch line has a
  `seq` and counts in heads. Every reader skips the batch by §4.1. The receiver audits
  `batch.incomplete` once per segment and offset, across drains and restarts.
- A trailing complete line without a `seq` travels with the origin's next envelope,
  not before. Such corruption changes neither cache while it waits. A torn partial line
  is not yet a line and waits until the origin terminates it.
- A foreign file ending mid-line MUST be completed only when its bytes are a strict
  prefix of the full line received from the origin. Append only the missing suffix.
  Otherwise refuse without writing and report the segment and offset to the owner;
  never truncate or expose an internal path to a channel client. The reference node
  records `sync.diverged` (`spec/data-dictionary.md §3.10`) the first time a log is
  refused this way, and again only after a range for that log has landed.
- A range starts with the lines without a `seq` that follow the receiver's head
  envelope. A write that stopped part-way can leave some of them whole in the copy.
  The receiver writes only the part of the range it does not already hold byte for
  byte, and looks for a torn line's full form after those lines, so its copy stays the
  origin's bytes.
- `pull` with `after=0` begins at the first envelope. A data page consists of the
  envelope lines with `seq` in `(after, pv-next]`, plus every line without a `seq`
  before or between them in file order. `pv-head` is the origin head at the frozen read
  boundary, and `pv-next` is the last envelope sent. When nothing remains both equal
  the head and the body is empty. No data page contains zero envelope lines.
- Choose `pv-next` to keep the page within `api.max_body` when possible and always
  include at least one envelope. A page MUST NOT end inside a batch: end before a
  header whose batch would not fit. §4.1 bounds a batch at `api.max_body`, so one always
  fits; preceding bounded filler plus one envelope or batch can require up to twice
  `api.max_body`. The client MUST bound its page read at that plus the channel head
  allowance (64 KiB and 20 framing/encryption bytes). Refuse a range that cannot fit
  that bound.
- A log written before that bound, or by hand, may still hold a range no page can offer
  and no request body can hold. It is refused for that log alone: the pass MUST carry on
  with the remaining apps and devices, and MUST NOT complete (§2.3.1), so nothing renews
  on it. A complete line beyond the bound still counts in heads. A log whose head cannot
  be read, such as one that ends in an unfinished line of `api.max_body` bytes or more,
  is left out of heads and refused in the same way by the node that holds it. A refusal
  names the operation, never a line's contents.
- A client MUST refuse a non-progressing page (`pv-next <= after`), an inconsistent
  head, heads JSON beyond 1 MiB, or more than 1024 pages for an app/device in a pass.
  Repeat pulls until `pv-next == pv-head`. Reads freeze the complete-line boundary of
  each segment, so concurrent appends do not extend an in-flight response. The node
  freezes it between its own writes, for a page it pushes as for one it serves, so a
  page never ends inside a batch that is still being written.
- The reference node gives one peer at most five minutes of a pass, so a peer that
  answers slowly cannot hold up the others. A peer that has not finished by then is
  refused, and the pass does not complete. The ranges already received are kept, and
  the next pass continues from fresh heads.
- A push MUST be `application/x-ndjson` (otherwise 415), at most `api.max_body` bytes
  (otherwise 413), and newline terminated. Empty input is a no-op. Success answers
  200 with `{"head": seq}` after durable receipt. Invalid or missing query values
  answer 400; a push to this node's own file answers 403.
- Received ranges MUST update caches from replay order (§4.5), fold accepted Lamport
  counters (§4.3), and publish each accepted event to app subscribers. Short batches
  and rejected future events produce no app callbacks or append frames.
- Peer heads, endpoint attempts, where served pages ended, and when a pass with each
  peer last completed and why the latest did not (§10.4) are node-local, in memory in
  the reference node, rebuilt at start. They MUST NOT be events or sync. A page that
  follows another starts where that one ended, after checking that the line there is
  still the envelope it ended with, so a catch-up does not read the log from its start
  for every page. The receive inbox holds at most 64 items (received pages, control
  records, and requests to freeze a log the node is about to push) and drains `_sys`
  before apps. No outbox dedupe table, transaction ID, or second cursor is involved.

### 10.3 Multi-node clusters

Because logs are single-writer and append-only, a cluster of nodes needs no coordination and
no primary. Every node holds every log it has seen; sync is a union.

**Worked example — the power-cut case.** Desktop and laptop are both nodes. Power fails;
the desktop stays off, the laptop's battery keeps it up. The phone, having pinned the cluster
key (§2.3.2), discovers the laptop over mDNS and syncs to it: the phone's own log lines are
written to `data/<app>/log/<phone-id>.jsonl` on the laptop. When the desktop boots it sees a
peer with higher heads for `<phone-id>` and pulls the missing range.

No conflict is possible at any point, because the phone remained the only writer of its own
log. The desktop being days behind is not a special case — it is the ordinary `seq` catch-up
in §10.1.

Implementations MUST NOT designate a primary, elect a leader, or treat any node's copy as
authoritative.

### 10.4 Endpoint selection and failover

A client keeps a **candidate endpoint list**, one entry per reachable path. The node
rebuilds it in memory from local hints and discovery at start:

```json
{"url":"http://192.168.1.5:8420","kind":"lan-ip","last_ok":"2026-08-28T14:03:11Z","rtt_ms":4}
```

`kind` is one of `lan-mdns`, `lan-udp`, `lan-ip`, `pkarr`, `dns`, `ddns`, `tunnel`,
`vpn`, `p2p`, `relay`, `static`, in that order. The reference node bounds the list to
64 candidates per peer; only LAN discovery and remembered URLs are implemented.
Discovery answers are not authenticated, so a full list makes room for a new address
by dropping the one offered longest ago among those that never answered. An address
that never answered and was not offered again for six hours is dropped too.

Requirements:

- Order by `last_ok` descending, then by `kind` in the order above. Recency beats category:
  the endpoint that worked a minute ago is the best guess now.
- Connect timeout MUST be short — 2500 ms RECOMMENDED — so a dead endpoint fails over
  quickly rather than hanging. Total attempt budget across all candidates SHOULD be ≤ 10 s.
- A node re-attempts on discovery, explicit `sync_now`, and a sixty-second timer after
  a peer has answered. Automatic sync also runs at startup and one second after local
  appends settle, or five seconds after the first of them when they do not settle;
  discovery is checked every five seconds. A peer whose pass did not complete is tried
  again after five seconds, then after thirty seconds, then every sixty seconds until a
  pass with it completes, whether or not any peer has answered yet. A node whose first
  pass failed at startup, as when the network was not yet up, therefore still syncs
  while idle, with no discovery and no local appends. Network-change and foreground
  triggers are a native client's responsibility (Phase 4).
  A client MUST NOT rely on a background timer alone.
- After exhausting candidates, enter offline mode (§10.6) rather than blocking the UI.
- Discovery results merge into the list; they do not replace it.

Only known peers in this node's cluster are dialed. A successful alternate after failure
records `endpoint.failover` with the endpoint kinds, without URLs. The first authenticated
contact per peer per process records `sync.peer_seen` once.

The reference node keeps, for each peer, when a pass with it last completed and the fixed
reason the latest pass did not, and shows both to the owner next to the peer on the
devices page. When three passes in a row with a peer do not complete, which takes at
least the first two retries above, it records `sync.incomplete` once, naming the
operation that was refused and never a line's contents. It records it again only after a
pass with that peer has completed.

**Browser clients are restricted to their own origin.** An HTTPS page cannot fetch an
`http://` LAN endpoint — mixed content forbids it — so a browser client MUST hold exactly
one endpoint, its own origin. Multi-endpoint failover is a native-client capability. See
§10.7.

### 10.5 Transports

| Transport | When | Notes |
|---|---|---|
| HTTP on LAN | Peers on the same network | Discovered by §6.1, §6.4 |
| Direct peer (QUIC) | Peers anywhere | Hole punching after §6.2/§6.3 discovery; relay fallback (§10.5.1) |
| HTTP over VPN / tunnel | Peers anywhere | Tailscale, Cloudflare, or the owner's own |
| HTTP via DDNS + certificate | Peers anywhere | DuckDNS or a real domain with DNS-01 |
| File sync | Any | Syncthing, rsync, or a USB stick on `data/`; no protocol involvement |

#### 10.5.1 Relay fallback

Hole punching does not always succeed — symmetric NAT and carrier-grade NAT, which is
standard on mobile carriers, are the common failures. When it fails, traffic is relayed.

A relay MUST NOT be able to read anything it forwards. Transport encryption is end-to-end
between peers, so a relay sees ciphertext, source and destination addresses, and timing.

Implementations MUST allow the relay to be configured, and SHOULD encourage an owner with an
always-on node to run their own (`docs/deployment.md §2`). A default public relay is
acceptable as an unconfigured fallback and MUST be disableable.

**A relay is a strictly better trust position than a node.** A relay holds nothing and can
decrypt nothing; a node holds a full plaintext replica. An owner with one machine to spare
should run a relay on it before considering a full node there.

File-level sync is a legitimate transport precisely because of the single-writer rule. A
node MUST notice a segment that another program created, grew or replaced under `data/`,
and re-materialize, before it next answers a request that reads that app. Comparing the
size of each segment with what the tables were built from, at each request and at each
stream keepalive, is enough; no filesystem watcher is required. A segment copied while
its last line was still being written is read to its last whole line, as any torn tail is
(§4.1). A segment of another device that the node cannot open or read, such as a file a
sync program keeps online only, MAY be left out of an app's log until it can be read. A
node that leaves one out MUST NOT count it as read, so it reads the segment at its next
start or once the segment changes, and MUST tell the owner once with a `log.unreadable`
warning (`spec/data-dictionary.md §3.10`) that names the device. A node MUST NOT leave out
a segment of `_sys`, because that segment may hold the revocations that decide who may
connect (§2.3.4). It stops instead, with a message that says why. A folder is kept in
step by file sync or by network sync (§10.2), never both, because the two would be two
writers of one device's file.

**An always-on machine is the RECOMMENDED answer to remote access**, and it can serve up to
four independent functions. Each is separately enableable; none is a protocol-level role.

| Function | What it does | Holds data? |
|---|---|---|
| **Relay** | Forwards ciphertext when hole punching fails (§10.5.1) | No |
| **pkarr relay / DNS** | Serves signed discovery packets over DNS where the DHT is blocked (§6.3) | No |
| **Certificate host** | A real domain with an ACME certificate, giving browsers and PWAs a usable HTTPS origin (§10.8) | No |
| **Full node** | An ordinary cluster member holding a complete replica | **Yes** |

The first three hold no application data and can decrypt nothing. **The fourth holds a full
plaintext replica and is the one to think hardest about** — an owner may reasonably run the
first three and decline the fourth.

Implementations MUST NOT give any node a protocol-level distinction. If a "server" role, a
leader election, or an authoritative-copy check appears anywhere, that is a defect.

### 10.6 Offline behaviour

A client that cannot reach any endpoint queues writes in an **outbox** and replays them on
reconnection, in the order they were queued.

The outbox requires no deduplication table, no transaction identifiers, and no
acknowledgement protocol, because **ULIDs make replay idempotent at the row**: a write that
may or may not have landed carries the same `(app, tbl, id)` on retry, and row-granularity
last-write-wins (§4.5) converges to one row either way — never two. Implementations MUST
NOT add a dedupe mechanism; doing so indicates a misunderstanding of §4.5.

Whether a write *did* land is decided by reading the log, never by remembering — and the
node reads it, under the lock in which it appends, immediately before appending. A queued
entry carries the Lamport high-water mark the client held when it queued it and, for each
row the client had read or written, the rank `(lam, ts, dev)` of that row's winning event
as the client last saw it; the replay carries both (`spec/data-api.md §2`, `since` and
`base`). For each event the node reads the row's events ranked past its `base`, or past
the mark where the client never saw the row. It MAY first read the rank of the row's
current winner from its cache, while the cache matches the log: an event ranks past `base`
exactly when the winner does, and a `lam` is past the mark exactly when the winner's is,
so a row whose winner is not past either has nothing to read. An exact copy of the client's event means it
landed — the node wrote it and the response was lost — and nothing is appended. Another
event on one of its rows means a newer change the client did not see, and the whole entry
is refused and reported to the app, never written over that change — a row the client
read is judged by what it read, so an unrelated read that moved the mark hides nothing.
No event on any row means it is appended. That read is the whole of the bookkeeping, and
it is not remembered either: the client remembers what it read, never what landed.

A browser client is not a device (§10.7): it holds no log and stamps nothing, so what it
does send is stamped by the node as it arrives, and what it cannot do is overwrite what
it did not see. A native replica's own log carries its own `lam` and merges by causal
order under §4.5 instead.

Reads in offline mode come from whatever the client cached. A client MUST show its offline
state explicitly and MUST NOT present stale data as current.

### 10.7 Client capability tiers

Not every client can do everything. What a client can do is a property of its runtime, not
of its configuration.

| Capability | Node | Native desktop | Native mobile | PWA / browser |
|---|---|---|---|---|
| Full replica (holds logs, materializes) | ✔ | ✔ | OPTIONAL | ✘ |
| mDNS / DNS-SD browsing | ✔ | ✔ | ✔ | ✘ — no browser API exists |
| UDP broadcast fallback | ✔ | ✔ | ✔ | ✘ |
| Pinned TLS / raw sockets | ✔ | ✔ | ✔ | ✘ — needs a CA in the trust store |
| Direct peer transport (§10.5) | ✔ | ✔ | OPTIONAL | ✘ |
| Multi-endpoint failover (§10.4) | ✔ | ✔ | ✔ | ✘ — single origin |
| Background sync | ✔ | ✔ | ✔ | ✘ on iOS |
| Durable storage | ✔ | ✔ | ✔ | ⚠ iOS evicts after ~7 days unused |

The first row is the significant one. **A browser client cannot find a node** — the user
supplies an address. Native clients discover it. That capability gap, not rendering, is what
justifies native shells.

A native mobile client MAY be a full replica by embedding the core library. It is not
required to be, and the default is a caching client with an outbox. Implementations MUST
declare which they are in `sys_device.replica` so a peer knows whether to offer sync.

#### 10.7.1 Where an app renders

Orthogonal to the capability table above, and frequently confused with it.

| | Rendered by | Delivered as | Offline reach |
|---|---|---|---|
| Tier 1 | the node | HTML | Cached pages and an outbox only |
| Tier 2 | the client | HTML, JS, WASM | Full, against the local replica |

Both are delivered dynamically and update as soon as the node's files change. Neither
requires rebuilding or redistributing a client.

Implementations MUST NOT ship a client that downloads and executes a Tier 1 app's Lua
locally. The exemption permitting dynamic delivery on restrictive platforms covers scripts
executed by the platform web view; native interpreters running downloaded source do not
qualify. Tier 2 already occupies the permitted path.

A generic client SHOULD therefore present itself as a client for the owner's own node, which
is what it is, rather than as a host for third-party applications.

### 10.8 The origin problem

A client that reaches a node at `http://192.168.1.5:8420` on the LAN and
`https://node.example.com` on cellular is talking to **two different origins**. For a browser
client that means a different service worker, a different storage bucket, and a different
session — switching networks does not degrade the app, it becomes a different installation.

Two mitigations, and an implementation SHOULD support both:

1. **Native clients own their storage** and merely swap endpoints (§10.4). Network
   transitions are invisible.
2. **One resolvable name for every path** — a DNS name answering with the LAN address at home
   and a reachable address away — gives a single origin, LAN latency at home, and a working
   PWA on cellular. The node answers that name only once the owner lists it under
   `[node] allowed_hosts` (§8.4). Note that some routers' DNS-rebind protection strips
   private addresses from responses; document this rather than working around it.

Implementations MUST NOT attempt to work around mixed-content restrictions, and MUST NOT
present a browser client with an endpoint list it cannot legally use.

---

## 11. Onion service

A node MAY host a Tor onion service in-process via `arti-client` with the
`onion-service-service` feature. When enabled:

- The `.onion` address MUST be displayed in settings and offered as a QR code.
- The onion service MUST route to the same HTTP server and MUST NOT bypass authentication.
- Implementations MUST NOT enable the `static` cargo feature (it pulls in native-tls);
  use `rustls`.
- `arti-client` may terminate the process on an obsolete-consensus signal. It MUST run
  supervised such that this does not take down the node.
- Nodes MUST also document the manual alternative (a `HiddenServicePort` directive in a
  system `torrc`) so owners can opt out of the bundled implementation entirely.

---

## 12. Version negotiation

- The major version appears in the mDNS TXT `v` key and the `/api/v1/` path prefix.
- A node MUST refuse a session with a peer advertising a different major version and MUST
  say so in plain language.
- Minor additions MUST be backward compatible by §4.2 (preserve unknown fields).
- `app.api` in an app manifest declares the framework API the app was written against. A
  node MUST refuse to load an app declaring a higher `api` than it implements.
- `api` names the version of `spec/app-contract.md` — its `api = 1` — and MUST be a
  positive integer. A build that speaks `pv/1` implements `api = 1` whether or not it
  satisfies every item of §13; the qualifier `spec/cli.md §1` puts on `--version` is a
  statement about conformance, not about which contract an app may target.

---

## 13. Conformance checklist

An implementation claiming `pv/1` conformance MUST satisfy all of:

- [ ] Deleting `cache/` and all `snap/` directories loses no data (§3.1, §5)
- [ ] Never writes to a log file for a device other than as specified in §10.2
- [ ] Preserves unknown envelope and `d` fields byte-for-byte (§4.2)
- [ ] Lamport counter is monotonic across restart and sync (§4.3)
- [ ] Rejects events > 24h in the future (§4.4)
- [ ] Row-granularity LWW ordered by `(lam, ts, dev)` (§4.5)
- [ ] Three-tier read fallback, with the tier used recorded (§5.3)
- [ ] Never prunes the oldest snapshot (§5.4)
- [ ] Advertises `_privatium._tcp` with the full TXT key set (§6.1)
- [ ] pkarr packets stay under 1000 bytes and carry no application data (§6.2.1)
- [ ] pkarr publishing is optional and individually disableable (§6.2.3)
- [ ] Uses BEP44 mutable items, never BEP5 infohash announcements (§6.2.3)
- [ ] Republishes pkarr records on a timer and on address change (§6.2.2)
- [ ] Runs all configured discovery mechanisms concurrently, not chained (§6.5)
- [ ] UDP fallback refuses non-private source addresses (§6.2)
- [ ] Pairing requires explicit owner action (§7.1)
- [ ] Pairing code is node-generated, 16-bit, 120s TTL, 5 attempts (§7.2, §7.5)
- [ ] Both emoji and word encodings accepted (§7.2)
- [ ] Variation selectors preserved on glyphs 8 and 9 (§7.3)
- [ ] No SAS confirmation step exists (§7.8)
- [ ] The pairing code is never transmitted as a bearer credential (§7.0)
- [ ] Pairing state persists per origin; loss requires re-pairing with no bypass (§7.6)
- [ ] A client declares `signed_sessions` only when scripts cannot read its private keys (§7.4.2, §7.6)
- [ ] A device that declared `signed_sessions` is refused without a valid confirm signature (§8.3)
- [ ] Plain-HTTP pairing screens disclose the property-1 gap (§7.7)
- [ ] Pinned key mismatch has no override path (§8.1)
- [ ] Session layer never skipped on plain HTTP (§8.2)
- [ ] Plain HTTP from a non-loopback peer serves only the bootstrap set (§8.4)
- [ ] A peer on another machine whose `Host` does not name this node is refused, the bootstrap set included (§8.4)
- [ ] A request from this machine that carries a proxy's forwarding header is refused, whatever its `Host` (§8.4)
- [ ] Framework-named scripts and stylesheets carry integrity through the channel (§8.3)
- [ ] Unauthenticated endpoints leak no app data (§9.2)
- [ ] Sync rejects `seq` gaps (§10.2)
- [ ] Refuses apps declaring a higher `api` (§12)
- [ ] Cluster private key never leaves nodes; devices receive the public key only (§2.3.3)
- [ ] Node certificates expire at 180 days and renew at start, daily and on sync (§2.3.1)
- [ ] A device pinned to a cluster trusts a node it has never met, if signed (§2.3.2)
- [ ] Cluster-key mismatch has no override path (§2.3.2, §8.1)
- [ ] Discovery filters by TXT `cl` once paired (§6.1)
- [ ] No node is designated primary or authoritative (§10.3)
- [ ] Endpoint failover uses ≤2500 ms connect timeouts; nodes re-attempt on discovery and explicit sync, native clients on network change (§10.4)
- [ ] Browser clients hold exactly one endpoint (§10.4, §10.8)
- [ ] Outbox replay relies on ULID idempotency, with no dedupe table (§10.6)
- [ ] `sys_device.replica` declared accurately (§10.7)

---

## 14. Open questions

Tracked, not decided. Do not implement speculatively.

1. **Log compaction.** `pv/1` never deletes events. A decade of daily use is perhaps tens
   of megabytes of text, so this is likely fine forever. If it is not, compaction must be
   designed together with a retention assertion (§5.4).
2. **Field-level merge.** Row-granularity LWW is a real limitation for concurrently edited
   free text. An `automerge`-backed column type is the likely answer, at the cost of a
   binary blob inside `d`.
3. **Sharing.** Multi-owner is out of scope. When it arrives it will need a capability
   model, not an ACL bolted onto `sys_app_grant`.
4. **Key rotation** (§2.3).
5. **Node key rotation** (§2.4) and a real revocation mechanism narrower than the 180-day
   certificate window (§2.3.4).
6. **NAT traversal.** Direct peer connections between nodes on different networks are not
   specified. The recommended answer is an always-on node (§10.5) or a VPN. Hole punching is
   a native-client capability that MAY be added without a protocol change, since it is a
   transport for the same §10.1 union.
7. **App data migrations.** Reserved, not implemented (`spec/data-dictionary.md §3.11`).
   The constraint is already fixed — a migration transforms events at replay and never
   mutates a log — but the transform language is undesigned, deliberately, until a real case
   exists.
8. **Attachments.** Binary blobs have no home in a JSONL log. Decided in principle, with
   the constraints fixed now and the wire shape left until sync lands: a content-addressed
   `data/<slug>/blob/<sha256>` directory of immutable files, each referenced from `d` by
   its hash, synced as a set union exactly as the logs are, inside the same backup, and
   never a mutable file sync — a file edited in place can conflict, and nothing here may.
   Do not implement before then.

---

Copyright © 2026 Gabriel Mongefranco
