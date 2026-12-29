<!--
This file is part of Privatium
spec/data-dictionary.md
Author(s): Gabriel Mongefranco
Created: 2026-08-28
Last Modified: 2026-12-28
Summary: NORMATIVE. System tables, app index, type mappings, and field definitions.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Data Dictionary — `pv/1`

Companion to `spec/protocol.md`. Defines the framework's own tables, the app index, and
the type system apps are written against.

---

## 1. Two stores

| Store | Path | Synced | In backup | Contents |
|---|---|---|---|---|
| **Replicated** | `data/_sys/log/<dev>.jsonl` | ✔ | ✔ | Device registry, app index, settings, grants, audit |
| **Local** | `local/state.jsonl` | ✘ | ✘ | Pairing codes, sync cursors, the highest `seq` this node has issued per app (`spec/protocol.md §4.1`), peer addresses, cache watermarks, whether each log still waits for a completed pass to confirm this node's own head there (`unconfirmed`, `spec/protocol.md §4.1`), whether the first-start question of `spec/app-contract.md §9` waits for an answer |
| **Local** | `local/port` | ✘ | ✘ | The port the running node bound, in decimal digits and a line feed, which `privatium pair` reads (`spec/cli.md §2`, `§8`). Present only while a node runs, or after one that did not stop cleanly |

Anything an owner would expect to see on all their devices is replicated. Anything that
would be actively wrong to copy to another machine is local. Getting this split wrong is
how you leak a live pairing code into a backup.

`_sys` is a reserved slug and is materialized into `cache/_sys.sqlite`. An app's connection
sees that database attached read-only as the schema `sys`, which is why the views of §4 are
spelled `sys.v_app_nav`; the framework's own connection is the file itself and names them
bare. It uses the identical event envelope as any app; the framework dogfoods its own
storage layer.

---

## 2. Type system

App authors declare column types in `schema.sql` with the type names below. SQLite has
storage classes and column *affinity* rather than types, so the framework — the only writer
of the cache — types every value from the declared type on the way in and stores it as the
**stored as** column says; a column declared `DECIMAL` is never a float. The scaffold
generator maps the logical types to HTML controls as follows; hand-written templates may do
anything.

| Logical type | Declared type | Stored as | HTML control | Notes |
|---|---|---|---|---|
| `text` | `VARCHAR` | `TEXT` | `input[type=text]` | `max_length` enforced server-side |
| `longtext` | `VARCHAR` | `TEXT` | `textarea` | |
| `integer` | `BIGINT` | `INTEGER` | `input[type=number]` | 64-bit, exact |
| `decimal` | `DECIMAL(18,4)` | `TEXT`, `decimal` collation | `input[type=number]` | precision overridable |
| `money` | `DECIMAL(18,2)` | `TEXT`, `decimal` collation | `input[type=number]` | never a float |
| `percent` | `DECIMAL(9,4)` | `TEXT`, `decimal` collation | `input[type=number]` | stored as `0.0725`, not `7.25` |
| `date` | `DATE` | `TEXT`, `YYYY-MM-DD` | `input[type=date]` | SQLite's `date()` and modifiers apply |
| `datetime` | `TIMESTAMPTZ` | `TEXT`, RFC 3339 UTC | `input[type=datetime-local]` | stored UTC; compares as time |
| `time` | `TIME` | `TEXT`, `HH:MM:SS` | `input[type=time]` | |
| `duration` | `INTERVAL` | `TEXT` | two numeric inputs | a modifier string, e.g. `+30 days` |
| `bool` | `BOOLEAN` | `INTEGER`, `1` or `0` | `input[type=checkbox]` | |
| `select` | `VARCHAR` | `TEXT` | `select` | `options` list required |
| `multiselect` | `JSON` | `TEXT`, a JSON array | checkbox group | query with `json_each` |
| `ref` | `VARCHAR` | `TEXT` | `select` | ULID pointing at another row; `ref_view` required |
| `note` | — | — | rendered text | display-only, no column |

`VARCHAR[]` is accepted as a spelling of `JSON` and stored the same way. Date arithmetic is
`date(filled_on, '+30 days')`, never `filled_on + 30`, which SQLite evaluates as an
integer; sums over a `DECIMAL` column are `decimal_sum(copay_amount)`, never `SUM()`, which
is a float. `privatium lint` catches both.

