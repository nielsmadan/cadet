# Storage formats

What each store holds and the invariants Cadet keeps when writing to it. Configuration files
(`config.toml`, `project.toml`) are in [configuration.md](configuration.md).

## Contents

- [Markdown backend](#markdown-backend)
- [Markdown read and write contract](#markdown-read-and-write-contract)
- [Git safety net](#git-safety-net)
- [Local-db backend](#local-db-backend)
- [Remote backend](#remote-backend)
- [Index](#index)

## Markdown backend

`crates/backend-markdown`. A project is a folder holding `project.toml` and one Markdown file
per task with YAML frontmatter. The folder may also hold ordinary notes.

### Which files are tasks

The scan walks the folder recursively, skips any entry whose name starts with `.`, and looks
only at `.md` files. A file is a task when its first line is `---` and its frontmatter has a
top-level `state` key (`probe`, `crates/backend-markdown/src/probe.rs`), including a `state`
with a block value. A nested `state:` under another key does not make a note a task. Every other
file is an ordinary note and is ignored. A task-shaped file without a valid `uid` is an adoption
candidate ([reconcile.md](reconcile.md#identity-resolution)).

`project.toml` accepts optional `[tasks]` `include` and `exclude` glob lists relative to the
project folder (`TaskPathFilter` in `crates/core/src/pathfilter.rs`). Omitting `include` (or
leaving it empty) matches all `.md` files; exclusions always take precedence over inclusions.
Filtered files are skipped during discovery, stay byte-identical on disk, are never adopted or
treated as deletions, and reappear with their original `uid` and `key` when the filter is removed.
Symbolic links whose real target lies inside the project folder must satisfy the filter at both
the visible link path and the in-root target path, while links to files or folders outside the
project folder are matched by their visible path. Excluded subdirectories are pruned before
reading so unreadable directories, placeholders, or broken links inside them do not fail or taint
scans. Local and remote undo refuse operations that would modify or remove an excluded file while
preserving history. The legacy `[tasks] match` key is accepted and ignored for compatibility with
existing configurations.

Links to files and folders are followed, also to places outside the project folder. Each real file
and folder is visited once, so a link to a task that is already in the project adds nothing, and a
folder that links to itself is no problem. A file is listed under its real path in the project if it
has one, otherwise under the first link in path order that leads to it. Pipes, sockets and devices
are ignored.

### Task file

```markdown
---
uid: 01M90KBZMR7BQJ8VNA7CVJ7KPB
key: DEMO-1
title: "Fix the login redirect"
state: doing
created: 2026-12-04T13:19:47.352493Z
updated: 2026-12-04T13:19:47.886119Z
due: 2026-12-05
priority: high
tags: ["bug"]
depends_on: ["01M90KBZMR7BQJ8VNA7CVJ7KPC"]
---

Users land on a blank page
```

| Key | Meaning |
|---|---|
| `uid` | ULID; the task's permanent identity |
| `key` | `PREFIX-N` display key; can be renumbered |
| `title` | Written double-quoted with YAML escapes |
| `state` | A state from the project's workflow; quoted when needed to preserve its spelling |
| `created`, `updated` | RFC 3339 UTC timestamps |
| `due` | Optional calendar date; read and written as described in the [contract](#read) |
| `priority` | A value from the project's `[priorities]` (defaults to `high`, `normal`, `low`, matched ignoring case); any undeclared value reads as the project's default |
| `tags` | Inline list of quoted strings; block lists and bare comma lists are read too; the key is removed when there are no tags |
| `depends_on` | List of permanent prerequisite links (ULIDs, `source:<source>/<uid>`, or `remote:<project>/<uid>`); absent means empty |
| `parent` | Optional ULID of this task's parent; absent means none; non-ULID values (such as note links, text, or numbers) are left untouched as user data |
| `renumbered_from` | The key this task held before a collision renumbered it |
| `possible_duplicate_of` | The `uid` this file was copied from, set when a copy got its own identity |
| any declared field | Custom fields from `project.toml`, coerced to their declared type on read |

The body is everything after the closing fence, kept verbatim.

### Writing files

- `Backend::put` compares the task with what the file reads as and splices only the frontmatter
  keys whose value differs (`edits` in `crates/backend-markdown/src/backend.rs`, `splice` in
  `crates/backend-markdown/src/frontmatter.rs`). It appends a missing key at the end of the block
  and removes one whose value is now empty. A changed key loses its whole old value, including
  list items that stand unindented under it.
- A change to an existing file resolves symbolic links to the target file, writes to a unique hidden
  sibling temporary file (`.cadet-<pid>-<id>.tmp`) in the target's directory, flushes it, restores
  the target's file mode, checks once more right before the rename that the path still leads to the
  same target with the bytes read earlier (refusing with a revision mismatch on a difference), and
  renames it into place. Symbolic links stay intact; a narrow residual race remains between that
  final read and the rename.
- A new task is written at the top of the project folder as `<slug>.md`: the title lowercased,
  ASCII letters and digits only, words joined by `-`, at most 40 characters, `untitled` if
  nothing is left. If that name is taken, the file is `<slug>-<KEY>.md`, then
  `<slug>-<KEY>-2.md` and so on. The file system creates the file only if the name is free, so an
  existing file is never replaced, whether it is a task or a note, differs only in case, or
  appeared a moment before. If `[tasks]` `include`/`exclude` filters out that filename, creation is
  refused without writing a file.
- A file is never renamed after it is created, even when its title changes, so links to it keep
  working. Moving or renaming a file by hand is fine: the `uid` identifies the task.
- Adoption adds only `uid`, `key`, `created` (an existing value is kept), `updated`, and (for a copy) `possible_duplicate_of` in one atomic write.

### Transferred keys

When a task is transferred out of a Markdown project, Cadet writes a forwarding record to
`transferred/<KEY>.toml` beside `project.toml` (written atomically via a hidden `.tmp` file and
renamed into place). Markdown-to-Markdown transfers preserve the source file's raw frontmatter
(including unmanaged keys, nested maps, comments, and undeclared priorities) by splicing only the
fields the move changes (`key`, `updated`, a mapped `state` or `priority`, and any dropped declared fields) into
a temporary file before linking it into place without overwriting existing files (falling back to
`create_new` + write + `sync_all` when the filesystem does not support hard links). Before any
intent is written, Cadet refuses duplicate or quoted built-in keys and verifies the spliced
Markdown in memory against the planned task; moving from Markdown to `local-db` or to a remote
project additionally requires every frontmatter entry to use a single-line scalar, one-line list, or
single-line-item block list with each key once and parseable timestamps/dependencies (non-built-in
fields may be dropped with `--drop-fields`; unreadable built-in keys are refused until rewritten).
When a task is transferred into a configured server project, the server records the write as a
`cadet-transfer` safety-net commit so `cadet undo` there cannot silently remove the moved task.
Because `transferred/` is a non-hidden directory and holds one `.toml` file
per key, sync tools replicate it cleanly, concurrent moves on two machines merge without conflict,
and older Cadet versions ignore `.toml` files during Markdown scans. Each file stores `key`,
`uid`, `to_project`, `to_key`, and `transferred_at`. Reconcile floors the project's `high_water`
mark at the highest transferred key number, so transferred keys are never reused even if `index.db`
is deleted. A sub-task added in another project while its parent is being transferred to another
machine can end up split from its parent.

### High-water mark

Markdown projects keep the highest issued task key number in `high-water.toml` beside
`project.toml` (`high_water = <N>`). Like `transferred/`, it is a non-hidden TOML file so sync
tools replicate it cleanly, older Cadet builds and Markdown scans ignore it, and `cadet undo`
never reverts it. Cadet never creates it for an empty project with no issued keys (`0`) and never
rewrites it when the stored value is already at least the current mark.

- Key reservations (`cadet add`, `cadet transfer` target allocation, and server key reservations)
  take a bounded exclusive lock on the project folder on Unix (5-second wait, returning
  `ProjectBusy` if still held; process-local fallback elsewhere), read `high-water.toml`,
  atomically replace it via a hidden sibling temporary file (`.cadet-<pid>-<id>.tmp`, the same name
  task writes use) with the next monotonic number, and record
  the mark before writing any task file.
- Explicit deletions (`cadet rm`), `cadet doctor accept-missing`, transfers, adoptions, and
  renumberings persist the high-water mark so deleting the highest-numbered task and rebuilding
  `index.db` never reuses its key number. Adoptions acquire the folder lock before reading the note
  so an intervening edit or adoption from another home is preserved rather than overwritten, and
  hold without writing if `project.toml` changed prefix while waiting.
- Reconciliation reads `high-water.toml` to floor `index.db` and backfills it when the index or
  project holds a higher number (such as an existing index mark, an imported task, or a restored
  older backup). On a read-only folder, reads still succeed (warning if an index mark above the
  live files could not be persisted).
- Only `NotFound` means `high-water.toml` is absent. A symlink, directory, unreadable file, or
  malformed TOML (such as conflict markers) stops the operation and names the path rather than
  falling back to `0`.

### Reading quirks

- A missing `created` reads as the Unix epoch, and an unparseable `key` as `?-0`.
- If a frontmatter key appears twice, the last occurrence wins.
- Scalar values are trimmed and empty list items dropped, so a padded title or an empty tag
  does not round-trip. The CLI trims titles and tags and refuses an empty tag, so this only
  bites direct `Backend::put` callers; local-db keeps both
  ([limitations.md](limitations.md#backend-parity)).
- A blank `due:` reads as no due date.
- An optional declared field (other than `owner`) whose bare unquoted YAML value is empty, `null`
  (any ASCII case), or `~` reads as absent while leaving the line in the file until that field is
  edited. Quoted values (`"null"`, `"~"`, `""`, `"True"`, `"fix #12"`) are never treated as null,
  empty, or commented. `owner` keeps its stricter rule: an empty, null, or non-scalar `owner` (with
  or without a trailing YAML comment) stays unsafe for ownership checks.
- Trailing YAML comments (`# ...` preceded by whitespace outside quotes) are ignored only on `int`,
  `float`, `bool`, `date`, `datetime`, and `enum` fields. For `enum`, the whole value is checked
  against the declared variants first so an allowed value containing ` #` still matches. `string`,
  `text`, and `list<string>` items (including block-list items such as `- fix #12`) keep `#` text
  intact. Boolean fields accept YAML's `true`/`True`/`TRUE` and `false`/`False`/`FALSE` spellings,
  and any unparseable boolean or non-finite float (`nan`, `NaN`, `inf`) stays text through the
  shared `coerce_scalar_field` / `coerce_stored_field` reader.

## Markdown read and write contract

`AGENTS.md` requires this section to stay true in full. Change it with the backend.

### Read

- Reading a Markdown task never changes the file's bytes.
- Cadet reads a `due` scalar that names a calendar date as that date's canonical spelling in
  the task model (`canonical_due_date`, `crates/core/src/due.rs`). That covers the extended,
  basic, and expanded-year ISO 8601 calendar-date spellings (`2026-08-10`, `20260810`,
  `+002026-08-10`), unpadded forms such as `2026-8-10`, and the time-bearing and zoned
  spellings `jiff::civil::Date` parses: `2026-08-10T14:30`, `2026-08-10 14:30`,
  `2026-08-10[America/New_York]`, and `2026-08-10T00:00:00+02:00`.
- A trailing `Z` is the exception: `jiff::civil::Date` rejects a Zulu offset where it accepts
  the numeric `+02:00`, so `2026-08-10T00:00:00Z` is not read as a date at all. That is the
  exact shape of Cadet's own `created:` and `updated:` lines, so copying one of those into
  `due:` is the realistic way to hit it, and the value falls through to raw text with no error
  and no date ordering.
- Cadet's model is date-granular, so a time or zone in the file is not part of the task and
  does not survive into a `--due-before` comparison; the file keeps those bytes under the same
  rule as any other preserved `due`.
- The canonical spelling is `YYYY-MM-DD` for an ordinary year, but a negative expanded year is
  its own canonical form, so `cadet set P-1 due=-002026-08-10` writes `-002026-08-10` and keeps
  its sign and width.
- The write path only requires a `due` to be its own canonical form, not to be fixed-width, so
  expanded-year values sort by ASCII against each other rather than by calendar date.

### Write

- A later write that does not itself set `due` keeps the author's original value text,
  including quotes, while that text still names the task's date (`PutOptions` in
  `crates/core/src/backend.rs`).
- A write that explicitly sets `due` writes the canonical form, even when the calendar date it
  names is the one already in the file.
- A write changes only the fields it is about, and `updated`. Every other key keeps its exact
  bytes: quoting, spacing, a comment on the line, a folded or literal block. That holds for a value
  Cadet cannot read too, such as `priority: urgent` (when undeclared), `created: 2026-12-01` or a text field written as
  a `|` block. Cadet shows its default for it (the project's default priority, the Unix epoch) until someone sets it.
- A field that a command names is always written, even if the value on file already reads the same:
  `cadet set P-1 priority=normal` replaces an undeclared `priority: urgent` (or a different-case spelling), and `cadet set P-1 tags=` removes tags
  Cadet cannot read (`PutOptions::set`).
- Cadet edits only the lines of the frontmatter keys it owns and of declared fields. It
  preserves comments, field ordering, unknown and nested fields, line endings and the Markdown
  body. It never parses a complete task into a generic YAML value and reserializes the file.
- An undeclared frontmatter key is never read into the task, so Cadet can never delete it. A
  declared field whose on-disk shape does not match its type — or an optional empty/null field,
  YAML boolean spelling, trailing comment, or invalid value that a write does not change — is
  preserved byte-for-byte the same way until someone edits that field.
- A value that a write does change is written in Cadet's own spelling: `title` double-quoted, lists
  inline, and `state` quoted when its spelling would otherwise be changed by reading it back.
- Adoption and renumbering follow the same rules: they change the identity keys they are about and
  leave every other value as it is.
- `cadet project prefix rename` splices only the `key:` line of each migrated Markdown task file
  (keeping `updated`, comments, unknown keys, body, and filename intact) and updates `[project]
  prefix` and `prefix_aliases` in `project.toml`. On `local-db`, all matching task keys update in
  a single SQLite transaction before `project.toml` is replaced.
- Prerequisites are stored by stable identity: bare ULIDs for tasks on the same machine or server,
  `source:<source>/<uid>` for a local task depending on a configured source, and
  `remote:<project>/<uid>` for a local task depending on a standalone remote project. A relation
  edit splices the `depends_on` field, removing the key when its last entry is removed. Unrelated
  edits preserve the original prerequisite field, including malformed text. A malformed field remains
  visible as an invalid wait until it is repaired.
- Parent links are stored as a single ULID under `parent:`. A non-ULID `parent:` value
  (such as a wiki-link, text, number, list, or nested map) is treated as user data,
  preserved byte-for-byte on every edit, and never treated as a task parent (`cadet parent set`
  refuses to overwrite it until it is edited or removed). Setting or removing a valid parent
  splices only `parent:`, removing the key when cleared.
- Reconciliation never rewrites a file merely because formatting differs.
- Filenames are cosmetic and may change independently of identity. The immutable `uid` is
  authoritative; the human-facing key may be renumbered after deterministic collision
  resolution ([reconcile.md](reconcile.md#key-collisions-and-renumbering)).

## Upgrading a custom `depends_on` field

Cadet reserves `depends_on` for prerequisites. A project with this previously declared custom
field must rename it before it can be opened by the new version. Back up the project and
rehearse a rename on a copy: pick an unused custom field name, rename the declaration in
`project.toml` and preserve the existing field values under the new name. In Markdown rename
the frontmatter key in the task files. In local-db rename the corresponding `name` in the
canonical database's `task_fields` rows in a transaction. Keep the existing type and values.
Rebuild the disposable index on the copy, verify the renamed field values and only then
upgrade the project. Cadet reports the conflicting declaration and leaves the task data in place.

## Upgrading a custom `parent` field

Cadet reserves `parent` for sub-task links. A project that previously declared `[[fields]] name = "parent"`
must rename that custom field before opening with the new version. Follow the same rehearsal
process as for `depends_on`: pick an unused custom field name, rename the declaration in
`project.toml`, rename the frontmatter key in Markdown task files (or `task_fields.name` in a
`local-db` transaction), rebuild the disposable index on a copy, verify the values, and then
switch. Existing Markdown files with an undeclared non-ULID `parent:` line (such as a note link)
do not conflict and stay untouched.

## Git safety net

`crates/app/src/git.rs`. Markdown projects only; local-db projects have none.

- For every project in a shared Cadet home (Markdown, `local-db`, and `remote`), task commands
  take a per-project file lock under `<cadet home>/locks/` before reconciliation and hold it
  through the write (and Git commit for Markdown); read commands release the project lock before
  formatting output. For Markdown projects, `ls`, `show`, and `tree` first take a shared lock
  (`LOCK_SH`) with a read-only index connection (`PRAGMA query_only = ON`) so clean concurrent
  reads overlap without waiting; whenever reconciliation needs to write (direct edits, adoption,
  renumbering, config changes, partial scans, or index recovery), the command drops the shared
  lock, takes the exclusive lock within the same ten-second total deadline, and re-opens and
  recomputes from scratch. When another command holds an incompatible lock (or waiters are
  already queued), Cadet
  reports the wait on stderr, enters a per-lock FIFO queue under `<cadet home>/locks/<name>.queue/`
  where each waiter holds an OS lock on its own ticket file (`-r` for shared readers so they
  stand behind any waiting writer and contiguous queued readers wake together), and gives up after
  ten seconds.
  A dead waiter's lock is released by the OS and its ticket is removed by the next waiter; a
  stopped or stalled head waiter is passed after the main lock is found free twice at least
  500 ms apart with the same head. Only that ticket is removed, so the waiters behind it keep
  their order and each stopped waiter costs up to about a second once; one that resumes queues
  again at the end. If the queue directory cannot
  be written, Cadet falls back to polling the lock file directly; if the system clock is set
  back, ticket order by name is momentarily out of order while mutual exclusion still holds.
  Concurrent adds each return the key of their own task. Interactive add prompts and
  `--body-file` and `--append-body-file` reads (including `-` from standard input) finish before locking, and
  `cadet edit` releases the lock while the editor runs.
- `cadet edit` without a file option, and "Open in External Editor" in `cadet-desktop`, open a copy of the task's file, `<cadet home>/edits/<uid>-<id>/<file name>`, readable
  only by its owner, with `.original` beside it holding the merge base. When `cadet edit` exits, or
  when `cadet-desktop` sees a saved, non-empty change in the copy, Cadet takes the lock and merges
  the copy into the file as it is by then: per frontmatter key, and per changed stretch of the
  body. A change made by another command or program meanwhile is kept, whether to a field or to the
  text. If both changed the same key or the same lines, the merged text is no longer the same task
  (including removing `state` or setting a newly undeclared, empty, non-scalar, or ambiguous
  `state`; a task already in an undeclared state can still be edited), the file changed externally
  before the rename, or the task is gone, nothing is written, the error names the copy, and the copy stays.
- In `cadet-desktop`, each successful merge updates `.original` after the task is saved so the next
  save merges against what was last taken from the copy, while keeping the copy on disk for further
  edits and watching it for as long as the app runs (including after closing the window without
  quitting). Opening the same task again reuses the existing copy only when the copy still matches
  `.original` and the task's file still has that text; otherwise it opens and watches a fresh copy.
  Pending changes in watched copies are merged before quitting when possible, and unmerged copies
  left in `<cadet home>/edits/` are named at every start and when opening the task again without
  auto-merging. Because the copy lives outside the project folder, an editor that only opens files
  inside its own folder (such as a vault-based notes app) will not find it.
- `cadet edit <KEY> --body-file <path>` (with `-` for standard input, up to 1 MiB) reads the
  text before taking the lock and replaces only the description on the revision read under the
  lock, leaving fields, tags, dates, unknown frontmatter keys, and comments as they are. A leading
  `\n` is added only when the text does not already start with `\n` or `\r\n`, and `cadet show
  --json` includes that leading line break, so writing `show --json`'s `body` back with
  `--body-file` is idempotent. An unconditional replacement can overwrite someone else's changes
  since your read, so use `--append-body-file` for notes or guard the replacement with
  `--if-revision <revision>` and the top-level `revision` from `cadet show <KEY> --json`.
  A stale revision refuses the write. The revision is
  Cadet's existing revision of the task. It includes the state and fields, normalizes CRLF to LF,
  and trims trailing whitespace from each line for the comparison.
- `cadet edit <KEY> --append-body-file <path>` appends a nonblank note to the description read
  under the lock. It joins the old text and the note with one empty line. An empty description
  gets the note as its body. The note can come from standard input with `-` and must fit within
  the same 1 MiB input limit.
- The copy is removed once it is saved. One that comes back unchanged stays, with its path in a note,
  because an editor may return while its window is open. Text saved to it later does not reach the
  task, but the next edit of the task names the copy. A later `cadet edit` removes copies that are
  unchanged for a week.
- If the task's file is a symbolic link, Markdown writes resolve the link and replace the file it
  leads to while keeping the link intact. Because the Git safety net never follows links out of the
  project folder, explicit writes warn and block plain `cadet undo` at that point unless forced,
  while adoptions and renumberings warn that the target edit was not recorded and stay outside the
  undo sequence.
- `cadet project add` and `cadet project rm` take the same lock. After getting it, every command
  checks that the project still points at the same place, and stops without writing if another
  command moved or removed it. Text typed in `cadet edit` then stays in its copy.
- Changes to `config.toml` are made one at a time, on a freshly read copy.
- Each project gets a repository at `<cadet home>/repos/<project id>.git`: an external Git
  directory whose work tree is the project folder, so the folder itself never contains `.git`.
- The repository's `cadet-source` file names the folder it belongs to: its path with links
  resolved, its inode number and its creation time. Cadet uses the repository only for that
  folder, so a new folder at the same path, or one restored from a backup, starts its own history
  and the earlier one is kept. On a filesystem that reports no creation time, or reports it as
  1 January 1970 as macOS does when it is missing, changes are saved but not recorded, with a
  warning, and undo is refused. An existing repository only gets the note described under
  [Changes that were not recorded](#changes-that-were-not-recorded).
- A command resolves the project path once, when it reads the registry. The configuration, the task
  files, the index, the work tree and the history all come from that one folder, even if a link in
  the path moves while the command runs. The next command follows the link to its new folder.
- Undo opens the folder, checks that it is the right one, and makes every change through that open
  folder, including putting files back after a failure. If the folder is moved or replaced
  meanwhile, the changes stay in the original one. Cadet then warns and clears the project's cached
  tasks, so that the next command reads them again.
- Once undo has restored the files and moved the history, it succeeds and prints `reverted` on
  stdout, and the change it took back on stderr. If the
  task list cannot be refreshed after that, it only warns, because running `cadet undo` again would
  undo the command before it too. An undo that fails prints an error and exits with a failure.
- Undo needs macOS, Linux or another Unix system. Elsewhere it is refused.
- Cadet checks that the path still leads to that folder before each commit and undo, again just
  before it adds the commit to the history, and again before undo changes the first file. It
  refuses if the path now leads elsewhere. A project pointed at another folder gets its own
  repository under `<cadet home>/repos/by-source/`, and returning to the first folder picks up its
  history again.
- A repository with commits but no `cadet-source` was made by an earlier version. Cadet cannot
  tell which folder its commits came from, so it leaves the repository as it is and starts a new
  one. This happens once per project: `cadet undo` cannot go back past that upgrade, and says
  where the earlier history is kept.
- The repository's `info/exclude` is seeded with `.obsidian/`, `.trash/`, `.DS_Store`, `*.swp`
  and `*~` when it is created. Its `info/attributes` turns off line-ending and other conversions.
- After a command writes, Cadet commits exactly the files it wrote (author `cadet`), never
  `add --all`, so the user's other notes never enter the history. `cadet edit` commits the file
  after the editor exits. `cadet project prefix rename` records `project.toml` alongside the
  migrated task files in one commit so `cadet undo` can revert both together.
- A command on several tasks that fails partway commits what it did, so `cadet undo` reverts exactly
  that. Its error names the tasks it changed and those it did not.
- `cadet rm` deletes a file only while it holds the index for writing, and `cadet add` records the
  key number before it creates the file. When the index stays locked, both fail with the files
  unchanged. If the index fails after the file was deleted, the command warns and succeeds, and the
  next one brings the index up to date.
- Before a command changes or deletes a task, Cadet commits the file as it is, as `snapshot before
  write`, unless the repository already holds that content. So the first change to a note Cadet
  has never recorded can be undone. If that snapshot fails, the write is left out of the history,
  with a warning.
- Adopting a note and renumbering a key can happen in any command, `cadet ls` included. Before
  rewriting those files, Cadet commits their exact bytes as `snapshot before reconcile` (unless the
  repository already holds them), and after rewriting commits the result as `snapshot after
  reconcile`, warning if either snapshot fails. `cadet undo` steps over both snapshots. This covers
  regular task files in the project folder; a task file that is a symbolic link (or inside a linked
  folder) cannot have its target's bytes recorded in the safety repository, so Cadet warns that
  neither the pre-rewrite text nor what was written could be recorded and leaves `cadet undo`
  pointing at the earlier change. To
  recover the exact original bytes of a regular file from the project's safety repository under
  `<cadet home>/repos/` (typically `<cadet home>/repos/<project>.git`, or under `by-source/` when a
  folder was replaced): find the `snapshot before reconcile` commit (or the parent of `snapshot
  after reconcile`) with `git --git-dir=<repo> log --oneline -- <file>`, then extract it with
  `git --git-dir=<repo> show <commit>:<file>`.
- A task is recorded wherever it lies in the project folder: also in a Git repository nested in it,
  and when a `.gitignore` or an exclude list covers it. Its text is then in the safety net although
  the project's own repository leaves it out. Cadet never reads or changes that repository or its
  index, also when one of its hooks runs `cadet`: the variables with which a hook points Git at a
  repository do not reach the safety net.
- Each commit is staged separately from the repository's own index, so a commit that fails leaves
  nothing behind for the next one, and anything staged there by hand stays as it was, even for a
  file Cadet changes. Snapshots, command IDs, and transfer markers (`cadet-transfer`) are marked
  in commit headers, never in the message, which can hold task titles.
- A `cadet-transfer` commit records a cross-project transfer (either tasks written into the target
  or removed from the source, naming the tasks of the group in the commit message). `cadet undo`
  refuses to revert a transfer commit — even with `--force` — naming the reverse `cadet transfer`
  command for local transfers (or telling you to remove/move the task manually for remote
  transfers), so undoing one side can never recreate a duplicate task. In `cadet-desktop`, `Cmd+Z`
  is disabled while a transfer commit is the latest change (and refuses with the same message if
  invoked from stale state). Later normal edits made after the transfer remain undoable.
- `cadet undo` first shows the last commit that is not a snapshot: its id, time, message and task
  keys. At a terminal it asks before it acts, without holding the project lock. Without a terminal
  it changes nothing, names the id and exits with 1. `cadet undo --op <id>` acts without asking,
  and only if that is still the last change. The history covers everyone who writes to the project
  on this machine, so the last change may be another person's or agent's.
- Undo then restores the files of that commit byte for byte and moves the history back to just
  before it. Other files stay as they are. It refuses, and changes nothing, in three cases:
  - the last change was not recorded ([below](#changes-that-were-not-recorded));
  - a file it would restore was changed, moved or removed since;
  - a task would return to a state or priority that `project.toml` no longer lists, as after
    `cadet project state rename` or `cadet project priority rename`/`rm`. Neither `[workflow]` nor
    `[priorities]` is part of the history.
- `--force` goes ahead in these cases. The message names the command to run, with the id. It does not
  replace the question or `--op`. Newer text in the files it restores is committed first and stays
  reachable in the repository's reflog.
- A command sent to `cadet-server` writes one commit per task. Local undo reverts neighbouring commits of
  one command together; a write by anyone else in between, or a hand edit to a file that the command
  writes twice, splits the command into separate undo steps. Attributed writes from configured
  identities also record `cadet-actor` and `cadet-actor-kind` commit headers (and `(actor, command)`
  pending marks). Remote Markdown undo applies a forward compensating commit (`cadet-undoes`,
  `cadet-undo-actor`, `cadet-undo-op`, `cadet-undo-preview`) preserving unrelated commits from other
  actors; local `cadet undo` refuses compensating remote-undo commits even with `--force`, while
  later local writes remain undoable normally.
- Before changing anything, undo checks every file it will touch and the folders above them. It
  refuses if a file Cadet does not track, a folder or a link is in the way, or if a folder cannot
  be written to. It also reads back everything it will write. If a write still fails, it puts the
  files back; if that fails too, it says so and names the commit that holds their contents.
- The first commit of a history cannot be undone. A command that made it is refused as a whole.
- A failed commit (no `git`, a broken repository) is a warning; the task write still stands.
- The safety net is a recovery aid, not the canonical task store, and never justifies rewriting
  unrelated files.

### Changes that were not recorded

A change can reach the task files but not the history: the command was killed in between, Git
failed, the task's file is a symbolic link, or a sync program added a copy with the same `uid` while
the command ran and the copy was written instead. Undo must not then take back the older change before
it. So before a command changes the first task file, it writes a note to `cadet-pending` in the
repository (`crates/app/src/pending.rs`), and removes it after the commit. The note holds the
command's message, the last commit, and a hash of each file.

- Every write and undo holds the project lock, so a note that a command finds there was left by one
  that ended early, never by one that is still running. If the files it names are as they were, or
  its commit is in the history, the command drops it. Otherwise the change counts as not recorded.
  An `add` that was killed always counts as not recorded, because its file has no known name.
- A change that was not recorded stops undo only at its place in the history. Later changes are
  undone as usual. `cadet undo --force` steps over it, takes back the change before it and forgets the
  note. The change that was not recorded stays in the files.
- When a commit fails, the warning says that undo cannot take the change back. `cadet-server` logs
  it and tells the client ([server.md](server.md#http-api)).
- If the repository cannot be written to, the note goes to `<cadet home>/unrecorded/`.
- Cadet versions from before these notes ignore them. What they record meanwhile is undone as usual.

## Local-db backend

`crates/backend-local-db`. Canonical project configuration and tasks in SQLite, for fast
scratch projects and as the cursor/delta model future remote backends will follow. This
database is the project's data, not a second copy of the [index](#index).

The project's registry `path` is the `.db` file; its config is the sibling `.toml`
(`scratch.db` pairs with `scratch.toml`). `cadet project add --backend local-db` defaults the
path to `<cadet home>/projects/<id>.db`.

- A command chooses the database and its `.toml` together, when it reads the registry: it resolves
  the directory in the configured path once and takes both from there. A link in the path that moves
  while the command runs changes neither. If the `.db` name is itself a link, the database is the
  file it leads to, and the `.toml` is still the one next to the link. The directory is opened
  first, and links are followed one step at a time from there, so both come from the same directory.
- On a filesystem that ignores case, `Work.db` and `work.db` are one database. Where case matters
  they are two, and the configured spelling decides.
- A command that waited for the project lock stops if either of them is now somewhere else. If the
  database file has become a link by the time it is opened, it is refused and nothing is written.
- The command also remembers which directories these are. The `.toml` is read through the open
  directory, and both directories are checked when the database is opened and again before each
  change is saved. If another directory has taken the path of either one, the command stops and
  saves nothing. Editing or replacing the `.toml` inside its directory is fine: the next command
  uses the new settings. This check needs a Unix system.
- On Unix, Cadet checks the database file's identity at the start and end of a scan and before
  committing a write. If the file was replaced, the next command opens the replacement.
- Tables (`crates/backend-local-db/src/schema.rs`): `tasks`, `task_tags`, `task_fields`, `task_dependencies`,
  `task_parents`, `transfers` (forwarded keys keyed by `(key_prefix, key_num)`), `deleted` (tombstones) and `meta`
  (`change_seq`, `prune_floor`, `store_id`, `stand_in`, `high_water`). Existing databases gain empty
  `transfers` and `task_parents` tables on write open; read-only opens of older databases without them treat them as
  empty, and older Cadet builds ignore the extra tables and `high_water`.
- `meta.high_water` stores the project's highest issued task key number monotonically inside the
  same SQLite database without adding sidecar files or changing the schema. Key reservations
  (`cadet add`, `cadet transfer` target allocation, and server key reservations) advance it inside
  a write transaction, and deletes, transfers, renumberings, and reconciliation keep it up to date
  so deleting the highest-numbered task and rebuilding `index.db` never reuses its key. Empty
  projects leave it absent until a key is issued, steady-state reads do not write to the database,
  and a corrupt `high_water` value stops the operation and names the database rather than falling
  back to `0`.
- `store_id` identifies the database, so a different one at the same path is noticed even when it
  is empty. A missing or empty database file (no schema, or a `stand_in` without a `store_id`)
  is refused by every command and by the desktop app with an error naming its path; only creating or
  re-adding a project (`cadet project add`) creates the database file.
  `cadet-server` answers `503` when the database file is missing or empty.
- Cadet checks SQLite ownership before switching the journal mode or migrating the schema.
  It refuses foreign databases and names the project database in SQLite errors.
- Complete snapshots from `local-db` are authoritative: restoring a backup replaces the local index
  immediately without Markdown's large-drop guard or 60-second grace period, while keeping the
  index's `high_water` mark so previously issued key numbers are not reused.
- **Backing up and restoring a `local-db` database:**
  - Back up with SQLite's own backup (`sqlite3 <path> ".backup <backup>"` or
    `sqlite3 <path> "VACUUM INTO '<backup>'"`). Copying the `.db` file alone misses writes still in
    `<path>-wal`.
  - Make sure no Cadet command, desktop app, or server is running on `<path>` while it is replaced.
    Remove any leftover `<path>-wal` and `<path>-shm` files first, then copy the backup to
    `<path>` as the last step; otherwise SQLite replays the old WAL onto the restored database and
    damages it.
  - The next read reconciles the restored file automatically, including a backup with the same
    change number on a different history. Keep `index.db` when restoring an older backup so Cadet
    also remembers numbers handed out after that backup was taken and carries them forward into
    the restored database's `meta.high_water`.
- `task_dependencies` stores ordered UID links alongside tasks. Existing databases gain an
  empty relation table when opened, and existing records have no prerequisites. The task
  revision includes nonempty prerequisite lists.
- `task_parents` stores `(uid PRIMARY KEY, parent_uid)` alongside tasks (without a foreign key to
  `tasks` so cross-project parents work). Existing databases gain an empty `task_parents` table on
  write open; read-only opens of older databases treat it as empty. Older Cadet builds ignore
  `task_parents`, so opening or editing a `local-db` file with an older build keeps every parent
  link intact (only deleting a task from an older build would leave a harmless orphan row that is
  ignored once the task is gone). The task revision includes `parent` only when present, so tasks
  without a parent keep the exact same revision as before.
- `task_priorities` stores custom priority names `(uid, priority_name, legacy_priority)` alongside
  `tasks.priority`. `tasks.priority` stays an integer (`0`/`1`/`2`, the nearest of `high`/`normal`/`low`
  by rank relative to the project's default), so existing databases open without rewriting rows and
  older Cadet builds can still open, list, and edit the same database. When an older build changes
  `tasks.priority` directly, `legacy_priority` no longer matches `tasks.priority` and the integer
  value wins on the next read. A standalone server refreshes the stored `tasks.priority` and
  `task_priorities.legacy_priority` values immediately when `[priorities]` changes; in `local-db`
  (where `[priorities]` lives in the sibling `.toml`), existing rows keep their prior legacy integer
  for older builds until rewritten while current builds read the stored name and compute rank from
  the live config. Undeclared stored values read as the project's default and remain untouched in
  the database until priority is explicitly set.
- Every write runs in one transaction and stamps the row with the next value of a monotonic
  `change_seq`; a delete leaves a tombstone so a later delta can remove the indexed task.
- Reconciliation compares the change number and a digest of task metadata, relations and transfers with
  the cursor stored in the home's index. A match reuses the index. A mismatch reads a complete
  snapshot in the same SQLite transaction. Older builds treat the digest cursor as unparseable
  and read a complete snapshot.
- The numeric `scan(cursor)` API returns everything with a higher sequence. It reads a complete
  snapshot for a missing, unparseable or out-of-range cursor. Serving a numeric delta prunes its
  acknowledged tombstones. A fresh reconciliation snapshot prunes tombstones through its change
  number. Both update `prune_floor` so numeric consumers with an older cursor get a complete snapshot.
- Applying every delta after a cursor must reconstruct the same state as a fresh complete
  snapshot. That equivalence is the backend's central conformance property
  (`assert_deltas_reconstruct_the_snapshot`, `crates/core/src/conformance.rs`).
- `put` ignores `PutOptions`: rows hold no author-written text to preserve.
- Only declared fields are reported; stored values of a field the config no longer declares are
  kept, not deleted.
- `Observed.path` holds the uid, since there are no files. This is a known abstraction wart:
  treat it as an opaque locator until the contract is renamed. This backend supports file-based
  description edits and their revision conditions as on Markdown. `adopt`, `edit` with an editor,
  and `undo` report that the backend does not support them.

## Remote backend

`crates/backend-remote` talking to `cadet-server` (`crates/server`). See [server.md](server.md)
for server configuration, deployment, HTTP API, and backup/restore.

- Canonical task data and `project.toml` live on the server's machine: in the projects configured
  there, or in a standalone WAL-mode SQLite database ([server.md](server.md#what-it-serves)).
- `RemoteBackend` uses synchronous `ureq` 3.x with `rustls` (`ring` crypto provider, bundled
  WebPKI roots) and `max_redirects(0)`, keeping the `cadet` CLI free of an async runtime.
- `has_authoritative_snapshots` returns `true`, so a complete server snapshot replaces the
  local index immediately without Markdown's drop guard or 60-second deletion grace periods.
- `allocate_key_number` calls `POST /v1/projects/{id}/next-key` so concurrent clients receive
  distinct monotonic key numbers.
- `load_project` caches the last `(version, toml, ProjectConfig)` and sends `If-None-Match`
  so unchanged configs return `304 Not Modified`; `save_project_toml` writes through
  `PUT /v1/projects/{id}/config` with optional compare-and-swap (`expected_version`), while
  `Backend::save_project` calls it without an expected version.
- In a standalone database, delete tombstones are retained for `CADET_TOMBSTONE_RETENTION_SECS`
  (default 30 days) rather than pruned on `scan`. Cursors are `<epoch>:<seq>`; a stale cursor or changed
  epoch triggers a complete snapshot resync.
- `put` sends its operation, whether to rewrite the `due` spelling and the names of the fields the
  command sets (`set`); a standalone server ignores all three. Undeclared custom fields survive writes
  on the server. `adopt` and `edit` with an editor report that the backend does not support them; `undo` works only for Markdown-backed projects on configured servers when authenticated with an individual server identity (and refuses `--force`, legacy shared logins, automated identities, `local-db`, and standalone SQLite servers).
- File-based description edits use the server's existing `expected_revision` check. A conditional
  replacement refuses on any revision conflict. An append retries definite revision conflicts a
  bounded number of times, reading the latest body for each attempt. If Cadet cannot confirm
  whether an append saved, it tells you to check the task with `cadet show` before trying again.
  The resulting task must fit in the [server's request body limit](server.md#configuration).

## Index

`crates/store-sqlite`. One `index.db` in the Cadet home serves every project; each row carries
the project id. All of it is derived from the backends (see
[ADR 0001](decisions/0001-disposable-index.md)), including each project's key high-water mark:
Markdown projects persist theirs in `high-water.toml` beside `project.toml`, `local-db` projects
persist theirs in `meta.high_water`, and standalone servers store theirs in `projects.high_water`.

| Tables | Purpose |
|---|---|
| `entries` | Last known path and revision per uid |
| `pending`, `pending_deletions`, `pending_renumbers` | Grace-period bookkeeping for reconcile |
| `shown_keys` | Key number the list shows for a task whose file still has the old one. Other tasks do not get it |
| `high_water` | Highest key number allocated per project |
| `tasks`, `task_tags`, `task_fields`, `task_dependencies`, `task_parents`, `task_priorities` | Full task cache (`body`, `created`, `updated`, `renumbered_from`, `possible_duplicate_of`, tags, fields, dependencies, parent links, custom priority names) read by `ls`, `tree`, and offline `show`; unique per project and key |
| `cached_hierarchy` | Parent support and scan hints for incomplete counts, stored with the project snapshot or delta. A cursor write invalidates the previous hints so a refresh by an older client leaves them unknown. |
| `project_configs` | Last reconciled `project.toml` per project, used for offline remote `ls`/`show` |
| `cursors` | Last delta cursor per project |
| `sources` | Location and database id the project's rows came from |
| `key_reservations` | Key numbers `cadet-server` handed out that no task uses yet |
| `snapshots` | Hash and sequence number of the last snapshot `cadet-server` sent |
| `source_listings`, `source_projects` | When each configured source last answered, from which URL, and the projects it has listed. A listing from another URL is ignored |
| `source_streams`, `source_stream_records` | For a source with one change stream per account: the provider's records, and the checkpoint they stand for. One transaction writes the records, the rows of every affected project and the checkpoint, and only if no other process has moved the stream on since the request started and the source is still configured. Forgetting a project clears the checkpoint, so the next refresh reads everything once |
| `source_waits` | Until when a provider asked not to be contacted again, one row per account |
| `syncs` | When a remote project's rows last matched its server |

When a project's registry entry points at another backend, path or URL, or a local-db file is
replaced by a different database, the next command clears the project's rows, including cursors,
the cached config, pending changes and key reservations, and reads the new store afresh. The high-water mark stays.
For Markdown, an edit to the same store, or a store that is briefly unavailable, goes through the
normal grace periods, and an index from before `sources` existed is kept. For `local-db`, a missing
or empty database file is refused immediately and a restored database replaces the index
immediately.

`SqliteIndex::clear` (behind `App::clear_index`) wipes a project's task, cache, and reconcile
tables while keeping `high_water`, `sources`, and `snapshots` (as well as the source-level
`source_listings`, `source_projects` and `source_stream*` tables); `SqliteIndex::purge_project` removes every
per-project table including `high_water`, `sources`, `snapshots`, and `project_configs` when
`cadet project rm` forgets a project. Deleting `index.db` is the user-facing rebuild.

`ls` sorts by due date (empty last, compared as text), then priority rank (distance from the
project's default priority, computed from the live `project_configs` entry so priority list changes
never leave stale sort order), then key number;
`App::list_filtered` then groups the rows stably by the workflow's state order, with undeclared
states last. Text order is date order only for canonical fixed-width values
([limitations.md](limitations.md#highest-priority)).
