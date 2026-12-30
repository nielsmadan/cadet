# Reconciliation

How the index converges with a project's backend, and the rules that keep a half-synced folder
from destroying data. Cadet treats an incomplete or surprising scan as uncertainty, not as
permission to delete. Entry point: `App::reconcile_with` (`crates/app/src/reconcile.rs`).

## Contents

- [Snapshots and deltas](#snapshots-and-deltas)
- [Identity resolution](#identity-resolution)
- [Safety guards](#safety-guards)
- [Key collisions and renumbering](#key-collisions-and-renumbering)
- [Running out of key numbers](#running-out-of-key-numbers)
- [Revisions and conditional writes](#revisions-and-conditional-writes)
- [Explicit deletes and undo](#explicit-deletes-and-undo)
- [Recovery](#recovery)
- [Gotchas](#gotchas)
- [Why](#why)

## Snapshots and deltas

`Backend::scan_for_reconcile` returns a `ChangeSet` when the index needs refreshing. The two
variants are distinct contracts:

- **`Snapshot`**: every task the backend can see, a `complete` flag, and an optional resume
  cursor. The Markdown backend always returns one, without a cursor. Only a complete snapshot
  may establish that a task is gone.
- **`Delta`**: upserts, deleted uids and the next cursor, nothing else. The remote backend
  can return a delta.

Reconcile passes the stored cursor when it can be used. Local-db verifies the digest in its
cursor and reuses the index on a match. Otherwise it reads a snapshot. Direct consumers of
local-db's numeric `Backend::scan` API can still request deltas
([storage.md](storage.md#local-db-backend)).

A delta is authoritative: deletes are forgotten at once and upserts are applied without any
waiting period. Complete snapshots from `local-db` and remote backends are authoritative too, so
they replace the index at once without the large-drop guard or 60-second grace period. The rest of
this page is mostly about Markdown snapshots, where absence and newness are ambiguous.

If the snapshot matches the index exactly (same uid, path and revision for every entry, nothing
pending, display cache current) reconcile returns without writing anything.

## Identity resolution

Every task has an immutable ULID `uid` and a mutable human-facing key. The uid drives
reconciliation and identity; renumbering a collision changes only the key
([ADR 0002](decisions/0002-uid-identity-and-display-key.md)).

`resolve_identity` (`crates/core/src/identity.rs`) is pure: it compares the snapshot with
the index's `IndexView` and returns one `Outcome` per observation. Rows are classified in path
order, so the result does not depend on directory walk order.

| Observation | Outcome |
|---|---|
| Task file with no readable `uid` | `PendingAdoption`, then `Adopt` once the grace period passes: Cadet stamps a new `uid`, `key`, `created` and `updated` into the file |
| `uid` the index has never seen | `Adopt`, registered as is; the file is not written |
| Known `uid` at its recorded path | `Update` |
| Known `uid` at a new path, old path gone | `Rename` |
| `uid` already claimed by another live path | `PendingCopy`, then `Copy`: the copy gets a fresh `uid` and key plus `possible_duplicate_of` naming the original. The path the index already records keeps the `uid`; failing that, the lexicographically smallest path does |
| Known `uid` absent from the snapshot, path still matches `[tasks]` | `PendingDeletion`, then `Delete` once the grace period passes |
| Known `uid` whose indexed path is unreadable or a cloud placeholder (and not claimed elsewhere) | `Unchanged`: kept in the index and display cache with warnings naming the file; rejected if another file also carries that `uid` |
| Known `uid` absent from the snapshot, indexed path excluded by `[tasks]` | `Filtered`: dropped from the index and cache immediately without touching the file, triggering deletion/large-drop/incomplete-scan guards, or lowering `high_water` |

While a copy is pending it stays out of the task list, and a warning names both files. `ls` and
`show` read the file at the recorded path. No command changes the task in that time, because the
change could land in the wrong file: `set`, `edit`, `done`, `mv`, `rm`, `claim`, `release`,
`depends`, `project state rename` and `rm`, and writes from a client all refuse, name both files
and exit with 1 (`crates/app/src/files.rs`). Every command reconciles first, a refused one too, so
this ends on its own about a minute after the copy last changed, or at once when one of the files
is removed or `cadet adopt` runs.

## Safety guards

These rules replace filesystem tombstones for the Markdown backend, and keep a partial sync or
a transient directory failure from becoming mass deletion.

1. **Deletion needs a complete snapshot.** If any known `uid` is absent and the snapshot is
   incomplete, the whole scan is rejected. The Markdown backend marks a snapshot incomplete
   when a file cannot be probed or read (`unreadable`), or when a file is a cloud placeholder
   (macOS only: the `SF_DATALESS` flag or a `.<name>.icloud` sidecar,
   `crates/backend-markdown/src/probe.rs`, `unmaterialised`), and records those relative paths
   on `Snapshot`. For a non-UTF-8 file that can still be read as bytes, it also extracts any
   frontmatter `key:` into `unreadable_keys` so `add` counts above it. When a known task's own
   indexed path is in `unreadable` or `unmaterialised` and no other file claims its `uid`,
   reconcile counts that task as present and unchanged (`Outcome::Unchanged`), keeping its index
   entry and cached content while still applying direct edits to other readable files and printing
   warnings naming the incomplete paths; commands that enumerate or check references (`rm`,
   `depends`, `parent`, `doctor repair-state`, `project state`/`priority` rewrites) and direct
   reads or writes on the unreadable task still refuse. If the same `uid` also appears at another
   path (such as a copy), or if any other known `uid` is missing without its indexed path being
   listed as unreadable or unmaterialised, the whole scan is rejected as incomplete. A file whose
   `uid` is missing or invalid does not make the snapshot incomplete: it is an adoption candidate,
   so the uid it used to carry counts as absent.
2. **A large drop is not evidence.** If more than 5 known uids **and** more than 10 % of them
   are missing, the whole scan is rejected (`DROP_ABSOLUTE`, `DROP_FRACTION` in
   `identity.rs`). When none of the known task files is there, whatever else lies in the folder, the
   warning asks whether the folder is complete and does not offer `cadet doctor accept-missing`.
   Otherwise, the warning names how many of how many task files are missing, the first few by key
   and path, and both ways out: put the files back, or confirm that they are gone with
   `cadet doctor accept-missing` (on the machine that holds the files for a remote project). A
   known task file still on disk without a readable `uid` (such as a conflict marker or a deleted
   `uid:` line) is named as damaged, and `accept-missing` refuses until it is repaired.
   `cadet doctor accept-missing` lists every missing task (key, title, and path), asks for
   confirmation at a terminal (or requires `--count <n>` matching the missing count without one),
   and removes only those tasks immediately without lowering `high_water`, so their key numbers are
   never reused; a small number of missing files can be accepted the same way without waiting out
   the grace period. It refuses when the project folder is missing, no known task files remain, any
   file is unreadable or a cloud placeholder, or the project is remote. `cadet undo` cannot take back
   an `accept-missing` removal; if an accepted file later returns to the folder, the next scan
   adopts it again as the same task (`uid` and `key` preserved). A folder synced across multiple
   machines has one index per machine, so each machine must accept missing files for itself.
3. **Grace period.** Absence must persist for `GRACE_MS` (60 s) before a deletion is
   confirmed. Every write reconcile makes to a file it did not just write (adoption, copy,
   renumber) needs the file observed at the same revision in two scans at least 60 s apart;
   changed content restarts the clock. Pending state lives in the index tables `pending`,
   `pending_deletions` and `pending_renumbers`, and stays there until a later observation
   shows the change settled.

A rejected scan applies none of its outcomes, including unrelated updates; reads keep coming
from the existing index, and the CLI prints why. A task waiting out its deletion grace period
stays in the list until the deletion is confirmed.

`cadet adopt` turns every pending adoption and pending copy into an immediate one. It does not
shorten deletion grace periods. Adopting a copy stamps `uid`, `key`, `created`, `updated`, and
`possible_duplicate_of` in a single atomic write so a failed write cannot leave a half-adopted
file without its duplicate hint. When an adoption, copy, or renumber cannot write its file
(read-only folder, locked file, or multiple `uid:` or `possible_duplicate_of:` lines), reconcile
holds that file back with a warning naming its path and reason, keeps its pending row without
bumping `high_water` on a failed adoption, and continues with the other tasks; `cadet doctor`
lists those unwritable files. `cadet doctor` also reports pending adoptions, pending deletions,
recorded and pending renumbers, and tasks stranded in states the workflow no longer declares.

## Key collisions and renumbering

Two files can carry the same key, for example when two machines each create the next task
before syncing. `resolve_collisions` (`crates/core/src/collision.rs`) runs over every
parsed task, whatever its prefix, so input order cannot decide the winner:

- Within a group sharing a key, the earliest `created` keeps it; ties break on the canonical
  projection and then on the path, so every machine picks the same winner from the same scan.
- Each loser gets the next number above both the stored high-water mark and the highest key in
  the scan, under the project's own prefix, and records the old key in `renumbered_from`.
- A loser that is waiting for its file to be rewritten keeps the number it was given (index table
  `shown_keys`). `add`, adoption and a server's key reservations count from above it, so the key
  that `ls` shows is not given to another task. An older build does not know the table. If it gave
  the number away, the loser gets a new one and a warning names both.

The index shows the new key immediately. On the snapshot path the file is rewritten only after
the grace period and only from a complete snapshot; until then the task counts as a pending
renumber. If the file is copied in that time, the rewrite waits until the task is in one file again,
and the key in the list stays the same. Commands take the new key and report it, and `cadet undo`
names the change by it; `depends`, `claim` and `release` refuse until
the file has it. On the delta path the loser is rewritten at once, and an upsert whose key collides
with a different uid already in the display cache is renumbered too. A local-db snapshot also
keeps a live cached task's key when another task claims the same key. A task the resolver could
not place in the display cache (a duplicate `uid` or key carried over from the previous cache)
is dropped from the list with a warning instead of failing the command.

The high-water mark is stored per project in the index and only ever rises. Markdown projects also
persist it beside `project.toml` in `high-water.toml` ([storage.md](storage.md#high-water-mark)),
and `local-db` projects persist it in `meta.high_water` inside the project database
([storage.md](storage.md#local-db-backend)). Each snapshot raises it to the highest live key with
the project's prefix or any kept `prefix_aliases`, the backend's persisted high-water mark, and
the highest key recorded under those prefixes in the project's transfer log
(`transferred/<KEY>.toml` or local-db `transfers`), so an index rebuild never mints a key that is
live, was transferred out, or was previously issued and deleted.

## Running out of key numbers

Key numbers are `u32`, so the largest is 4294967295. Nothing aborts a reconcile at that
ceiling; Cadet holds back what it cannot number and says so:

- `cadet add` fails with "project … has no task key numbers left" (`App::reserve_next_key`).
- A note that cannot get a number stays unadopted, keeps its pending record, and is named in a
  warning. `cadet adopt` fails when every note it tried was held.
- A collision group is renumbered whole or not at all. A group whose losers need more numbers
  than remain is reported unresolved and spends nothing, so a smaller group after it can still
  fit. Every member keeps the duplicate key and gets a warning; the display cache lists one and
  hides the rest.
- On the delta path the batch's renumbers and its collisions with cached keys are counted
  before anything is written. If they do not fit, every one of those rows is held back from the
  list, its stale cached row is removed, and a warning names it.
- A pass that leaves a group unresolved, holds rows back, or holds an adoption does not store
  its cursor, so the next scan delivers the same rows again. On the delta path a pass with an
  unresolved group also skips raising the high-water mark to the batch's highest key, so the
  ceiling it reported does not become permanent.
- `ReconcileReport::held_from_list` counts the rows a pass kept out of the list.
  `cadet doctor repair-state`, `cadet project state rm` and `cadet project state rename` refuse
  while it is non-zero or the scan is incomplete or rejected.

The remaining gaps around the ceiling are in [limitations.md](limitations.md#highest-priority).

## Revisions and conditional writes

A task's revision is the BLAKE3 hash of its canonical projection (`revision` in `crates/core/src/canonical.rs`).
The projection normalises CRLF and trailing whitespace, sorts tags, length-prefixes every value,
and leaves out the fields Cadet rewrites itself: `key`, `updated`, `renumbered_from` and
`possible_duplicate_of`. Renumbering therefore never changes a revision.

Every update passes the revision it read to `Backend::put`, which fails with
`RevisionMismatch` if the stored task has changed. This detects a stale index; for the
Markdown backend it is a re-read before the write, not an atomic compare-and-swap across
processes.

## Explicit deletes and undo

- `cadet rm` deletes through the backend's write path and removes the task from the index at
  once. It never masquerades as inferred absence and never enters the deletion grace period.
- `cadet transfer` writes the target task (keeping its `uid` and `created`), records the old key in
  the source project's transfer log, and deletes the source task through the write path while
  updating both indexes directly (or, for a remote target, writes via idempotent `PUT` with
  `transfer_from`, verifies the copy on the server before taking the source lock, and then records
  and deletes the source). A transfer therefore never enters the 60-second deletion grace
  period, never triggers the large-drop guard (even for hundreds of tasks), and never stamps
  `possible_duplicate_of`. While an interrupted move is open (both projects briefly hold the same
  `uid`), cross-project links see `ambiguous_uid` and block claiming dependents until the move is
  finished or cancelled.
- `cadet undo` (Markdown projects only) shows the last recorded operation and, once confirmed,
  restores the files it changed ([storage.md](storage.md#git-safety-net)). It refuses to undo a
  `cadet transfer` commit (even with `--force`), naming the reverse `cadet transfer` command for
  local transfers or telling you to remove/move the task manually for remote transfers. After an
  ordinary undo it runs `App::reconcile_after_undo`: a uid seen absent for the first time is
  deleted immediately, while a uid already counting down keeps its own grace period.

## Recovery

The index is a cache, so reconciliation is the primary crash-recovery mechanism. The Markdown
backend adds atomic file replacement and the optional git safety net; the local-db backend uses
SQLite transactions and its change log.

## Gotchas

- Reconcile runs only when a command runs, so the grace period in practice means "two commands
  at least a minute apart". A new hand-written note shows up as "ready to adopt" until then.
- Because every task command reconciles first, a read such as `cadet ls` can write to the
  project folder (adoption, renumbering) once a grace period has passed.
- Both Markdown (`high-water.toml` beside `project.toml`) and `local-db` (`meta.high_water` in the
  project database) persist the high-water mark alongside the tasks, so deleting `index.db`
  preserves it across deletions and rebuilds. Restoring an older backup after also deleting
  `index.db` only knows the mark recorded in that backup.
- A hand edit that breaks a task's `uid` line turns the file into an adoption candidate: after
  the grace period its old uid is deleted from the index and the file is adopted under a new uid
  and key.

## Why

Markdown projects often live in folders synced by Syncthing, Dropbox or iCloud, where files
arrive out of order, a rename can land as create-then-delete, and a half-downloaded folder looks
like mass deletion. Cadet has no daemon watching the files, so it treats every ambiguous
observation as "wait and look again" rather than as permission to write or delete. See
[ADR 0005](decisions/0005-wait-before-destructive-reconcile.md).