### 2.1 JSON encoding rules

Because `d` is JSON, values are encoded as follows on write and decoded on replay:

| Declared type | JSON |
|---|---|
| `VARCHAR`, `DATE`, `TIME`, `TIMESTAMPTZ`, `INTERVAL` | string |
| `DECIMAL`, `BIGINT` | **string**, not number |
| `BOOLEAN` | `true` / `false` |
| `JSON` (`VARCHAR[]`) | the value itself — an array of strings for a multiselect |
| NULL | `null`, or key omitted (equivalent) |

`DECIMAL` and `BIGINT` are encoded as strings because JSON numbers are IEEE 754 doubles in
most parsers and would silently lose precision on money and large integers. This is
non-negotiable. A replay reads each value's own digits and never routes a number through a
double, so a value a client wrongly sent as a JSON number still lands exactly; a `DECIMAL`
lands at its declared scale (`12.3` in a `DECIMAL(18,2)` column is `12.30`). A value that
does not parse as its declared type materializes as NULL — the log line cannot be corrected
and MUST NOT stop the app — and the data API refuses it before it is ever appended.

In Lua, `pv.dec` is the same exact type: `+`, `-`, `*` and `/` at the larger scale of the
operands (`/` rounding half away from zero; `a:div(b, scale)` at a named scale),
comparison across scales, and an error rather than a saturated value when a result does
not fit (`spec/lua-api.md §3.2`). The SQL functions above saturate; an app's arithmetic
errors.

**On write** — `pv.append`, `sample/seed.jsonl`, and the data API — the framework
normalizes every value that names a declared column to the encoding above and refuses one
it cannot, before anything is appended: a `BIGINT` given as a number becomes its digits, a
`DECIMAL` lands at its declared scale, and a `DATE`, `TIME` or `TIMESTAMPTZ` typed in any
of the spellings `spec/lua-api.md §3.3` lists lands in the ISO spelling. The NULL rule
above is what happens to a line that reached the log some other way — `echo`, a restore
from another node — and could not be refused.

Dates are `YYYY-MM-DD`. Timestamps are RFC 3339 UTC with a literal `Z`.

---

## 3. System tables

All are event-sourced into `cache/_sys.sqlite`. `id` is a ULID unless stated otherwise.

### 3.1 `sys_node`

One row per node whose public identity record has reached this store; `id` is the Node
ID. Exactly one describes **this installation**: the row selected by the Node ID derived
from `identity/node.key`. Restore and sync can bring other nodes' rows. Readers asking
"who am I" MUST select by that local ID, never by row order or table cardinality.

Every node also appears in `sys_device` with `kind = 'node'`, including this one. The two
tables answer different questions: `sys_node` holds public installation facts, while
`sys_device` records paired devices. The local `sys_node` row answers "who am I."
A node's `sys_device` row is what makes it revocable (§3.1c) and what carries its
`replica` flag. Registry presence alone does not establish cluster trust
(`spec/protocol.md §2.3`).

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Node ID (8-char Crockford Base32) |
| `display_name` | `VARCHAR` | Owner-set. Used as the mDNS instance name. |
| `pubkey` | `VARCHAR` | Ed25519 public key, base64 |
| `created_at` | `TIMESTAMPTZ` | |
| `protocol` | `VARCHAR` | e.g. `pv/1` |
| `build` | `VARCHAR` | `official` \| `custom` \| `fork:<name>` |
| `cluster_id` | `VARCHAR` | → `sys_cluster.id` |
| `cert` | `VARCHAR` | This node's cluster-signed certificate, base64 |
| `cert_expires_at` | `TIMESTAMPTZ` | Moves on at each renewal: at start, daily and after a completed sync (`spec/protocol.md §2.3.1`) |

### 3.1b `sys_cluster`

One row per cluster whose public identity record has reached this store
(`spec/protocol.md §2.3`). Exactly one is current for this installation: the row selected
by the Cluster ID derived from its verified `identity/cluster.key` and bound by its node
certificate. Readers asking for the current cluster MUST select by that local identity,
never by row order or table cardinality. The full public key, rather than the short ID
alone, establishes cryptographic identity.

Restore and sync can bring other cluster records; their presence does not make this
node a member. Startup preserves them. A node admitted to another cluster tombstones
only its own empty founding cluster, under `spec/protocol.md §2.3`'s conditions. Losing
local keys is not evidence that another cluster has ceased to exist.

