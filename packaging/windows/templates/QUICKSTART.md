# RBCSP Windows quick start

## 1. Extract the complete archive

Create a dedicated folder that your Windows account can write to, for example:

```text
C:\Users\<you>\Applications\RBCSP
```

Extract the complete archive into that folder. Do not run RBCSP inside the ZIP
viewer, do not copy `RBCSP.exe` by itself, and do not use `Program Files` or
another read-only or administrator-owned folder. The extracted folder should
contain the twelve release files, including `RBCSP.exe`, `Start-RBCSP.bat`,
`VERSION`, `MANIFEST.json`, and `SHA256SUMS`. It should not contain a `data`
folder before the first run.

If your distribution channel publishes a SHA-256 hash for the ZIP, compare it
before opening the archive. After extraction, `SHA256SUMS` can be compared with
the output of the built-in PowerShell `Get-FileHash -Algorithm SHA256` command.
Do not run a package whose expected and actual hashes differ.

## 2. Start RBCSP

Double-click `Start-RBCSP.bat`. You can also run `RBCSP.exe` directly. Keep the
console window open. RBCSP creates `data\rbcsp.sqlite` beside the program and
opens a private loopback page in your default browser.

The first database is empty: the archive does not ship Rutgers course or open-
Section data. With Internet access, RBCSP obtains current data from the
official Rutgers services. Multiple browser tabs share the one local process
and do not each poll Rutgers.

If a copy is already running, starting RBCSP again should open that existing
local instance. It does not create a second database.

## 3. Exit safely

Closing one tab does not stop RBCSP while another RBCSP page remains open.
Closing the last page removes the physical watches, retains your stored watch
choices, and starts the console's visible 60-second exit countdown. Reopening a
page during that countdown cancels the exit and restores every still-watchable
choice; otherwise RBCSP shuts down in order. You can press Ctrl+C in the
console for an immediate manual exit. Wait for the process to stop before
copying the database, upgrading the program, moving the folder, restoring a
backup, or deleting the folder.

## Offline use

RBCSP can start while offline. Existing course data remains local and is shown
with its real freshness or stale state, but searches and open-Section status
cannot become more current and watches cannot observe new changes until
Rutgers is reachable. On a first offline start, the local database is created
without course data; results appear only after a later successful refresh.

## Back up local data

1. Exit RBCSP completely.
2. Copy the entire `data` folder to a backup location outside the RBCSP folder.
3. Label the backup with the value from `VERSION` and the backup date.
4. Keep the backup private: it can contain settings, selected Sections,
   desired-watch choices, Saved views, history, and fetched Rutgers data.

Do not back up only a live `-wal` or `-shm` sidecar, and do not copy the
database while RBCSP is running. The complete stopped `data` folder is the
backup unit.

## Upgrade without losing data

1. Exit the current RBCSP process.
2. Back up the complete `data` folder.
3. Keep a copy of the current release archive for rollback.
4. Extract the new archive into a separate temporary folder and verify its
   hashes and `VERSION`.
5. Copy the new release's twelve root files into the existing RBCSP folder,
   replacing the old root files but leaving the existing `data` folder intact.
   Do not delete the whole existing folder first.
6. Start the new `RBCSP.exe` and verify search, settings, Saved views, history,
   freshness, and watch behavior. Stored desired-watch choices survive the
   restart. The first page to connect re-materializes every choice that is
   still watchable, and the page reports a choice as watching only after the
   current server evidence confirms it.

Do not extract a new archive over a running process. Do not maintain two active
copies that point at independently copied versions of the same database.

## Recover or roll back

If an upgrade fails:

1. Exit RBCSP completely.
2. Preserve the failed folder for diagnosis, but do not continue writing to
   its database.
3. Restore the previous release's twelve root files.
4. Replace `data` with the complete backup made before the upgrade. Keep the
   failed `data` folder under a different name until recovery is confirmed.
5. Start the restored version and verify local state.

Always pair an older program with its matching pre-upgrade database backup.
Do not assume that a database opened by a newer version can be safely opened by
an older version, and do not attempt rollback by deleting individual tables.

