<!--
This file is part of Privatium
docs/backup-and-restore.md
Author(s): Gabriel Mongefranco
Created: 2026-08-28
Last Modified: 2026-12-28
Summary: The backup and restore procedure, written to be usable by a non-technical owner.
Notes: See README file for documentation and full license information.

Copyright © 2026 Gabriel Mongefranco

Permission is granted to copy, distribute and/or modify this document
under the terms of the GNU Free Documentation License, Version 1.3 or
any later version published by the Free Software Foundation; with no
Invariant Sections, no Front-Cover Texts, and no Back-Cover Texts.
See <https://www.gnu.org/licenses/fdl-1.3.html>.
-->

# Backup and Restore

## The short version

**Copy the `data` folder. That's the backup.**

**Copy it back. That's the restore.**

Everything else in this document is elaboration.

## 1. What to back up

| Folder | Back it up? | Why |
|---|---|---|
| `data/` | **Yes** | Every event. This is your information. |
| `identity/` | Yes, separately and privately | Your node key (`node.key`), cluster key (`cluster.key`), and node certificate (`node.cert`). Losing the keys means re-pairing devices; leaking them exposes the cluster. |
| `apps/` | Optional | Re-downloadable. Back it up if you customized one. |
| `config.toml` | Optional | Two minutes to recreate. |
| `local/` | **No** | Node-specific. Copying it to another machine causes confusion, not recovery. |
| `cache/` | **No** | Rebuilt on demand from `data/`. |

Everything in `data/` is a text file. You can open one in Notepad and read your own
information. This is on purpose. If a backup format needs special software to inspect, it
is not a backup, it is a hostage situation.

**Where these folders are.** Every start prints a line beginning `privatium: data in`,
and the settings data page shows the same folder. It is one of three places
(`spec/cli.md §1`): the folder you named with `--data-dir`; a `privatium-data` folder
beside the program, if you created one or downloaded the portable zip; otherwise the
platform's data directory — `%LOCALAPPDATA%\privatium` on Windows,
`~/Library/Application Support/privatium` on macOS, `~/.local/share/privatium` on Linux.
The Windows one is hidden by default; paste the path into the Explorer address bar.

The first start creates both keys, including when you upgrade a folder made by an earlier
build. The node renews its certificate by itself when fewer than ninety days remain: at
each start, once a day while it runs, and after each completed sync. A node that joins
another node's cluster (`docs/deployment.md §3`) replaces its `cluster.key`,
`cluster.pub` and `node.cert` with that cluster's, in one swap a crash cannot leave half
done; its `node.key` never changes. Ordinary data backups never
include either private key.

**A damaged key file.** If `node.key` or `cluster.key` is cut short or empty, Privatium
does not start, and its message names the file. Privatium never replaces a key file by
itself, because that would give this computer a new identity. Copy the file back from
your backup of `identity/`, then start Privatium again.

**An expired certificate.** A node off for more than 180 days starts anyway. If it is
the only node in its cluster, it renews its own certificate as it starts and says so, and
your phones work again. If the cluster has another node, the expired one serves you alone:
it serves this computer, answers no phone and no other node, and says so on its Space
settings page and when it starts. It waits even when the other node has been off just as
long, because it cannot tell whether that node still runs. The way back is to re-admit it
to its own cluster. Run `privatium pair --node` on another node of the cluster and
`privatium pair --join` on this one, or the other way round. That keeps its identity, its
data and its devices and issues a fresh certificate. If the other nodes are gone for good,
revoke each of them on this node's Devices settings page instead. This node then renews
its own certificate at its next daily check, or when you restart Privatium.

Restoring `data/` preserves records of the original nodes and clusters. Your keys in
`identity/` determine which node and cluster this installation uses. Other records can
remain in the backup without making this installation a member of those clusters.

## 2. Choosing a method