The row is written by the founding node alone — at the start that generated the cluster
key, or at a first start whose log holds no record of the node at all — and
`cluster.created` is recorded then and never again; a row absent from a log that already
records the node is not founding. A node admitted to a cluster writes no row for it —
the founder's row reaches it by sync — and until then reads its cluster ID from
`identity/`.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Cluster ID (8-char Crockford Base32) |
| `pubkey` | `VARCHAR` | Ed25519 cluster public key, base64. **Never the private key.** |
| `pkarr_name` | `VARCHAR` | z-base32 encoding of the cluster public key — the DHT-resolvable name |
| `created_at` | `TIMESTAMPTZ` | |
| `created_by` | `VARCHAR` | Node ID of the founding node |
| `label` | `VARCHAR` | Owner-set, e.g. "Home" |

The cluster **private** key lives in `identity/cluster.key` on nodes only. It MUST NOT appear
in any event, log, snapshot, or backup export.

### 3.1c `sys_node_revocation`

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Revoked Node ID |
| `revoked_at` | `TIMESTAMPTZ` | |
| `revoked_by` | `VARCHAR` | Node ID that issued the revocation |
| `reason` | `VARCHAR` | Nullable |

Replicated, so revocation propagates. Bounded by the 180-day certificate lifetime — see
`spec/protocol.md §2.3.4` for the honest statement of the gap.

### 3.2 `sys_device`

Every paired device, including browsers and other nodes.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Device Node ID |
| `label` | `VARCHAR` | Owner-set, e.g. "Pixel 9" |
| `kind` | `VARCHAR` | `browser` \| `desktop` \| `mobile` \| `node` |
| `replica` | `BOOLEAN` | Holds full logs and materializes locally. Nodes always; native mobile optionally; browsers never. Peers use this to decide whether to offer sync (`spec/protocol.md §10.7`). |
| `ed25519_pub` | `VARCHAR` | base64 |
| `x25519_pub` | `VARCHAR` | base64 |
| `paired_at` | `TIMESTAMPTZ` | |
| `paired_via` | `VARCHAR` | `lan` \| `iroh` \| `onion` \| `tunnel` |
| `last_seen_at` | `TIMESTAMPTZ` | Written at the channel handshake (`spec/protocol.md §8.3`) when the row holds none or one more than an hour old, and by the first request an hour or more after the last write — at most hourly, never per request, and never per page navigation, each of which opens a channel of its own |
| `user_agent` | `VARCHAR` | Nullable; browsers only |
| `revoked_at` | `TIMESTAMPTZ` | Nullable. Set = access denied immediately. A device is revoked as well when `sys_device_revocation` (§3.2b) or `sys_node_revocation` (§3.1c) names it, whatever this column holds. |
| `revoked_reason` | `VARCHAR` | Nullable |
| `signed_sessions` | `BOOLEAN` | Nullable; absent means `false`. `true` when the device declared at pairing that it signs every session handshake; the node then refuses a session from it without a valid signature (`spec/protocol.md §8.3`). Written once, at pairing. Never `true` on a `kind = 'node'` row. |

A row with `kind = 'node'` is a cluster member and holds the cluster private key; every other
kind holds the public key only (`spec/protocol.md §2.3.3`). Revoking a node also requires a
`sys_node_revocation` entry (§3.1c), because a node's certificate is presented to devices that
may not have synced `sys_device` recently.

A node's row has two writers by construction: the node itself, at every start, and the
node that admitted it (`spec/protocol.md §2.3.1`). Both write the same facts — `kind =
'node'`, `replica = true`, both public keys, the `paired_at` the admitter sent,
`paired_via = 'lan'`, the label the joiner offered, no `user_agent` — so the two rows
materialize to the same columns whichever `spec/protocol.md §4.5` picks; the joiner
writes its own after folding the admitter's counter, so that row outranks its bootstrap
row. `paired_via` is `lan` for a URL the owner typed beyond the LAN too. Every later
amendment by either side carries every field forward (`§4.2`).

Revocation is a `put` with `revoked_at` set, never a `del`, written together with a
`sys_device_revocation` row (§3.2b). The historical record of what was paired MUST
survive.

### 3.2b `sys_device_revocation`

