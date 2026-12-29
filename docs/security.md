<!--
This file is part of Privatium
docs/security.md
Author(s): Gabriel Mongefranco
Created: 2026-08-28
Last Modified: 2026-12-28
Summary: Threat model, protections, and honest statements of what is not protected.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Security Model

Non-normative narrative. Normative requirements live in `spec/protocol.md §7–9`.

**Current build:** the node provides live pairing at `/ws/pair` and the encrypted
application channel at `/ws`. The node binds IPv4 on every interface and IPv6 where
available. Unpaired LAN browsers receive only the bootstrap set, and only when they use
an address or name the node answers to (§2.1); a request from the node's own machine —
loopback, or the node's own LAN address opened from its keyboard — keeps the owner's
existing access, held to a `Host` header that names the machine the same way
(`spec/protocol.md §8.4`). The node advertises itself over mDNS and answers UDP probes
(`spec/protocol.md §6`); what it advertises is its public identity and app slugs, never
data. What it hears back is checked before it is listed — an ID that is not shaped as
one is dropped, a name is cut to length — and the UDP responder answers a bounded number
of probes a second from a bounded number of addresses, so a flood of invented addresses
cannot use it to amplify traffic.

A device proves who it is in the first messages of the encrypted channel
(`spec/protocol.md §8.3`). Until it has, the node keeps a place for its connection for
at most ten seconds, and it keeps few such places: 32 in total, and 8 for one address
that is not the node's own machine. A connection past either number is closed with code
4429 before the node reads anything from it, and the browser asks the person to wait a
moment and reload. A first message longer than 8192 bytes is refused. A session that is
open holds no place. These limits bound the memory a stranger can make the node use;
they do not remove it. Each connection that holds a place can still make the node hold
one message as large as a request, which is `api.max_body` plus 64 KiB, until its ten
seconds end. With the default settings that is about 130 MiB in total.

The node also limits how many network connections it keeps open, because each one uses
one of the files the operating system lets a program open, and a program that runs out
cannot accept anyone, its owner included. It allows 128 connections from its own computer,
512 from all other devices together, and 128 from any one address on the network. A new
connection past one of those numbers is closed at once. A connection that does not send a
complete request within 30 seconds is closed too, and so is one that stays quiet for 30
seconds after its answer. On Linux and macOS the node raises its own open-file limit to
8192 when the system allows it; if the limit stays lower, the node allows fewer
connections in the same proportions. When the node closes connections for one of these
reasons, it says so on standard error, at most once a minute for each reason. These
limits keep the owner's own browser and the devices already connected working while
someone floods the node. They do not stop the flood. While it lasts, a device that is not
yet connected may be refused, and a device that uses many addresses, as an IPv6 device
can, counts as many devices.

Pairing opens only from the node itself — the devices page, `privatium pair`, or
`--open` on a node no device has paired with yet — and the code is shown there as four
emoji and two words. A phone that loads the node's address gets the pairing screen; a
paired device is listed on the devices page, where the owner can label or revoke it, and
a revoked device's open channel closes at once. A paired device cannot open pairing,
revoke another device or rename the node: those need the owner at the node.

The session helpers reject invalid keys, expired or mismatched certificates, altered
handshake transcripts, and unauthentic frames. A certificate is dated by the clock of
the node that issued it, so one dated up to a day ahead of the device's clock is
accepted; one dated further ahead is refused with a message saying that the two
computers disagree about the date and time (`spec/protocol.md §2.3.2`). A failed frame
permanently closes its direction; the transport must close the whole connection. Fresh
ephemeral keys are required on reconnect, and counters stop at 2³² frames per direction.
Browser helpers use vendored Noble cryptography and `crypto.getRandomValues`. On a
plain-HTTP page they use nothing from `crypto.subtle`, because a browser does not offer
it there. On an HTTPS page they use `crypto.subtle` for one purpose: to create and use
the device's two private keys as keys that scripts cannot read (section 2.3).

