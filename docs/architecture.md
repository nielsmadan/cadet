# Architecture

## Source-of-truth boundary

The selected backend is authoritative for task content.
The local SQLite index is a disposable read model: deleting it and reconciling against the same backend restores everything the backend contains.

Two pieces of local data are deliberately durable exceptions:

- the project registry, which tells a fresh installation where each backend lives;
- optional Git safety state for Markdown projects.

The local-database backend is itself canonical storage, so it is not the same database as the disposable read index.

## Crate boundaries

`core` owns the domain model, validation, workflow rules, identity resolution, and traits without filesystem, SQLite, or network orchestration.
`app` owns reconciliation, writes, backend/index coordination, deletion guards, and Git side effects.
Backend and index implementations sit behind the traits defined by Core, and the CLI remains a thin caller of App.

Backend values cross the trait boundary by value.
This keeps the boundary compatible with future UniFFI consumers, which cannot implement foreign trait methods that borrow Rust values.

## Read, write, and reconcile

- Reads come from the local index after reconciliation.
- Writes validate in Core, write conditionally to the backend, refresh the index, and apply the backend's safety integration.
- Reconciliation consumes a backend `ChangeSet` and updates the index.

`ChangeSet::Snapshot` and `ChangeSet::Delta` are distinct contracts.
A snapshot states whether it is complete and may carry a resume cursor; a delta contains only upserts, deletes, and its next cursor.
Deletion inference is legal only from a complete snapshot.

Backend revisions are content hashes over a canonical projection.
Conditional writes detect a stale index but do not pretend the filesystem offers an atomic compare-and-swap across processes.

## Identity

Every task has an immutable ULID `uid` and a mutable human-facing project key.
The UID drives reconciliation and identity; renumbering a collision changes only the display key.

Collision resolution is whole-scan and order-independent.
It ranks candidates using creation time, canonical content/hash, and path so every device selects the same winner from the same snapshot.
Retired keys are not reused.