| Method | Setup | Good for |
|---|---|---|
| **Syncthing** | Install on two machines, point both at `data/` | Continuous, automatic, no cloud, no account |
| **Dropbox / OneDrive / Drive** | Put `data/` inside the synced folder | People who already have it running |
| **USB stick, monthly** | Drag and drop | People who want something they can hold |
| **rsync / cron** | One line | People reading this section for fun |

**All of them work.** No configuration in Privatium is required for any of them. This is
the direct consequence of the single-writer log rule: each computer writes only its own
log files, so two computers never edit the same file. When a copy arrives, Privatium reads
it on the next page load. It ignores the temporary files a syncer leaves beside the logs.

With Dropbox, OneDrive or Drive, set the folder to be kept on this computer, not
online-only. Privatium has to read every log file. A log file from another computer may
not be readable, for example because it is online-only and this computer is offline.

- For an app, Privatium shows the app without that computer's records. It says so once in
  a message when it starts, and the app's card on the **Apps** settings page names the file
  until Privatium can read it. Privatium reads the file when it next starts, or when the
  file next changes.
- For Privatium's own records, Privatium does not start. Those records include which
  devices and computers you removed, and without them a removed device could connect
  again.

Either message names the file and says what to do. Nothing is lost.

Syncthing can also keep two computers in step, each running Privatium, as long as the two
were never joined into one cluster. That works the same way, and each computer shows the
other's records on its next page load.

Use file sync or network sync between two computers, never both. Network sync runs only
between computers joined into one cluster (`docs/deployment.md §3.1`). Syncthing shares a
folder when that folder holds a hidden folder named `.stfolder`. So do not share `data/`
with Syncthing between two computers you joined, because two programs would then write the
same copy of each computer's log. The **Devices** page does not tell the two apart: it
lists the other computer as a space either way, because the list itself is copied.

Never run a copy of a whole data folder, `identity/` included, on a second computer. The
two would write under the same name. If the copy's log then replaces this computer's own,
Privatium stops writing to that app and shows a `log.replaced` alert on the
**Space settings** page. To recover:

1. Stop Privatium on both computers, and remove the copy from the second one.
2. On this computer, move `data/<app>/log/<space ID>.jsonl` out of the folder. The
   **Space settings** page shows the space ID.
3. Run `privatium restore --from <the backup> --app <app>`. It copies the missing file
   back. It stops without writing anything if another log of that app also differs from
   the backup; move that file out too, then run it again.
4. Start Privatium.

A "conflicted copy" from your syncer means one of those two mistakes happened. Privatium
ignores the conflicted copy.

**Do not** point a sync tool at a live database file from any other application; that is
where the folklore about sync corrupting data comes from, and it does not apply here
because Privatium keeps nothing important in a database file.

### The Backup data button

The **Apps** tab of **Space settings** has a **Backup data** button for each app. It
downloads a file named `<app>-backup.zip`. The file holds a folder named after the app,
such as `hello`, with that app's history files and snapshots from `data/` in it.
`privatium restore` reads the file as it is, so you do not need to unzip it.

The file is complete, or it is not made. If Privatium cannot read one of the app's files,
or finds a link where it expects a file, nothing downloads. The **Apps** tab then shows a
warning that names the file and says what to do.

One backup file holds at most 65,534 files and about 4 GB in all. If the app's folder
is larger, nothing downloads, and the warning tells you to copy the app's folder from
`data/` instead.

Keep this file as carefully as the records in it:

- The file has no password and no encryption. Anyone who opens it can read every record,
  such as names, dates and amounts.
- Your browser saves it in your Downloads folder. That folder may be copied to a cloud
  drive, so move the file somewhere private, such as an encrypted drive or folder.
- Do not attach it to an email or a message unless the other person may see every record.
- Delete copies you no longer need, and then empty the trash.

The button is a quick way to save one app before you use **Clear data**. The file is a
copy you can read, and it cannot undo Clear data on this computer. Clear data adds delete
events to the end of this computer's history file for the app. `privatium restore` adds
only lines that a history file here lacks. The file holds no such lines, so the records
stay deleted.

