# animals — Tier 1 at its interesting end

The guess-the-animal game that shipped with every BASIC and Unix system worth using. It
starts with one question, "Does it have legs?", a dog on the yes side and a fish on the no
side, and learns one animal per round, forever.

It is here because it forces the framework to prove things `hello` does not.

## Features shown

| Feature | Where |
|---|---|
| **Multi-event atomic writes** | `app.lua` → `pv.batch` emits three events as one |
| **`tx.append` returning minted ULIDs** | The new leaves are referenced before they exist |
| **Recursive SQL over event-sourced rows** | `lib/tree.lua` → `knowledge()` |
| **Stored session state** | The `cursor` table — a round survives a reload and continues on another device |
| **Splitting logic out of routes** | `lib/tree.lua` is `require`d by name |
| **Tombstones** | `reset` empties the tree and plants the starter again; the log keeps every round you played |
| **Accessible forms** | `fieldset`/`legend` for the radio pair, labels on every input |
| **The HTMX / Alpine boundary** | Both on one screen — see below |
| **Progressive enhancement** | `app.lua` → `board()` returns a fragment or a redirect |
| **Swap navigation** | `app.toml` → `[ui] navigation = "swap"`: pages change under a bar that does not move |
| **A strict CSP, satisfied** | `static/animals.js` — Alpine's CSP build, no `eval` |
| **Live updates from other devices** | `views/knowledge.lsp` → the history panel, over `/api/stream` |

## Purpose, in one sentence

**The animal tree *is* the event log.** The system learns by appending, and nothing is ever
updated. Teach it "ostrich" and that is a new line in a JSONL file you can `cat`. That is
the founding invariant made visible to a non-technical person in about fifteen seconds —
`hello` cannot show it without ceasing to be minimal, and `sketch` never touches SQL.

## HTMX and Alpine, on one screen

These are often described as opposite philosophies. They are better understood as
complementary halves of one rule:

> **If losing it on refresh loses data, it is HTMX.
> If losing it on refresh is fine, it is Alpine.**

`animals` has both, unforced:

| Interaction | Tool | Why |
|---|---|---|
| Submit a guess | HTMX | appends an event |
| Teach a new animal | HTMX | appends events, atomically |
| Tree fragment re-renders | HTMX | the node owns the truth |
| "Show the question path" disclosure | Alpine | pure UI, nothing persisted |
| Show example questions when teaching | Alpine | a hint, not an answer |
| Confirm before forgetting everything | Alpine | ephemeral by definition |

Two cases that look like exceptions and are not. **Teaching and forgetting are
plain form posts**, with no `hx-post` of their own, because they are navigations — a
separate page you arrive at and leave, and swapping a fragment there means owning the
back button. The frame's swap navigation (below) carries them like any other page change,
and the redirect each route answers with is where you land. And **every HTMX form still
carries `method` and `action`**: `hx-post` is an
enhancement, and `board()` in `app.lua` returns a fragment or a redirect depending
on `req.is_htmx`, so recording a guess never requires JavaScript.

The rule has a corollary the Alpine half has to honour too: **every write is reachable
with JavaScript off.** Alpine hides the reset form behind a confirmation and the
question paths behind a toggle, and without Alpine nothing would ever reveal them. So
`static/animals.css` has an `@media (scripting: none)` block that reverts `x-cloak` and
hides the buttons marked `pv-js-only`, the ones whose only job is to toggle Alpine state.
It is a media query rather than a `<noscript>` link because a swapped page is parsed with
scripting off, and a link inside `<noscript>` would arrive in the page as a live
stylesheet with JavaScript on. With JavaScript off the paths are printed and the reset form is
simply on the page: one step instead of two, and nothing you can do with scripts that you
cannot do without them.

### Alpine here is the CSP build, and that is the interesting part

An app runs under `script-src 'self'` with no `'unsafe-eval'`
(`spec/app-contract.md §5.4`). Standard Alpine compiles `x-data="{ open: false }"`
with the `Function` constructor, so it cannot run at all under that policy. The
CSP build trades inline expressions for registered components: `x-data` names
something in `static/animals.js`, and bindings reference its properties and
methods by key.

That is more typing and it is the right trade — the alternative is granting the
app `eval`, which hands any injected string a JavaScript engine to save a few
characters. An earlier version of `knowledge.lsp` used
`onsubmit="return confirm(...)"`, which was not a style problem but a silent
failure: an inline handler is script, and the policy blocks it.

One more thing the browser taught this app: `static/animals.js` must load **before**
Alpine. Alpine's CDN builds start themselves in a microtask as soon as their script runs,
and `alpine:init` fires right then — a component registered afterwards does not exist as
far as Alpine is concerned, and every `x-data` is an "Undefined variable" in the console.
`[ui] scripts` in `app.toml` keeps the order, and the frame loads both with `defer`.

Each use is commented in the source with *why that tool*, not *how it works*. The teaching
happens in the contrast, on one page.

Across the reference apps a reader sees all three postures without a comparison
document: server-owned state (`animals`, HTMX), client-owned ephemeral state (`animals`,
Alpine), and client-owned everything (`sketch`).

## Pages change in place

