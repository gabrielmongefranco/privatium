<?--
This file is part of Privatium
apps/animals/views/knowledge.lsp
Summary: Everything the app has learned, and the button that forgets it.
Notes: See README file for documentation and full license information.
--?>

<div class="animals">
<h1>What I know</h1>

  <table>
    <thead>
      <tr>
        <th scope="col">Animal</th>
        <th scope="col">Questions leading here</th>
      </tr>
    </thead>
    <tbody>
    <? for _, r in ipairs(rows) do ?>
      <tr>
        <td><?= r.animal ?></td>
        <? if r.path == '' then ?>
          <td class="pv-path">(the first one)</td>
        <? else ?>
          <?-- ALPINE. Collapsed by default so the table stays scannable; paths get
               long fast. `disclosure` is registered in static/animals.js — the CSP
               build cannot evaluate an inline x-data object, and this app does not
               grant itself 'unsafe-eval' to get one. --?>
          <td class="pv-path" x-data="disclosure">
            <button type="button" class="pv-btn pv-btn-quiet pv-js-only"
                    x-on:click="toggle"
                    x-bind:aria-expanded="open"
                    aria-controls="path-<?= r.animal_id ?>">
              <span x-text="label">Show</span> path
            </button>
            <span id="path-<?= r.animal_id ?>" x-show="open" x-cloak>
              <?= r.path ?>
            </span>
          </td>
        <? end ?>
      </tr>
    <? end ?>
    </tbody>
  </table>

  <?-- HTMX over the stream. The section opens the app's stream of changes once (`hx-ext`,
       `sse-connect`), and the list fetches itself again (`hx-trigger`, `hx-get`) when a
       change lands, when the node says it rebuilt the app's data, and when the stream opens
       or reopens, because nothing written while it was closed is sent afterward. A change
       synced from another device lands like one made here. On a paired device the stream
       travels through the encrypted channel (static/VENDOR.md says how).

       There is no live region: every answer in a round, on any device, also refreshes the
       list, and a screen reader would read the same questions out again each time. The
       list holds nothing focusable, so a refresh never moves focus. --?>
  <section id="history" class="animals-history" aria-labelledby="history-heading"
           hx-ext="sse" sse-connect="<?= url('/api/stream') ?>">
    <h2 id="history-heading">Newest questions</h2>
    <p>Each animal you teach adds one question. The newest come first, including the ones
       you teach on your other devices.</p>
    <div hx-get="<?= url('/knowledge/history') ?>"
         hx-trigger="sse:append, sse:resync, htmx:sseOpen from:#history">
      <?= render('_history', { recent = recent }) ?>
    </div>
  </section>

  <?-- ALPINE for the confirmation, HTMX-shaped form for the write.

       The old version of this used onsubmit="return confirm(...)". That was a bug
       rather than a preference: an inline handler is script, this app's CSP has no
       'unsafe-inline', and it would never have run. Two states in a component,
       one plain form underneath, nothing persisted either way. With JavaScript
       off the first button is gone and the form is shown: one step instead of
       two, and the write is still yours to make. --?>
  <?-- Shown once a tree is stored. Before that the table lists the starter tree, which
       there is nothing to forget in, and the form would store one. --?>
  <? if stored then ?>
  <div class="animals-reset" x-data="confirmable">
    <button type="button" class="pv-btn pv-btn-danger pv-js-only" x-on:click="ask">
      <?= icon('trash') ?> Forget everything
    </button>

    <div x-show="asking" x-cloak role="group"
         aria-label="Confirm forgetting every animal">
      <p>Forget every animal and start from scratch? The game goes back to its first
         question. Your event history is kept either way — reset writes tombstones, it
         never rewrites a log.</p>
      <form method="post" action="<?= url('/reset') ?>">
        <?= csrf() ?>
        <button type="submit" class="pv-btn pv-btn-danger">Yes, forget them</button>
        <button type="button" class="pv-btn pv-js-only" x-on:click="cancel">Keep them</button>
      </form>
    </div>
  </div>
  <? end ?>

<footer class="pv-meta">
  <a href="<?= url('/') ?>"><?= icon('arrow-left') ?> Back to the game</a>
</footer>
</div>