## Reset or uninstall

Use the Settings page when you want to reset only filters, only Saved views, or
all local user data. The full local-user reset stops watches, clears stored
desired-watch choices, retains Catalog and open-Section operational data, and
retains `data\rbcsp.sqlite`.

To uninstall everything:

1. Exit RBCSP completely.
2. Back up `data` if you may want it later.
3. Delete the complete extracted RBCSP folder.

RBCSP does not install a Windows service or require an uninstaller. Deleting
the folder deletes both the program and its package-relative local data.

## Command line

`RBCSP.exe` also runs single commands, so that a script or an AI agent can
read the same local course data the page uses. Running `RBCSP.exe` with no
arguments, as `Start-RBCSP.bat` and a double-click do, still starts the RBCSP
service, opens your default browser and keeps running. Running it with
arguments runs one command instead. An argument that is not a command, such
as a file dropped onto `RBCSP.exe` or a shortcut that adds arguments, ends
with the error `UNKNOWN_COMMAND` and exit code 2, and nothing is started.

The commands in this release report whether course data is ready; list
subject codes, core codes and filter values; search courses and Sections;
show one course or Section; report open-Section status; and start, inspect or
stop the local instance. None of them changes settings, filters, selected
Sections, Saved views or desired-watch choices.

### Help

Open Command Prompt in the RBCSP folder and run the commands below. In
PowerShell, write `.\RBCSP.exe` instead of `RBCSP.exe`.

```text
RBCSP.exe help
RBCSP.exe help courses search
RBCSP.exe describe
```

`help` lists every command, the global options, the exit codes and typical
calls as text, and `help <command>` lists everything one command accepts.
`describe` prints all of this as one JSON document, together with every error
code, whether it can be retried and the next step it suggests. These three
commands do not start the local instance.

### Typical calls

```text
RBCSP.exe service status
RBCSP.exe catalog subjects --term current --campus NB --query computer
RBCSP.exe sections search --term current --campus NB --subject <CODE> --course-number-band 300 --open-status open --available TUE@12:00-18:00
RBCSP.exe sections show <TERM>/NB/<INDEX>
RBCSP.exe open status <TERM>/NB/<INDEX> <TERM>/NB/<INDEX>
RBCSP.exe instance status
RBCSP.exe instance start
RBCSP.exe instance stop
```

`<CODE>` is a subject code that `catalog subjects` lists. A term is written as
a term ID such as `92026`, as `current` or `next`, or as a season and year such
as `fall-2026`. A Section is written `TERM/CAMPUS/INDEX`, such as
`92026/NB/09223`, and a course `TERM/CAMPUS/COURSE`, such as
`92026/NB/01:198:111`.

### Output and exit codes

Every command except `help` and `serve` writes one JSON document to standard
output, also when it fails, on one line unless `--pretty` is given, and writes
nothing to standard error unless `--verbose` is given. `ok` is `true` exactly
when the exit code is 0, and the result is in `data`; otherwise `error.code`
names the error and `error.hint` names the next step. Times such as
`meta.evaluatedAt` are in UTC. Characters outside ASCII are written as
`\uXXXX` escapes unless `--utf8` is given. For example, with `meta` shortened:

```text
> RBCSP.exe instance status
{"cliContract":1,"ok":true,"command":"instance status","data":{"running":false,"lockRecord":"ABSENT"},"meta":{...}}
```

| Exit code | Name | Next step |
|---|---|---|
| 0 | `SUCCESS` | Use `data`. |
| 1 | `INTERNAL` | Report the error: the command line or the local instance failed, or an answer could not be decoded. |
| 2 | `USAGE` | Correct the command line; nothing was sent to the local instance. `RBCSP.exe help <command>` lists the options. |
| 3 | `INSTANCE_UNAVAILABLE` | Check the local instance with `RBCSP.exe instance status` or start it with `RBCSP.exe instance start`, then repeat the command. |
| 4 | `REJECTED` | Change the request: it was refused as given. |
| 5 | `NOT_FOUND` | Change the key: the course or Section it names does not exist. |
| 6 | `TEMPORARILY_UNAVAILABLE` | Wait `error.retryAfterSeconds`, then repeat the same command. |

