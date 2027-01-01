# Remote server (`cadet-server`)

`cadet-server` is a lightweight Rust HTTP server that serves one or more Cadet projects over
HTTP. It serves either the projects configured on its own machine, so local and remote commands
edit the same tasks, or a standalone database of its own. Clients connect to it using `cadet-backend-remote` (`--backend remote`) while
keeping a local read cache in `index.db` for fast queries and offline `ls`/`show`.

## Contents

- [What it serves](#what-it-serves)
- [Serving configured projects](#serving-configured-projects)
- [Architecture](#architecture)
- [Configuration](#configuration)
- [Running locally](#running-locally)
- [Deploying](#deploying)
- [WAL-safe backup and restore](#wal-safe-backup-and-restore)
- [Security](#security)
- [HTTP API](#http-api)
- [Adding Postgres via `Storage`](#adding-postgres-via-storage)

## What it serves

The first match decides:

| Selection | Serves | Default address |
|---|---|---|
| `--db` or `CADET_SERVER_DB` | That standalone database | `0.0.0.0` |
| `--config` or `CADET_SERVER_CONFIG` | Configured projects, as that file selects | `127.0.0.1` |
| Neither, and `./cadet.db` exists | That standalone database, as earlier versions did, with a startup warning | `0.0.0.0` |
| Neither | Configured projects of this machine's Cadet home | `127.0.0.1` |

Setting both a database and a server config is an error. A `server.toml` in the Cadet home does
not override an existing `./cadet.db`; pass it with `--config` to switch.

## Serving configured projects

On the machine that stores the tasks, with its projects already registered
(`cadet project add`):

```bash
CADET_SERVER_TOKEN="$TOKEN" cadet-server
```

This serves every local project in the Cadet home on `127.0.0.1:8080`. To choose which projects
to share, write `<cadet home>/server.toml`, or any file you pass with `--config`:

```toml
projects = ["*"]
exclude = ["private-*"]
```

| Key | Default | Meaning |
|---|---|---|
| `cadet_config` | The [Cadet home](configuration.md) of the server process | A Cadet `config.toml`, or the directory holding it. A relative path starts at the server config file |
| `projects` | Every local project | Project ids or `*` patterns to serve. Any other project answers as if it did not exist |
| `exclude` | None | Project ids or `*` patterns to leave out. Exclusions always win over `projects` |
| `allow_project_creation` | `false` | Allow clients to create new Markdown projects on this server without a restart. Requires `projects_dir` |
| `projects_dir` | None | Existing directory where client-created Markdown projects are placed at `<projects_dir>/<id>`. A relative path starts at the server config file |
| `identities` | None | Optional `[[identities]]` entries (`id`, `kind = "individual" \| "automated"`, `token_envs = [...]`) mapping named environment variables to immutable server identities. Loaded on startup only |
| `retired_identities` | None | Optional list of retired identity ids that cannot be reassigned in `[[identities]]` |

In both `projects` and `exclude`, `*` matches any run of characters and everything else is literal
and case-sensitive, using the same characters as project ids (`ASCII letters, digits, -, _, .`, up
to 64 characters, not `.` or `..`). An unknown key, an empty `projects` list, or an invalid pattern
stops the server at startup, naming the file and entry. An exact name in `projects` that is missing
or belongs to a remote project also stops the server at startup. A wildcard in `projects` that
matches nothing, an exact name in `projects` that is excluded by `exclude`, or an `exclude` entry
that matches no configured project warns only. Without `projects`, remote projects are skipped with
a warning. Projects of a source are never served.

Remote project creation is off by default. To opt in, set both `allow_project_creation = true` and
`projects_dir` in `server.toml` (setting `allow_project_creation = true` without an existing
directory in `projects_dir` stops the server at startup; setting `projects_dir` while
`allow_project_creation` is off logs a warning and keeps creation disabled). When enabled:

- Clients send only a project id and its initial `project.toml`, never a filesystem path. The
  server rejects ids containing `..`, slashes, or a leading `.` so every new project stays directly
  inside `projects_dir`.
- New projects are created as Markdown folders at `<projects_dir>/<id>` with `project.toml`,
  registered in the server's `config.toml`, and served immediately without a restart when they
  match `projects` and `exclude`.
- If the id does not match the server's `projects` or `exclude` filter, creation is refused before
  anything is created unless the client sends `force = true` (`--force`). With `--force`, the
  project is created and registered on the server, `server.toml` is never modified, and the answer
  carries `not_shared_reason` so the client can explain that no client sees it until `server.toml`
  is updated on the server.
- An existing project id, a prefix already used (case-insensitively) by any local project on
  the server (without naming unshared projects), or an existing file, folder, link, or overlapping
  Markdown store at `<projects_dir>/<id>` is always refused — even with `--force` — without
  touching existing data or leaving anything behind. If any local project's configuration on the
  server (shared or unshared) cannot be read to verify prefix uniqueness, creation is refused
  (`503`) with a generic message while logging the unreadable project on the server; unrelated
  client-only `remote` entries in the server's `config.toml` do not block creation.
- Deleting projects and changing existing project settings from a client remain refused.

The running server notices projects added to or removed from its Cadet home and applies `projects`
and `exclude` to them without a restart. A removal takes effect from the moment the server can read
the updated home config. If the Cadet home `config.toml` is transiently unreadable or invalid TOML,
the server logs a warning and keeps serving the projects that were already shared until it can be
read again (`/healthz` still reports `503` while the home config cannot be read); if `config.toml`
is missing altogether, the server fails closed (`503`) and serves nothing until it returns. Changing
`server.toml` itself still requires a restart.

If an unshared Markdown project lies inside the folder of a shared Markdown project, or both point
at the same store, its tasks may still be visible through the shared project. The server logs a
warning naming both at startup and whenever a new overlap appears, without refusing to start.
Symlinks inside a shared folder are followed and not detected by this check.

One exception to "as if it did not exist": when a task in an unshared project interacts with a
shared project, operations that must protect data still refuse — a claim waits for an unshared
prerequisite, a delete is refused when an unshared task depends on it, and a transfer refuses a
duplicate UID already present in an unshared project. Those refusals say that something is there,
never its project id, name, key, title, or path. A claim still reveals whether the hidden
prerequisite is finished, and deletes and transfers are refused while an unshared project cannot be
read.

On the other machine, add this one as a [source](configuration.md#sources) to use every project it
serves, or attach to one existing project by its id:

```bash
cadet source add studio --url https://cadet.example.com
cadet project add work --backend remote --url https://cadet.example.com
```

Both ask for the token without showing it. In a script, pass `--token-stdin` and send the token on
standard input.

To let other machines connect, put a TLS proxy or a private network in front, or set `--bind`.
`PORT` changes only the port. Run the server as the user who owns the task files, with the same
`CADET_HOME` as local commands, because both must use the same locks and index.

To keep a standalone deployment, name its database: `cadet-server --db /path/to/cadet.db`.

### How requests behave

- Each request takes the project lock, reconciles as a local command does, and then acts.
  Concurrent threads in `cadet-server` and local processes queue in arrival order on the same
  per-project lock; if the lock is not free within 10 seconds the answer is `503`. On a
  configured server, if a client disconnects while a write is waiting for the project lock, the
  write is not started once the lock is acquired; once started, it finishes.
- When a remote `put` or `delete` fails in a way that may have reached the server (transport
  timeout after connect, connection reset, post-handshake TLS I/O error while reading the answer,
  `500`, `502`–`504`, `520`–`524`, or a truncated response), the client reads the task back once
  (5 s limit) and compares everything sent (`updated` included); if confirmed, the command succeeds,
  and otherwise it reports that the change may have been saved and how to check (except a `503`
  with Cadet's own JSON error body, which keeps the server's reason when unconfirmed). Failures
  before anything was sent (including TLS handshake and certificate errors) keep their direct
  error. When a pre-write refresh fails during duplicate-key renumbering, Cadet reports any
  renumbered keys that already landed or an uncertain renumber reply instead of claiming nothing
  was changed.
- A project that cannot be read completely because of a sudden mass disappearance, held-back
  duplicate keys, a missing folder or database, or a database that a local command created in
  place of a missing one answers `503`. Other projects are unaffected. On `503`, when the
  server is down, or when the local project lock is busy for more than 2 s while a cache
  exists (or the server does not answer within 15 s), `cadet ls` and `cadet show` warn on
  stderr (with the cache age when known), exit 0, and serve the cached tasks without holding the
  lock (`open_cached` in a single SQLite read transaction); JSON output adds `cached: true` and
  `as_of` (RFC 3339, omitted if unknown). Writes and uncached reads still wait up to 10 s for
  the lock and 30 s for the server.
- A single unreadable file or cloud placeholder does not stop a served project: the server keeps
  last-known tasks in its index (so clients keep them too), serves healthy tasks and `add`,
  logs the full paths once per distinct set of incomplete files, and sends `complete: false` in
  `ScanResponse::Snapshot` whenever any unreadable or unmaterialised file is present.
  On a client, `rm` and prerequisite changes refuse on an incomplete snapshot (`complete: false`)
  and point to the server's log; on the server's own machine they name the paths.
- A file that cannot be written during reconciliation (read-only folder, locked file, or multiple
  `uid:` lines) is held back with its path and reason logged once per distinct set, while the
  server keeps serving healthy tasks and `add`.
- When the server answers with `503` and Cadet's own JSON error body (such as a mass disappearance
  or held-back duplicate keys), the client shows the server's reason as-is instead of calling the
  server or source "unreachable"; "unreachable" is reserved for a server that did not answer.
- Deletion, adoption and renumbering wait out the usual grace period
  ([reconcile.md](reconcile.md)).
- An update or delete needs the current revision, and a claim or release also the current key. Workflow, fields, prerequisites, ownership and
  deletion references are checked again under the lock.
- A new task needs a key number obtained from `next-key`. Numbers that are never used are
  skipped.
- Creating projects remotely on a configured server requires opting in with
  `allow_project_creation` and `projects_dir` in `server.toml`. Removing projects, configuring
  existing projects, workflow and priority changes, and `doctor repair-state` run only on the
  machine that stores the project; remotely they are refused.

### Client versions

| Client | Server | Behaviour |
|---|---|---|
| Before operations were added | Configured projects | Reads, adds and deletes work; edits, moves and claims are refused with a request to upgrade |
| Current | Standalone or older | Works as before. A claim on a task with prerequisites warns that the server did not recheck them |
| Before `set` was added | Configured projects | Works. A value the server cannot read stays in the file when the client sets the field to what it already reads as, such as `priority=normal` over an undeclared priority or `tags=` over unreadable tags; any other value replaces it |
| Current | Before `set` was added | Works. The server still replaces values it cannot read on every write, as it did |
| Current | Before `transfer` was added (`supports_transfer = false`) | Normal commands work. `cadet transfer` checks `supports_transfer` fresh (without `If-None-Match`) and refuses before writing anything, asking to update `cadet-server` on the server |
| Before configurable priorities | Current | Works. The server sends the nearest of `high`, `normal`, `low` (above default -> `high`, default -> `normal`, below default -> `low`) in `priority` and the real name in `priority_name`. Edits and deletes from an older client that do not change priority preserve the real value; attempts to set a legacy priority the project does not declare are refused before writing |
| Current | Before configurable priorities (`supports_custom_priorities = false`) | Works as before for `high`, `normal` and `low`. Writing a custom priority value or a custom `[priorities]` config refuses cleanly before allocating a key or changing anything, asking to update `cadet-server` on the server |
| Before sub-tasks | Current | Works. An older client that edits, moves, or deletes a sub-task preserves its parent (the server accepts the revision computed without `parent`). Closing a parent with open sub-tasks or deleting a task with sub-tasks is refused with HTTP 409 naming the blocking sub-tasks (without naming unserved projects) |
| Current | Before sub-tasks (`supports_parent = false`) | Works as before for tasks without a parent. Setting a parent or transferring a task with a parent refuses cleanly before allocating a key or changing anything, asking to update `cadet-server` on the server |
| Before configured project creation | Current (opted in) | Works. `POST /v1/projects` defaults `force` to `false`: names matching the server's filter are created and served immediately without a restart; names outside the filter or colliding with an existing project receive a `409` error |
| Current | Before configured project creation | Works. Attempting to create a project on an older configured server returns a `409` refusal without creating anything; standalone servers continue to accept `POST /v1/projects` |
| Before storage/version metadata | Current | Works. Older clients ignore `storage` on `ProjectSummaryDto` / `ProjectConfigResponse` and ignore the `X-Cadet-Version` response header |
| Current | Before storage/version metadata | Works. Absent `storage` or `X-Cadet-Version`, or an unfamiliar `storage` value from a newer server, displays as `unknown` in `cadet source ls` and the desktop app |
| Before individual identities | Configured projects with `[[identities]]` | Works for ordinary reads and writes. Under an individual or automated login, `GET …/config` without `?identity_bound=true` returns `checks_operations: false`, so legacy clients refuse to send unbound queued outbox writes (and `claim` with prerequisites prints its non-recheck warning); shared `CADET_SERVER_TOKEN` logins keep `checks_operations: true` |
| Before field defaults | Current | Works. The client ignores `default` and keeps asking for a required field, or refusing a task without it. The server stores the default of an optional field the client left out. If the server's answer is lost, `cadet add` then reports that the change may have been saved instead of confirming it, so check with `cadet show` before adding the task again |
| Current | Before field defaults | Works. The client sends the default as part of the new task; the server ignores `default` in `project.toml` |
| Current | Before remote undo (`supports_remote_undo = false`) | Normal commands work. `RemoteBackend` treats absent `supports_remote_undo` as `false` for capability checks and maps `404` `not_found` from `/undo/*` to `Unsupported`; CLI and desktop gating and confirmation flows follow separately |

## Architecture

- **`crates/server`** (`cadet-server`): `axum` 0.8 + `hyper` 1 HTTP/1.1 server with constant-time
  bearer auth middleware, structured JSON errors, a 10-second header read timeout, a 30-second
  request body read timeout (`408`), descriptor-bounded concurrent connections (raising the Unix
  soft open-file limit up to 4096 when the hard limit allows, while reserving headroom for storage
  and Git), and bounded graceful `SIGINT`/`SIGTERM` shutdown (5-second HTTP drain deadline;
  already-running blocking storage work can outlive it during runtime shutdown). The 10-second
  header timeout also applies while a keep-alive connection is idle between requests. A client that
  reuses a closed connection can see a connection reset. Open a new connection after an idle
  timeout.
- **`Storage` trait** (`crates/server/src/storage/mod.rs`): async persistence boundary held as
  `Arc<dyn Storage>`. HTTP handlers and auth do not depend on SQLite directly.
- **`ConfiguredStorage`** (`crates/server/src/storage/configured.rs`): opens the machine's own
  projects through `crates/registry` and `App`, on Tokio's blocking pool.
- **`SqliteStorage`** (`crates/server/src/storage/sqlite.rs`): standalone storage using
  WAL-mode SQLite (`PRAGMA journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`,
  `busy_timeout = 5000`), a serialized writer connection, and a bounded read-only connection pool.
- **`crates/remote-protocol`**: shared wire DTOs and `validate_project_id` used by both
  `cadet-server` and `cadet-backend-remote`.
- **`crates/backend-remote`**: synchronous HTTP client (`ureq` 3.x + `rustls`/`ring`, no Tokio
  in `cadet` CLI) implementing `cadet_core::Backend`.

For configured projects, `scan` always returns a complete snapshot, the cursor is a hash of that
snapshot, and `config_version` is a hash of the project's location and config text. Versions are
compared for equality only and do not increase.

Each project in a standalone database carries a ULID `epoch`, a monotonic `change_seq`, a
`prune_floor`, a `config_version`, and a `high_water` key counter:

- Cursors encode as `<epoch>:<seq>`.
- Every project gets a fresh `epoch` whenever the standalone database is opened, so each client
  takes one complete authoritative snapshot after a server restart or restore.
- Tombstones are never pruned during `scan`, so multiple clients can track independent cursors.
  Expired tombstones are pruned on `delete_task` according to `CADET_TOMBSTONE_RETENTION_SECS`,
  raising `prune_floor`; clients with stale or mismatched-epoch cursors transparently receive a
  complete authoritative snapshot.
- `POST /v1/projects/{project_id}/next-key` allocates key numbers atomically on the server so
  concurrent clients do not collide or reuse deleted keys.
- `PUT /v1/projects/{project_id}/config` enforces optional `expected_version` compare-and-swap,
  refuses to remove a workflow state or priority value still held by a live task, and raises `prune_floor` so
  clients resync newly coerced custom fields.

## Configuration

Every option can be passed as a CLI flag or environment variable:

| Flag | Environment variable | Default | Purpose |
|---|---|---|---|
| `--bind` | `CADET_SERVER_BIND` | Port `$PORT`, else `8080`, on the address under [What it serves](#what-it-serves) | Socket address to listen on |
| `--db` | `CADET_SERVER_DB` | — (`/data/cadet.db` in Docker) | Standalone SQLite database to serve |
| `--config` | `CADET_SERVER_CONFIG` | `<cadet home>/server.toml` if present | Server config for configured projects |
| `--token` | `CADET_SERVER_TOKEN` | *(required unless configured `[[identities]]` provides active credentials)* | Static shared bearer token; required for standalone databases and for configured servers without active `[[identities]]`. Server refuses to start if unset (when required), empty, or padded with whitespace. Prefer the variable: anyone on the machine can read an option with `ps` |
| `--tombstone-retention-secs` | `CADET_TOMBSTONE_RETENTION_SECS` | `2592000` (30 days) | Seconds a standalone database keeps delete tombstones before pruning (`0` retains forever) |
| `--max-body-bytes` | `CADET_MAX_BODY_BYTES` | `2097152` (2 MiB) | Maximum request body size in bytes (must be `> 0`) |
| `--version` | — | — | Prints `cadet-server <version>` and exits |
| — | `RUST_LOG` | `info` | `tracing_subscriber` log filter |

`--bind` / `CADET_SERVER_BIND` takes precedence over `PORT`.

## Running locally

With a standalone database:

```bash
CADET_SERVER_TOKEN=dev-secret \
CADET_SERVER_DB=/tmp/cadet-server.db \
CADET_SERVER_BIND=127.0.0.1:8080 \
just serve
```

Verify readiness:

```bash
curl -sS http://127.0.0.1:8080/healthz
```

Register a remote project from the CLI (creates the project on the server if it does not exist,
or attaches to it if it already does), and enter `dev-secret` when it asks for the token:

```bash
cadet project add work --backend remote --url http://127.0.0.1:8080
```

## Deploying

These deployments serve a standalone database; the image sets `CADET_SERVER_DB`.

Keep the token in a file that only you can read. An option such as `-e CADET_SERVER_TOKEN=…` would
show it to anyone who runs `ps`, and leave it in the shell's history:

```bash
(umask 077 && printf 'CADET_SERVER_TOKEN=%s\n' "$(openssl rand -hex 32)" > cadet-server.env)
```

### Docker

`Dockerfile` builds `cadet-server` in a multi-stage Rust Bookworm builder (pinned in `Dockerfile`) -> `debian:bookworm-slim`
image. Its entrypoint ensures `/data` is owned by UID/GID `10001` when started as root and
drops privileges via `setpriv` before execing `/usr/local/bin/cadet-server`. Running `docker run`
without `-v` keeps the database inside the container layer, so `docker rm` destroys it.

```bash
docker build -t cadet-server .
docker run --rm -p 8080:8080 \
  -v cadet-data:/data \
  --env-file cadet-server.env \
  cadet-server
```

### Railway

`railway.toml` configures Railway to build `Dockerfile` and probe `/healthz`:

1. Create a new service from this repository.
2. Attach a persistent volume mounted at `/data`.
3. Set `CADET_SERVER_TOKEN` (and optionally `CADET_SERVER_DB=/data/cadet.db`, which is already
   the container default). Railway injects `PORT` automatically.

### Render

`render.yaml` defines a `starter` Docker web service with a persistent disk mounted at `/data`,
`healthCheckPath: /healthz`, `CADET_SERVER_DB=/data/cadet.db`, and a secret `CADET_SERVER_TOKEN`
prompt (`sync: false`). Deploy as a Render Blueprint and supply `CADET_SERVER_TOKEN`.

### Fly.io

Use the repository `Dockerfile` with a persistent volume mounted at `/data`:

```bash
fly launch --no-deploy --dockerfile Dockerfile
fly volumes create cadet_data --size 1
fly secrets import < cadet-server.env
```

Mount `cadet_data` at `/data` in `fly.toml`, set `internal_port = 8080`, configure an HTTP
health check on `/healthz`, and run `fly deploy`.

### Cloudflare Containers

Build and run `Dockerfile` with `CADET_SERVER_TOKEN` configured as a secret and persistent
storage mounted at `/data`, exposing port `8080` and probing `/healthz`.

## WAL-safe backup and restore

This applies to a standalone database. Configured projects are backed up where they are stored.

Because `SqliteStorage` runs in WAL mode, copying `cadet.db` while the server is running can
produce a corrupt backup if `-wal` and `-shm` are out of sync.

Safe online backup (while `cadet-server` is running). The Docker image installs only
`ca-certificates` (no `sqlite3`), so run these commands on the host against the mounted volume or
from a container that has `sqlite3` installed:

```bash
sqlite3 /data/cadet.db ".backup '/backups/cadet-$(date +%Y%m%d).db'"
```

Or using SQL:

```bash
sqlite3 /data/cadet.db "VACUUM INTO '/backups/cadet-snapshot.db';"
```

To restore, stop `cadet-server`, remove any stale `cadet.db-wal` and `cadet.db-shm` files,
replace `cadet.db` with the backup, and start `cadet-server` again. Opening the database gives every
project a fresh `epoch`, so clients that synced after the backup automatically take a full snapshot
on their next sync and converge to the restored state. Key numbers allocated after the backup are
no longer in the restored `high_water` counter and can be handed out again to new tasks.

## Security

- **Always terminate TLS in front of `cadet-server`** for any non-loopback deployment (Railway,
  Render, Fly.io, Cloudflare, or a reverse proxy such as Caddy/Nginx). The CLI warns on stderr
  whenever a token is sent over non-loopback `http://`, and says so when that goes through a proxy.
- **Fail-closed auth**: `cadet-server` refuses to start if no active credentials are configured
  (`CADET_SERVER_TOKEN` / `--token`, or configured `[[identities]]` in `server.toml`). All `/v1/*`
  endpoints require `Authorization: Bearer <token>` (RFC 6750 case-insensitive scheme) checked with
  constant-time comparison. At startup, `cadet-server` also logs informational warnings if any
  configured token is shorter than 16 characters or if it binds to a non-loopback address without
  TLS, without preventing the server from starting.
- **Optional individual and automated identities (configured servers)**: in `server.toml`,
  configured servers may optionally declare `retired_identities = [...]` and `[[identities]]`
  entries with immutable `id`, `kind = "individual" | "automated"`, and `token_envs = [...]`
  referencing named environment variables only (no inline secrets). Each identity may hold multiple
  device credentials for separate devices or rotation, and `CADET_SERVER_TOKEN` remains supported
  as a shared login alongside or instead of `[[identities]]`. Startup refuses ambiguous
  configuration (duplicate IDs, retired ID reuse, duplicate env vars, duplicate resolved tokens,
  inline tokens, or missing/blank env vars). Project access rules (`projects` and `exclude`) remain
  unchanged across all active credentials. Because `server.toml` and process environment variables
  are loaded at startup, credential additions, rotations, and revocations take effect when
  `cadet-server` restarts.
- **One access scope, all served projects**: anyone with an active credential can read and write
  every project the server serves. Use `projects` and `exclude` to limit them. Responses leave out
  server paths; the log has them.
- **Remote `undo` (configured Markdown projects with individual identities)**: authenticated
  writes and deletes on configured Markdown projects record `cadet-actor` and `cadet-actor-kind`
  in the server's Git safety net from the verified bearer credential (never from client headers).
  Individual identities (`kind = "individual"`) can preview, execute, and check lost-reply status
  for only their own most recent recorded command through `POST …/undo/preview`, `POST …/undo`,
  and `GET …/undo/status` (`ProjectConfigResponse.supports_remote_undo`); CLI (`cadet undo`) and
  desktop confirmation flows are not wired yet. No lock is held between preview and execution;
  execution re-verifies every affected task, active task-path filter, intervening edit, move/copy,
  unrecorded change, workflow state/priority, hierarchy, and dependency under the project lock and
  records a forward compensating commit rather than rewriting Git history. Unknown execute request
  fields (such as `force`), legacy shared logins, automated identities, configured `local-db`
  projects, and standalone SQLite servers are refused
  ([limitations.md](limitations.md#backend-parity)). On an uncertain transport or `5xx` error
  during execution, `RemoteBackend` checks read-only `GET …/undo/status` once and never resends
  `POST …/undo`.
- **No secret logging**: HTTP request spans record only method and path, never `Authorization`
  headers or query strings; CLI and server `Debug` impls redact tokens.
- **Pass tokens via environment or file, not `--token`**: a `--token` flag is visible to other
  users on the machine via `ps` and may be saved in shell history; prefer `CADET_SERVER_TOKEN` or
  an `--env-file` with mode `0600`.
- **Client credentials and cache**: `config.toml` never stores tokens. Tokens live in environment
  variables (`token_env` or `CADET_REMOTE_TOKEN`) or `<cadet home>/credentials.toml` written
  atomically with Unix mode `0600` ([configuration.md](configuration.md#remote-credentials-credentialstoml)).
  Tasks synced from a server are cached in the client's `<cadet home>/index.db` and can be read
  locally by `cadet ls` and `cadet show` without re-presenting the bearer token.

## HTTP API

| Method & path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | No | Standalone: checks storage is open read-write and acquirable (`is_readonly` + `BEGIN IMMEDIATE; ROLLBACK`). Configured: checks the registry can be read, not each project. Returns `200` `HealthResponse` or `503` |
| `GET /v1/identity` | Bearer | Returns `IdentityResponse` (`id` and `kind`: `individual`, `automated`, or `shared`) for the authenticated credential |
| `GET /v1/projects` | Bearer | Lists projects (`200` `Vec<ProjectSummaryDto>`) |
| `POST /v1/projects` | Bearer | Creates a project (`201` `ProjectSummaryDto`, `400`, `409`). Optional `force` allows creating outside a configured server's filter (returning `not_shared_reason`) |
| `GET /v1/projects/{project_id}/config` | Bearer | Returns `ProjectConfigResponse` with `ETag` and `Vary: Authorization`; supports `If-None-Match` -> `304`, `?check_transfer=true` to verify server-wide duplicate-check readiness before transferring (`409` on unreadable projects), and `?identity_bound=true` so legacy clients without identity-bound queues receive `checks_operations: false` under individual/automated logins |
| `PUT /v1/projects/{project_id}/config` | Bearer | Updates `project.toml` with optional `expected_version` CAS (`200`, `400`, `404`, `409`) |
| `POST /v1/projects/{project_id}/next-key` | Bearer | Allocates next key number for project prefix (`200`, `400`, `404`, `409`) |
| `GET /v1/projects/{project_id}/scan` | Bearer | Returns `Snapshot` or `Delta` given optional `?since=<cursor>` (`200`, `400`, `404`) |
| `GET /v1/projects/{project_id}/tasks/{uid}` | Bearer | Fetches one task and its revision (`200`, `400`, `404`) |
| `PUT /v1/projects/{project_id}/tasks/{uid}` | Bearer | Upserts a task with optional `expected_revision` CAS (required on configured projects for updates) and optional `transfer_from` for idempotent transfers (`200`, `400`, `404`, `409`, `422`) |
| `DELETE /v1/projects/{project_id}/tasks/{uid}` | Bearer | Deletes a task with optional `?expected_revision=<rev>` (required on configured projects) and `?expected_key=<key>` (`204`, `400`, `404`, `409`) |
| `GET /v1/projects/{project_id}/unowned` | Bearer | Lists task UIDs missing optional string `owner` field (`200`, `404`, `422`) |
| `GET /v1/projects/{project_id}/transfers/{key}` | Bearer | Resolves an old key recorded by a transfer (`200` `TransferLookupResponse`, `400`, `404`; unserved destinations return `hidden`) |
| `POST /v1/projects/{project_id}/undo/preview` | Bearer (individual) | Previews the authenticated individual identity's most recent undoable remote Markdown change (`200` `RemoteUndoPreviewResponse`, `404`, `409`, `503`) with `Vary: Authorization` and `Cache-Control: no-store` |
| `POST /v1/projects/{project_id}/undo` | Bearer (individual) | Executes a previewed remote Markdown undo under the project lock given `{ command_id, op_id, preview_token }` with unknown fields (such as `force`) rejected (`200` `RemoteUndoExecuteResponse`, `400`, `404`, `409`, `503`) with `Vary: Authorization` and `Cache-Control: no-store` |
| `GET /v1/projects/{project_id}/undo/status` | Bearer (individual) | Read-only lost-reply confirmation given `?command_id=…&op_id=…&preview_token=…` (`200` `RemoteUndoStatusResponse`: `applied` or `not_applied`, `400`, `404`, `409`, `503`) with `Vary: Authorization` and `Cache-Control: no-store` |

With configured projects, any project route can answer `503`, `PUT …/config` answers `409`,
`POST /v1/projects` answers `409` unless `allow_project_creation` and `projects_dir` are enabled
in `server.toml`, and `GET /v1/projects` leaves out a project that is unavailable.
`ProjectConfigResponse.checks_operations` tells a client that the server checks the `operation`
sent with a task `PUT`, and `ProjectConfigResponse.supports_transfer` tells a client that the
server handles `PutTaskRequest.transfer_from` (idempotent create ignoring key number, key
reallocation if the reserved key was taken meanwhile, duplicate-UID rejection across projects,
and `cadet-transfer` safety-net commits) and `GET …/transfers/{key}`. `ProjectConfigResponse.supports_parent` tells a client that the server stores and validates `parent` links (with `parent_aware` and `allow_open_sub_tasks` on `PUT`, and `parent_aware` on `DELETE`); a standalone database stores parent links in a `task_parents` side table so rolling back to an older server binary keeps parent rows intact on edits. `ProjectConfigResponse.supports_remote_undo` is `true` only when the project is Markdown-backed on a configured server and the bearer token belongs to an `individual` identity.

On a standalone database, a task `PUT` without `expected_revision` replaces an existing task, and a
declared field it leaves out is cleared. Field defaults are added only while the UID does not exist
yet: a create that is sent again looks the same as a request to clear the field, so the second one
removes a default that the first one stored. After a lost answer, read the task by its UID before
sending the create again, and edit with `expected_revision` and every field value that should stay.
A configured server recognises a repeated create and answers with the stored revision.

A client may send `X-Cadet-Command: <ULID>` with a task `PUT` or `DELETE`, using one value for all
requests of one command. Configured Markdown projects record it, so one `cadet undo` (once
confirmed, or with `--op`) on the server's machine reverts neighbouring writes with the same value
together; another write in between splits them. Without the header, or with any other value, each
request is its own undo step. The CLI sends a new value for each command. Library users opt in with
`RemoteBackend::for_command`.

`X-Cadet-Unrecorded: 1` on the answer to a `PUT` or `DELETE` says that the change is saved but could
not be recorded, so `cadet undo` on the server's machine cannot take it back
([storage.md](storage.md#changes-that-were-not-recorded)). The server logs the reason. The CLI prints a
warning; clients from before this header ignore it.

Every authenticated `/v1/*` response carries `X-Cadet-Version` with the server's `CADET_VERSION`
build string (the same string `/healthz` and `cadet-server --version` report). Each
`ProjectSummaryDto` and `ProjectConfigResponse` carries an optional `storage` field (`markdown` or
`sqlite`) naming the project's underlying store without exposing file paths or capability lists.
Clients treat an absent or unfamiliar `storage` value, or an absent version header, as `unknown`.

`POST` and `PUT` routes with JSON bodies can also return `408` (request body timeout) and `413`
(body exceeds `--max-body-bytes`), and any route can return `500` on an internal storage error.
API handler errors use JSON `{"code": "<snake_case>", "message": "..."}` (`ErrorResponse` in
`crates/remote-protocol/src/lib.rs`); HTTP-layer rejections such as `405` Method Not Allowed,
`404` on paths outside `/v1`, and `431` Request Header Fields Too Large return empty bodies, and
malformed percent-encoding in a path returns plain text.

## Adding Postgres via `Storage`

To back `cadet-server` with PostgreSQL:

1. Implement `cadet_server::storage::Storage` (`crates/server/src/storage/mod.rs`) in a new
   module under `crates/server/src/storage/`.
2. Reuse the backend-agnostic contract suite in `crates/server/tests/integration/storage.rs` against the
   Postgres implementation.
3. Select the storage backend in `crates/server/src/main.rs` and pass it as `Arc<dyn Storage>`
   into `AppState::new`. No HTTP handler, protocol DTO, or auth code needs to change.
