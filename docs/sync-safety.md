# Reconciliation and sync safety

Cadet treats an incomplete or surprising scan as uncertainty, not as permission to delete.

## Deletion gates

- Only `Snapshot { complete: true }` may establish absence.
- A snapshot dropping more than 10 percent and more than five tasks is rejected as a whole.
- First-seen absence and other identity mutations remain pending until two unchanged observations separated by at least 60 seconds.
- Placeholder, malformed, excluded, or incomplete observations cannot confirm absence.
- Explicit deletion uses the write path and does not masquerade as inferred absence.

These rules replace filesystem tombstones for the Markdown backend and prevent a partial sync, narrowed glob, or transient directory failure from becoming mass deletion.

## Collision handling

The immutable UID and mutable display key are resolved separately.
Resolution considers the complete scan so input order cannot decide the winner.
Pending renumbers and deletions remain explicit index state until the backend observation proves they settled.

## Recovery

The index is a cache, so reconciliation is the primary crash-recovery mechanism.
The Markdown backend additionally uses atomic file replacement and optional Git snapshots; the local-database backend uses SQLite transactions and its change log.
