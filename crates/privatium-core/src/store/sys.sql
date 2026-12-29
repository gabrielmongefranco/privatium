-- This file is part of Privatium
-- crates/privatium-core/src/store/sys.sql
-- Author(s): Gabriel Mongefranco
-- Created: 2026-09-01
-- Last Modified: 2026-12-28
-- Summary: The framework's own schema.sql (spec/data-dictionary.md §3). `_sys` is an app and is
--          materialized by exactly the machinery any app gets; this is the file it would have
--          shipped if it had a folder.
-- Notes: See README file for documentation and full license information.
--
-- Copyright © 2026 Gabriel Mongefranco
--
-- This program is free software: you can redistribute it and/or modify
-- it under the terms of the GNU General Public License as published by
-- the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
--
-- This program is distributed in the hope that it will be useful,
-- but WITHOUT ANY WARRANTY; without even the implied warranty of
-- MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
-- GNU General Public License for more details.
--
-- You should have received a copy of the GNU General Public License along
-- with this program. If not, see <https://www.gnu.org/licenses/>.

-- Materialized into cache/_sys.sqlite. An app's connection will see these tables and views
-- attached read-only as the schema `sys` (spec/data-dictionary.md §1, §4), which is why the
-- dictionary spells the views `sys.v_app_nav`; the framework's own connection is the file
-- itself and names them bare.

-- Every table below is REPLICATED — event-sourced into data/_sys/log/ and synced.
--
-- Four tables of §3 are deliberately absent, and their absence is the design rather than
-- an omission. §3.3 `sys_pairing`, §3.7 `sys_peer`, §3.7b `sys_endpoint` and §3.8
-- `sys_sync_state` are marked **local store only**: they live in `local/state.jsonl`, are
-- never synced and are not in a backup (§1), so there are no events in data/_sys/ for them
-- to be replayed from. Adding them here would create four permanently empty tables that
-- look like a sync bug.
--
-- §3.11 `sys_migration` is absent because it is reserved and not implemented in pv/1.
--
-- The types are the dictionary's (§2); the materializer maps each to the storage SQLite
-- keeps it in, so a TIMESTAMPTZ is the RFC 3339 text the event carried and a BOOLEAN is 1 or 0.

-- One row per node whose public identity record has reached this store (§3.1).
CREATE TABLE sys_node (
    id              VARCHAR PRIMARY KEY,   -- Node ID, not a ULID (§3.1)
    display_name    VARCHAR,
    pubkey          VARCHAR,
    created_at      TIMESTAMPTZ,
    protocol        VARCHAR,
    build           VARCHAR,
    cluster_id      VARCHAR,
    cert            VARCHAR,
    cert_expires_at TIMESTAMPTZ
);

-- One row per recorded cluster; local verified identity selects the current one (§3.1b).
CREATE TABLE sys_cluster (
    id         VARCHAR PRIMARY KEY,        -- Cluster ID (§3.1b)
    pubkey     VARCHAR,                    -- public key only; never the private key
    pkarr_name VARCHAR,
    created_at TIMESTAMPTZ,
    created_by VARCHAR,
    label      VARCHAR
);

CREATE TABLE sys_node_revocation (
    id         VARCHAR PRIMARY KEY,        -- the revoked Node ID (§3.1c)
    revoked_at TIMESTAMPTZ,
    revoked_by VARCHAR,
    reason     VARCHAR
);

CREATE TABLE sys_device (
    id             VARCHAR PRIMARY KEY,    -- device Node ID, not a ULID (§3.2)
    label          VARCHAR,
    kind           VARCHAR,                -- browser | desktop | mobile | node
    replica        BOOLEAN,
    ed25519_pub    VARCHAR,
    x25519_pub     VARCHAR,
    paired_at      TIMESTAMPTZ,
    paired_via     VARCHAR,
    last_seen_at   TIMESTAMPTZ,
    user_agent     VARCHAR,
    revoked_at     TIMESTAMPTZ,
    revoked_reason VARCHAR,
    signed_sessions BOOLEAN                -- NULL means false; true demands a signed confirm (protocol §8.3)
);

