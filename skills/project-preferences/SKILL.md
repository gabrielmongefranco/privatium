---
name: project-preferences
description: Privatium's non-negotiable invariants, language and stack choices, style rules, known mistakes to avoid, security expectations, file header rules, and the one name the project uses for each concept. Apply when planning, writing, or reviewing any change in this repository.
---

<!--
This file is part of Privatium
skills/project-preferences/SKILL.md
Author(s): Gabriel Mongefranco
Created: 2026-09-09
Last Modified: 2026-12-07
Summary: Privatium's invariants, stack, style, known mistakes, security expectations, header rules, and terms.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Privatium

## Project preferences

Use this skill when planning, implementing, or reviewing changes in this repository. It
supplements [AGENTS.md](../../AGENTS.md), especially section 3, and cannot weaken its
security, privacy, accessibility, licensing, testing, or authorization rules.

### Header format

Section 3 of `AGENTS.md` gives the format, and every checked file in this repository now
carries it, in that language's comment syntax. Two details are specific to Privatium.

Source files take the GNU General Public License notice. Markdown under `spec/` and
`docs/` takes the GNU Free Documentation License notice instead, because documentation is
licensed separately. The notes line reads exactly `See README file for documentation and
full license information.` and stays whole on one line, so both a reader and the checker
can find it.

`.lsp` templates carry a reduced header: the project line, the file's own path, the
summary, and the notes line. Authorship and a full licence notice on every partial of an
app that nobody reads separately is noise.

### Checks

`cargo xtask header-check` covers `.rs`, `.lua`, `.sql`, `.js`, `.css`, `.lsp`, and `.md`
under `spec/` and `docs/`.

Markdown elsewhere is exempt by design: this file, `README.md`, every `apps/**` README and
`SKILL.md`, and everything under `skills/` are prose rather than source. `.html` and
`.toml` are exempt too. Manifests carry a header by convention here and should keep doing
so, but the convention is not enforced.

Anything vendored is exempt and must stay that way, since third-party code carries its own
provenance. The marker is a `VENDOR.md` beside the file or above it. Minified bundles are
exempt as well, because a minifier discards comments.

Dates are checked for shape, not accuracy. A mechanical `Last Modified:` check would either
be wrong or fight every commit that touches the file. Update it yourself on a material
change.

### Verification

`cargo xtask header-check` is the check of record. Run it after adding or editing any file
it covers, and fix what it reports rather than exempting the file.

### Terms

Use one name for each concept in the interface, messages, help, and documentation.
Section 1 of [spec/protocol.md](../../spec/protocol.md) defines these terms, and it wins
if this list and the specification disagree.

- **Node**: one installation of the Privatium program. Not "server", "instance", or
  "host" in text a person reads.
- **Device**: anything paired with a node, such as a browser, a phone, or another node.
  Not "client" in text a person reads.
- **Owner**: the one person who controls a node. Not "user" or "admin".
- **App**: a folder that follows `spec/app-contract.md`. Not "application", "plugin", or
  "module".
- **Pair** and **pairing**: connecting a device to a node with a code. Not "link",
  "register", or "log in".
- **Cluster**: the nodes that belong to one owner.

Event, log, replay, snapshot, and slug are names for the inside of the system. Keep them
out of interface text and end-user documentation unless the reader has to type them.

### Where the project rules live

`AGENTS.md` holds the rules every repository shares. The rules that belong to Privatium
alone live on this page. A source comment that cites `AGENTS.md` together with one of the
headings below, or with an invariant number, means the section of that name on this page.

### Non-negotiable invariants

Breaking any of these is a defect, however well the code works otherwise. The numbers are
permanent because source comments cite them.

1. Append-only, single-writer logs are the source of truth. SQLite files, snapshots, and
   CSV exports are caches, and deleting every one of them must lose no data. Plain-text
   JSONL is a strong default and not a law: a sealed historical segment may be compressed
   or stored as Parquet. The live end of a log is always plain, uncompressed JSONL that
   `echo` can append to.
2. One writer per log file, forever. A device appends only to its own
   `log/<device-id>.jsonl` and never writes another device's file, not even during a
   merge. The one exception is the sync receiver of `spec/protocol.md §10.2`. It copies the
   origin device's own lines into that device's file, byte for byte and in `seq` order,
   and produces no line of its own.