## 1. Who this protects against, and who it does not

| Adversary | Outcome |
|---|---|
| A passive sniffer on your LAN | **Defeated for channel content.** Application requests and responses are encrypted; bootstrap documents, public assets and network metadata remain visible. |
| Someone who finds your node on the network — a guest on your Wi-Fi | **Defeated.** No pairing, no data. Unauthenticated endpoints return an ID and nothing else. See §2.1. |
| Someone on your network who floods the node with connections to stop it answering | **Limited, not prevented.** Your own computer and the devices already connected keep working, but a device that is not yet connected may be refused while the flood lasts. See the connection limits above. |
| An active on-path attacker on any plain-HTTP load, including after pairing | **Wins by replacing the client.** Stored device keys are exposed. See §4. |
| A substituted node reached by a genuine client | **Refused.** Pinned key mismatch, no override. |
| Someone with your unlocked laptop | **Wins.** Privatium is not disk encryption. Use LUKS/FileVault/BitLocker. |
| Another account or program on the node's own computer | **Wins while Privatium runs.** The node treats every request from its own computer as the owner's. See §1.1. |
| Someone who steals your backup folder | **Wins.** Backups are plain text by design. Encrypt the destination. |
| A malicious app folder you installed | **Contained, not eliminated.** See §6. |
| Another account on the same computer, opening the data folder's files directly | **Refused on Linux and macOS** when Privatium created the data folder, because only your account and an administrator can open it. On Windows, Privatium makes the `identity/` folder and each private key in it with an access list that lets in only your account and SYSTEM and ignores the permissions of the folder above it. The rest of the data folder on Windows keeps whatever access its parent folder gives. A folder or key file that already existed, such as a `privatium-data` folder you made or one an earlier version created, keeps its permissions. Privatium warns at start when other accounts can open `identity/`, `node.key` or `cluster.key`, or on Linux and macOS the data folder, and says how to fix it. A Windows drive formatted as FAT32 or exFAT, as many USB drives are, has no access lists, so every account can open every file on it. Privatium warns about that too and asks you to move the data folder to an NTFS drive. File permissions do not stop an account from using Privatium while it runs. |
| A nation-state | Out of scope. This is a refill tracker. |

### 1.1 Other accounts and programs on the node's computer

The node treats a request that comes from its own computer as the owner's. Such a
request needs no pairing and no password, and it reaches every page
(`spec/protocol.md §8.4`). The node looks only at the address the request came from. It
cannot tell which account on the computer sent it.

While Privatium runs, this means:

- Anyone signed in to the computer, under any account, can open the node's local
  address, such as `http://127.0.0.1:8420/`, and use Privatium as you do. They can read
  and change the records of every app, pair a device of their own, and revoke yours.
- Any program on the computer can do the same, whichever account runs it.
- File permissions on your data folder do not prevent this. An account that cannot open
  the folder can still ask the running node for what is in it.

What you can do:

- Run Privatium only on a computer where you trust every account and every program.
- On a computer you share, stop Privatium before someone else uses the computer.
  Switching to another account without stopping it leaves it running.
- Look at the **Devices** page from time to time. A device that someone paired this way
  stays paired after Privatium restarts. Revoke any device you do not know (section 8).

Section 2.3 covers a proxy, tunnel or port forward on the node's computer, which gives
the same standing to people who are not at the computer at all.

## 2. Three properties, often confused

Almost every muddled conversation about pairing comes from collapsing three separate
guarantees into one. Normative version: `spec/protocol.md §7.0`.

| # | Property | Question | Mechanism |
|---|---|---|---|
| **1** | Program authenticity | Is this client genuine? | Package signature, notarization, or a CA chain |
| **2** | Device authentication | May this device talk to the owner's cluster? | PAKE first contact, pinned keys after |
| **3** | Transport security | Is the channel confidential? | The derived session key |

