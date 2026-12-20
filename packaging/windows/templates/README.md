# Rutgers Better Course Schedule Planner for Windows

RBCSP is a portable, local application for searching Rutgers courses, applying
course and Section filters, viewing current Section status, and watching open
Sections. This archive is for 64-bit x86-64 Windows; it is not an ARM64 build.
The exact release version is recorded in `VERSION`.

## What you need

- A 64-bit x86-64 Windows computer.
- A current default web browser.
- A folder in which your Windows account can create and update files.
- Outbound HTTPS access to the official Rutgers Catalog and open-Sections
  services when you want current course or availability data.

RBCSP does not require administrator access, Node.js, npm, Python, Git, a
separate SQLite installation, OpenSSL, or a background service. Do not extract
it into a read-only or administrator-owned location such as `Program Files`.

## How the local application works

Run `Start-RBCSP.bat`, or run `RBCSP.exe` directly. One local RBCSP process
starts on a random loopback port and opens the application in your default
browser. The browser talks only to that local process. Opening another copy
while RBCSP is already running reuses the existing local instance instead of
creating another database or Rutgers polling process.

Keep the console window open while using RBCSP. Closing one tab has no effect
while another RBCSP page remains open. After a page has registered, closing every page and watch connection starts a
60-second countdown. A returning page or watch connection cancels it. When
the last watch connection closes, physical watches stop and the saved
policies remain available for the next connection. You can also press Ctrl+C in the console for
an immediate manual exit. Wait for the process to stop before moving, backing
up, or replacing files.

## Your data

The release archive contains no database, seed, preloaded course records, open-
Section records, Saved views, history, or other user data. On first start,
RBCSP creates its schema and its single primary database at:

```text
<the folder containing RBCSP.exe>\data\rbcsp.sqlite
```

Rutgers course and open-Section data appear only after this copy of RBCSP has
successfully fetched them. Settings, selected Sections, desired-watch choices,
Saved views, and local history are stored in the same package-relative
database. SQLite may create temporary sidecar files while the application is
running; do not copy the database until RBCSP has stopped.

The `data` folder deliberately travels with the extracted application folder.
Moving the complete folder after RBCSP has stopped moves both the program and
its local data. Deleting the complete folder also deletes that data.

## Network and privacy

RBCSP binds only to the local loopback interface and gives each run a new local
session value. Do not share the private loopback URL shown by a running copy.

The single local process makes the Rutgers Catalog and open-Sections requests;
browser tabs do not contact Rutgers independently. RBCSP does not send Saved
views, local history, settings, desired-watch choices, or the local database to
Rutgers. A currently open page may, with your permission, use a page-level
browser notification when it cannot be heard; this is not cloud sync, email,
server push, a service-worker notification, or a public-server service. Course
and availability responses fetched from Rutgers are stored locally so that
RBCSP can search them and report their freshness.

## Offline behavior

RBCSP can open without an Internet connection. If the database already
contains Rutgers data, the application may continue to show it with its actual
freshness or stale status. Search results and open-Section state cannot become
more current until Rutgers is reachable again, and watches cannot observe new
changes while offline. A first start while offline still creates the empty
local database, but it cannot show courses until a later successful refresh.

## Reset is not uninstall

The Settings page exposes three deliberately different reset scopes:

- Reset current filters clears only the current filter definition.
- Delete Saved views clears only the Saved view library.
- Reset all local user data stops watches and clears desired-watch choices,
  local settings, filters, Saved views, selected Sections, and local history.
  It retains Catalog and open-Section operational data and does not delete the
  database file.

To remove everything, first exit RBCSP and then delete the complete extracted
folder. Back up `data` before doing so if you may want the local state later.

## Command line

Running `RBCSP.exe` with no arguments starts the RBCSP service, opens your
default browser and keeps running. Running it with arguments runs one command
instead, so that a script or an AI agent can read the same local course data
the page uses.

| Command | Operation |
| --- | --- |
| `help`, `describe`, `version` | Print text help, the machine-readable command contract, or the release and protocol versions. |
| `instance start`, `instance status`, `instance stop`, `serve --headless` | Start, inspect or gracefully stop the local instance, or run it in the foreground. |
| `service status` | Read readiness. Supply `--term TERM` and optionally repeat `--campus CAMPUS` to request refresh for that scope. |
| `catalog subjects`, `catalog core-codes`, `filters options` | Read the subject, core-code and dynamic filter dictionaries. |
| `courses search`, `courses show`, `sections search`, `sections show` | Search the prepared course data and retrieve individual records. |
| `open status`, `open target` | Inspect section observations or a target's freshness, scheduler and circuit breaker. |
| `watch list`, `watch add`, `watch remove` | Inspect or edit the saved watch list shared with the page. |
| `watch wait`, `watch events` | Wait for a fresh open seat or stream watch events as JSON Lines. |
| `watch ack`, `watch dismiss`, `watch resume`, `watch reset-audible` | Control the active watch using identifiers from its events. `watch ack --all` acknowledges all active continuous episodes. |
| `terms pull`, `history`, `settings get` | Request a manual term, read the first history page, or read the local settings. |
| `filters validate`, `filters schema` | Validate dynamic course filter values or inspect the definitions of the 18 fields. |