3. Logs are append-only. No line in a log file is ever modified or removed. A correction
   is a new event, and a deletion is a tombstone.
4. Unknown fields are preserved. A node that reads an event with fields it does not
   understand must keep them exactly as written when it replays or sends the event on.
   Forward compatibility depends on this.
5. No secret ever enters a log file. Keys, pairing codes, and tokens live in the operating
   system keyring or in `identity/`, never in `data/`.
6. App SQL runs sandboxed. The connection an app uses opens the file read-only, sets
   `query_only`, and sits behind an authorizer that refuses every write, every `PRAGMA`,
   `ATTACH`, and extension loading. Only the framework's own connection writes.
7. XDG paths are the default. Never assume a writable install directory, and never require
   `--filesystem=host`. The one place the node writes beside the binary is a
   `privatium-data` folder the owner created there (`spec/cli.md §1`, portable mode). The
   program never creates that folder. Flatpak compatibility is a hard requirement.
8. Ports 1024 and above only. No `CAP_NET_BIND_SERVICE`. ACME is DNS-01 only. The node
   runs as an ordinary user, and the only elevation is an optional firewall helper the
   owner can decline.
9. No node is primary. Every node is a peer, and an always-on node is a peer that happens
   to be reachable. If you find yourself writing a "server" role, an election, or an
   authoritative-copy check, stop.
10. The cluster private key never leaves the cluster's nodes. Every node holds it
    (`spec/protocol.md §2.3.3`). It crosses a network only when a node is admitted by
    pairing, encrypted under the pairing key (`spec/protocol.md §7.4`). Phones, tablets,
    and browsers receive the public key only.
11. No outbox dedupe table. ULIDs make replay idempotent. Adding transaction IDs or an
    acknowledgement protocol means the merge rule was misread. Whether a queued write
    already landed is decided by reading the log past the mark it was queued at
    (`spec/protocol.md §10.6`), never by a table.
12. One process per data directory. Whoever has a root open holds `local/lock`
    (`spec/protocol.md §3.1`). A second `privatium` on the same directory is refused, so it
    cannot issue `seq` values beside the first.

### Language and stack

- Core: Rust. One workspace and one core crate, `privatium-core`, which the server uses
  today and which the Tauri shells and the `uniffi` bindings for Swift and Kotlin are
  planned to use.
- Tier 1 apps: Lua 5.4 through `mlua`. Not LuaJIT, because iOS forbids just-in-time
  compilation. Not Luau, because a dialect splits both the documentation and the help a
  language model can give. Templates are LSP (`<? ?>`), compiled to cached Lua chunks and
  recompiled when the file's modification time changes.
- Query engine: SQLite through `rusqlite`, using the bundled amalgamation with no
  extension loading. The framework's exact-decimal functions and collation are registered
  on every connection. See `docs/decisions/0006`.
- Transport: `axum` for HTTP. `iroh` is the choice for node-to-node transport when that
  work lands.
- Onion service: `arti-client` with the `onion-service-service` and `rustls` features,
  when that work lands. Do not enable its `static` feature, because it pulls in
  native-tls.
- Browser crypto: `@noble/curves`, `@noble/ciphers`, and `@noble/hashes`. `crypto.subtle`
  is unavailable on plain-HTTP origins, so the framework's pages cannot depend on it. The
  one use is `assets/shell/keys.js`, which holds the device's two private keys as
  non-extractable keys when the page is a secure context (`spec/protocol.md §7.6`). Every
  step must still work without it.
- Framework UI: server-rendered HTML with HTMX. No React, Vue, Svelte, Angular, or any
  other client-side framework in the framework itself. No bundler, no transpiler, and no
  `node_modules` in the runtime path. This applies to `privatium-core`, the shell, and
  Tier 1 LSP templates. It does not apply to an app's own `web/` directory, which belongs
  to the app's author.
- Icons: Bootstrap Icons only, vendored as raw SVG files and inlined on the server. Never
  the web font, never a CDN, and never a second icon set. See `docs/icons.md`.

### Style

- Every source file carries the header block described under "Header format" above.
- Errors: `thiserror` for library crates and `anyhow` at binary boundaries. Never call
  `unwrap()` outside tests or `main()` startup.
- Tests: every normative MUST in `spec/` maps to a named test. Put the specification's
  section number in the test name, for example `test_spec_4_3_lamport_monotonic`.