| Client | 1 | 2 | 3 |
|---|---|---|---|
| Native desktop / mobile | ✔ | ✔ | ✔ |
| Browser or PWA over TLS | ✔ | ✔ | ✔ |
| **Browser over plain HTTP on LAN** | **✘ §4** | Conditional on genuine client code | Conditional on genuine client code |

**Property 2 is not a login step layered on property 3.** A password-authenticated key
exchange does both at once — deriving a usable key *is* the proof that both sides held the
code. There is no "authenticate, then encrypt." An attacker without the code does not get a
rejected login; the handshake produces nothing at all.

The practical consequence: never run a PAKE to open a channel and then send the code as a
bearer token to log in. That puts the code on the wire, makes it replayable, and throws away
the reason for choosing a PAKE.

### 2.1 The guest on your Wi-Fi

The common worry, and the one property 2 exists for.

Discovery is public — anyone on the network can see a node exists, which is inherent to
mDNS. What a guest gets from that:

1. They load the page.
2. Pairing mode is closed unless you pressed the button. The handshake is refused.
3. Even with it open: 16 bits, a 120-second window, rate limiting, and at most fifteen
   attempts before the window closes. That is roughly 1 in 4,400, and every attempt
   writes a replicated audit event that appears on your phone.

A guest is a **passive** adversary, so property 1 never enters into it. Property 2 excludes
them, and it does so identically on plain HTTP and on TLS.

A web page cannot take the guest's place. DNS rebinding is a trick where a website points
its own name at your node's address, so a visitor's browser sends that site's requests to
your node. Such a request names the site in its `Host` header. From another machine, the
node answers only a `Host` that names the node itself:

- one of the node's own addresses, with or without the port;
- a loopback name, such as `localhost`;
- the `.local` name the node advertises, which is its Node ID followed by `.local`;
- a name you list under `allowed_hosts` in the `[node]` section of `config.toml`.

It refuses every other name before it serves the pairing page, the manifest or a
WebSocket (`spec/protocol.md §8.4`). The refusal tells the visitor that the node does not
answer to that address, and that you can add the name to `allowed_hosts`.

What this does not stop:

- A device on your network can still do everything a guest can, because it can use the
  node's real address. Pairing keeps guests out, not this check.
- The node trusts every name you list under `allowed_hosts` the same way. List only names
  you control, such as your own proxy's.
- Any other name stops working from other machines until you list it. That includes a
  DNS or dynamic DNS name, a public address that your router forwards to the node, and
  the computer's own `.local` name, which is not the one the node advertises. For
  example: `allowed_hosts = ["notes.example.org"]`. Restart the node after you change it.
- Requests from the node's own computer follow the owner rule of `spec/protocol.md §8.4`,
  which checks `Host` in its own way.

### 2.2 Pair once, trusted after

The browser generates its own keypair during pairing and stores it with the pinned cluster
key under the page origin. Subsequent visits use those directly — no code, no prompt. Native
clients use Keychain, Keystore, or the OS keyring.

Lose that storage and you re-pair. There is deliberately no recovery path that skips
pairing. Each device is separately revocable, so your laptop's browser and your phone's
browser are two entries. Revoking one on the devices page writes the revocation to the
registry — the record of the pairing stays — closes that device's open channel at
once, and refuses its next handshake. A device's key is never registered twice: a browser
that lost its storage pairs again with a new key and appears as a new entry.

Browser storage is per-origin, so a device paired at a LAN address has no credential at a
public name and must pair again — the everyday argument for one resolvable name across all
paths.

### 2.3 Where a browser keeps its keys

A paired browser holds two private keys. Where it keeps them depends on how the page was
loaded.

| Page loaded over | Private keys are kept as | A script in the page can |
|---|---|---|
| Plain HTTP, the usual case on a home network | Bytes in `localStorage` | Read the keys and copy them |
| HTTPS, in a browser that offers Ed25519 and X25519 keys | Key objects in IndexedDB that cannot be exported | Use the keys while it runs, but not copy them |

