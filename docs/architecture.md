# Architecture

## Contents

- [Source-of-truth boundary](#source-of-truth-boundary)
- [Crates](#crates)
- [Boundaries](#boundaries)
- [Queued task changes](#queued-task-changes)
- [How a command runs](#how-a-command-runs)
- [Tests that guard the design](#tests-that-guard-the-design)
- [Why](#why)

## Source-of-truth boundary

The selected backend is authoritative for task content. The local SQLite index is a disposable
read model: deleting it and reconciling against the same backend restores everything the
backend contains ([ADR 0001](decisions/0001-disposable-index.md)), apart from the key
high-water mark ([reconcile.md](reconcile.md#gotchas)).

Local state that reconciliation cannot rebuild includes

- the registry (`config.toml`) and any stored remote tokens (`credentials.toml`), which tell a
  fresh installation where each backend lives and how to authenticate
- the git safety net of each Markdown project, whose undo history goes with it
- any open transfer intent files under `<cadet home>/transfers/` while a `cadet transfer` is in
  progress or waiting to be resumed
- queued changes to a source's tasks and the problems retained for resolution
  ([ADR 0008](decisions/0008-private-task-outbox.md)).

The local-db and remote backends are themselves canonical storage, so their databases are not
the same thing as the disposable index.

## Crates

| Crate | Owns | Depends on |
|---|---|---|
| `core` | Task model, `project.toml` parsing and TOML rendering, shared field codec, validation, workflow transitions, field merging, identity resolution, key-collision resolution, revision hashing, due-date parsing, list filters, the `Backend` trait and its conformance suite | no I/O crates |
| `remote-protocol` | HTTP wire DTOs, `Task` <-> `TaskDto` conversion, `validate_project_id` | `core`, `serde`, `jiff` |
| `backend-markdown` | One Markdown file per task; frontmatter parsing and splicing; cloud-placeholder probing | `core` |
| `backend-local-db` | Tasks in a SQLite file, with a change sequence that serves deltas | `core`, `rusqlite` |
| `backend-remote` | Synchronous HTTP client (`ureq` + `rustls`/`ring`) talking to `cadet-server` | `core`, `remote-protocol`, `ureq`, `rustls` |
| `store-sqlite` | The disposable read index shared by every project (`SqliteIndex`) | `core`, `rusqlite` |
| `app` | Reconciliation, the write path, cross-project transfers, deletion guards, cached reads, the durable task outbox, shorthand parsing and the git safety net | `core`, `store-sqlite`, `backend-markdown`, `remote-protocol`, `rusqlite` |
| `registry` | `config.toml`, the project lock, and opening a local project as an `App`; shared by the CLI, server, and desktop app | `app`, `backend-markdown`, `backend-local-db`, `store-sqlite` |
| `sources` | External project sources: the shared adapter contract (`AdapterRegistry`, `SourceAdapter`, `SourceConnection`, `SourceBackend`), discovery, capability reporting, saved listings, `credentials.toml`, adding and removing sources, and opening any project as an `App` | `app`, `registry`, `backend-remote`, `store-sqlite` |
| `cli` | The `cadet` binary: project selection, argument parsing, output | all client crates |
| `server` | The `cadet-server` HTTP server (`axum`, `tokio`), bearer auth middleware, async `Storage` trait, standalone WAL SQLite storage, and storage over the machine's configured projects | `core`, `remote-protocol`, `registry`, `app`, `rusqlite`, `axum`, `tokio` |
| `desktop` | The `cadet-desktop` GPUI app: a bounded worker pool for local projects and per-source threads (`CadetWorker`), a debounced Markdown watcher and local-db stamp checks, list/detail/create views, `gpui-shortcutkit` bindings | `core`, `app`, `registry`, `sources`, `store-sqlite`, GPUI |

`App` sees backends only through `Box<dyn Backend>`. The index has no trait: `App` holds the
concrete `SqliteIndex`, and `core` defines only the `IndexView` and `IndexEntry` it reads
(`crates/core/src/identity.rs`). `Registry::open_local_app`
(`crates/registry/src/open.rs`) picks a local project's backend and builds its `App` for the
CLI, server, and desktop app. `cadet_sources::open_project` (`crates/sources/src/open.rs`) resolves the source through
`AdapterRegistry` (`crates/sources/src/adapter.rs`) to open remote backends for clients, which
keeps HTTP clients out of `cadet-server` ([source-adapters.md](source-adapters.md)). The CLI
otherwise stays a thin caller of `App`. The server applies client writes through `App::apply_client_write`
(`crates/app/src/serve.rs`).

## Boundaries

- **`core` performs no I/O.** Time comes in as arguments (`ScanClock`, a `today` date), and
  config parsing takes a string someone else read. No filesystem, SQLite or network
  orchestration lives there. `crates/app/tests/integration/purity.rs` enforces this with an allow-list of
  `core` dependencies and a scan of its source for `std` I/O.
- **All task-file I/O goes through the backend.** `App` never touches a project folder.
  `Backend::adopt` and `Backend::location_of` exist so reconciliation and the git safety net
  can name files without opening them (`crates/core/src/backend.rs`). `crates/registry`
  instantiates concrete local backends in `Registry::open_local_app`
  (`crates/registry/src/open.rs`) and reads `project.toml` in `load_project_config`.
- **The `Backend` trait takes every parameter by value**, so a future Swift implementation
  through UniFFI stays possible: UniFFI consumers cannot implement foreign trait methods that
  borrow Rust values.
- **`app` never prints.** Non-fatal problems queue in `App::warn`; the CLI drains them with
  `drain_warnings` after each command (`collect_warnings` in `crates/cli/src/main.rs`) and the
  desktop worker drains them into snapshot notices. The CLI prints each warning once per project
  per invocation, and escapes control and bidirectional override characters in it, as it does in
  the keys, titles, states, fields and bodies of its plain-text output and in errors, so a hand-written
  value or a server's reply cannot rewrite the terminal.
- **`sources` never prints.** A function that sends a token first passes any warning about the
  connection to the caller's `warn` callback, and `SourceError` tells a bad config, a
  rejected token, an unreachable source and a project that is not served apart. `known_sources`
  and `find_project` for a project seen before read only `config.toml` and `index.db`;
  `refresh_source`, `refresh_sources` and `check_source` make requests. `Registry::find` and
  `Registry::projects` never contain a source's project, so `cadet-server` cannot serve one.
- **Client keys** go through `ProjectNames::server_key` on input and `ProjectNames::client_key_in`
  on output in `crates/sources/src/names.rs`, using the project that owns each key.
- **The CLI loads project config** for argument checks (field names, states) through
  `load_config_for_app` and `load_config_with_remote` (`crates/cli/src/main.rs`). For local
  backends they read `project.toml` directly; for remote projects they call
  `App::load_project` (or `RemoteBackend::load_project` before `App` is opened), which
  fetches from the server with `ETag`/`If-None-Match` caching. Offline `ls` and `show` fall
  back to the cached `project_configs` row in `index.db` via `App::load_cached_project`
  (`list_project_offline` and `show_task_cached`).
- **Desktop runs no Cadet I/O on the UI thread.** `CadetWorker` (`crates/desktop/src/worker.rs`)
  runs local projects on a bounded thread pool (up to 4 threads, spawned on demand) and each
  `backend = "remote"` entry on a thread of its own. Within one local project jobs stay in FIFO
  order and never overlap, while different local projects run side by side so one locked project
  does not hold up the others; a cross-project link reserves both named projects without deadlock,
  while undo and single-project commands reserve only their own project. Workspace refreshes probe unlocked projects
  sequentially in Phase 1 to limit `index.db` write contention and probe locked ones in parallel
  in Phase 2; any local refresh that times out on a project lock retries automatically with
  growing pauses (1 s up to 30 s) and clears its error banner once the lock frees. Every worker
  job runs inside `catch_unwind`: a crashed write is never tried twice, reports whether it was not
  saved (before the write began) or may not have been saved (during or after the write) with the
  task's name in a persistent banner that stays until dismissed (with a repeat count so no loss is
  dropped or hidden, and in Preferences for source settings) while keeping typed form text,
  refreshes that project, and continues with the next job. A crashed refresh does not start another
  refresh.
  A source has two threads, one for its projects and one that asks what it serves, so a request
  that hangs does not hold up finding out that the source is gone. Changes to sources run on
  another. Task changes go ahead of coalesced refreshes. A source that does not answer delays only
  itself. Reading its last known state (`App::cached_list`, `App::cached_detail`) needs neither the
  source nor its project lock and runs on the local pool. When a request about a project gets no
  answer, the thread asks the source for its list once, which tells one unavailable project from
  a source that is gone. In that case the commands waiting for it are answered with the
  error; none is sent again by itself. A project with its own `backend = "remote"` entry has no
  source to show that error, and its address may have changed since, so its waiting refresh still
  runs and reports for itself.
- **Desktop watches Markdown projects with a missed-event fallback and compares `local-db` stamps.**
  `ProjectWatcher` (`crates/desktop/src/watcher.rs`) watches Markdown project folders recursively
  for immediate updates. Because macOS FSEvents can silently drop notifications under heavy write
  load, a background fallback task also scans configured Markdown projects every 15 seconds
  (`MARKDOWN_FALLBACK_INTERVAL`) off the UI thread using `MarkdownStamp`
  (`crates/desktop/src/markdown_stamp.rs`: `project.toml` and filtered `.md` file metadata —
  device, inode, size, modification time, Unix `ctime`, and macOS cloud-placeholder flags,
  applying the project's `[tasks] include`/`exclude` `TaskPathFilter` before symlink real-path
  deduplication just like `MarkdownBackend`). Each project snapshot captures `project.toml`
  metadata before reading config and its baseline `MarkdownStamp` before reconciling task files so
  a silent edit during load cannot be masked, idle passes open no files and skip UI updates when
  unchanged, changed non-task `.md` files are probed without refreshing, and broken or locked
  projects do not loop refreshes; a change whose notification was dropped is recovered on the next
  15-second scan interval plus scan and refresh latency without needing window focus. `local-db` projects are compared every 2 seconds off the UI
  thread rather than watched with FSEvents: when at least one `local-db` project is configured, a
  background timer reads `DbStamp` (`crates/desktop/src/db_stamp.rs`: device, inode, size, and
  modification time of the database, non-empty `-wal`, and sibling `.toml`) and requests one
  refresh per newly observed stamp so the app's own writes, read-only opens, and persistently
  broken or locked databases do not cause refresh loops.
- **Closing the desktop window or quitting asks about what would be lost.** Unsaved text in the
  window, the New Task form or the source form in Preferences can be saved, dropped or kept open.
  A change without an answer, adding or removing a source included, is shown until it has one or
  the person leaves anyway (`crates/desktop/src/views/leave.rs`,
  `CadetWindow::may_leave`). When macOS ends the app without that question, changes already sent get
  up to 2 seconds for a source and 15 seconds for the local projects (`CadetWorker::finish`).
- **A priority, due date or tag change in the desktop is one worker command** (`ChangeTask`): it
  loads the task, applies what was added and removed to it, writes, and starts again if someone else
  was faster. A body keeps the revision it was typed on, so an older one never replaces a newer one. Its
  save waits until the window's own earlier changes to the task are answered, so the app does not
  conflict with itself (`CadetWindow::continue_detail_save`).
- **`Cmd+Z` in the desktop takes back only what the app wrote itself.** `CadetService` notes the
  project and the operation id of each write (`App::last_write`) before the window hears of it, so an
  answer that a refresh overtakes still counts. Undo names that id. If something else was recorded
  since, or undo refuses, the worker changes nothing and answers with a question
  (`crates/desktop/src/views/undo.rs`), and the reply names the change that was shown. The window
  refuses to undo while a change has no answer yet, because behind a change that fails the undo
  would take back the one before it; in a smart view it follows the order in which the user made
  changes rather than worker completion order.
- **A desktop job holds a project lock only while it runs.** It takes `Registry::lock_tasks` for
  its project and drops it when it is done, so CLI commands wait for one job at most. Both `SqliteIndex` and `LocalDbBackend` enable
  `busy_timeout(5s)`, `PRAGMA journal_mode = WAL`, and `BEGIN IMMEDIATE` write transactions.

## Queued task changes

`cadet_app::outbox` provides the desktop write path for remote projects (both named sources and
explicit remote projects) whose servers enforce workflow checks. The desktop stages each task
change in the window, then saves it through its local worker. The project view combines the last
server snapshot with the durable outbox and any changes still being saved on this machine. A failed
local save rolls back the display and retains editor text. Local projects save directly using the
same presentation. Commands and older servers use direct writes. Workflow support and the active
outbox target are recorded against the server address, authenticated server identity (when
configured), and project the first time Cadet reads it successfully; changing a source or remote
project's credentials or target clears its active target until the next online read. A new task has
a client-chosen UID and a temporary display identity. Prerequisite and parent links use UIDs, so a
link can wait for a creation in another project of the same source. `cadet_sources::outbox` resolves
the current source or explicit remote project, checks that the live server identity matches the
queued change's binding before sending, reads its bound cache and publishes fresh server state as
changes settle. The desktop schedules one step at a time per project and honors its next retry time. Starting the app, saving a change and refreshing wake the scheduler.
An explicit refresh, a new token or **Try now** clears the matching retry deadlines. The outbox
records a request before the network write. A pending change can be withdrawn up to that point.
The cache and outbox use server keys. The caller applies `ProjectNames` when displaying
keys. Error text from the server uses its own keys.

The sender reads the task, merges the requested fields, then records the conditional request
before sending it. Creates reserve a server number before committing their request.
If the sender stops before the write, it can reuse the recorded request. If the answer
goes missing, it compares the server's task with the recorded before and after values. A
successful edit can be recognized even if someone else changed other fields meanwhile.
Tags and prerequisites merge by membership. If a changed field diverges from both values,
the server's value is shown and the outbox retains the local intention. Use Mine submits
that intention against a fresh server read. Drop removes the problem. Both the task detail
conflict banner and Task sync problem cards share `crates/desktop/src/views/conflict.rs` to
highlight line and inline differences and offer separate verbatim copy actions for each
version before choosing what to keep.

A confirmed request and any assigned task number are recorded before refreshing the cache.
Several confirmations can share a project refresh. If the client stops during that refresh,
the next sender refreshes again without resubmitting the requests. Failures opening or reading
a project pause it with a growing retry delay. Its changes stay in their phases and the caller
receives a project-level reason when it is blocked. An ambiguous write pauses only that change.
After eight unconfirmed attempts it becomes a problem with the last error. A connection
refused before sending counts as three attempts. Retry starts the counter again, using the
recorded request to check what arrived.
A workflow refusal, deleted task, conflict or missing source binding becomes a problem for
the change. If a missing project or source binding interrupts recovery, Retry resumes the
recorded request by reading the server's task again. Later changes can proceed after a problem.
Edits and links that need a recoverable creation wait until the task arrives. A definite
failure or Drop gives those changes their own problems. Cycles among waiting creations are
reported as soon as the queue can see them.

## How a command runs

1. `Registry::load` reads `config.toml` from the Cadet home
   ([configuration.md](configuration.md)).
2. `cadet project …` runs against the registry alone and never opens a backend, apart from
   the state commands, which open the project to move its tasks.
   `cadet ls --all-projects` repeats steps 5-7 for every registered project and every project
   of a source. A project that merely lacks a requested `--state`, `--field`, or `owner`
   field (for `--unowned`) has no matches unless no project knows it; a broken, missing, or
   unsafe-to-check project is left out, named on stderr and in JSON `warnings`, while the rest
   are listed and the command exits 1 (omitting `"no tasks"` in text mode when nothing is
   listed).
3. `dirmatch::resolve` picks the project: `--project`, then `CADET_PROJECT`, then a matching
   `dirs` pattern, then the registry default. An id `<source>/<project>` is resolved by
   `cadet_sources::find_project`.
4. `cadet add` turns its title shorthand, flags, defaults and any interactive wizard answers
   into a `TaskDraft` before the backend is opened; the task itself is written after step 6.
5. `open_app` opens `index.db`, the project's backend, and for Markdown projects a `GitNet`.
   For Markdown `ls`, `show`, and `tree`, the CLI first takes a shared project lock
   (`Registry::lock_tasks_shared_for`) with `cadet_sources::open_local_markdown_read_only`
   (wrapping `Registry::open_local_markdown_read_only`, `PRAGMA query_only = ON`, with the
   client foreign reader so live server prerequisites are verified) and `App::reconcile_read_only`;
   if the scan is clean and complete, the command serves from that snapshot without writing and
   drops the lock before formatting.
   Otherwise it drops the shared lock, takes the exclusive lock within the same total deadline,
   and runs `open_app` and `App::reconcile` from scratch.
6. `App::reconcile` brings the index up to date with the backend
   ([reconcile.md](reconcile.md)). It runs before **every** task command, `ls` and `show`
   included, so any command can adopt notes, renumber keys or confirm deletions. Read commands
   release the project lock before formatting output, and reuse a complete reconciled snapshot
   within that command for prerequisite checks.
7. The command runs:
   - `ls` reads the index's display cache. `show` and `edit` read the task from the backend.
     For remote projects:
     - **When the cache is served:** `ls` (including `--state`, `--field`, `--all-projects`,
       `--json`) and `show` (including numeric/prefix lookup, body, fields, dependencies,
       `--json`) serve `index.db` without holding the project lock (`open_cached` inside a
       single SQLite read transaction) when the server is unreachable (`BackendError::Unavailable`),
       when a cached read times out after 15 s, or when the local project lock is busy for more
       than 2 s while a cache exists.
     - **What it says:** text and JSON exit 0; stderr warns with the reason and the cache age when
       known; JSON adds `cached: true`, `as_of` (RFC 3339, omitted if unknown), and `warnings`
       for incomplete scans or partial `--all-projects` lists (omitted when fresh and complete).
     - **What never uses it:** writes, `--unowned`, and `--eligible` fail rather than falling back
       to cache (waiting up to 30 s if the server hangs), and auth/config/TLS errors never fall
       back to cache.
     Prerequisite display and eligibility use a fresh project snapshot when needed (reusing
     the reconciled `index.db` full-task cache on authoritative cursor backends). For links
     pointing outside the current project, Cadet uses `index.db` as a hint and reads only the
     target local project(s) fresh without acquiring a second project lock (and without
     migrating, creating files, or writing to the other project; for `local-db`, the database
     content is never changed, though SQLite may still put `.db-wal` and `.db-shm` side files
     beside it, so in a read-only folder the project counts as unreadable and the task waits).
     Cadet computes direct waits
     and invalid graph paths from UID edges and each owning project's configured terminal
     states; `--eligible` filters waits out of the list. The scan is shared across the list,
     and claim rechecks prerequisites under the project's own lock. Within a remote source
     (`crates/sources`), CLI `show`, `ls --eligible`, and `depends add` read sibling projects
     of the same source fresh (fetching the server's project list once and each needed neighbour
     at most once per command), while `cadet-desktop` and offline cached reads resolve
     same-source prerequisites from `index.db` without extra network requests; on `claim` and
     `rm`, the client lets unknown or unreadable neighbours pass to the server so the server
     decides against all projects there. A local task may also depend on a task in a configured
     source (`source:<source>/<uid>`) or standalone remote project (`remote:<project>/<uid>`), in
     that direction only; both CLI and `cadet-desktop` verify remote prerequisites live against
     their named authority (following moves across projects on the same source by stable UID),
     keep the local task ineligible and refuse `claim` whenever the server is unreachable or
     unverifiable even after a cached success, and keep a deleted prerequisite broken until
     explicitly removed (including offline by UID). A dependency edit and
     deletion check use complete snapshots before writing, and `done` / `mv` report newly
     unblocked tasks of their own project only.
   - Writes go through `App` (`crates/app/src/write.rs`): validate in `core`, allocate keys
     via `Backend::allocate_key_number` when supported (else local `high_water`), then
     `Backend::put` with the revision the task was read at, then commit the written files to the
     git safety net, then refresh the display cache from the backend. A failed cache refresh or commit becomes
     a warning, never an error, because the backend write has already landed and a retry would
     duplicate it. `App::begin_write` and `App::begin_create` note each write before it starts, so
     that `undo` can tell when one is missing from the history.
   - `transfer` (`crates/app/src/transfer.rs`) never holds two project locks at once and never
     holds a source project lock while waiting on the network: it locks the source to resolve keys
     and check other local projects are readable, releases it before checking the target (for
     remote targets, fetching a fresh `GET /v1/projects/{id}/config` without `If-None-Match` to
     verify `supports_transfer` before locking the local target cache or writing anything, and
     checking cross-machine links in both directions), then executes local moves in chunks of up
     to 20 tasks or remote moves one by one (`POST /next-key`, idempotent `PUT /tasks/{uid}` with
     `transfer_from`, and a read-back `GET /tasks/{uid}` right before taking the source lock to
     re-verify links and delete the source with its read revision). If a reserved key was taken on the server meanwhile, the server allocates a fresh
     key without overwriting the other task and the client records the stored key in its intent
     and forwarding log. While an intent is open, every write path (CLI, server, and desktop)
     refuses to modify the source task; `show` and `depends` follow recorded forwarding entries
     locally and over `GET /v1/projects/{id}/transfers/{key}` on a source (returning `hidden`
     without leaking project names or keys when the destination is unserved).
   - `undo` plans first (`App::next_undo`), acts on the change with the expected id
     (`App::undo_change`), and then reconciles with immediate deletion
     (`App::reconcile_after_undo`).
   - Sub-task hierarchy (`crates/core/src/hierarchy.rs`, `crates/app/src/parent.rs`):
     parent-setting writes, closes without `--force`, deletes, `save_edit` when setting a
     parent or closing, and `undo` of hierarchy-affecting writes acquire
     `<cadet home>/locks/parent-links` inside `crates/app` as the **innermost** lock —
     strictly after the per-project lock, just around check plus write, never waiting for
     another lock while holding it — so a busy project never delays unrelated projects while
     concurrent cross-project cycles and close races serialize without deadlocks. Display
     counts (`ls`, `show`, `tree`) read `index.db` `task_parents` without reconciling
     unrelated local projects. The desktop worker reads cached hierarchy for list rows and
     task pages. After a linked task changes, it refreshes counts from the index for the
     other projects on the same machine or source. When a close is refused because of
     open sub-tasks, the window asks before resending that task's state change with force.

For a Markdown project each command walks and probes every `.md` file under the project folder
at least once, so command latency grows with the folder size.

## Tests that guard the design

- `crates/core/src/conformance.rs`: the contract every backend must pass (round-trip of every
  persisted field, a default `put` carrying a task forward unchanged, stale-revision rejection,
  scans seeing external changes, complete `scan(None)`, deletion, deltas reconstructing the
  snapshot). All three backends' `backend.rs` integration suites run it (`backend-remote` over real HTTP
  against a live `cadet-server`), and `crates/core/tests/conformance.rs` proves it fails a
  deliberately broken backend.
- `crates/app/tests/integration/properties.rs`: deleting the index and reconciling again yields the same
  tasks with the same keys.
- `crates/app/tests/integration/reconcile.rs` and `crates/cli/tests/integration/cli.rs`: end-to-end behaviour of
  reconciliation and of each command.
- `crates/desktop/tests/integration/e2e.rs`, `crates/desktop/tests/integration/worker_resilience.rs`, and
  `crates/desktop/src/`: headless GPUI (`#[gpui::test]`) coverage for `gpui-shortcutkit` bindings
  (`CTX_LIST` / `CTX_DETAIL` mutual exclusion, `shift+/` legend, `shift+cmd+backspace` delete,
  `WindowKeyboardOwnership`, `FocusGateConfig`, rebind persistence), full-pane
  list/detail/quick-create flows, `CadetAssets` icon resolution, corrupt-prefs save blocking,
  worker crash isolation, lock-free cross-project concurrency and lock-timeout retries, and live
  watcher refreshes (`ProjectWatcher::new_polling` for deterministic test delivery), Markdown
  missed-event fallback recovery (`ProjectWatcher::new_silent` + `MarkdownStamp`), and `local-db`
  stamp comparisons.

## Why

The domain rules live in a pure crate so they can be tested without a filesystem and reused by
multiple front ends (`cadet-cli` and `cadet-desktop` share `cadet-core` and `cadet-app`); the
purity test names WASM and Swift as additional targets. The larger choices are recorded in
[decisions/](decisions/).