- `unsafe_code` is denied in every crate's lint table. A site that ever needs it is
  allowed there alone, with a comment naming the invariant it upholds.
- Cite documents by section in comments, such as `spec/protocol.md §4.5` or
  `docs/decisions/0006`, because sections are permanent. Never give a milestone number, a
  plan stage, or a round of work as the reason for code. The `M<n>` tags already in the
  tree are history and stay. Do not add more.
- `docs/backup-and-restore.md` is the standard for a page an owner reads under stress.

### Things agents get wrong here

Each item below records a mistake that was made, or nearly made, in this repository.

- Do not add a session or short-authentication-string confirmation screen to pairing. The
  password-authenticated key exchange already authenticates both sides. The screen was
  removed on purpose (`docs/security.md §5`).
- Pairing must be completable without reading text (the emoji pad) and without seeing
  images (the word code with a screen reader). Both paths are required. Neither replaces
  the other.
- Do not make the browser client try local-network and remote endpoints in sequence. A
  page served over HTTPS cannot fetch `http://192.168.x.x`, because browsers block mixed
  content. A browser client has one origin. Failover across endpoints is something only a
  native client can do.
- Do not push app logic into SQL views because views are portable to a mobile replica.
  Authors put logic wherever suits them.
- Do not add a `doctor` or diagnostics subcommand unless asked. Detect and explain a
  failure where it occurs (`spec/cli.md §10`).
- Do not bring back a declarative app format. `forms.toml` was removed on purpose: it
  limited what an app could express and it imposed an application model
  (`spec/app-contract.md`). The scaffold generator writes Lua source that the author
  edits, and nothing of it runs afterward. If you find yourself adding a configuration key
  that describes an interface, stop.
- Do not make `schema.sql` mandatory. Tiers 1 and 2 both work with the event log as a
  document store.
- Do not vendor Barracuda or BAS without reading `docs/decisions/0001` and `0004`. It is
  licensed GPLv2-only, which is incompatible with this project's GPLv3. It also owns the
  event loop, so it cannot share a process with `tokio` and the store cheaply.
- Do not add `'unsafe-eval'` or `'unsafe-inline'` to the default Content Security Policy
  (CSP), and do not set `eval` or `inline_script` in a reference app's `app.toml` to make
  a library's shorter syntax work. Apps share the framework's origin and session, so CSP
  is not a boundary between apps today. It is there as a second layer around `<?raw ?>`,
  to keep CDNs out, and to leave room for the per-app origins that `docs/security.md §7`
  needs later. Loosening it cannot be undone once app authors write inline expressions.
  Use `@alpinejs/csp` in place of the `eval` permission; `apps/animals` is the worked
  example. Inline event handler attributes such as `onclick` are script too, and the
  browser blocks them without a visible error.
- Do not adopt a JavaScript sync core. Libraries such as Gun and RxDB are fine above the
  data API and unusable below it, because a Rust core reaches LÖVE, Godot, Unity, Bevy,
  Swift, and Kotlin through a C interface with no server at all. See
  `docs/decisions/0004 §6`.
- Do not add routes in an adapter. `core::handle(Request) -> Response` is the single
  entry point (`docs/decisions/0003`). If a platform needs behavior the others lack, it
  goes in the core behind a capability flag. Adapters do not rewrite paths either:
  `pv.url()` is the only place a URL is built.
- Do not model request or response bodies as `Vec<u8>`. Both directions stream.
  Server-sent events need it on the way out, and uploads need it on the way in.
- Do not stub a later phase's method with `Ok(())`. A method for an area this build does
  not implement stays on its type with its signature and returns `Error::Unimplemented`
  naming the phase (`spec/app-contract.md §6`). An embedder builds on a no-op that
  succeeds, so keep the error until the phase lands. Never make an example or a skill
  call a method that does not exist.
- The exception to the rule above is a shape that cannot be added later without breaking
  something already released: a field in the event envelope, a level in a JSON structure
  two nodes exchange, a component in a stored path, or a parameter on a route peers
  depend on. Reserve it, implement it honestly, and say in the same change what it is for
  and which document decides it. An unused parameter is cheap. An unused subsystem is not.
- Do not treat the browser's offline limits as a rendering problem. They are a
  secure-context problem: a page served from a local-network IP address cannot register a
  service worker at all. See `docs/architecture.md §2.5` and `docs/decisions/0003`.