To read the records again, restore the file into a data folder of its own:

1. Make a new, empty folder outside your real Privatium folder. Section 4 calls such a
   folder `privatium-test`. If the app is not one of the examples, copy your `apps`
   folder into `privatium-test`.
2. Run this command, with the path to your file in place of `hello-backup.zip`:

   ```sh
   privatium --data-dir privatium-test restore --from hello-backup.zip
   ```

   It lists each file it copies, on lines that start with `copy`. If the app is not one
   of the examples and is not in `privatium-test/apps`, a line says that no app of that
   name is installed there. Copy your `apps` folder in as step 1 says, and then go on.
3. Start Privatium on the test folder and open the app. Steps 3 and 4 of section 4 give
   the command and the address to open.

`restore` unpacks the file into a temporary folder that only your account can open, and
deletes that folder when it finishes. If it cannot delete the folder, it names the folder
so that you can delete it yourself. Your computer needs enough free space for the
unpacked files.

You can also unzip the file with your computer's own tool into `privatium-test/data/`,
so that `privatium-test/data/<app>/log` exists. If the page then asks whether this is
your first Privatium computer, the test is not reading the file. Do not choose an
answer. Stop the test and check where the folder went.

Never join the test folder to your real computer, and never sync the two. The delete
events would reach the test folder, and the records would disappear there as well. When
you no longer need the test folder, stop Privatium there with Ctrl-C and delete the
folder.

To restore a whole computer, use a copy of the whole `data/` folder, as section 3
describes.

## 3. Restore

### On a new machine

Put your folders in place before Privatium starts on the new computer for the first
time. A first start in an empty folder makes new keys and writes its first lines under
them. If you copy your backup in after that, the **Devices** page lists an extra space
that is not a real computer.

1. Install Privatium. Do not start it yet.
2. Create the data folder. Section 1 lists the three places it can be. If you use the
   portable zip, the `privatium-data` folder is already there.
3. Copy your backed-up `data/` folder into the data folder. Copy `apps/` in too if you
   backed it up.
4. Copy `identity/` in beside `data/` if your copy of `data/` is the newest one, or if
   another computer in your cluster still runs Privatium. *`identity/` and an older
   backup* below says how to tell and what happens. Otherwise leave `identity/` out.
   You then get a new node identity and pair your devices again. **Your information is
   not in `identity/`.**
5. Start Privatium.

If Privatium has already started on the new computer and you have entered nothing
there, stop it. Move the data folder it made somewhere else, then begin at step 2.

With `identity/` and the newest copy of `data/`, you keep your original node and
cluster identity. Without `identity/`, you get a new node and cluster; the original
cluster may still be running elsewhere. Restore leaves its records intact and does not
make this installation a member. To join a surviving node's cluster, admit the rebuilt
node as you would a new one (`docs/deployment.md §3`): the rows another node wrote do
not stop a fresh identity from joining, and once it has joined, the restored data and
the cluster's are one.

It rebuilds everything — database, snapshots, views — from the text files. Depending on
history size this takes seconds.

`privatium restore --from <the backup>` copies the backup's `data/` in for you and
rebuilds the database from the copied files. It tells you which of the three tiers below
it read from. It does not start Privatium, so do step 5 yourself when it finishes.
`<the backup>` can be your copy of `data/`, the folder that holds it, or a file that
**Backup data** made, such as `hello-backup.zip`.

Every folder directly inside the backup must be named after an app, such as `hello`, or
`_sys` for Privatium's own records. If `restore` finds another folder, for example
because you named your Downloads folder, it names that folder and copies nothing. Name
the folder that holds only the app folders instead. If the backup holds an app that is
not installed here, `restore` copies its data and says so. The records appear once you
put the app's folder in `apps/`.

`restore` never copies `identity/`, even when the backup holds one. On a new computer,
do steps 2 and 4 by hand before you run it. Without your keys in place, it makes new
ones, as a first start does.