One row per revoked device, of any kind, nodes included; `id` is the device's Node ID.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Revoked device's Node ID |
| `revoked_at` | `TIMESTAMPTZ` | |
| `revoked_by` | `VARCHAR` | Node ID that issued the revocation |
| `reason` | `VARCHAR` | Nullable |

Replicated. This table exists because rows merge whole (`spec/protocol.md §4.5`). A
`sys_device` row has many writers: any node marks `last_seen_at`, and the owner can
relabel a device on any node. A node that has not yet heard of a revocation writes the
row without `revoked_at`, and its put can outrank the revocation and win the row. The
revocation row has no such writer, so a later put of the `sys_device` row cannot undo it.

Every revocation writes this row and the `revoked_at` put of §3.2. A node MUST treat a
device as revoked when any one of three things holds: this table names it,
`sys_node_revocation` names it, or its `sys_device` row carries `revoked_at`. It MUST NOT
let a later `sys_device` put that lacks `revoked_at` make the device active again. Rows
revoked before this table existed carry `revoked_at` alone and still count as revoked. A
node MUST NOT write a `del` for a row of this table.

### 3.3 `sys_pairing` — **in memory only**

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | ULID |
| `created_at` | `TIMESTAMPTZ` | |
| `expires_at` | `TIMESTAMPTZ` | `created_at` + 120s |
| `attempts` | `INTEGER` | Max 5 |
| `consumed_by` | `VARCHAR` | Device ID, nullable. Set at the client's sealed message, which for a node is before its admission ends; `outcome` says how it ended |
| `consumed_at` | `TIMESTAMPTZ` | Nullable |
| `outcome` | `VARCHAR` | Nullable — set when the window is consumed: `pending`, then `paired`, `admitted`, `joined` or `failed` (`spec/protocol.md §9.2`). The first outcome after `pending` stands |
| `failure` | `VARCHAR` | Nullable — one sentence saying why, when `outcome` is `failed` |
| `generation` | `INTEGER` | Codes issued after the first, when five attempts exhausted one (`spec/protocol.md §7.5`); a surface showing the code compares it to notice a new one. At most 2 for a window for devices and 0 for a window for a node |
| `closed` | `VARCHAR` | Nullable — `attempts` once the window's last code was exhausted and the window closed (`spec/protocol.md §7.5`) |
| `node` | `BOOLEAN` | Whether the window was opened for a node (`spec/protocol.md §7.1`); `false` is a window for devices |

Never written — neither to `data/` nor to `local/`, which holds only the files
`spec/protocol.md §3` lists. The node holds the one open window in memory: the code, which
`GET /api/v1/pair` and the settings page show again on request (`spec/protocol.md
§9.2`), and the PAKE secret `w` derived from it (`§7.4.1`). A hash of a sixteen-bit code
kept next to the secret that answers the handshake would protect nothing, so there is
none; dropping the code while keeping `w`, which is a function of it, would hide nothing
either. The protections are the 120-second TTL, the 5-attempt cap, the per-source rate
limit, and the PAKE.

### 3.4 `sys_app` — the app index

The registry that makes multi-app hosting work. One row per app folder the node knows
about.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | The slug. Not a ULID — slugs are the natural key. |
| `title` | `VARCHAR` | Display name from `app.toml` |
| `version` | `VARCHAR` | Semver from `app.toml` |
| `api` | `INTEGER` | Framework API version the app targets |
| `tier` | `VARCHAR` | `lua` \| `web` \| `rust` |
| `icon` | `VARCHAR` | Icon token |
| `source` | `VARCHAR` | `bundled` \| `local` \| `url:<origin>` |
| `enabled` | `BOOLEAN` | Disabled apps keep their data and vanish from nav and mDNS |
| `nav_order` | `INTEGER` | Ascending. Ties broken by `title`. |
| `installed_at` | `TIMESTAMPTZ` | |
| `updated_at` | `TIMESTAMPTZ` | |
| `schema_hash` | `VARCHAR` | SHA-256 of `schema.sql`. Change triggers rematerialization. |
| `manifest_hash` | `VARCHAR` | SHA-256 of `app.toml` |
| `advertise` | `BOOLEAN` | Advertise a DNS-SD subtype for this app |
| `permissions` | `VARCHAR` | JSON. Non-default CSP and API permissions granted (Tier 2). |
| `last_error` | `VARCHAR` | Nullable. Load/validation failure text, shown in settings. |

