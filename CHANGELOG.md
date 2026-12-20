# Changelog

`curtains` writes each release's section from its commit messages when the release is cut.
Don't edit this file by hand or add an `Unreleased` section; `curtains` refuses to release while
one is present.

## 0.1.0 - 2026-12-20

### Features

- Add cargo workspace and core task model
- Parse project.toml into ProjectConfig
- Validate tasks against project schema and workflow
- Add canonical task projection and revision hash
- Add order-independent key collision resolution
- Add identity resolution with deletion guards
- Parse and splice yaml frontmatter without re-serialising
- Add slug generation, task probe and placeholder detection
- Add filesystem backend behind a Backend trait
- Add disposable sqlite index
- Add git safety net with repository outside the work tree
- Add reconcile loop and task write path
- Add the cadet cli
- Cache tags and custom fields in the index
- Parse cli field assignments against the project schema
- Add a task filter predicate
- Let tasks be created and updated with any field
- Filter the task list
- Store a project root and allow default and removal changes
- Add a tty-gated prompt helper
- Replace init with a project command group
- Set and filter task fields from the cli
- Show priority and custom fields on show and ls
- Guard project add against a folder already full of notes
- Add a just recipe to open the config in $EDITOR
- Add a local-db backend over sqlite
- Serve cursor-based deltas from the local-db backend
- Make the git safety net optional per backend
- Handle a delta changeset in reconcile
- Dispatch on a project's backend kind
- Create and use local-db projects from the cli
- Add directory glob support for adding tasks via cli
- Add workflow state editing and a default workflow
- Add due filters and defaults, edit, and batch done and rm
- Tag shorthand
- Add task wizard
- Add fast cross-project task listing
- Make task bodies editable
- Add --json to ls and show
- Report a malformed project config distinctly
- Refuse a project root the scan cannot fully read
- Sort hand-written due dates by the date they mean
- Warn and hold when reconcile runs out of task key numbers

### Fixes

- Correct key allocation, identity resolution and cache consistency
- Stop a duplicate key or uid killing every command
- Make the registry save atomic and process-unique
- Preserve field and workflow declarations on project add --force
- Tighten field, project and filter validation
- Preserve a project.toml that is valid toml but an invalid config
- Config home location
- Stage only the files cadet wrote in the safety net
- Reject a cursor above head and make scan's prune atomic
- Stop a delta narrowing entries and let a snapshot record its cursor
- Correct delta-path key minting and pending-row cleanup
- Reject a newline in a task title
- Clear settled renumber rows and stop --project failing cadet project
- Align ls columns from row widths
- Report exhausted task key space
- Escape untrusted titles before the terminal reads them
- Keep concurrent Markdown adds independently recoverable (#1)
- Report project lock contention and time out after ten seconds (#2)
- Keep workflow edits and task moves under one project lock