On a computer that already holds your records, add `--dry-run` to see what it would
copy first. A new computer holds nothing to compare the backup with, so run `restore`
there without `--dry-run`.

`restore` never overwrites a log file at all: a file you lack is copied in whole, a file you
hold the start of grows by the rest, and one it cannot reconcile with what is already
there stops the restore before anything is written (`spec/cli.md §7`). Stop the node
first — a data folder is one process's at a time, and `restore` refuses to run while a
node has it open.

If the backup changes while `restore` runs, for example because a file sync program is
still copying it, `restore` can stop after it has copied some files. Its message says how
many. Nothing is damaged. Wait until the backup stops changing, then run it again.

A backup copied while Privatium was writing can end in the middle of a line. `restore`
copies only the whole lines and says when it left an unfinished line out. If an app does
not load after the copy, `restore` names the app, gives the reason, and ends with an
error. The app's data is in place, and Privatium builds the app's cache once the problem
is fixed and Privatium starts.

### An incomplete line at the end of a log file

A power cut, a crash or a full disk while Privatium writes can leave one of this
computer's own log files ending in a line that was never finished. Privatium still starts,
and you can still read everything before that line. But it saves nothing new there until
you deal with the line, and it says so in three places: a message when it starts, an alert
in **Settings**, and the message any change you try to save shows.

- For an app, the alert is on the **Space** page, and the app's card on the **Apps** page
  says it too.
- For Privatium's own records, such as settings and paired devices, the alert is on the
  **Space** page.

You can fix it in one of two ways.

**Set the line aside.** This is the usual fix.

1. Open **Settings**. Go to the **Apps** page for an app, or the **Space** page for
   Privatium's own records.
2. Choose **Set aside the incomplete line**. The page that opens says how many bytes are
   unfinished.
3. Choose **Set aside the incomplete line** again to confirm.

Privatium moves only the unfinished bytes into a new file in the same folder as the log
file. The new file's name is the log file's name followed by the date and time and
`.incomplete`, such as `k7m2q9xf.jsonl.20261228T101500Z.incomplete`. Every whole line
stays as it was, and nothing is deleted. Privatium never reads the new file, so you can
open it in a text editor, or delete it once you are sure you do not need it. The app then
saves new changes again.

**Finish the line from a backup.** If a backup holds that log file with the line
finished, stop Privatium and run `privatium restore --from <the backup> --app <app>`.
For `<app>`, use the folder name that comes after `data/` in the message, such as
`hello`, or `_sys` for Privatium's own records. `restore` adds the rest of the line.
Then start Privatium.

### `identity/` and an older backup

Your copy of `data/` is the newest one only if Privatium did not run on the old computer
after you made the copy. A copy you make from the old computer's disk after Privatium
stopped there is the newest. If the old computer still works, stop Privatium on it
first, and then make the copy. A copy made last month is most likely not the newest,
even if you added nothing since, because Privatium writes lines of its own while it
runs, such as a record of each weekly snapshot.

Privatium numbers the lines this computer writes, in each app and in its own records.
When it starts with `identity/` but without `local/`, it cannot be sure that your copy
holds every line the old computer wrote. So it checks with the other computers in your
cluster before it saves anything:

- **Another computer in your cluster still runs Privatium.** This computer saves nothing
  until it has synced with that computer once. You can read everything meanwhile. Each
  app's page says that this computer cannot save changes there yet, and the **Apps**
  page says the same about settings and devices. During the sync, this computer copies
  back the lines of its own that your copy lacks, and then it carries on after them.
  Keep the other computer on, and where this one can reach it, such as on the same
  network, until the message goes away.
- **The other computer holds different lines under this computer's numbers.** This
  happens when a computer has already run with an older copy and written new lines.
  This computer then saves nothing more in that app, and the app's page says that its
  records here do not match the copy on another computer. The **Devices** page on this
  computer also says, under that computer, that syncing with it does not finish. After
  a restart, this computer checks again at its first sync with that computer.
  Privatium never changes the files to make them match. To fix it, stop Privatium and
  restore your newest copy of `data/`, or start again without `identity/` as the steps
  below describe.
