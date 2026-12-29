<!--
This file is part of Privatium
spec/cli.md
Author(s): Gabriel Mongefranco
Created: 2026-08-30
Last Modified: 2026-12-28
Summary: NORMATIVE. The command-line interface, including the linter that makes the skills system
         enforceable rather than advisory.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Command-Line Interface — `pv/1`

One binary, `privatium`. Running it with no arguments starts a node; every other function is
a subcommand.

Referenced throughout `app-skills/` and `docs/skills.md`. This document is what those references
point at.

---

## 1. Global behaviour

```text
privatium [--data-dir <path>] [--config <file>] [--verbose] [--version] [<command> [args]]
```

| Flag | Default |
|---|---|
| `--data-dir` | A `privatium-data` folder beside the executable when one exists; else `$XDG_DATA_HOME/privatium`, or the platform equivalent |
| `--config` | `<data-dir>/config.toml` |
| `--verbose` | off |
| `--version` | — |

**Where the data root is** (`spec/protocol.md §3`), most explicit first: `--data-dir` when
given; else the folder named `privatium-data` beside the running executable, when the
owner has created one there — *portable mode*, the whole installation in one folder; else
the platform data directory. The program never creates the portable folder itself, so a
zip run from Downloads and the same program installed behave the same until the owner
makes that folder. A portable folder that exists and cannot be written is a runtime error
naming it, never a silent fall-through to the platform directory. Every run of a node
prints the root it chose and which of the three rules chose it, and the settings data
page shows the same. When the portable folder is the root and the platform data directory
holds a `data/` folder, the run also names that directory, and the launcher names it above
the first-start question (`spec/app-contract.md §9`): an owner who made the portable folder
after using the program has their earlier records there.

`--version` prints the build version and the protocol version it implements on its first
line, then the project's own facts: the product name, the author, the copyright, the
licence, the project URL and the author's site. An implementation that does not satisfy
every item in `spec/protocol.md §13` MUST qualify the protocol string rather than print a
bare `pv/1` — for example `pv/1 (partial: phase 1)`. The version is written the way the
release tags spell it, `major.minor.patch`, exactly as the workspace manifest has it. Only
the first line is normative; an implementation MUST print it, and the rest is what this
one prints:

```text
privatium 0.3.2 pv/1 (partial: phase 2)
Privatium™ is a framework for building small, personal apps that sync across your devices seamlessly without cloud services
Product:       Privatium
Author:        Gabriel Mongefranco (@gabrielmongefranco)
Copyright:     © 2026 Gabriel Mongefranco
Licence:       GPL-3.0-or-later — see main README.md for full license information.
Project:       https://github.com/gabrielmongefranco/privatium
Author's site: https://gabriel.mongefranco.com
```

These are the same facts a platform's own file properties carry where it has somewhere to
put them. On Windows that is the `VS_VERSION_INFO` resource, which fills the Details tab
of the properties dialog. A Mach-O binary and an ELF binary have no equivalent section a
file manager reads, so `--version` is the whole answer on macOS and Linux; a `.app`
bundle's `Info.plist` would be the macOS counterpart and this specification does not
require one.

`--verbose` widens what a command reports on standard error from what failed to what
happened: the apps a node loaded and the maintenance it decided on. It changes no
behaviour. Failures and warnings are reported whether or not it is set.

Global flags may stand anywhere on the line; `--version` and `--help` end parsing where
they stand.

A data directory is one process's at a time (`spec/protocol.md §3.1`): every command that
opens the node — a bare run, `dev`, `snapshot`, `restore` — takes its lock and holds it to
the end, and a second on the same directory is a runtime error naming the lock file.
`new`, `lint` and `skill` open no node and take nothing.

**No subcommand requires elevated privileges.** The one exception is `privatium firewall
--apply`, which prints what it would run and requires explicit confirmation
(`docs/deployment.md §4.2`). Implementations MUST NOT elevate silently.

Exit codes: `0` success, `1` runtime error, `2` usage error, `3` lint findings present.

---

## 2. `privatium` — run a node

```text
privatium [--port 8420] [--solo <slug>] [--no-discovery] [--open]
```

Starts the node, mounts every enabled app, begins discovery (`spec/protocol.md §6`), and
prints the LAN URL — the address of the interface the default route uses; every other
interface under `--verbose`. The node binds every interface on `[node] port`, and there
is no flag to choose one; a loopback request stays the owner's own, with no pairing
(`spec/protocol.md §8.4`). A port below 1024 is refused (`spec/protocol.md §6.6`): on
`--port` it is a usage error, and in `config.toml` it stops the start and names the file.
Port 0 asks the operating system for a free port.