**Rules:**

- The app index is replicated, so all your devices agree on which apps exist. The app
  *folders* are not replicated — a device that lacks the folder shows the app as
  unavailable rather than pretending it is gone.
- `source` says where the folder came from. `bundled` is a folder shipped with the
  framework — the repository's `apps/` in a development checkout, the package's at
  install. `local` is `<data-root>/apps/<slug>/`, the owner's, writable and surviving
  upgrades; the example apps a first run or `privatium new --examples` writes there
  (`spec/cli.md §2`, `§4`) are `local` like anything else the owner may edit.
  `url:<origin>` is reserved: `pv/1` has no registry (`spec/app-contract.md §9`).
- One row per folder whose name is a valid, unreserved slug, written whether or not the
  app loaded: a refusal at any step of `spec/app-contract.md §8` sets `last_error` on it.
  `installed_at` is when the app first loaded cleanly and is NULL for a folder that never
  has; `enabled` is the owner's and survives every reload. An app a program opens with no
  folder — embedded mode, `open_app` (`spec/app-contract.md §2.3`) — has no row: the
  index is of folders, and `source`, `enabled` and `last_error` have nothing to say about
  a binary's own app. Its data under `data/<slug>/` is as real as any other's.
- Removing a folder MUST NOT delete the index row or the app's data. It sets
  `last_error = "folder missing"`.
- Uninstalling is an explicit owner action that sets `enabled = false`. Data deletion is a
  separate, separately-confirmed action.
- `id` is the slug, so an app renamed is an app replaced. Say so in the UI.

### 3.5 `sys_app_grant`

Which devices may access which apps. In `pv/1` the default is "all devices, all apps";
this table exists so that a shared-household node can hide the medication tracker from the
kitchen tablet without waiting for a protocol version.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | ULID |
| `device_id` | `VARCHAR` | → `sys_device.id`, or `*` for all |
| `app_id` | `VARCHAR` | → `sys_app.id`, or `*` for all |
| `access` | `VARCHAR` | `none` \| `read` \| `write` |
| `granted_at` | `TIMESTAMPTZ` | |

Resolution: most specific match wins (`device+app` > `device+*` > `*+app` > `*+*`).
Absent any row, the default is `write`.

### 3.6 `sys_setting`

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Setting key, dotted, e.g. `snapshot.retention_days` |
| `value` | `VARCHAR` | JSON-encoded scalar |
| `updated_at` | `TIMESTAMPTZ` | |

Settings are replicated. Node-specific things that must *not* replicate (listen port,
data directory, tunnel credentials) live in `config.toml` and the OS keyring, not here.

**Reserved keys:**

| Key | Default | Meaning |
|---|---|---|
| `snapshot.retention_days` | `365` | §5.4 |
| `snapshot.interval_days` | `7` | |
| `snapshot.min_events` | `100` | Also snapshot after N events, whichever first |
| `discovery.mdns` | `true` | LAN, multicast |
| `discovery.udp` | `true` | LAN, broadcast fallback |
| `discovery.pkarr` | `true` | Publish signed records to the mainline DHT (`spec/protocol.md §6.2`) |
| `discovery.pkarr_publish` | `true` | Publishing may be disabled independently of resolving |
| `discovery.dns` | `true` | Resolve pkarr records over DNS where the DHT is blocked |
| `discovery.dns_origin` | `""` | Empty uses the library default; set to a self-hosted pkarr relay |
| `p2p.enabled` | `true` | Hole punching for direct peer connections |
| `p2p.relay_url` | `""` | Empty uses the library default; set to a self-hosted relay |
| `p2p.relay_only` | `false` | Skip hole punching entirely — for hostile networks |
| `pairing.ttl_seconds` | `120` | |
| `pairing.max_attempts` | `5` | |
| `ui.locale` | `en-US` | |
| `ui.date_format` | `iso` | `iso` \| `us` \| `eu` |
| `api.sql_rate` | `20` | Ad-hoc SQL requests per second per session (`spec/data-api.md §7`) |
| `api.max_batch` | `1000` | Events per `POST /api/events` |
| `api.max_body` | `4194304` | Bytes per data API request, and the most the rows of one `/api/sql` or `Node::query` result may come to as JSON (`spec/data-api.md §7`) |
| `api.max_rows` | `10000` | The most a query returns: a larger `limit` on `/api/q` or `/api/events` is clamped, and a larger `/api/sql` or `Node::query` result is refused |
| `api.max_streams` | `8` | Open `/api/stream` connections per device |