- **Your cluster has no other computer.** There is nothing to check with, so Privatium
  starts at once and continues from the last line in your copy. That is safe only with
  the newest copy. With an older copy, it gives new lines numbers that the old computer
  already gave to other lines. A newer backup that you find later then cannot be
  restored after this computer has written anything new. `privatium restore` stops and
  writes nothing, because the two copies of this computer's history differ.

A log file can be closed to new changes for both reasons at once: an incomplete line at
its end, as the section above describes, and a sync that has not happened yet. Then
Privatium saves nothing there until you have set the line aside and the sync has
finished. Set the line aside first. Until you do, this computer cannot copy back any of
its own lines that come after that line, so the sync does not finish if the other
computer holds some.

Lines that the old computer wrote and never sent to another computer are only in your
backups. If you find a newer backup that holds them, restore it before this computer
saves anything new.

Leaving `identity/` out always works. Do that when your cluster has no other computer
and you are not sure that your copy is the newest, or when this computer says that its
records do not match:

1. Do steps 1 to 3 and step 5 of *On a new machine*, without `identity/`. Privatium
   makes new keys on its first start. Your records are all there, because they are in
   `data/`.
2. If another computer of yours still runs Privatium, join this one to its cluster as a
   new computer (`docs/deployment.md §3`). Sync then brings in what that computer
   holds, including the old computer's lines that your copy lacks, if that computer
   received them.
3. Pair again each phone and browser that you use with this computer.
4. If you find a newer copy of `data/` later, stop Privatium and run
   `privatium restore --from <the newer copy>`. It adds the lines that your first copy
   lacked.

### After a restore, check the Devices page

Your list of paired devices is kept in `data/`. So is the fact that you revoked one.
When you restore onto a new computer, or into an empty data folder, the list comes back
as it was when the backup was made. A device or space that you revoked after that day is
in the list again, and this computer treats it as paired again.

After such a restore:

1. Start Privatium and open the **Devices** page. It lists only the devices and spaces
   that are not revoked.
2. Find each one that you had revoked since the backup was made, and choose **Revoke**
   for it again.
3. Revoke any device you do not know. A phone or browser that you revoke by mistake can
   be paired again.

### From a partial backup

The system reads in three tiers, and tells you which one it used:

| You have | Result |
|---|---|
| Everything | Normal. Fast. |
| Logs but no snapshots | Full rebuild. Slower once, then normal. Nothing lost. |
| Snapshots but damaged SQLite files | Falls back to the CSV copies automatically. |
| Only some log files | Those devices' history is restored; the others are missing. Partial, honest, no crash. |
| One log file, opened in a text editor | You can still read your data with your eyes. |

When Privatium has to rebuild an app from its text files alone, which is tier 3, it
writes a `restore.tier3` alert. You find the alert on the **Space settings** page, under
**Alerts**. It means "I rebuilt from scratch," not "something is broken."

## 4. Verify your backup — do this once

A backup you have never restored is a rumour.

`--data-dir` names the folder that holds `data/`, not the `data` folder itself. So the
test needs a folder of its own, with your copy inside it.

1. Make a new, empty folder for the test, on a second computer or on this one. These
   steps call it `privatium-test`. Keep it outside your real Privatium folder.
2. Copy your backed-up `data` folder into it, so that `privatium-test/data` exists. If
   you use apps other than the examples, copy your `apps` folder in beside it. Do not
   copy `identity/` into the test folder. The test would then run under your real
   computer's name, which section 2 warns against.
3. Start Privatium on the test folder:

   ```sh
   privatium --data-dir privatium-test --port 8421 --no-discovery
   ```

   With `--port 8421`, the test can run while your real Privatium runs on this computer.
   With `--no-discovery`, the test does not announce itself on your network.
4. Open the address it prints after `local browser at`, and confirm your information is
   there.
5. Stop the test with Ctrl-C, then delete `privatium-test`.