`RBCSP.exe help` lists every command, the global options, the exit codes and
typical calls, and `RBCSP.exe help <command>` lists everything one command
accepts. `RBCSP.exe describe` prints all of this, with every error code and
the next step it suggests, as one JSON document. In PowerShell, write
`.\RBCSP.exe` instead of `RBCSP.exe`. Typical calls:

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

JSON commands write a final result envelope to standard output, also when they fail. `ok` is `true` exactly when the exit code is 0;
otherwise `error.code` names the error and `error.hint` names the next step.
Times are in UTC. The commands in this release end with one of these exit
codes:

| Exit code | Name | Next step |
|---|---|---|
| 0 | `SUCCESS` | Use `data`. |
| 1 | `INTERNAL` | Report the error: the command line or the local instance failed, or an answer could not be decoded. |
| 2 | `USAGE` | Correct the command line; nothing was sent to the local instance. `RBCSP.exe help <command>` lists the options. |
| 3 | `INSTANCE_UNAVAILABLE` | Check the local instance with `RBCSP.exe instance status` or start it with `RBCSP.exe instance start`, then repeat the command. |
| 4 | `REJECTED` | Change the request: it was refused as given. |
| 5 | `NOT_FOUND` | Change the key: the course or Section it names does not exist. |
| 6 | `TEMPORARILY_UNAVAILABLE` | Retry after the indicated interval when one is supplied. |
| 7 | `WAIT_TIMEOUT` | Inspect the last observations and choose whether to wait again. |
| 8 | `WAIT_INTERRUPTED` | Check the interruption reason and reconnect if appropriate. |

A command that needs course data uses the local instance of its own folder,
over the loopback interface, and does not print the local session value. When
no instance is running, the command starts one without a browser window, a
headless instance. A headless instance exits by itself when, for 10 minutes,
no page has been open, no watch connection has been open and no request has
arrived; every command that reaches it starts the 10 minutes again.
`RBCSP.exe instance stop` does not stop an instance while an RBCSP page is
open on it unless `--force` is given. The instance prepares the current term
and the next two terms automatically. To pull an earlier term in the window,
use the Pull button on the RBCSP page or run `RBCSP.exe terms pull <TERM>`.
`QUICKSTART.md` describes first use, the local instance and open-Section
status in more detail.

### Watching a section

```text
RBCSP.exe watch add current/NB/09223 --mode one-shot --max-audible 3
RBCSP.exe watch list --view full
RBCSP.exe watch wait current/NB/09223 --timeout 2m --stream --no-add
RBCSP.exe watch events --section current/NB/09223 --timeout 30s
RBCSP.exe watch remove current/NB/09223
```

The instance polls for seats while a page or a command-line watch connection is active.
A wait first checks the current section status. Fresh OPEN evidence up to `--max-age`
old (default 60 seconds) can satisfy it immediately. Otherwise the wait connects and
monitors the saved list. It adds missing keys unless `--no-add` is given.
Use `--remove-added` to remove this wait's additions at the end if their revisions
still match. The final read and cleanup share the overall timeout. A wait that adds keys reserves
up to 10 percent of its remaining time for these operations, capped at 250 milliseconds.
Cancellation (Ctrl+C) stops further persistent writes. If the result lists `desiredWatch.unverified`
or a `cleanupError`, run `RBCSP.exe watch list` to check the saved entries.
The result reports how long all requested keys had verified coverage and which additions remain.
A timeout includes the last observation for each section. `watch events` and
`watch wait --stream` write one compact JSON object per line and end with the
result envelope. With a section filter, global events have no matching key.

## Package integrity and licensing

`SHA256SUMS` records SHA-256 hashes for the other package files.
`MANIFEST.json` records the package contents, and `BUILD-PROVENANCE.json`
records the build inputs. Dependency information and notices are in
`SBOM.cdx.json` and `THIRD-PARTY-NOTICES.txt`.

RBCSP is provided under the ISC License. See `LICENSE`.

For installation, backup, upgrade, recovery, and troubleshooting steps, read
`QUICKSTART.md`.