The node itself serves plain HTTP. A browser reaches the second row only when a proxy
that holds a certificate serves the node at an HTTPS address. Privatium does not set
this up for you, and no proxy product has been tested with it yet. The node expects
three things of the proxy:

- The proxy runs on a different machine from the node. Never run a proxy, tunnel or port
  forward on the node's own machine. It connects to the node from that machine, so the
  node may treat every visitor as its owner, with no pairing.
  - When the program adds a header proxies add, such as `X-Forwarded-For`, `Via` or
    `Forwarded`, the node answers 403 with a message that says the proxy has to run on
    another computer (`spec/protocol.md §8.4`).
  - When it adds none of them, the node cannot tell it from your own browser. Many
    programs add none by default: an nginx `proxy_pass`, port forwards such as `ssh -R`
    and `socat`, and tunnels in TCP mode. If the program sends this machine's own name
    or address as `Host`, as nginx does by default, every visitor is treated as the
    owner. If it passes `Host` through, a visitor only has to send that name.
- The proxy passes the `Host` header through unchanged.
- The proxy's name is listed under `allowed_hosts` in the `[node]` section of
  `config.toml`, such as `allowed_hosts = ["notes.example.org"]`. The node refuses any
  other name from another machine (§2.1).
- The proxy passes WebSocket connections through, including the `Origin` header.

The proxy still reads the pages from the node over plain HTTP. The certificate protects
the network between the browser and the proxy, and nothing protects the network between
the proxy and the node. Put those two machines on a network you trust.

A key that cannot be exported is not enough by itself. A script can still ask the
browser to combine that key with the node's public key, and the result is a long-term
secret that opens sessions from any machine. So a browser in the second row also signs
every session it opens, and it tells the node so when it pairs. The node records this
for the device and refuses a session from that device without a valid signature
(`spec/protocol.md §8.3`). The signature covers values the node chose for that one
connection, so a signature cannot be prepared ahead of time or used twice. The devices
page shows "Signs every connection" beside such a device.

What this does and does not give you:

- Malicious code that runs in the page, for example a replaced script, can act as the
  device for as long as it runs. It cannot take the keys away and keep acting as the
  device later from somewhere else.
- A device paired before the node had this feature, or paired over plain HTTP, keeps
  working without signatures. To get the protection, pair the browser again over HTTPS
  and revoke the old entry on the devices page.
- The refusal is made by each node. A node that runs an older version ignores the
  setting, so update every node in the cluster.
- A browser that cannot store key objects, for example one that blocks site storage,
  pairs with key bytes as on plain HTTP. Its entry on the devices page does not say
  "Signs every connection".
- The **Forget this pairing and pair again** button, which the browser shows when it
  cannot verify the space or when the space did not accept the device, deletes the
  stored key objects as well as the `localStorage` entry.

## 3. What is encrypted where

| Path | Confidentiality | Peer authentication |
|---|---|---|
| Native client ↔ node | X25519 + HKDF + ChaCha20-Poly1305, pinned statics | Pinned key, TOFU at pairing |
| Browser ↔ node, LAN HTTP | Same, in pure JS, inside the `/ws` channel (`spec/protocol.md §8.3`); only code and the bootstrap page cross in the clear (`§8.4`) | Pinned cluster key, TOFU at pairing |
| Browser ↔ node, Tailscale | WireGuard + TLS on `ts.net` | Tailnet identity |
| Browser ↔ node, DuckDNS + LE | TLS | webPKI |
| Tor Browser ↔ node | Tor | Onion address is the key |
| Node ↔ node, LAN | X25519 + HKDF + ChaCha20-Poly1305 inside `/ws` | Pinned cluster certificate and static key |
| Node ↔ node, via relay | Same — the relay forwards ciphertext | Pinned key |
| `data/` at rest | **None.** Plain text, deliberately. | — |