### 3.7 `sys_peer` — **local store only**

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Peer node ID |
| `p2p_node_id` | `VARCHAR` | Nullable; direct-transport identity where available |
| `last_addrs` | `VARCHAR[]` | Cached hints; may be stale, never authoritative |
| `last_sync_at` | `TIMESTAMPTZ` | |
| `transport` | `VARCHAR` | `lan` \| `p2p` \| `file` |

The reference node keeps these hints as one `peers` line in `local/state.jsonl`
(`spec/protocol.md §3`), never as a table and never as an event: for each hint the
peer's ID, its X25519 public key, and the URL it was joined at or the owner typed, when
one is known. The line is written at admission (`§2.3.1`) — the joiner records its
admitter, so it can reach it before `_sys` has carried the admitter's `sys_device` row —
and it holds no secret. A `sys_device` row for the peer, revoked or not, supersedes the
hint the moment it arrives, even when that row is invalid. Endpoints and per-pass heads
are held in memory and rebuilt at start; the table shapes here describe their facts,
not replicated SQL tables.

### 3.7b `sys_endpoint` — **local store only**

The candidate endpoint list (`spec/protocol.md §10.4`). Node-local because a good address on
one device is meaningless on another.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | ULID |
| `url` | `VARCHAR` | e.g. `http://192.168.1.5:8420` |
| `kind` | `VARCHAR` | `lan-mdns` \| `lan-udp` \| `lan-ip` \| `pkarr` \| `dns` \| `ddns` \| `tunnel` \| `vpn` \| `p2p` \| `relay` \| `static` |
| `via` | `VARCHAR` | Nullable. Which discovery mechanism produced this entry. |
| `node_id` | `VARCHAR` | Which node this reaches, once known |
| `last_ok` | `TIMESTAMPTZ` | Primary sort key — recency beats category |
| `last_fail` | `TIMESTAMPTZ` | Nullable |
| `rtt_ms` | `INTEGER` | Nullable |

Browser clients hold exactly one row: their own origin. Multi-endpoint failover is a
native-client capability.

### 3.8 `sys_sync_state` — **local store only**

The reference node keeps these facts in memory for a pass and reads fresh heads from
logs at start. There is no persisted cursor table and no cursor event.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | `<peer_id>:<app>:<origin_dev>` |
| `peer_id` | `VARCHAR` | |
| `app_id` | `VARCHAR` | |
| `origin_dev` | `VARCHAR` | The device whose log this cursor tracks |
| `their_seq` | `BIGINT` | Highest `seq` this node believes the peer holds |
| `our_seq` | `BIGINT` | Highest `seq` this node holds |
| `updated_at` | `TIMESTAMPTZ` | |

### 3.9 `sys_snapshot`

Index of snapshots, mirroring what is on disk. Replicated so that any device can tell the
owner when the last good snapshot was taken, even if it does not hold the files.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | Snapshot ID, e.g. `2026-W35-k7m2q9xf-8830` |
| `app_id` | `VARCHAR` | |
| `created_at` | `TIMESTAMPTZ` | |
| `hi_lam` | `BIGINT` | |
| `row_counts` | `VARCHAR` | JSON object, table → count |
| `bytes` | `BIGINT` | |
| `created_by` | `VARCHAR` | Node ID |
| `verified_at` | `TIMESTAMPTZ` | Nullable. Last successful checksum verification. |

### 3.10 `sys_audit`

Security-relevant events. Replicated, so a pairing on the laptop is visible from the phone.

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | ULID |
| `at` | `TIMESTAMPTZ` | |
| `kind` | `VARCHAR` | See below |
| `actor` | `VARCHAR` | Device ID or `system` |
| `subject` | `VARCHAR` | Nullable — device, app, or snapshot ID |
| `detail` | `VARCHAR` | JSON object |
| `severity` | `VARCHAR` | `info` \| `warn` \| `alert` |

**`kind` values (normative):**