-- One row per revoked device of any kind (§3.2b). A separate table because rows merge whole
-- (protocol §4.5): a later put of the sys_device row from a node that had not heard of the
-- revocation wins that row, and cannot remove this one.
CREATE TABLE sys_device_revocation (
    id         VARCHAR PRIMARY KEY,        -- the revoked device's Node ID (§3.2b)
    revoked_at TIMESTAMPTZ,
    revoked_by VARCHAR,
    reason     VARCHAR
);

CREATE TABLE sys_app (
    id            VARCHAR PRIMARY KEY,     -- the slug; slugs are the natural key (§3.4)
    title         VARCHAR,
    version       VARCHAR,
    api           INTEGER,
    tier          VARCHAR,
    icon          VARCHAR,
    source        VARCHAR,
    enabled       BOOLEAN,
    nav_order     INTEGER,
    installed_at  TIMESTAMPTZ,
    updated_at    TIMESTAMPTZ,
    schema_hash   VARCHAR,
    manifest_hash VARCHAR,
    advertise     BOOLEAN,
    permissions   VARCHAR,
    last_error    VARCHAR
);

CREATE TABLE sys_app_grant (
    id         VARCHAR PRIMARY KEY,        -- ULID (§3.5)
    device_id  VARCHAR,
    app_id     VARCHAR,
    access     VARCHAR,
    granted_at TIMESTAMPTZ
);

CREATE TABLE sys_setting (
    id         VARCHAR PRIMARY KEY,        -- the dotted setting key (§3.6)
    value      VARCHAR,
    updated_at TIMESTAMPTZ
);

CREATE TABLE sys_snapshot (
    id          VARCHAR PRIMARY KEY,       -- snapshot ID (§3.9)
    app_id      VARCHAR,
    created_at  TIMESTAMPTZ,
    hi_lam      BIGINT,
    row_counts  VARCHAR,
    bytes       BIGINT,
    created_by  VARCHAR,
    verified_at TIMESTAMPTZ
);

-- `detail` is VARCHAR holding JSON, not a JSON column. §3.10 types it VARCHAR and §2.1
-- encodes VARCHAR as a string, so a row carries "detail":"{\"dev\":\"…\"}" — a string that
-- contains JSON. Typing it JSON here would diverge from the dictionary on the one table
-- whose whole job is to be trustworthy. §3.9's `row_counts` is the same shape.
--
-- `at` is quoted so the dictionary's name (§3.10) is used exactly as written; §5's list of
-- column names to avoid — date, time, order, group, user — does not include it.
CREATE TABLE sys_audit (
    id       VARCHAR PRIMARY KEY,          -- ULID (§3.10)
    "at"     TIMESTAMPTZ,
    kind     VARCHAR,
    actor    VARCHAR,
    subject  VARCHAR,
    detail   VARCHAR,
    severity VARCHAR
);

-- Framework views (spec/data-dictionary.md §4). Apps MAY read these; they MUST NOT write
-- to sys tables.
--
-- `v_health` is the fourth and is NOT here. It reads `pv_health`, a table the framework
-- maintains in cache/_sys.sqlite with each app's restore tier (§5.3), and this file is
-- parsed in an in-memory database that has no such table for a view to bind against.
-- `Store::ensure_health` creates both, after every rebuild, beside the views below. The
-- restore tier is node-local by nature — a fact about this node's cache — which is why it
-- is a cache table joined to the replicated `sys_snapshot` rather than an event.

-- `last_error` is carried so the launcher can show an enabled app whose folder is missing
-- as unavailable rather than pretending it is gone (§3.4, rules). §4 does not enumerate the
-- view's columns, so this is the framework's call and not a dictionary change.
CREATE VIEW v_app_nav AS
    SELECT id, title, icon, nav_order, last_error
    FROM sys_app
    WHERE enabled
    ORDER BY nav_order NULLS LAST, title;

-- A device is revoked when its row carries revoked_at or either revocation table names it
-- (§3.2b, §3.1c); rows revoked before sys_device_revocation existed carry revoked_at alone.
CREATE VIEW v_device_active AS
    SELECT * FROM sys_device AS d
    WHERE d.revoked_at IS NULL
      AND NOT EXISTS (SELECT 1 FROM sys_device_revocation AS r WHERE r.id = d.id)
      AND NOT EXISTS (SELECT 1 FROM sys_node_revocation AS n WHERE n.id = d.id);

CREATE VIEW v_audit_recent AS
    SELECT * FROM sys_audit ORDER BY "at" DESC LIMIT 200;