The at-rest decision is the whole product. Encrypting the logs would defeat the restore
story, which is the reason the project exists. The correct place for at-rest encryption is
the filesystem, where the OS already does it well.

Node sessions can use only the sync routes, health and manifest; they cannot browse
apps, settings, skills or pairing routes. Sync carries whole log streams, including
apps that are not mounted locally. Every cluster member therefore holds all data that
has reached the cluster. Revocation overrides remembered peer hints and is checked
again before queued incoming app ranges are written.

### 3.1 Full-page response handoff

Full-page forms cross the encrypted channel once. The node can retain the response
stream in memory while the browser opens a fresh document with the destination app's
permissions. Per-tab storage holds only an opaque reference and destination metadata,
never the form body or rendered page. The same active device can consume the response
once. Slots are bounded and expire after 120 seconds; nothing is written to a disk
cache. This is response delivery, not event deduplication (`protocol.md §8.3.1`).

If delivery is lost, the operation may already have completed. The browser asks you to
check before submitting again. It does not automatically repeat the form.

If the tab opens a different page before the response is shown, the browser asks the
node to drop the response and opens the page you asked for.

## 3b. Relays, discovery, and what leaks

Three pieces of infrastructure sit outside your machines. None can read your data; each
leaks something.

| Component | Sees | Does not see |
|---|---|---|
| **Relay** (hole-punching fallback) | Source and destination addresses, timing, volume | Anything inside — transport encryption is end to end |
| **Mainline DHT** (pkarr discovery) | That a key published an address, and which address | Who you are, what the node is, any content |
| **pkarr DNS server** | Which keys are being resolved, and by whom | The same — nothing readable |

### A relay is a safer place than a node

This is worth stating plainly because the intuition runs the other way. A relay forwards
ciphertext and stores nothing. A **full node holds a complete plaintext replica**. If you
have one rented machine and health data, host the relay and decline the node
(`docs/deployment.md §2.1`).

### pkarr exposure equals dynamic DNS

Anyone holding the key resolves the current address — exactly as anyone holding a DDNS
hostname resolves theirs. It is not worse. Specifically:

- BEP44 targets derive from the public key, so the keyspace is **not enumerable**
- Records expire within hours, so an offline node leaves no trail
- pkarr uses **BEP44 mutable items, not BEP5 infohash announcements** — a node never appears
  as a peer for any content and must never be made to
- Publishing is optional and separately disableable; a LAN-only node should not publish

For better than DDNS-equivalent, publish under a key derived per period from the cluster key.
An observer who captures the key once then cannot track the node indefinitely.

### Direct addresses are opt-in, and publishing them is the trade

The transport publishes only the home relay address by default. Direct addresses require
`include_direct_addresses`, and **the account-free remote path needs them** — a relay-only
record means relayed traffic, which is exactly what hole punching exists to avoid.

The trade is explicit: publishing direct addresses associates the node's public key with
its current IP address, for anyone holding the key. This is the same exposure as the
dynamic-DNS comparison above rather than a new one, but it is a separate switch and should
be presented as one. A LAN-only node should publish nothing.

### One operational note

DHT traffic resembles BitTorrent to deep packet inspection and is blocked on many corporate
and campus networks. Nothing is being shared, but on a managed network the traffic pattern
alone may draw attention. Owners in those environments should disable `discovery.pkarr` and
rely on DNS discovery.

## 4. Property 1: the honest gap

Every load over plain HTTP is exposed to client replacement, including the stored
device keys. An active on-path attacker can replace the bootstrap page and JavaScript
on any visit. The replacement runs under the same origin and can read the keys the
browser kept in localStorage, impersonate the paired device and read its data. Pairing
does not have to be open, and the attacker need not have been present at first pairing.

The bootstrap's integrity hashes arrive over the same HTTP connection. An attacker can
replace those too. Pinning a cluster key protects a genuine client from a substituted
node; it cannot make a replaced client check that key. This differs from SSH, where the
installed client executable is already trusted.

