# 0001: The backend is canonical; the local index is disposable

**Status:** accepted
**Date:** 2026-08-01 (`5778220`); amended 2026-12-30

## Context

A project's tasks live in a backend the user controls, often a folder of notes that other tools
edit and sync. Cadet still needs fast listing, filtering and key lookup across that data.

## Decision

- The backend is the only source of truth for task content.
- A single SQLite index (`index.db` in the Cadet home) caches identities, display data and
  reconcile bookkeeping. Deleting it loses nothing the backend has: the next reconcile rebuilds
  it.
- Listing reads such as `cadet ls` are served from the index after reconciliation, while `show`,
  `ls --unowned`, and `ls --eligible` read the backend (authoritative backends such as `local-db`
  and `remote` may reuse a complete reconciled cache for `--eligible`).
- The registry (`config.toml`) is the one piece of local state that is not disposable, because
  it is how a fresh install finds the backends.

## Consequences

- Every task command reconciles the index with the backend before it runs
  ([reconcile.md](../reconcile.md)).
- `crates/app/tests/integration/properties.rs` checks that a rebuild returns the same tasks and keys.
- The key high-water mark is cached in the index and also persisted alongside each backend's tasks
  (`high-water.toml` for Markdown, `meta.high_water` for `local-db`, and `projects.high_water` on
  standalone servers), so deleting `index.db` preserves it across deletions and rebuilds. Restoring
  an older backup after also deleting `index.db` only knows the mark recorded in that backup
  ([reconcile.md](../reconcile.md#gotchas)).
- The registry is saved atomically and refuses to load when malformed, instead of degrading to
  an empty registry.
