# Remote server (`cadet-server`)

`cadet-server` is a lightweight Rust HTTP server that hosts one or more Cadet projects over
HTTPS/HTTP. Clients connect to it using `cadet-backend-remote` (`--backend remote`) while
keeping a local read cache in `index.db` for fast queries and offline `ls`/`show`.

## Contents

- [Architecture](#architecture)
- [Configuration](#configuration)
- [Running locally](#running-locally)
- [Deploying](#deploying)
- [WAL-safe backup and restore](#wal-safe-backup-and-restore)
- [Security](#security)
- [HTTP API](#http-api)
- [Adding Postgres via `Storage`](#adding-postgres-via-storage)

## Architecture

- **`crates/server`** (`cadet-server`): `axum` 0.8 HTTP server with constant-time bearer auth
  middleware, structured JSON errors, and graceful `SIGINT`/`SIGTERM` shutdown.
- **`Storage` trait** (`crates/server/src/storage/mod.rs`): async persistence boundary held as
  `Arc<dyn Storage>`. HTTP handlers and auth do not depend on SQLite directly.
- **`SqliteStorage`** (`crates/server/src/storage/sqlite.rs`): default embedded backend using
  WAL-mode SQLite (`PRAGMA journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`,
  `busy_timeout = 5000`), a serialized writer connection, and a bounded read-only connection pool.
- **`crates/remote-protocol`**: shared wire DTOs and `validate_project_id` used by both
  `cadet-server` and `cadet-backend-remote`.
- **`crates/backend-remote`**: synchronous HTTP client (`ureq` 3.x + `rustls`/`ring`, no Tokio
  in `cadet` CLI) implementing `cadet_core::Backend`.

Each project on the server carries an immutable ULID `epoch`, a monotonic `change_seq`, a
`prune_floor`, a `config_version`, and a `high_water` key counter:

- Cursors encode as `<epoch>:<seq>`.
- Tombstones are never pruned during `scan`, so multiple clients can track independent cursors.
  Expired tombstones are pruned on `delete_task` according to `CADET_TOMBSTONE_RETENTION_SECS`,
  raising `prune_floor`; clients with stale or mismatched-epoch cursors transparently receive a
  complete authoritative snapshot.
- `POST /v1/projects/{project_id}/next-key` allocates key numbers atomically on the server so
  concurrent clients do not collide or reuse deleted keys.
- `PUT /v1/projects/{project_id}/config` enforces optional `expected_version` compare-and-swap,
  refuses to remove a workflow state still held by a live task, and raises `prune_floor` so
  clients resync newly coerced custom fields.

## Configuration

Every option can be passed as a CLI flag or environment variable:

| Flag | Environment variable | Default | Purpose |
|---|---|---|---|
| `--bind` | `CADET_SERVER_BIND` | `0.0.0.0:$PORT`, else `0.0.0.0:8080` | Socket address to listen on |
| `--db` | `CADET_SERVER_DB` | `cadet.db` (`/data/cadet.db` in Docker) | Path to the SQLite database file |
| `--token` | `CADET_SERVER_TOKEN` | *(required)* | Static bearer token; server refuses to start if unset, empty, or padded with whitespace |
| `--tombstone-retention-secs` | `CADET_TOMBSTONE_RETENTION_SECS` | `2592000` (30 days) | Seconds to keep delete tombstones before pruning (`0` retains forever) |
| `--max-body-bytes` | `CADET_MAX_BODY_BYTES` | `2097152` (2 MiB) | Maximum request body size in bytes (must be `> 0`) |
| `--version` | — | — | Prints `cadet-server <version>` and exits |
| — | `RUST_LOG` | `info` | `tracing_subscriber` log filter |

Bind address precedence: `--bind` / `CADET_SERVER_BIND`, then `0.0.0.0:$PORT` when `PORT` is
set and non-empty, then `0.0.0.0:8080`.

## Running locally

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
or attaches to it if it already does):

```bash
cadet project add work \
  --backend remote \
  --url http://127.0.0.1:8080 \
  --token dev-secret
```

## Deploying

### Docker

`Dockerfile` builds `cadet-server` in a multi-stage `rust:1.100.1-bookworm` -> `debian:bookworm-slim`
image. Its entrypoint ensures `/data` is owned by UID/GID `10001` when started as root and
drops privileges via `setpriv` before execing `/usr/local/bin/cadet-server`.

```bash
docker build -t cadet-server .
docker run --rm -p 8080:8080 \
  -v cadet-data:/data \
  -e CADET_SERVER_TOKEN="$(openssl rand -hex 32)" \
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
fly secrets set CADET_SERVER_TOKEN="$(openssl rand -hex 32)"
```

Mount `cadet_data` at `/data` in `fly.toml`, set `internal_port = 8080`, configure an HTTP
health check on `/healthz`, and run `fly deploy`.

### Cloudflare Containers

Build and run `Dockerfile` with `CADET_SERVER_TOKEN` configured as a secret and persistent
storage mounted at `/data`, exposing port `8080` and probing `/healthz`.

## WAL-safe backup and restore

Because `SqliteStorage` runs in WAL mode, copying `cadet.db` while the server is running can
produce a corrupt backup if `-wal` and `-shm` are out of sync.

Safe online backup (while `cadet-server` is running):

```bash
sqlite3 /data/cadet.db ".backup '/backups/cadet-$(date +%Y%m%d).db'"
```

Or using SQL:

```bash
sqlite3 /data/cadet.db "VACUUM INTO '/backups/cadet-snapshot.db';"
```

To restore, stop `cadet-server`, remove any stale `cadet.db-wal` and `cadet.db-shm` files,
replace `cadet.db` with the backup, and start `cadet-server` again.

## Security

- **Always terminate TLS in front of `cadet-server`** for any non-loopback deployment (Railway,
  Render, Fly.io, Cloudflare, or a reverse proxy such as Caddy/Nginx). The CLI warns on stderr
  whenever a token is sent over non-loopback `http://`.
- **Fail-closed auth**: `cadet-server` refuses to start if `CADET_SERVER_TOKEN` is unset or
  empty. All `/v1/*` endpoints require `Authorization: Bearer <token>` (RFC 6750
  case-insensitive scheme) checked with constant-time comparison.
- **No secret logging**: HTTP request spans record only method and path, never `Authorization`
  headers or query strings; CLI and server `Debug` impls redact tokens.
- **Client credentials**: `config.toml` never stores tokens. Tokens live in environment
  variables (`token_env` or `CADET_REMOTE_TOKEN`) or `<cadet home>/credentials.toml` written
  atomically with Unix mode `0600` ([configuration.md](configuration.md#remote-credentials-credentialstoml)).

## HTTP API

| Method & path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | No | Checks storage is open read-write and acquirable (`is_readonly` + `BEGIN IMMEDIATE; ROLLBACK`); returns `200` `HealthResponse` or `503` |
| `GET /v1/projects` | Bearer | Lists projects (`200` `Vec<ProjectSummaryDto>`) |
| `POST /v1/projects` | Bearer | Creates a project (`201` `ProjectSummaryDto`, `400`, `409`) |
| `GET /v1/projects/{project_id}/config` | Bearer | Returns `ProjectConfigResponse` with `ETag: "<version>"`; supports `If-None-Match` -> `304` |
| `PUT /v1/projects/{project_id}/config` | Bearer | Updates `project.toml` with optional `expected_version` CAS (`200`, `400`, `404`, `409`) |
| `POST /v1/projects/{project_id}/next-key` | Bearer | Allocates next key number for project prefix (`200`, `400`, `404`, `409`) |
| `GET /v1/projects/{project_id}/scan` | Bearer | Returns `Snapshot` or `Delta` given optional `?since=<cursor>` (`200`, `404`) |
| `GET /v1/projects/{project_id}/tasks/{uid}` | Bearer | Fetches one task and its revision (`200`, `400`, `404`) |
| `PUT /v1/projects/{project_id}/tasks/{uid}` | Bearer | Upserts a task with optional `expected_revision` CAS (`200`, `400`, `404`, `409`) |
| `DELETE /v1/projects/{project_id}/tasks/{uid}` | Bearer | Deletes a task with optional `?expected_revision=<rev>` (`204`, `400`, `404`, `409`) |
| `GET /v1/projects/{project_id}/unowned` | Bearer | Lists task UIDs missing optional string `owner` field (`200`, `404`, `422`) |

Error responses use JSON `{"code": "<snake_case>", "message": "..."}` (`ErrorResponse` in
`crates/remote-protocol/src/lib.rs`).

## Adding Postgres via `Storage`

To back `cadet-server` with PostgreSQL:

1. Implement `cadet_server::storage::Storage` (`crates/server/src/storage/mod.rs`) in a new
   module under `crates/server/src/storage/`.
2. Reuse the backend-agnostic contract suite in `crates/server/tests/storage.rs` against the
   Postgres implementation.
3. Select the storage backend in `crates/server/src/main.rs` and pass it as `Arc<dyn Storage>`
   into `AppState::new`. No HTTP handler, protocol DTO, or auth code needs to change.
