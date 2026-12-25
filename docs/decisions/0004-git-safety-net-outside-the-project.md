# 0004: A git safety net that lives outside the project folder

**Status:** accepted
**Date:** 2026-08-01 (`8366a01`); amended 2026-08-02 (`1030185`) and 2026-08-03 (`202a90a`); amended 2026-12-23 and 2026-12-25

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
- Each write is noted before the first file changes and the note is cleared by the commit. Undo
  refuses at a change that was not recorded instead of taking back the one before it.
- Undo names the change and acts only on a yes or on that change's id. Many agents write as one user,
  so Cadet cannot tell whose change it is.

## Consequences

- Sync tools never replicate git internals, and Cadet never touches a repository the user owns.
- `cadet undo` reverts the files Cadet's last operation changed, and no others. It refuses if one
  of them was edited since; with `--force` that edit is committed first, so undo cannot destroy it.
  Notes Cadet never wrote stay out of the history.
- Without a terminal, plain `cadet undo` changes nothing and exits with 1. A script passes `--op <id>`.
- `cadet undo` is unavailable for local-db projects.