With genuine client code, the encrypted channel protects application data from passive
listeners. Scripts and stylesheets recreated by that client receive integrity hashes
from authenticated channel bytes for same-origin resources. A permitted remote
resource needs a canonical integrity hash of the declared digest length in the
authenticated HTML; malformed hashes are refused before the resource is loaded. Imported JavaScript
modules, including framework modules, have no per-import integrity. Neither protection authenticates the next bootstrap.

The plain-HTTP path still needs no domain, account or certificate setup. The pairing
screen a new device sees and the node's code page both disclose the risk, in the same
words, and the risk applies to every visit. A paired device sees no notice between pages:
the bootstrap it loads on each navigation shows nothing of its own until the requested
page arrives. A signed native client or an independently authenticated transport on every
visit closes this gap; protecting only initial pairing does not protect later HTTP loads.

Serving the node at an HTTPS address through a proxy on a second machine is one such
transport, for the network between the browser and the proxy. The certificate
authenticates each page load there, and a browser paired there keeps its keys in a form
that scripts cannot copy. Section 2.3 lists what the proxy has to do and what it leaves
unprotected. This needs a domain, a certificate and that second machine, which the
plain-HTTP path does not.

## 5. Why there is no verification screen

An earlier draft included a short-authentication-string step: both screens show three
emoji, the human confirms they match.

It was removed because **a PAKE already does that job**. SAS exists in ZRTP and Signal
because their Diffie-Hellman is unauthenticated — there is no shared secret, so a human has
to supply the authentication out of band. Privatium has a shared secret: the pairing code.
An attacker without it cannot complete the handshake at all.

And against the one attack the PAKE cannot stop — the substituted client in §4 — a SAS is
useless, because the attacker's client displays whatever numbers it wants.

So the SAS would have been a screen that adds friction, teaches users to click through
security dialogs, and protects against nothing. It is normatively forbidden
(`spec/protocol.md §7.6`).

## 6. Pairing code strength

16 bits, node-generated, single-use, 120-second TTL, 5 attempts per code, rate-limited to
one attempt per two seconds per source.

A window for devices issues at most three codes, so an online attacker gets at most 15
guesses out of 65,536, a 0.023% chance, however many addresses the guesses come from.
A window that admits another space issues one code, so 5 guesses, a 0.008% chance,
because admission hands over the cluster key. When the last code is used up the window
closes, the closing is written to the audit log, and nothing can pair until the owner
opens pairing again. The attacker must also be attacking during a window the owner
deliberately opened.

The two-second limit counts an IPv6 source by its /64 prefix, because one machine
usually holds a whole /64 and could otherwise use a new address for every guess. An
IPv4-mapped IPv6 address is counted as its IPv4 address. Because the code goes through a
PAKE rather than being sent as a bearer token, there is no offline dictionary attack: each
guess costs a full network round trip. A guess is counted the moment the node answers a
device's first message, because that answer already reveals whether the code matched; a
device that never sends its confirmation has still spent one, and five spent guesses
replace the code inside the same window, or close the window when it was the last code. A guess is against the code it was made
against: once five failures have replaced the code, or another device has paired, a
confirmation still on its way is refused and nothing is sealed for it. A device that
opens the pairing socket and then says nothing is dropped after thirty seconds, with no
guess counted.

A node runs one pairing at a time (`spec/protocol.md §7.5`). While a device or another
space is pairing with it, or while it joins another space, any other device that tries is
told the space is busy and to try again in a moment, and that try is not counted as a
guess. A join the owner asks for at such a time is refused the same way, before anything
is dialed. This stops two pairings from acting on an older picture of the node, such as
a cluster it has just left. Keeping the node busy costs a stranger a guess each time,
because a pairing starts only when the node accepts a device's first message.

For comparison, a 6-digit banking OTP is roughly 20 bits with far worse ergonomics and
frequently a 5-minute window.

