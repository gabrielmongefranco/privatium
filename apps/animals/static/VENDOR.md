# Vendored assets

Everything a Privatium app loads is served from its own folder. No CDN, no
`node_modules`, no build step. `docs/frameworks.md §2` explains why; the short
version is that a CDN is a third party on the critical path and this project
does not have those.

| File | Package | Version | Source | Licence | SHA-256 |
|---|---|---|---|---|---|
| `alpine-csp.min.js` | `@alpinejs/csp` | 3.17.1 | `dist/cdn.min.js` | MIT | `dd45019f9fba2b5edd4cfdc5870df1acb22d918a0ede0d0a0699ae0c866049bf` |
| `htmx-ext-sse.js` | `htmx-ext-sse` | 2.2.4 | `dist/sse.js`, unmodified | 0BSD | `3b5992a541619babefc4c169505af474df5c3039da51e59b96ccf9241ecd61d2` |

## Reproducing them

```bash
npm pack @alpinejs/csp@3.17.1
tar xzf alpinejs-csp-3.17.1.tgz
cp package/dist/cdn.min.js apps/animals/static/alpine-csp.min.js

npm pack htmx-ext-sse@2.2.4
tar xzf htmx-ext-sse-2.2.4.tgz
cp package/dist/sse.js apps/animals/static/htmx-ext-sse.js
sha256sum apps/animals/static/*.js
```

The `@alpinejs/csp` package declares the MIT License but ships no licence file, so the
text from `LICENSE.md` in <https://github.com/alpinejs/alpine> is kept beside the script as
`alpine-csp.min.js.LICENSE.txt`. The MIT License requires that notice to travel with every
copy, and this folder is built into the program.

`htmx-ext-sse` is published from the `src/sse/` folder of
<https://github.com/bigskysoftware/htmx-extensions>. Its licence is the Zero-Clause BSD
License in that folder's `LICENSE` file, the same text the npm package carries. The
unminified file is kept on purpose: it is 8.9 KB, about 2.5 KB compressed, and a reader
can check what it does.

## The SSE extension and the encrypted channel

The extension opens each stream through `htmx.createEventSource(url)`, and sets that
function only when nothing else has. On a page that a paired device opened over plain
HTTP, every request has to travel through the encrypted channel
(`spec/protocol.md §8.3`), so the framework's `client.js` replaces the function with one
that reads the stream through the channel. On the node's own computer the extension's
default, the browser's `EventSource`, is used. The app does nothing different in either
case. The extension's reconnect timer cannot be cancelled, so `client.js` also refuses a
reconnect for an element a page swap has already removed, rather than let it hold one of
the device's stream slots. If an upgrade removes `htmx.createEventSource`, the history panel on a paired
device stops updating; check for it before upgrading.

## Reasons for the CSP build of Alpine

An app is served with `script-src 'self'` and no `'unsafe-eval'`
(`spec/app-contract.md §5.4`). Standard Alpine compiles attribute expressions
with the `Function` constructor, so `x-data="{ open: false }"` cannot run under
that policy. The CSP build removes inline expressions instead: `x-data` names a
component registered with `Alpine.data()`, and bindings reference its properties
and methods by key. See `static/animals.js`.

The alternative — setting `eval = true` in `app.toml` — would hand any injected
string a JavaScript engine in order to save some typing. Do not.

## Upgrading

Bump the version, re-run the commands above, update the hashes, and re-read
<https://alpinejs.dev/advanced/csp>: the CSP build supports a subset of Alpine's
syntax, and that subset has changed between releases. For the SSE extension, confirm
that `htmx.createEventSource` is still read on every connection, and that a source whose
`readyState` is `2` after an error is still reconnected.