`app.toml` sets `[ui] navigation = "swap"`. A link or a form inside the page fetches the
next page as usual, and the frame swaps only its main region in, so the bar and footer stay
put and the screen does not flash between pages. The new page's heading takes focus, the
window title changes, and the address bar shows where you are. The back button reloads the
page you go back to. Anything outside the app — Settings, the launcher, another app — is a
full page load, as before. See `spec/lua-api.md §4.1` for the rules.

Two things follow for the code. The stylesheet and both scripts are listed under `[ui]` in
`app.toml` and loaded once, in the head, so no view carries a `<link>` or a `<script>` of
its own (`PV111`): a swapped page never runs one. And `static/animals.js` binds its
listeners to `document` once, when it loads, so a swapped page needs nothing re-run. Alpine
starts the components of a swapped page by itself, since it watches the document for new
elements.

## The starter tree

A game with no tree shows the starter tree: two animals and the question that tells them
apart. Opening the game or **What I know** writes nothing. Your first answer, **Start
over** or **Forget everything** stores the starter tree as three ordinary `put` events in one batch. `lib/tree.lua` holds the words
in `STARTER` and the write in `plant(tx)`. The framework runs the game's POST requests one
at a time, so if a form is sent twice, the second request finds the tree the first one
stored. After that, nothing is special about those
rows; the first wrong guess turns a leaf into a question the same way it always has.

Because opening the game writes nothing, you can open Animals on a new computer before
you pair it, and nothing reaches your other computers. If you play on two computers
before you pair them, each one stores its own tree, and after they sync you have both.
Each new round starts from the same tree on every computer: the older of the two, or the
example records if one computer loaded them. **What I know** lists the animals of both.

**Forget everything**, on the What I know page, tombstones every node and plants the same
starter tree in the same batch, so the game goes back to its first question rather than
to an empty screen.

## The learning step

You land on a leaf. The app guesses "is it a *penguin*?" You say no, and tell it you meant a
*wombat*, distinguished by "does it have cubic droppings?"

The naive move creates a new question node and re-points the parent at it — but the parent
may not exist (this could be the root), and finding it means a traversal.

Instead, **the leaf becomes the question, in place, keeping its own ULID:**

```
before:                  after:
                                [does it have cubic droppings?]
   [penguin]      →             /                            \
                           yes /                              \ no
                       [wombat]                            [penguin]
```

Three `put` events: one rewriting the leaf into a branch, two creating fresh leaves. The
parent is never touched, and every existing pointer into the tree stays correct because the
branch reuses the leaf's id.

That is only clean when identity is a ULID you control and writes are appends.

## Sample data

`sample/seed.jsonl` holds seven events — three questions and four animals — a larger tree
than the starter, for seeing the knowledge page and the question paths populated. It loads
only when you ask (`spec/app-contract.md §9`). Answer **This is my first Privatium
computer** when the launcher first asks, or choose **Add example records to Animals** on
the launcher while the game holds no records. The events are appended as this node's own,
with fresh envelopes. There is no `cursor` row in it, so the first round starts at the
root.

Load it before you play. Your first answer, **Start over** or **Forget everything**
stores the starter tree, and a seed loads only while the app holds no records, so once
the game holds those three records the offer is gone. To try the seed after that,
choose **Clear data** for the game on the settings page, then add the example records
from the launcher before you play again.

## Reading your own game history

```bash
jq -r '[.ts, .op, .d.text] | @tsv' data/animals/log/*.jsonl
```

Every animal you ever taught it, in order, including the ones you reset away.

## Watching another device teach

The **What I know** page has a panel called **Newest questions**. Each animal you teach
adds one question to the tree, and the panel lists the five newest, newest first. Teach
an animal on your desktop while your phone shows that page, and the phone's list changes
on its own. If the phone is paired with the desktop, that happens at once. If it is
paired with another computer in your cluster, it happens when the two computers sync.
There is no polling code and no reload.

It takes four attributes on two elements, and one vendored file:

```html
<section id="history" hx-ext="sse" sse-connect="<?= url('/api/stream') ?>">
  <div hx-get="<?= url('/knowledge/history') ?>"
       hx-trigger="sse:append, sse:resync, htmx:sseOpen from:#history">
```

- `hx-ext="sse"` and `sse-connect` open the app's stream of changes, `/api/stream`
  (`spec/data-api.md §3`). The stream sends an `append` event for every change, made on
  this device or synced from another.
- `hx-get` and `hx-trigger` fetch the list again from `/knowledge/history`, which
  answers with `views/_history.lsp` alone. The list refreshes on each `append`, on a
  `resync` (the node rebuilt the app's data), and each time the stream opens. The last
  one matters after a lost connection: changes made while the stream was closed are not
  sent later, so the list asks for them.
- `static/htmx-ext-sse.js` is htmx's SSE extension, version 2.2.4, listed in
  `[ui] scripts` and recorded in `static/VENDOR.md`.

The same markup works on the node's own computer and on a paired phone. On the phone,
every request travels through the encrypted channel, and the framework's `client.js`
makes the extension read the stream that way too. The app does nothing different.

Every answer in a round also writes a change, so the list refreshes then as well. That is
why the panel is not a live region: a screen reader would read the same questions out
after every answer. The list holds nothing you can focus, so a refresh never moves your
place on the page. With JavaScript off, the list is part of the page and shows what was
true when the page loaded.

To try it, pair a phone with the node (**Settings › Devices**), open **What I know** on
the phone, and teach an animal on the desktop.

---

Copyright © 2026 Gabriel Mongefranco