`[node] allowed_hosts` lists more names that a device on another machine may use to
reach the node, such as an HTTPS proxy's name, a DNS or dynamic DNS name, or the
computer's own `.local` name:

```toml
[node]
allowed_hosts = ["notes.example.org", "203.0.113.5:8443"]
```

Each entry is a host name or an address, with an optional port, and an IPv6 address goes
in brackets, such as `[2001:db8::5]:8443`. An entry without a port matches every port. The node always answers to its own interface addresses, loopback
names and the `.local` name it advertises (`spec/protocol.md §6.1`), so those need no
entry. From another machine, a request that names any other host is refused, the
pairing page and the WebSocket routes included, and the refusal says to add the name
here (`spec/protocol.md §8.4`). An entry that is not a host name, such as one that
starts with `https://` or ends with a path, stops the start and names the file. The node
reads the list when it starts.

`--open` opens a browser on the node and prints a QR code of the LAN URL beside the URL in
text; on a node with no paired device it also opens one pairing window as the node starts
and prints the code beneath the QR code (`spec/protocol.md §7.1`), and once any device is
paired it does that no more.

**The port in use.** `--port` holds for one run and is never written to `config.toml`, so
the node records the port it actually bound in `local/port` (`spec/data-dictionary.md
§1`), where `privatium pair` finds it (`§8`). The file holds the port in decimal digits
followed by a line feed, such as `8421`. The node writes it after the listener binds and
before it prints the LAN URL, under a temporary name that it then renames, so a reader
never sees part of a number. It removes the file when it stops cleanly, on Ctrl-C or
after an error. A node that crashes or is killed leaves the file behind, and the next
start replaces it.

The node bounds the connections it holds open: a number for its own machine, a number for
every other address together and a smaller one for each address, so a flood from the
network cannot stop the node from answering the owner's own browser. It closes a connection past a bound at
once, and closes a connection that takes more than 30 seconds to send a request, the first
or the next. Where the platform has an open-file limit, the node raises it toward the hard
limit as it starts, and allows fewer connections if it stays low. A connection closed for a
bound, and a connection the listener could not accept, is one line on standard error, at
most once a minute for each reason; `docs/security.md` gives the numbers.

Discovery is mDNS and the UDP responder on port 52525, started together
(`spec/protocol.md §6.5`), on the port the node actually bound. `--no-discovery` starts
neither for this run and says so; the `discovery.mdns` and `discovery.udp` settings
(`spec/data-dictionary.md §3.6`) turn each off durably. A mechanism the platform refuses
— no multicast interface, the port taken — is one line on standard error, never a reason
for the node not to serve, and the `discovery.method` audit row names what started.

`--solo <slug>` overrides `[node] mode` from the config file for this run.

**First run.** When `<data-dir>/apps/` holds no app folder — it does not exist yet, or
nothing in it is a directory — the node writes the example apps the binary carries —
`hello`, `animals`, `sketch` and `pantry`, the folders of `apps/README.md`, unchanged —
into it before it loads anything, so the launcher is never empty. The rest of the data directory
is not consulted: a root used before the binary carried the examples gets them too. Once
any app folder is there, the owner's or an example's, nothing is written again, so an
example the owner edits or deletes stays edited or deleted; `privatium new --examples`
(`§4`) writes them again on request. A binary running from a source checkout already
mounts the checkout's `apps/` as `bundled` (`spec/app-contract.md §3.1`) and writes
nothing.

The examples start with no records. A node's first start leaves a question on the
launcher, whether this is the owner's first computer running Privatium, and no sample data
is loaded until it is answered (`spec/app-contract.md §9`). While the question waits, each
start in host mode says so in one line on standard error.

---

## 3. `privatium dev` — the development loop

```text
privatium dev [--app <slug>] [--open]
```

Runs a node and opens it for editing. The reloading below is the host's own behaviour on
every run — a change is noticed by a stat on the next request, with no daemon and no flag
(`spec/lua-api.md §7`) — and `dev` is the front door to it, adding only its two flags.
`--app <slug>` names the app being edited: `dev` prints where its folder is and its URL,
`--open` opens that URL rather than the node's, and an app that did not load is a runtime
error naming the load failure. Without `--app`, `dev` is a node that reports what it
loaded. On change:

| Changed | Effect |
|---|---|
| `views/*.lsp` | Template chunk cache invalidated; next request recompiles |
| `app.lua`, `lib/*.lua` | App reloaded in place, routes re-registered |
| `static/*` | Served fresh; no action needed |
| `schema.sql` | Rematerialization from the logs (`spec/app-contract.md §4.5`) |
| `app.toml` | Routes and manifest re-read; data untouched |

**No restart, ever.** If a change requires restarting the node, that is a defect in the host
(`docs/architecture.md §2.4`).

Errors render in the browser with the Lua traceback and the offending template line, and are
also written to the terminal. A save that does not load is that error on every request
beneath the mount until the next save loads — never the code from before it.

---

## 4. `privatium new` — scaffold an app

```text
privatium new <slug> [--tier lua|web|rust] [--from <existing-app>] [--scaffold <table>]
privatium new --examples
```

Creates `<data-dir>/apps/<slug>/` populated for the chosen tier. Defaults to `--tier lua`.
The slug is validated as `spec/app-contract.md §3` requires and a reserved one is a usage
error; the title is the slug's words capitalised, for the author to change.

- `--from hello` copies an example app and rewrites its slug and title. `<existing-app>`
  is an installed app's slug, an example app's — `hello`, `animals`, `sketch` or
  `pantry`, from the checkout's `apps/` or, on a binary with no checkout beside it, the
  copy the binary carries — or a folder holding an `app.toml`. What is rewritten is what names the app —
  the manifest's `slug` and `title`, the `apps/<old>` path in file headers and READMEs,
  the `privatium-app-<old>` skill name, a heading that is the bare slug, an HTML
  `<title>` equal to the old title — and prose is left alone. The tier is the copied
  app's; `--tier` beside `--from` must agree with it.
- `--examples` writes every example app under its own slug, exactly as the repository
  holds it, with nothing rewritten — what a first run writes (`§2`), on request. It takes
  no slug and no other flag; combining them is a usage error. Because `new` never
  overwrites, an example whose folder already exists is a runtime error naming it, before
  anything is written.
- `--scaffold <table>` reads the app's own `schema.sql` — the one `--from` copied, or the
  one already in the folder — and emits `app.lua` plus `views/*.lsp` giving list, detail,
  create, and edit screens for that table. Structured columns (`JSON`, `VARCHAR[]`) are
  shown and not edited. It is the one form of `new` that accepts an existing folder.

**`new` never overwrites a file.** Within one invocation a later source replaces an earlier
one — `--from hello --scaffold profile` copies hello, then the scaffold's `app.lua` and
views stand in for hello's — but a file already on disk is a runtime error naming it,
before anything is written.

**The generator has no runtime presence.** It writes ordinary source files you then edit,
delete, or rewrite. Implementations MUST NOT introduce a config format that describes a UI
(`spec/app-contract.md §1`).

---

## 4.1 `privatium install` — install an app from a zip file

```text
privatium install <zip> [--yes]
```

Reads an app zip file, checks the manifest, surfaces security and privacy warnings, and
extracts into `<data-dir>/apps/<slug>/`.

The archive may be flat (`app.toml` at the root) or wrapped in a single top-level folder
(`<slug>/app.toml`). It must contain a valid `app.toml` specifying an allowed slug
(`spec/app-contract.md §3`). The manifest is checked as solo mode checks it, whatever
`[node] mode` says, because `--solo` can start the node in solo mode for one run (§2). So
an app that declares `permissions.cross_origin_isolated`, which is refused at load in host
mode (`spec/app-contract.md §5.4`), is installed. Before asking for confirmation the
command says that the app opens only in solo mode and gives the `privatium --solo <slug>`
command that opens it.

The command reads a zip file whose files are stored as they are (method 0) or compressed
with deflate (method 8), which is what most zip tools and `git archive --format=zip` make.
It takes each file's sizes and CRC-32 from the central directory, so a file written with a
data descriptor is read like any other. It refuses a file compressed with any other method,
an encrypted file, a zip file with Zip64 records, and a zip file split into parts; for
each it writes nothing and tells the owner to unzip the file with their computer's own
tool and move the app's folder into `<data-dir>/apps/`.

The command holds the app's files in memory while the owner reads what it will write, so
it refuses a zip file whose files would unpack to more than 512 MiB, one file or all of
them together. The check uses the sizes the central directory gives, before anything is
unpacked, and unpacking stops with an error as soon as a file grows past the size given
for it, so a small zip file that would unpack to far more fills neither memory nor a
disk. A file whose data does not unpack to exactly that size, or whose CRC-32 does not
match, is refused as damaged.