The commands in this release end with one of these exit codes.

### The local instance

A command that needs course data uses the local instance of the folder that
contains the `RBCSP.exe` you run. When none is running, the command starts one
without a browser window, called a headless instance, and waits up to
`--start-timeout` (default 60 seconds) for it to answer; the whole command,
start included, is limited by `--timeout` (default 100 seconds).
`RBCSP.exe instance start` starts one ahead of a series of commands,
`RBCSP.exe instance status` reports whether one is running without starting
one, and `RBCSP.exe instance stop` asks it to exit in order and waits up to
`--wait` (default 20 seconds) for it.

A headless instance exits by itself when, for 10 minutes, no page has been
open, no watch connection has been open and no request has arrived. Every
command that reaches it, `instance status` included, starts the 10 minutes
again, and an open page keeps it running. The `--idle-exit <DURATION>` option
of `instance start` sets another period, from 5 seconds to 24 hours, for the
instance it starts. To keep one running for a long session, run
`RBCSP.exe serve --headless` as a background job; it runs until its idle
period passes or `instance stop` stops it, and ends at once, leaving the
running instance alone, when an instance is already running.

Starting RBCSP without arguments while a headless instance runs opens the
page of that instance, as it does for any running copy. The instance still
follows its idle rule: after its last page closes, it exits when the idle
period has passed, not after the 60-second countdown. A copy started without
arguments keeps the behavior described in "3. Exit safely".

`instance stop` does not stop an instance while an RBCSP page is open on it:
it ends with `INSTANCE_IN_USE` and exit code 4, and the instance keeps
running. `RBCSP.exe instance stop --force` stops it anyway and disconnects the
open page.

### First use and data readiness

In a new folder, the local instance first lists the terms and campuses Rutgers
offers, and it serves no term until that has succeeded. In that state
`RBCSP.exe service status` reports `discovery.availability` as
`UNAVAILABLE_NO_FIRST_SUCCESS`, and the other query commands ask again every
2 seconds for up to `--wait-ready` (default 30 seconds) and then end with
`DISCOVERY_NOT_READY` and exit code 6. `service status` also reports for each
term and campus whether its data is `usable`.

The instance prepares the data of the current and the next term by itself; a
command on one of them whose data is not usable yet waits in the same way and
ends with `SEARCH_DATA_NOT_READY` and exit code 6. Other terms in the term
window become usable only after you pull them with the Pull button in the
RBCSP page. The command line in this release has no pull command, and a
command on such a term ends at once with `TERM_NOT_PULLED` and exit code 4.

### Open seats

`RBCSP.exe open status` reads the instance's open-Section record. One request
takes about one second with a full database and holds the database while it
runs, so repeating it in a tight loop slows the page and every other command.
Each answered request also asks the instance to keep refreshing that term and
campus from Rutgers for the next two minutes.

In `courses search` and `sections search`, `--open-status open` also keeps
Sections whose open status is not fresh or not certain, with `match.outcome`
`UNCERTAIN`. A Section has open seats by the instance's evidence only when its
`match.outcome` is `MATCH`, its `open.state` is `OPEN` and
`open.freshAtEvaluation` is `true`.

## Troubleshooting

- **The data-directory message appears:** move the complete extracted folder
  to a location owned and writable by your Windows account.
- **The browser does not open:** confirm that Windows has a working default
  browser, then start RBCSP again.
- **No courses appear:** check the network connection and the freshness/status
  information in RBCSP. A first offline database contains no courses.
- **Open status or watches do not update:** Rutgers must be reachable; stale or
  unavailable status is not a current open-Section observation.
- **A second launch reports an instance problem:** close any stale RBCSP
  process, wait a few seconds, and try once more.
- **The launcher reports a nonzero exit code:** read the message printed above
  it, verify that all twelve release files remain together, and confirm the
  folder is writable.

Do not disable Windows security controls merely to run an unverified package.
Verify the package hash and follow your organization's security policy.