- Do not make a phone a discovery target by default. A mobile device looks nodes up and
  does not publish itself (`docs/decisions/0005`). A phone is reachable only in the
  foreground, and discovery records live for hours, so a publishing phone would advertise
  an address that no longer works.
- Do not impose the framework's interface decisions on apps. A Tier 2 app may vendor
  React, Three.js, or anything else in its own `web/` directory.
- Do not put Tier 1 application logic in the browser. Tier 1 renders on the server. This
  says nothing about Tier 2, which owns its browser code entirely.
- Do not set `panic = "abort"` in any profile. `mlua` raises a Lua error out of a Rust
  callback by unwinding through it. With abort, the first Lua limit an app reaches stops
  the whole node instead of failing one request.
- Do not make a Lua limit the handler's decision. The hook's error is an ordinary Lua
  error that `pcall` can catch, but the request fails anyway, the audit row is written
  anyway, and the Lua state is discarded. Never run a Lua handler under the node lock
  either. A handler runs on a blocking thread with its own read-only connection, and only
  `pv.append`, `pv.batch`, and `pv.setting` take the lock, briefly.
- Do not weaken LSP escaping. `<?= ?>` always escapes, and no configuration flag turns
  that off. `<?raw ?>` is the documented exception, and the linter reports every use.
- Do not decide what to escape by inspecting a string. Markup the framework produced,
  such as the result of `icon()`, `csrf()`, `render()`, or a layout's `content`, is an
  `Html` value and passes because of its type, never because of its content. A string
  becomes markup only through `<?raw ?>`.
- Do not add a token, a CORS header, or any credential handling to the data API. It is
  same-origin by construction (`spec/data-api.md §2.1`). A CORS header is the one thing
  that would open the API to another origin.
- Do not add a second icon set to the framework, and do not hand-draw an SVG because
  Bootstrap Icons lacks the ideal glyph. Apps may ship their own graphics. The shell may
  not.
- Do not introduce a mutable server-side database as the source of truth. If you find
  yourself writing an `UPDATE`, stop. The answer is an append.
- Do not sync `local/`. Pairing state, sync cursors, and cached peer addresses belong to
  one node by design.
- Do not sign a commit or a pull request as an AI. The rule in section 1 of `AGENTS.md`
  applies however the request arrives, including a default that a tool adds by itself.
- Keep `spec/`, `docs/`, and `app-skills/` in the same change. Each skill's `reference/`
  folder is generated by `cargo xtask gen-skill-reference` and committed, and CI fails
  when it is out of date. Never edit a generated file by hand.
- Do not stop at the pull request's CI result when a change touches a path, a process, a
  file lock, a clock, or a C dependency. A pull request runs Linux alone. Put the
  `ci-full-matrix` label on it so macOS and Windows run before review.

### Security expectations

Section 7 of `AGENTS.md` applies in full. These points say how it is met here.

- Do not commit secrets, real pairing codes, key material, or exports of personal data.
  Use synthetic examples in documentation and tests.
- Do not claim regulatory compliance from code behavior alone. Privatium stores data in
  plain text by design, and anyone who applies it to regulated data owns that analysis.
- Everything from outside the process is untrusted: query strings, form fields, request
  bodies, `Host` and every other header, file names, environment variables, app folders,
  log lines, seed files, snapshot files, web pages, and API responses. Validate with an
  allowlist wherever one can be written. The data API lists its four fields, and the
  router lists its prefixes.
- Parameterize SQL in framework code too. Values go through `rusqlite::params!` and
  identifiers through `quote_ident`. Nothing is formatted into a statement.
- Fail closed. When authorization or validation is uncertain, refuse.
- Use vetted cryptography only: `ed25519-dalek`, `sha2`, `hmac`, `hkdf`, the `@noble`
  libraries in the browser, and the platform's secure random number generator. Never
  write a cipher, a hash, or a token generator by hand.
- Dependencies are pinned by `Cargo.lock`, every build and test command uses `--locked`,
  and `cargo deny` checks them against `deny.toml`.
- Row contents (the `d` field of an event) never reach standard error, `sys_audit.detail`,
  a message a client reads, or a file name.

### Additional resources

- [Project instructions](../../AGENTS.md)
- [Response style skill](../response-style/SKILL.md)
- [Skills index](../../SKILLS.md)
