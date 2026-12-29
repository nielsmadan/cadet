# Changelog

`curtains` writes each release's section from its commit messages when the release is cut.
Don't edit this file by hand or add an `Unreleased` section; `curtains` refuses to release while
one is present.

## 0.2.0 - 2026-12-29

### Features

- Add task prerequisites (#6)
- Expose updated timestamps in list JSON
- Add self-hosted cadet-server backend and remote CLI sync
- Serve this machine's configured projects from cadet-server
- Add gpui desktop app with gpui-shortcutkit
- Minor UI improvements
- Add sources for projects served by another Cadet
- Show and edit tasks from sources in the desktop app
- Add doctor accept-missing and name missing tasks (#36)
- Add --body-file to add and edit (#38)
- Merge external editor saves in desktop app (#39)
- Commands waiting for the same project take turns in the order they arrived (#43)
- Refuse a key prefix that another project already uses (#44)
- Support cross-project task prerequisites (#45)
- Link tasks across projects of a source and in the desktop app (#46)
- Move tasks to another project with cadet transfer (#47)
- Move tasks to a project on another machine (#48)
- Find a task's project from its key in every command (#49)
- Add the helmet app icon
- Show Cadet as the app name in the menu bar
- Add configurable per-project priority values (#53)
- Choose shared and shown projects with wildcards and exclusions (#60)
- Add sub-tasks with parent links and tree view (#62)
- Give source projects a client prefix and display name (#63)
- Show and manage sub-tasks on the desktop (#64)
- Protect concurrent task description edits (#65)
- Keep offline task changes until they reach the server (#67)
- Identify development builds by commit (#66)
- Blocking a task can require a reason

### Fixes

- Keep task data through edits, failed batches and name clashes (#12)
- Keep the place in the list when a task leaves it (#14)
- Ask before unsaved work is lost, and keep what others changed (#17)
- Undo names the change it takes back and never crosses one that was not recorded (#15)
- Wait for changes to sources before quitting, and for earlier changes before saving text (#19)
- A command takes only the task it names, never a guess from an empty, short or mangled argument (#22)
- Show what someone else wrote after an own change to the task failed (#21)
- Cmd+Z takes back your own last change and asks before any other (#20)
- Never change a copied task, list a linked file twice, or reuse a key the list shows (#23)
- Undo in the app asks again when more would be lost than it said (#24)
- Never write a waiting key into a copy, and name a change by the key the list shows (#26)
- Project add --force keeps a project's configuration and says where an id was (#25)
- A stored token is only sent to the address it was given for (#27)
- Registering a project again without a place leaves it where it is (#28)
- Name unreadable task files and keep served projects running (#29)
- Serve cached reads when a remote project is busy and mark cached JSON (#30)
- Confirm lost remote write answers and skip cancelled writes on lock (#31)
- Ignore closed pipes and release lock before printing (#32)
- Keep listing healthy projects when one fails in ls --all-projects (#33)
- Require tag brackets to sit at word or tag boundaries (#34)
- Hold unwritable files during reconciliation and name paths (#35)
- Distinguish server holds from unreachable and note uid-less files (#37)
- Read merge base from .original and merge text by stretches (#40)
- Remove VOLUME from Dockerfile for Railway compatibility (#42)
- Apply local-db snapshots authoritatively and refuse missing or empty stores (#41)
- Batch watcher root sync off main thread
- A mistyped date or an odd field value no longer crashes Cadet or blocks a task (#50)
- Typing in the app no longer triggers commands, loses text or keeps the wrong due date (#51)
- Improve app icon legibility at small sizes
- Keep the app working after internal errors and locked projects (#61)
- Restore task keyboard focus with Preferences open (#68)
- Reconcile restored local databases (#69)
- Release the outbox sender lock when a sync step ends (#70)
- Identify development builds from Git archives
- Wait for the local project before testing desktop forms (#73)
- Make the state removal prompt test report subprocess failures
- Retain listener for concurrent cached reads (#74)
- Isolate Cadet tests from exported Cadet and Git settings (#78)
- Refuse odd server answers when finding a key's project (#79)
- Log bound server address and stop reclaiming a released port in startup test (#80)
- Bound server shutdown grace period
- Require top-level state in note probes and snapshot before reconcile rewrites
- Preserve task symlinks on writes and validate states in edit (#86)
- Retry concurrent WAL switch on missing index startup (#84)
- Bound server request timeouts and half-open connections
- Rotate standalone project epochs on database open
- Align repeated-line merges and debounce external-edit retries (#90)
- Limit duplicate-key cache recovery to constraint violations (#91)
- Tighten CLI prompts, output escaping, assignments, and offline cache warnings (#93)
- Warn on weak server config and clean up build and prompt tests (#92)
- Improve source command diagnostics and credential error handling (#94)
- Anchor draft watcher debounce after reads and stabilize retry tests (#97)
- Report uncertain remote writes and refresh renumbering accurately (#98)
- Preserve unreadable known paths and adopt copies atomically (#99)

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
