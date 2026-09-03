# Local database backend

The local-database backend stores canonical project configuration and tasks in SQLite.
It is intended for fast scratch projects and as the cursor/delta model used by future remote backends.
It deliberately has no Git safety layer.

Every mutation advances a monotonic change sequence.
`scan(cursor)` returns a delta after a valid cursor and a complete snapshot when the cursor is absent, stale, invalid, or from the future.
Deletes become tombstones so a later delta can remove the corresponding indexed task.
Tombstones may be pruned only after the consumer has acknowledged a cursor beyond them.

Applying all deltas after a cursor must reconstruct the same state as a fresh complete snapshot.
That equivalence is the backend's central conformance property.

The backend's `Observed.path` currently carries a UID rather than a filesystem path.
This is a known abstraction wart; consumers must treat it as an opaque locator until the contract is renamed.
