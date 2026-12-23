# 0004: A git safety net that lives outside the project folder

**Status:** accepted
**Date:** 2026-08-01 (`8366a01`); amended 2026-08-02 (`1030185`) and 2026-08-03 (`202a90a`); amended 2026-12-23

## Context

Cadet writes to files in the user's notes folder, including files it did not create
(adoption, renumbering). Those writes need an undo. The folder is often synced, and may sit
inside a repository or vault the user manages themselves.

## Decision

- Each Markdown project gets its own git repository in the Cadet home
  (`repos/<id>.git`) with the project folder as its work tree. The folder never gets a `.git`.
- A repository belongs to one folder. A project pointed at another folder gets a separate one, so
  undo never writes one folder's text into another.
- Each write commits exactly the files Cadet wrote, never the whole work tree (`1030185`).
- The safety net is optional per backend (`202a90a`): local-db projects have none.
- A failed commit is reported as a warning; it never fails the write it records.

## Consequences

- Sync tools never replicate git internals, and Cadet never touches a repository the user owns.
- `cadet undo` reverts the files Cadet's last operation changed, and no others. Uncommitted edits
  to tracked files are committed first, so undo cannot destroy them; notes Cadet never wrote stay
  out of the history.
- `cadet undo` is unavailable for local-db projects.
