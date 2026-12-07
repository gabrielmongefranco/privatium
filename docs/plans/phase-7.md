<!--
This file is part of Privatium
docs/plans/phase-7.md
Author(s): Gabriel Mongefranco
Created: 2026-09-05
Last Modified: 2026-12-06
Summary: Phase 7, the first real app, is complete. This page links the app's repository and
         keeps the framework follow-ups that are still open. Non-normative.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Phase 7: the first real app

**Status:** complete as of 2026-12-06. The app is the Medication Tracker. It lives in its
own repository as an app folder:
[privatium-app-meds](https://github.com/gabrielmongefranco/privatium-app-meds).

No milestone plan was written for this phase. The roadmap's rule still governs the app:
if it needs a framework change to work, the framework was wrong and the change belongs
in `pv/1`. When a change to Privatium affects the app, the needed work is recorded as an
issue in the app's repository.

Deliverable, from the roadmap: the medication fill and prior-authorization tracker.

The earlier plans left these framework follow-ups for this phase. They are still open:

- Attachments (Phase 3, M25) exist for this app: a photo of a prescription, a PDF from the
  pharmacy. Whether the type whitelist, the size default and the scaffold's control fit a
  real form is decided here, against real use.
- Issue #21's second half — framework-provided Lua modules behind the `require` whitelist
  of `spec/lua-api.md §5` — waits for this app to show which module it actually lacks; the
  vendoring convention of `docs/frameworks.md §3` is the answer until then.
- `docs/frameworks.md §7`'s rule: a library earns a row by being used in a real app. This
  is the app.
- The open questions of `docs/roadmap.md` — Tier 1 rendering offline, SQLite in the
  browser — are re-read with this app's screens in front of you, and stay unscheduled
  unless one of them is what the app needs.

---

Copyright © 2026 Gabriel Mongefranco
