<?--
This file is part of Privatium
apps/animals/views/_history.lsp
Summary: The newest questions the tree learned, for the history panel on the knowledge page. Its own
         file because htmx fetches it again whenever the app's data changes.
Notes: See README file for documentation and full license information.
--?>

<ol class="animals-history-list">
<? for _, q in ipairs(recent) do ?>
  <li><?= q.text ?></li>
<? end ?>
</ol>
