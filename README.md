# Rutgers Better Course Schedule Planner

Rutgers Better Course Schedule Planner (RBCSP) is a course search, filtering,
section-status, and live-watch application for Rutgers University.

The repository contains two supported products built from one Rust workspace and
one shared React frontend:

- **Windows local application** — runs on the user's computer, stores desired
  watches and other personal state locally, and restores those choices after a
  restart.
- **Linux public service** — runs as a centrally operated web service with
  session-scoped watches. It does not persist personal desired-watch state or
  provide server-push, service-worker, or native notification infrastructure.

## Download

Published packages are available from
[GitHub Releases](https://github.com/VVittgenstein/Rutgers-BetterCourseSchedulePlanner/releases).
Version `0.2.1` uses these two assets:

- `rbcsp-windows-x86_64-0.2.1.zip`
- `rbcsp-linux-x86_64-0.2.1.tar.gz`

Windows users can extract the archive and run `Start-RBCSP.bat`. The Linux
archive includes deployment configuration and an operator runbook.

## Features

- Search by course code, title, instructor, subject, campus, level, credits, and
  meeting time.
- Inspect sections, meeting details, and open/closed status.
- Monitor seat availability with automatic connection recovery, honest
  readiness status, audio self-healing, and an optional current-page browser
  notification fallback.
- Keep desired watches across Windows-local restarts; the first page to return
  re-materializes every still-watchable section.
- Run either as a local desktop-oriented service or as a public Linux service.
- Serve the target-specific React application directly from the Rust binary.

## Source tree

```text
apps/               Rust binary entry points
crates/             Application, domain, storage, Rutgers, watch, and runtime crates
frontend/           Shared React frontend with local and public target builds
deploy/public/      Linux service, Caddy, configuration, and operator files
packaging/          Windows and Linux release builders and verifiers
tools/architecture/ Product-boundary and public-surface checks
.github/workflows/  Continuous-integration workflow
```

The command line of the Windows local application (`RBCSP.exe help`) is the
`cli` module of the local runtime crate, `crates/bcsp-local-runtime/src/cli/`.
`apps/bcsp-local` passes its arguments there and starts the browser
application only when it has none.

### Windows CLI commands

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

| Exit code | Meaning |
| --- | --- |
| 0 | Success, including a completed event stream. |
| 1 | Internal failure or malformed response. |
| 2 | Command-line usage error. |
| 3 | Instance unavailable. |
| 4 | Request rejected. |
| 5 | Requested target not found. |
| 6 | Temporarily unavailable or revision retries exhausted. |
| 7 | Watch wait timed out. |
| 8 | Watch interrupted. |

## Prerequisites

The pinned development toolchains are:

- Node.js: see `.node-version`
- Rust: see `rust-toolchain.toml`
- npm: see `frontend/package.json`

The Linux and Windows packaging scripts also require the platform tools listed
in their respective scripts.

## Build and test

Install frontend dependencies:

```bash
npm --prefix frontend ci
```

Run the complete frontend verification suite:

```bash
npm --prefix frontend run verify
```

Build target-specific frontend assets:

```bash
npm --prefix frontend run build:local
npm --prefix frontend run build:public
```

Run the Rust checks:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

Run the command-line tests of the Windows local application on their own:

```bash
cargo test -p bcsp-local-runtime --lib cli::
cargo test -p bcsp-local-runtime --test cli_client
cargo test -p bcsp-local --test cli_process
```

The first two compare help text, `describe` output, request bodies and summary
projections with the files in `crates/bcsp-local-runtime/tests/golden/cli/`.
After a deliberate change, run them with `BCSP_CLI_GOLDEN_UPDATE=1` set to
rewrite those files, and review the difference. `cli_process` copies the built
`bcsp-local` binary into a temporary folder and runs it there, including
starting and stopping headless instances.

The Rust release binaries embed the corresponding frontend build:

```bash
cargo build --release --locked --bin bcsp-local
cargo build --release --locked --bin bcsp-server
```

## Development

The source tree above shows where each area lives. Tests sit next to the code
they cover: Rust tests in the crates' `src/` and `tests/` folders, frontend
tests in `frontend/tests/`, and deployment and packaging tests in
`deploy/public/tests/` and `packaging/tests/`. Guard self-tests are the
`*.test.mjs` files under `frontend/tools/` and `tools/architecture/`.

Source changes run product tests, type checks, both frontend builds, and Rust
boundary checks on Linux and Windows in `product-verify.yml`; packaging and
deployment checks remain in `public-ops.yml`.

Start either frontend target with Vite:

```bash
npm --prefix frontend run dev:local
npm --prefix frontend run dev:public
```

The local and public product compositions are intentionally separate. Boundary
checks prevent personal-only code from entering the public build.

## Packaging

From a clean Windows checkout, build the checked-out commit.

```powershell
pwsh ./packaging/windows/build.ps1 -SourceRoot . -SourceCommit (git rev-parse HEAD)
```

On Linux, run the builder from the repository root against a clean detached worktree in /tmp.

```bash
(
  set -e
  source_root=$(mktemp -d /tmp/rbcsp-source.XXXXXXXX)
  git worktree add --detach "$source_root" HEAD
  trap 'git worktree remove "$source_root"' EXIT
  bash ./packaging/linux/build.sh --source-root "$source_root"
)
```

The release contract and expected archive contents are defined in
`packaging/release-inputs.json`. Package-specific verification scripts are kept
next to each builder.

## Security and privacy

- Persisted personal watch data is limited to the local product.
- The public product excludes persisted personal watch state and server-push,
  service-worker, and native notification surfaces. A currently open page may,
  with the user's permission, use a page-level browser notification fallback.
- Public deployment configuration uses loopback binding, a reverse proxy, and
  systemd sandboxing defaults.
- Secrets and local runtime data must not be committed.

## License

RBCSP is released under the [ISC License](LICENSE).