`privatium restore` reads a backup zip file with the same reader, which refuses the same
names, methods and sizes, with the limits of §7.

Before unpacking anything:
- Refuses the archive when the name of any entry is not a plain relative path. Each part
  between `/` characters must be non-empty, must not be `.` or `..`, must not contain `:`
  or `\`, and must not end with a dot or a space. A name with a drive letter or a
  network share, which Windows would write outside the app's folder, is refused by this
  rule on every platform.
- Refuses the archive when any part of the name of an entry is a name Windows reserves
  for a device: `CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`, `LPT1` to `LPT9`, or `COM`
  or `LPT` followed by a superscript 1, 2 or 3. The name counts in any letter case, alone
  or followed by spaces or by a dot and an extension, such as `nul.txt` or `web/Con.html`.
  Windows would open the device instead of writing a file, so such a name is refused on
  every platform.
- Refuses the archive when the name of any entry holds a control character (U+0000 to
  U+001F, or U+007F to U+009F). A terminal obeys some of these, so such a name could hide
  a line of the list below.
- Refuses the archive when two entries name the same file, compared without regard to
  letter case. The warnings below describe the first `app.toml`, so no later entry may
  take its place.
- Refuses if `<data-dir>/apps/<slug>/` or any target file already exists (`install` never
  overwrites). Each file is created new, so a write that would replace a file fails.
- Displays the app's title, slug, and destination folder, alongside the list of files to
  be written. A control character in the title, and a character in the title or in a
  file name that changes the direction of text, is displayed as an escape such as
  `\u{1b}` and never sent to the terminal as it is.
- Displays the security warning (`spec/app-contract.md §9`) and any privacy warnings for
  widened permissions (`spec/app-contract.md §5.4`).
- Prompts the owner for confirmation before extracting files (`--yes` skips confirmation).

The files are written into a folder beside the app's folder, named
`_install-<slug>-<number>`. The loader never reads it as an app, because it skips every
folder whose name starts with `_`. Once every file is written, one rename makes
that folder `<data-dir>/apps/<slug>/`. If a write or the rename fails, the command removes
the folder, so nothing is installed and the command can be run again.

---

## 5. `privatium lint` — the enforcement mechanism

```text
privatium lint [<path>...] [--format text|json] [--severity error|warn|info] [--fix]
```

With no path, lints every installed app plus the node configuration.

A `<path>` is an app folder — one holding `app.toml` — a folder of app folders, which is
searched to three levels so the corpus of `§5.4` is one path, or a file inside an app,
which lints that app and reports the findings in that file. A path with no app under it
is one `PV101` finding. Installed apps are the folders the node would mount
(`spec/app-contract.md §3.1`): the owner's `apps/` and, in a checkout, the repository's.
"The node configuration" is `config.toml` as `--data-dir` and `--config` name it: its
mode decides `PV502` and `PV506`, and a configuration that does not load is a runtime
error, since the node would not start on it either. `--severity` is a floor — `warn` is
warnings and errors — and the exit code is `3` when anything at or above it remains
(`§1`), whatever the format. `--format text` is one line per finding, `<file>:<line>:
<id> <severity>: <message>`, with the fix and the section after it; a count goes to
standard error.

Advice an assistant can ignore is worth little. The linter is what makes `app-skills/`
enforceable rather than advisory, which is why it ships with the first working node.

### 5.1 Rule classes

Rule IDs are stable. Removing or renumbering one is a breaking change to the skills.

**Contract — `PV1xx`**

| ID | Rule | Severity |
|---|---|---|
| `PV101` | `app.toml` parses and carries `slug`, `title`, `version`, `api`, `tier` | error |
| `PV102` | Slug matches `^[a-z][a-z0-9-]{1,30}$` and is not reserved (`spec/protocol.md §1.1`) | error |
| `PV103` | `api` does not exceed the framework's supported version | error |
| `PV104` | Slug directory name matches `app.slug` | error |
| `PV105` | Tier-required files present — `app.lua` for `lua`, `web/index.html` for `web` — and every `app.lua`, `lib/*.lua` and `views/*.lsp` parses | error |
| `PV106` | Every table in `schema.sql` has `id VARCHAR PRIMARY KEY` | error |
| `PV107` | `schema.sql` contains only `CREATE TABLE`, `CREATE VIEW`, `CREATE INDEX` and comments | error |
| `PV108` | No `UNIQUE` constraint or index beyond `id`'s primary key (`spec/app-contract.md §4.5`) | error |
| `PV109` | A document that takes the standard chrome — a Tier 2 HTML document, or the document a `layout()` owns — has `</head>`, `<body>`, `</body>` and a main region with `id="main"` (`spec/app-contract.md §5`) | error |
| `PV110` | Every `[ui]` reference resolves: `scripts` and `styles` name files under `static/` and belong to a Tier 1 app, whose frame loads them; every menu item has a label and a mount-relative path; `navigation = "swap"` is not declared by a Tier 2 app (`spec/app-contract.md §3`) | error |
| `PV111` | A view of an app with `navigation = "swap"` carries no `<script>` or `<link rel="stylesheet">`; they belong in `[ui] scripts` and `[ui] styles`, which the frame's head loads once (`spec/lua-api.md §4.1`) | error |
| `PV112` | No column in `schema.sql` declares a `DEFAULT`: the framework stores NULL for a key an event leaves out, so a default is never applied (`spec/app-contract.md §4.5`) | warn |

**Security — `PV2xx`**

| ID | Rule | Severity |
|---|---|---|
| `PV201` | No string-concatenated SQL — parameters must be bound | error |
| `PV202` | Every `<?raw ?>` use is reported for review | warn |
| `PV203` | No banned Lua global — `io`, `os.execute`, `os.getenv`, `debug`, `load`, `dofile`, `package.loadlib`, and the rest of `spec/lua-api.md §5`'s closed list | error |
| `PV204` | Every non-GET form contains `csrf()` | error |
| `PV205` | Declared `[permissions]` beyond the defaults carry a justifying comment | warn |
| `PV206` | No `innerHTML` with non-literal data in Tier 2 JavaScript | error |
| `PV207` | No external origin referenced without a matching `permissions.remote` entry | error |
| `PV208` | No apparent secret in `schema.sql`, `app.toml`, or sample data | error |

**Correctness — `PV3xx`**

| ID | Rule | Severity |
|---|---|---|
| `PV301` | No literal `/a/<slug>/` path — use `url()` or `pv.url()` (breaks solo mode) | error |
| `PV302` | No `tonumber()` or JavaScript `Number()` applied to a `DECIMAL` or `BIGINT` column | error |
| `PV303` | No `INSERT`, `UPDATE`, or `DELETE` in app SQL — writes are appends | error |
| `PV304` | Client code does not set `seq`, `lam`, `ts`, `dev`, or `app` on an event | error |
| `PV305` | No outbox dedupe table, transaction ID, or acknowledgement protocol | warn |
| `PV306` | Multi-event writes that must land together use `pv.batch` | warn |
| `PV307` | No global assigned in a handler expecting persistence, and no load-time table mutated from one — a global lives one request, and a VM's baseline is never shared (`spec/lua-api.md §5`) | warn |
| `PV308` | No `SUM()` over a `DECIMAL` column and no `+` or `-` on a `DATE` column in app SQL — `decimal_sum()` and `date(x, '+30 days')` (`spec/data-dictionary.md §2`) | error |

**Accessibility — `PV4xx`**

| ID | Rule | Severity |
|---|---|---|
| `PV401` | No icon-only control without a label argument or `aria-label` | error |
| `PV402` | Every form input has an associated `<label for>` | error |
| `PV403` | Radio and checkbox groups are wrapped in `fieldset`/`legend` | warn |
| `PV404` | Heading levels do not skip; exactly one `<h1>` per rendered page — a view with its partials inside the page frame, or the document a `layout()` owns; a fragment answering an htmx request is judged by the element it replaces, not on its own | warn |
| `PV405` | No status conveyed by colour alone | warn |
| `PV406` | Declared colour tokens meet 4.5:1 body / 3:1 large and UI | warn |
| `PV407` | Tabular data uses `<table>` with `<th scope>`, not a grid of divs | warn |
| `PV408` | No second way back: under the standard chrome the app draws no link of its own to the launcher or the settings pages — an `href` of `/` or `/settings…`, or a path that climbs out of the mount in browser code (`spec/app-contract.md §5`) | warn |

The `PV4xx` rules are the framework's reading of WCAG 2.2 AA (`AGENTS.md`, Accessibility
target), and this table is the document they enforce: `PV401` is 1.1.1 Non-text Content
and 4.1.2 Name, Role, Value; `PV402` 1.3.1 Info and Relationships and 3.3.2 Labels or
Instructions; `PV403` and `PV407` 1.3.1; `PV404` 1.3.1 and 2.4.6 Headings and Labels;
`PV405` 1.4.1 Use of Color; `PV406` 1.4.3 Contrast (Minimum) and 1.4.11 Non-text Contrast;
`PV408` 3.2.3 Consistent Navigation.
`PV401`'s icon requirements — `aria-hidden` beside text, a label when the icon is the only
content, `focusable="false"` always — are `docs/icons.md`'s, which is what its findings cite.

**Portability — `PV5xx`**

| ID | Rule | Severity |
|---|---|---|
| `PV501` | Slug ≤ 15 characters when `nav.advertise = true` (DNS-SD label limit) | error |
| `PV502` | `permissions.cross_origin_isolated` only in solo mode (`docs/frameworks.md §5.4`) | error |
| `PV503` | Icon names exist in the vendored Bootstrap Icons set | warn |
| `PV504` | No CDN reference — libraries are vendored under `web/vendor/` | error |
| `PV505` | No absolute filesystem path, and nothing written beside the binary | error |
| `PV506` | No app route matching a framework prefix — shadowed in solo mode (`spec/protocol.md §9.1`) | warn |

**What the linter reads.** Lua — `app.lua`, `lib/*.lua`, and the code inside a template's
tags — is judged over a syntax tree, never by pattern-matching the text. A template is
read through the same front end that compiles it, so a `<? if ?>` is a branch and each
branch is a state of the page; the HTML between tags is parsed as it would render, with
`icon()` and `csrf()` standing in for what they emit. `schema.sql` is judged by the
engine: `PV106`, `PV108` and `PV112` ask the catalog, and `PV107` prepares each statement and
classifies it by the actions SQLite reports, never by its first word. The SQL literals handed to
`pv.query`, `pv.query1` and `pv.sql`, and the bodies of `CREATE VIEW`, are tokenized for
`PV303` and `PV308`. A Tier 2 app's JavaScript is lexed — strings, template literals,
comments, identifiers — not parsed, which is enough for the rules that read it and no more.

### 5.2 Output

`--format json` emits one object per finding so an assistant can read its own failures and
iterate:

```json
{"id":"PV301","severity":"error","file":"apps/meds/app.lua","line":42,
 "message":"Literal mount path '/a/meds/' breaks solo mode",
 "fix":"Use url('/') instead","spec":"spec/app-contract.md §2.2"}
```

Every finding MUST carry a `spec` reference. A rule that cannot cite the document it
enforces does not belong in the linter.

### 5.3 `--fix`

Applies only unambiguous mechanical corrections — literal mount paths to `url()`, missing
`focusable="false"` on inline icons. It MUST NOT touch SQL, Lua control flow, or anything
where the intent is inferred. Everything else is reported for a human.

A mount path is rewritten only where the literal is the whole value — a Lua string that
is exactly the path, an attribute whose value is exactly the path — and only for the
app's own slug; a path to another app has no mechanical answer. After fixing, the linter
lints again and reports what remains, so the exit code describes the files as they now
stand; the files it rewrote are named on standard error.

### 5.4 In CI

`privatium lint` runs against every app in this repository. The reference apps are the
linter's test corpus, and a rule without a passing and a failing case in `apps/` is not
considered implemented.

The cases live under `apps/_lint/pass/<rule>/<slug>/` and `apps/_lint/fail/<rule>/<slug>/`
— the rule directory holds the app rather than being it, since `PV104` compares the slug
to the folder name and a rule ID is not a slug. A `pass` app is clean under every rule; a
`fail` app trips its own. A rule directory may hold a `config.toml`, the node
configuration the fixture is linted under (`pass/PV502` needs solo mode), which the test
suite reads and the command line takes as `--config`. The loader never mounts anything
under `_lint/`: a folder whose name starts with `_` is not an app.

The `PV4xx` rules bind the framework's own pages too — the launcher, the settings pages,
the error pages, and the page frame a Tier 1 view renders inside — not only apps. Those
pages have no template for the linter to read, so the framework's own test suite holds
their *rendered* HTML to `PV401`–`PV407` on every run, and a change to the shell that
fails one of them fails CI exactly as an app would.

---

## 6. `privatium skill` — skills for an assistant

```text
privatium skill list
privatium skill export [<name>...] [--out <dir>]
```

Writes the skill folders matching **the running version** to disk, so an owner on v1.2 hands
their assistant v1.2's contract rather than whatever a search engine returned
(`docs/skills.md §6`). `list` prints each skill's folder name and, indented beneath it,
the `description` of its front matter. `export` writes each named folder — every folder
and `README.md` when none is named — under `--out`, which defaults to `skills/` in the
working directory, replacing files already there: a re-export after an upgrade is the
new version. A name this build does not ship is a usage error listing what it does.

A running node also serves them at `/skills/<name>.md` — `app-skills/<name>/SKILL.md` — and
`/skills/bundle.zip`, which holds every file under `app-skills/` at its path relative to
that folder: `README.md`, each `<name>/SKILL.md`, and each skill's `reference/`. Extracting
it into a `skills/` folder reproduces the tree `export` writes, which is what the `curl`
line in `app-skills/README.md` does. The entries are stored, not compressed: the bundle is
a few hundred kilobytes of Markdown and every extractor reads a stored zip.

---

## 7. `privatium snapshot` and `privatium restore`

```text
privatium snapshot [--app <slug>] [--verify]
privatium restore --from <path> [--app <slug>] [--dry-run]
```

`snapshot` writes a SQLite + CSV + `schema.sql` set (`spec/protocol.md §5`) for `--app`,
or for `_sys` and every loaded app. `--verify` writes nothing: it recomputes the checksums
of every existing snapshot of those apps against its `MANIFEST.json`, records a match as
`sys_snapshot.verified_at`, and exits non-zero on any mismatch.

`restore --from <path>` takes a backup — a `data/` folder as `spec/protocol.md §3` lays it
out, a data root containing one (`docs/backup-and-restore.md §1`), or a zip file that
holds such a `data/` folder's contents — and brings it into this node's data root, for
`--app` or for every app the backup holds, before rebuilding.

The **Backup data** file that the Apps page downloads is such a zip file. It holds every
file of the app's folder in `data/` at `<slug>/<path below that folder>`, stored without
compression, so it unzips to a folder named after the app. It is sent as a stream with its
length declared, and it is refused with a plain message, and not sent, when it would need
Zip64 records: more than 65,534 files, or a file or the whole zip file of about 4 GiB or
more.
When `--from` names a file, `restore` reads it with the zip reader of §4.1. The reader
refuses a name that is not a plain relative path or that holds a control character, a
method other than stored or deflate, encryption, Zip64 records and a split zip file, and
it stops unpacking a file that grows past its given size. One file, or all of them
together, may unpack to at most 0xFFFF_FFFE bytes, the most a zip file without Zip64
records holds. `restore` unpacks the zip file into a new folder in the system's temporary
folder, which only the owner's account can open, before anything in the data root is
created or locked, and removes that folder when the restore ends, or names it and asks the
owner to delete it when it cannot be removed; `--dry-run` reads a zip file the same way. A refused zip file is named with what is wrong with it and what the
owner can do.

Every folder directly inside the backup's `data/`, and every folder at the top of a zip
file, must be named after an app: `_sys`, or a valid slug that is not reserved
(`spec/protocol.md §1`). A backup that holds any other folder, such as a Downloads folder
given as `--from`, is refused with exit code 1, naming that folder, before anything is
created or locked. A hidden folder, whose name starts with `.`, such as a file sync
program's `.stfolder`, is left out, and so is a file at the top of a zip file.
An `--app` that names no folder in the backup is refused with exit code 1, naming the apps
the backup holds, before anything is created or locked.
A log file is copied when this node has none of that name, or when this node's copy is a
byte-for-byte prefix of the backup's; only the backup's whole lines are copied, so bytes
after its last newline, a line still being written when the backup was taken, are left out
and the report says so (`spec/protocol.md §4.1`); it is kept when identical or when this
node's copy is the longer one; and a file that is neither — two writers, or an edited
backup — refuses the whole restore before anything is written, since a device's log is one
writer's (`§3.1`). Snapshot directories are copied when absent. `local/` and `cache/` are
never read from a backup. A copy never overwrites: a log this node lacks is written beside
its destination and renamed into place, a log this node holds a prefix of grows by the
backup's suffix, appended and synced, and each file is decided again against the disk at
the moment it is written, so a log that stops matching after other files were copied, such
as a backup a file syncer is still writing, stops the restore there with a message that
says how many files were copied; the root's lock (`§1`, `spec/protocol.md §3.1`) is held
from before the plan is read until the rebuild is done, so a node that is running is
refused rather than raced. Then each app's cache is rebuilt by `§5.3`'s three tiers, and
`restore` reports which tier it used per app and exits non-zero if it fell through to tier
3 unexpectedly. An app the backup holds but this node has no folder for in `apps/` keeps
its data and is not rebuilt; `restore` names it as not installed here, and its records
appear once the app is installed. An app whose folder is here but that does not load keeps its data too;
`restore` names it with the reason and exits non-zero. `--dry-run` prints what would be
copied and, for each app, the tier the rebuild would use *as the node stands* — a
prediction over the logs and snapshots already present, since nothing is copied. It
opens no node and changes nothing in the data root: a root that does not exist yet is
not created, so no identity and no log appear. While a node has the root open, a dry
run is refused as `restore` is.

Neither is required for normal operation — snapshots are written automatically and restore
is ordinarily "copy the folder back" (`docs/backup-and-restore.md`).

---

## 8. `privatium pair`

```text
privatium pair [--open] [--timeout 120] [--node] [--join <url>]
```

Opens pairing mode and prints the code as four emoji with their labels, two words, and a
QR code of the node's URL — never of the code — with the URL in text beside it. Closes
after the timeout or the first success (`spec/protocol.md §7`). When wrong codes use up
every code the window may issue (`spec/protocol.md §7.5`), the command says that pairing
closed after too many wrong codes and exits 1; running it again opens a new window.

`pair` opens no node of its own: a data directory is one process's (§1). It asks the
running node over loopback — `POST /api/v1/pair` to open the window, `GET /api/v1/pair`
to follow it (`spec/protocol.md §9.2`) — reports the device that paired and exits 0, or
the expiry and exits 1; with no node running it is a runtime error saying to start one.
The command reports a success only from the window's `outcome`, never from
`consumed_by` alone: while the outcome is `pending` it keeps following the window, and
when it is `failed` it says what did not finish, why, and that running the command
again opens a new window, and exits 1.
It looks for the node on the port in the data directory's `local/port` (`§2`), and on
`[node] port` from `config.toml` when that file is missing. A file that does not hold a
port number from 1024 to 65535 is reported in one line and treated as missing.
Before it asks anything, it compares the Node ID in the answer of `GET /api/v1/manifest`
with the one derived from the data directory's `identity/node.pub`, and when they differ
it exits 1 without asking. On the port from `local/port`, a different answer or none
means the file was left by a run that did not stop cleanly: the message says this data
directory's node does not seem to be running and gives the command that starts it. On
the configured port, the node there belongs to another data directory, and the message
says to set `port` under `[node]` to the port this directory's node uses.
`--join` makes the same check. `--open` opens the devices page in a browser.

`--node` opens the window **for a node** instead of for devices (`spec/protocol.md
§7.1`): the code is printed the same way, beside the command to run on the other
machine, and the command reports the node that was admitted and exits 0 — or, when the
exchange decided that this node is the one that joins (`spec/protocol.md §2.3.1`), that
this node joined the other's cluster. A node whose admission did not finish was not
admitted, and the command says so and exits 1. A window of the other kind already open
is reported and exits 1.

`--join <url>` is the other machine's half: it prompts on the terminal for the code the
first machine shows — the two words, or the four glyph labels — and asks the running
node over loopback to join, `POST /api/v1/join` (`spec/protocol.md §9.2`, `§2.3.1`).
Which node joins which is decided by the exchange, not by which command ran; the
command says which it was, names the cluster and the peer, and exits 0, or names the
refusal and exits 1 with this node's identity untouched. The code is read from standard
input, never taken as an argument, so it appears in no shell history and no process
list. `--join` with `--node` or with `--open` is a usage error.

Pairing mode MUST NOT open without this command, its equivalent in the settings UI, or
the first-run window of `§2` (`spec/protocol.md §7.1`).

---

## 9. `privatium firewall`

```text
privatium firewall [--apply]
```

Detects the platform and prints the exact command that would open the node's TCP port and
UDP 5353 (`docs/deployment.md §4.2`). `--apply` runs it after showing it and asking for
confirmation.

Never runs implicitly, never elevates silently, and the node runs correctly without it on
any network that does not block inbound connections.

---

## 10. What is deliberately absent

| Not doing | Why |
|---|---|
| `doctor` / `diagnose` | Detect and explain failures where they occur, in context, rather than in a separate command nobody runs |
| `serve` | Running a node is the default; a subcommand for it is ceremony |
| `migrate` | Schema changes rematerialize automatically (`spec/app-contract.md §4.5`) |
| `install <app>` from a registry | There is no registry (`spec/app-contract.md §9`) |
| `login` / `account` | There are no accounts anywhere in this system |

---

Copyright © 2026 Gabriel Mongefranco