The code is never owner-chosen. Owner-chosen codes get reused, get written on the monitor,
and get set to `0000`.

## 7. App folders are trusted-ish code

Installing an app folder means running its SQL on your node. The sandbox
(`spec/app-contract.md §7`) blocks the dangerous part — a connection that can `ATTACH`
can read `identity/node.key` into a table — but within its own tables an app sees
everything.

Therefore:

- App SQL runs on a read-only, `query_only` connection behind an authorizer that refuses
  every write, every `PRAGMA`, `ATTACH` and extension loading. These are hard requirements,
  not defaults to be overridden, and the framework's own connection is never handed out.
- Apps may read `sys.v_*` views but MUST NOT write to `sys` tables.
- The node reads and serves only files that are really inside the app folder. A
  symbolic link in the folder whose real target is outside it is refused, so a cloned
  folder with a link such as `static/k.bin` pointing at `../../../identity/node.key`
  cannot hand that file to a browser or to the app. A request for a file behind such a
  link gets a 404. A template or `sample/seed.jsonl` behind one is treated as missing,
  `require` refuses a `lib/` module behind one, and an `app.toml`, `app.lua` or
  `schema.sql` behind one stops the app from loading. Each time the app loads, the node
  names every such link once, as a load warning, so the owner can replace it with a copy
  of the file. A link whose target stays inside the folder works as before, and so does
  an app folder that is itself a link, such as a development checkout linked into
  `apps/`.
- The install flow warns the owner in the same terms you would warn them about running a
  script from a stranger.
- There is no app registry in `pv/1`, deliberately. A registry implies curation, curation
  implies a trust signal, and a false trust signal is worse than none.
- Apps share the node's origin. Script from an installed app running in the owner's own
  browser on the node has the owner's standing there: it can open pairing through
  `/api/v1/pair` or submit the devices page's forms, as the owner could. That is one more
  reason to treat an app folder as code you chose to run, not a boundary the framework
  draws for you.
- The bar and footer the node inserts into a Tier 2 document (`spec/app-contract.md §5`)
  change nothing about that document's policy. The two pieces it adds to the head are the
  chrome's own stylesheet and script, served from the node's `/static/` with their
  integrity hashes, so the app's `default-src 'self'` admits them as it stands and no
  permission widens. Nothing inline is added and nothing from another origin. The
  inserted markup is the node's, rendered from the app's manifest with every value
  escaped, and the document between the anchors is served as the app wrote it.
- Swap navigation (`[ui] navigation = "swap"`) keeps one document across an app's pages,
  so the mount is the boundary a swap may not cross. A document's security policy and its
  loaded scripts cannot be changed by swapping HTML into it; a page from another app or
  from the framework's own prefixes would otherwise run under the wrong policy, next to
  the wrong scripts. The scope rule in `chrome.js` sends every boosted request that leaves
  the mount, or touches `/settings`, `/api`, `/skills`, `/static` or `/ws`, to a fresh
  document, on the encrypted channel and on plain HTTPS alike
  (`spec/protocol.md §8.3.1`). A swapped page's head is never used and htmx runs no
  script that arrives in swapped content, with `allowScriptTags` off in every frame.
  htmx's history cache is off, so a swapped page is never copied into browser storage.

## 8. Revocation

Revoking a device does two things. It sets `revoked_at` on the device's `sys_device` row,
and it writes a row for the device in `sys_device_revocation`
(`spec/data-dictionary.md §3.2b`). Both are replicated, so revocation propagates to every
node. Sessions are checked per request, so revocation is immediate on any node that has
received it.

The second row is needed because nodes write to a device's row for other reasons too. A
node notes when it last saw the device, and the owner can relabel a device on any node.
A node that has not heard of the revocation yet writes the row without `revoked_at`, and
when the nodes sync, that copy can replace the revoked one. No node writes to the
revocation row that way, so every node keeps refusing the device.