The test folder has none of your keys, so the test makes new ones. Its **Devices** page
lists your real computer as a second space. That is expected.

If the page asks whether this is your first Privatium computer and your records are
missing, the test is not reading your copy. Do not choose an answer. Stop the test and
check that `privatium-test` holds a folder named `data`.

Ten minutes, once. Put a reminder in whatever you use for reminders.

## 5. Snapshots

Snapshots are written weekly by default into `data/<app>/snap/`. Each contains:

- `*.sqlite` — one database per table, opens in DB Browser for SQLite, the `sqlite3` shell,
  Python, R, and anything else that reads SQLite, which is everything
- `*.csv` — one file per table, opens in Excel or Numbers
- `schema.sql` — the exact column types, so the CSVs restore correctly
- `MANIFEST.json` — row counts, checksums, and which CSV format the files use

Privatium writes the CSV files so that they are safe to open in a spreadsheet:

- Each file starts with an invisible marker called the UTF-8 byte order mark. It tells
  Excel on Windows how to read letters such as é or ñ, so names show correctly.
- A spreadsheet treats a cell that starts with `=`, `+`, `-` or `@` as a formula and runs
  it. A record could hold text like that, typed on a paired device or copied from a web
  page. When a text cell starts with one of those characters, a tab, or a single quote,
  Privatium puts one single quote (`'`) in front of it. The spreadsheet then treats the
  cell as text and does not run it. You may see the quote at the start of the cell.
  Number columns, such as amounts and counts, never get the quote, so `-12.50` stays a
  number.

When Privatium restores from a CSV file, it removes that one quote again, so you get back
exactly what was stored. Snapshots made by older versions of Privatium have no marker and
no added quotes, and Privatium reads them exactly as they are.

To tell the two kinds apart, open the snapshot's `MANIFEST.json`. A snapshot with the
added quotes has the line `"csv_format": 2`. If you copy a value out of one of its CSV
files by hand, leave off the first `'` of a cell that starts with one. In a snapshot
without that line, a `'` at the start of a cell is part of the value, so keep it.

Snapshots are a convenience, not a backup. They speed up startup and give you clean exports
for analysis. Deleting all of them loses nothing.

Default retention is one year. The oldest snapshot is never deleted, whatever the setting
says.

## 6. Taking your data elsewhere

You are not locked in, and here is the proof:

```bash
# Read your entire history with no Privatium installed
cat data/hello/log/*.jsonl | jq .

# Or a snapshot, with the sqlite3 shell that ships with most operating systems
sqlite3 data/hello/snap/<snapshot-id>/profile.sqlite 'SELECT * FROM profile'

# Or with nothing at all
less data/hello/log/*.jsonl
```

The CSV files open in Excel by double-clicking. Section 5 explains the single quote you
may see at the start of some cells.

## 7. What backup does not protect against

- **Someone stealing the backup.** It is plain text. Encrypt the destination — Syncthing
  over the network is already encrypted in transit; a USB stick in a drawer is not.
- **Deleting data on purpose and syncing it.** Sync propagates your deletions. Keep one
  periodic copy that is *not* live-synced.
- **Clear data.** The **Clear data** button on the settings page deletes every record
  that this space holds for one app. Each paired device and space loses the same
  records the next time it connects. A record made on another device that has not
  reached this space yet is not deleted, and it comes back when that device connects.
  Clear data works by adding delete events, so no file is removed and the old records
  stay in the files under `data/<app>/log/`. The app cannot show them again. No button
  brings them back, and neither does `privatium restore`, because a backup made before
  the clearing holds nothing this computer lacks. Choose **Backup data** first if you
  may want to read the records later. Section 2 says how to open that file in a folder
  of its own.
- **Losing `identity/` and needing the same node ID.** Nothing recovers that. Store it
  with your passwords, not with your data. A copy of `identity/` keeps the same node ID
  safely only together with the newest copy of `data/` (section 3).

---

Copyright © 2026 Gabriel Mongefranco
