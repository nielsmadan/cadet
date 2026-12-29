# 0002: A permanent uid for identity, a renumberable key for display

**Status:** accepted
**Date:** 2026-08-01 (`b415b9c`, `3aea5d1`); amended 2026-12-29

## Context

People refer to tasks by short keys such as `PERS-4`. Two devices working offline on the same
synced project can both mint the next key, and task files get renamed and copied outside Cadet.
A key alone cannot identify a task across those events.

## Decision

- Every task carries an immutable ULID `uid`. Identity resolution, the index and conditional
  writes all key on it.
- The `key` is a display handle. When two tasks share one, a whole-scan, order-independent
  rule picks the winner (earliest `created`, then canonical content, then path) and renumbers
  the others to fresh numbers above both the high-water mark and every key in the scan,
  recording `renumbered_from`.
- A task's revision hash excludes `key`, so renumbering does not look like a content change.

## Consequences

- Renaming or moving a task file never changes the task.
- A task's key can change after a sync; `renumbered_from` records the old key on the task, and
  `cadet doctor` reports counts of recorded and pending renumbers.
- Every device picks the same winner for a collision without coordinating, though the loser's new
  number can differ when devices have different local high-water marks.