Two gaps remain while the cluster mixes versions. A node that runs an earlier version
reads `revoked_at` alone, so it can accept a revoked device again. A device that an
earlier version revoked has `revoked_at` alone, with no second row. It still counts as
revoked, but a later write from a node that had not heard of that revocation can bring
it back. Update every node in the cluster to close the first gap. For the second, open
the **Devices** page after every node is updated, and revoke again any device you had
revoked that is listed there.

Revocation is not a delete. The record of what was paired and when survives permanently —
that history is a security feature.

A revoked browser still holds its old pairing. The next time it opens the space, the page
says that the space did not accept this device and shows a **Forget this pairing and pair
again** button. The button removes the old pairing from the browser, and the pairing
screen then appears. To use that browser again, open a new pairing code on the node and
enter it there.

**Revoking a node** (`spec/protocol.md §2.3.4`) is the same button on the devices page,
on a row whose kind is a space. It revokes the node's device row as it revokes any
device's, and writes a `sys_node_revocation` row beside it, all of which replicate; every
node that holds them refuses that node's channels and never admits its key again. The
revoked node itself, once the row reaches it, stops syncing, refuses every channel, and
tells its owner; to use that machine again, stop it, delete its `identity/` folder, start
it, and admit it as a new space. A phone or a browser that never syncs keeps trusting the
revoked node's certificate until that certificate expires, at most 180 days. There is one
exception: a revoked node that has not heard of its revocation, and finds no other space
of its cluster in its own records, renews its own certificate (`spec/protocol.md §2.3.1`),
so that limit does not hold for it. An owner who needs a hard cut rotates the cluster.

**Rotating the cluster** (`spec/protocol.md §2.3.5`) is a procedure, not a command. On
each node you keep, stop it, delete its whole `identity/` folder, and start it again.
Each node then has a new key, so a new ID, and stands alone in a fresh cluster. The new
key is needed because every node still holds the old rows, and a node that comes back
with a key the others already know is refused. Admit the nodes to one another as
`docs/deployment.md §3` describes: a window on one, and `pair --join` from each other.
Each joins as a new node. Then, on the devices page, revoke every device row the old
cluster had, which means phones, browsers and the nodes' old IDs alike. A row's keys are
accepted by every node that holds the row, whatever cluster it was paired into, and a
node cannot tell an old cluster's row from a new one on its own. Pair the devices again.

There is no key rotation in `pv/1` (`spec/protocol.md §2.3`). A compromised *node* key
means re-initializing the node and re-pairing every device. This is a known gap.

## 9. Data destruction

There is no "hard delete." `op: "del"` writes a tombstone; the original event remains in
the log forever, and that is intentional — an append-only log you can secretly rewrite is
not an append-only log.

**Clear data** on the settings page follows the same rule. It writes one delete event
for each record in the app and removes no file (`spec/protocol.md §4.6`). The records
this node holds disappear from the app on every paired device. A record made on a
device that has not synced since is not deleted, and it returns when that device
connects. The old events stay readable in
`data/<app>/log/` to anyone who can read that folder. The confirmation page says so
before the owner types the app's name.

**Set aside the incomplete line** is the one action that changes a log file. It moves
only the bytes after the file's last newline, which a write cut short left there and which
are not a line of the log, into a file beside it. It runs only when the owner confirms it
on the settings page of the computer that runs Privatium, with the form's token, and only
on that computer's own log file (`spec/protocol.md §3.1`, `§4.1`). No whole line moves or
changes, and the moved bytes are kept.

The supported way to destroy data irrecoverably is to destroy `data/`, including every
copy your sync tool has made. Say that plainly in the UI. Anyone whose threat model
requires deniable deletion should not use an append-only system.

## 10. Reporting

Report suspected vulnerabilities to <privatium@mongefranco.com>. Do not open a public
issue for a security defect.

---

Copyright © 2026 Gabriel Mongefranco