`pair.opened`, `pair.attempt`, `pair.success`, `pair.failed`, `pair.expired`,
`node.admitted`, `node.revoked`, `cluster.created`, `cluster.rotated`, `cert.renewed`,
`cert.expired`, `endpoint.failover`, `outbox.replayed`, `pkarr.published`, `pkarr.blocked`,
`p2p.direct`, `p2p.relayed`, `discovery.method`,
`device.revoked`, `key.mismatch`, `app.installed`, `app.enabled`, `app.disabled`,
`app.load_failed`, `lua.limit_exceeded`, `snapshot.created`, `snapshot.pruned`,
`restore.tier2`, `restore.tier3`, `clock.skew`, `event.rejected`, `batch.incomplete`,
`log.replaced`, `log.unfinished`, `log.unreadable`, `log.diverged`, `sync.peer_seen`,
`sync.incomplete`, `sync.diverged`, `config.changed`.

`lua.limit_exceeded` (`spec/lua-api.md §5`) is `warn`, its `subject` the app, and its
`detail` names the route, which limit (`instructions` | `memory` | `seconds`), and what
was measured.

`batch.incomplete` (`spec/protocol.md §4.1`) is `warn`, its `subject` the device whose
log holds the batch, and its `detail` names the app, the first line's `seq`, the count
announced and the count found, the segment and the byte offset. Written once per batch.

`log.replaced` (`spec/protocol.md §3.1`) is written by a node that found its own log file
for an app replaced by one it did not write and stopped appending to it, once each time it
opens that app's log. Its `subject` is the app, and its `detail` names the app and what was
found, such as a file shorter than what the node wrote. When the file replaced is
`_sys`'s own, the row cannot be written, and the node reports it on standard error only.

`sync.incomplete` (`spec/protocol.md §10.4`) is `warn`, its `subject` the peer, and its
`detail` names the fixed reason the latest pass did not complete and, when the refusal
concerned one app's log, that app. A node writes it once when passes with that peer stop
completing, and again only after one has completed. `sync.diverged` (`§10.2`) is `warn`,
its `subject` the device whose log was refused, and its `detail` names the app, the
segment's file name and the byte offset. A node writes it once per log until a range for
that log lands. Neither holds a line's contents.

`log.unfinished` (`spec/protocol.md §4.1`) is written by a node that found its own log
file for an app ending in the middle of a line, and so serves the whole lines and writes
nothing more to that log until the owner resolves it, once each time it opens that app's
log and once when a running node finds it. Its `subject` is the app, and its `detail`
names the app, the segment and the byte offset where the unfinished line starts. When the
file is `_sys`'s own, the row cannot be written, and the node reports it on standard error
and on its settings page instead.

`log.unreadable` (`spec/protocol.md §10.5`) is `warn`, written by a node that could not
open or read another device's log file of an app and serves the app without it until it
can, once each time it opens that app's log and once when a running node finds it. Its
`subject` is the app, and its `detail` names the app, the segment and the device. A
`_sys` file that cannot be read stops the node instead, so it has no row.

`log.diverged` (`spec/protocol.md §10.2`) is `warn`, written once per app while the node
runs by a node that found that a peer holds lines under its own numbers in that app's log
that are not the ones in its own file, and stopped writing to that log. Its `subject` is
the app, and its `detail` names the app, the peer and the peer's head for this node.
When the log is `_sys`'s own, the row cannot be written, and the node reports it on
standard error only.

`key.mismatch`, `node.admitted`, `node.revoked`, `cluster.rotated`, `restore.tier3`,
`log.replaced` and `log.unfinished` MUST be `alert` and MUST surface in the UI, not only
in the log.

`node.admitted` (`spec/protocol.md §2.3.1`) is written by the admitting node once the
joiner has answered `joined`; its `subject` is the joiner and its `detail` says whether
this was a re-admission. `node.revoked` (`§2.3.4`) is written by the node that revoked,
with the revoked node as `subject`, and once by a node that finds itself revoked, about
itself. `cert.expired` (`§2.3.1`) is `warn`: its `subject` is the node whose certificate
expired, written once per peer per start by a node that refused that peer's certificate,
and once by an expired node about itself.

### 3.11 `sys_migration` — reserved

**Not implemented in `pv/1`.** The table and the `migrations/` folder
(`spec/app-contract.md §4`) are reserved so that adding them later is not a schema change.

Schema edits do not need migrations: changing `schema.sql` rematerializes from the logs, and
a new column is simply NULL for events that predate it (`spec/app-contract.md §4.5`).
Migrations are only needed when the *meaning* of stored data changes — a unit conversion, a
re-encoding, a renamed field whose old values must be rewritten on read.

