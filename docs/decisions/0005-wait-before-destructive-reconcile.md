# 0005: Reconcile waits before any destructive or unrequested write

**Status:** accepted
**Date:** 2026-08-01 (`26a55ab`)

## Context

Cadet has no daemon watching a project folder; it sees the folder only when a command scans it.
Sync tools deliver files out of order (a rename can arrive as create-then-delete), cloud
folders hold placeholders that are not downloaded yet, and a single unreadable file makes a
scan partial. Any of these can look like mass deletion or a duplicated task.

## Decision

- Deletion is inferred only from a complete snapshot. An absence in an incomplete snapshot
  rejects the whole scan.
- A snapshot missing more than 5 and more than 10 % of the known tasks is rejected as a whole.
- An absence, and any write to a file Cadet did not just write (adoption, copy, renumber),
  waits until the file has been observed unchanged in two scans at least 60 seconds apart.
- An explicit user command is confirmation enough: `cadet adopt`, `cadet rm` and the
  reconcile after `cadet undo` skip the wait for what they act on.
- A backend that reports changes authoritatively (a delta, or a complete snapshot from `local-db`
  or remote) skips all of this. For `local-db`, a missing or empty database file is refused with an
  error instead of creating a blank project.

## Consequences

- A partial sync never deletes tasks; at worst changes appear one command late.
- New hand-written notes and external deletions take effect only on a command at least a
  minute after they were first seen.
- The rules live in pure code (`resolve_identity`, `crates/core/src/identity.rs`) and the
  pending state in the index; see [reconcile.md](../reconcile.md).