Nothing in the reference apps needs that yet, and specifying a transform language before a
real case exists is how the declarative tier happened. When a case appears, the design
constraint is fixed: a migration transforms **events at replay time** and MUST NOT mutate a
log. See Open Question 8 in `spec/protocol.md §14`.

Reserved shape:

| Column | Type | Notes |
|---|---|---|
| `id` | `VARCHAR` | `<app>:<version>` |
| `app_id` | `VARCHAR` | |
| `from_version` | `VARCHAR` | |
| `to_version` | `VARCHAR` | |
| `applied_at` | `TIMESTAMPTZ` | |
| `schema_hash` | `VARCHAR` | Post-migration hash |

Migrations transform *events*, not tables — because tables are derived. An app migration is
a mapping applied at replay time, expressed as SQL. This row records that a node has
acknowledged the app is now at a given version; it does not record a mutation, because
none occurred.

---

## 4. Framework views

Views the framework exposes to apps and to the shell UI, spelled as an app sees them —
`cache/_sys.sqlite` attached read-only as `sys` (§1) on every app connection, by the
framework and before the authorizer that refuses `ATTACH` goes on
(`spec/app-contract.md §7`), so `pv.query` and `/api/sql` read `sys.v_app_nav` as they
read the app's own tables. Apps MAY read these; they MUST NOT write to `sys` tables, and
cannot: the attachment is read-only, as `main` is, and cannot be detached.

| View | Returns |
|---|---|
| `sys.v_app_nav` | Enabled apps, ordered, with icon and title — powers the launcher |
| `sys.v_device_active` | Devices that are not revoked: `revoked_at IS NULL`, and neither `sys_device_revocation` nor `sys_node_revocation` names the device (§3.2b) |
| `sys.v_health` | Restore tier in use, last snapshot age, log sizes, `unsynced_peers`: active node peers other than this node that have not completed a pass since this process started; NULL before `start_sync` |
| `sys.v_audit_recent` | Last 200 audit rows, newest first |

The reference cache records process-local completion in `pv_peer(id, synced)`, one row
per active node peer and one for this node after `start_sync`. This is a disposable
cache, cleared on process open, never an event. Invalid and revoked peers are removed.

---

## 5. Naming conventions

Normative for both system and app tables.

| Rule | Example |
|---|---|
| Table names singular, `snake_case` | `fill`, not `fills` |
| System tables prefixed `sys_` | `sys_device` |
| Names starting `pv_` belong to the framework | `pv_tombstone` |
| Views prefixed `v_` | `v_upcoming_refill` |
| Primary key is always `id` | |
| Foreign keys are `<table>_id` | `device_id` |
| Timestamps end `_at`; dates end `_on` | `paired_at`, `filled_on` |
| Booleans read as assertions, no `is_` prefix | `enabled`, not `is_enabled` |
| Money columns end `_amount`, currency in a sibling `_currency` | `copay_amount` |
| No column named `date`, `time`, `order`, `group`, `user` | reserved words |

The framework keeps tables of its own in each app's cache, such as `pv_tombstone` and
`pv_rank`, and creates them again on every rebuild. A `schema.sql` that declares a table,
view or index whose name starts with `pv_`, in any letter case, MUST be refused at load,
with a message that names it.

---

## 6. Worked example

The `hello` app's complete state after a name change, as it exists on disk:

`data/hello/log/k7m2q9xf.jsonl`
```
{"seq":1,"lam":1,"ts":"2026-08-28T14:03:11.412Z","dev":"k7m2q9xf","app":"hello","op":"put","tbl":"profile","id":"01J9YQ2W7C8XKF3M0N5RTVB6ZP","d":{"display_name":"Gabe"}}
{"seq":2,"lam":2,"ts":"2026-08-28T14:07:44.008Z","dev":"k7m2q9xf","app":"hello","op":"put","tbl":"profile","id":"01J9YQ2W7C8XKF3M0N5RTVB6ZP","d":{"display_name":"Gabriel"}}
```

Replay: group by `id`, order by `(lam, ts, dev)`, take last → one row,
`display_name = 'Gabriel'`. The first line is history and stays forever.

That file is the entire backup. That is the point.

---

Copyright © 2026 Gabriel Mongefranco
