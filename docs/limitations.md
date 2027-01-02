# Known limitations

These items are current limitations, not implemented behavior.

## Highest priority

- Read-time normalization reaches only the Markdown backend's parseable `due` scalars, so local-db and remote rows and an unparseable `due` are still compared and sorted as raw text, declared `Date` fields are compared as raw text for equality alone, and all three stay canonical only while every write goes through Cadet.
- Duplicate frontmatter keys use the last value and read-time workflow state is not validated against the project configuration.
- A row the key ceiling holds back is absent from `ls` and `ls --json` while the command still exits 0, so a stderr warning is the only notice that the listing is short.
- Reconciliation runs ahead of every command and a held project can never answer from a stored cursor, so for as long as the hold stands each command replays a delta that only grows.
- Holding the high-water mark and the scan cursor across a pass that refuses at the ceiling is the local-database arm's behaviour alone, where a cached row can sit above the mark until the refusal clears and the held cursor is what makes the next pass re-deliver those rows. The Markdown backend has no cursor and raises the mark to the highest key in the snapshot before any refusal is known, so one refused pass leaves that project's mark at the ceiling.
- `cadet doctor` reads stranded tasks from the same cached listing the ceiling holds back, so a held row in an undeclared state is reported as no stranded tasks at all and nothing points at `repair-state`.
- `cadet doctor repair-state`, `cadet project state rm` and `cadet project state rename` refuse outright while any row is held back from the list or the scan is incomplete or rejected, because each rewrites task state or the workflow around an enumeration that would be short. State repair is unavailable until the duplicate keys are resolved by hand, or the unreadable files are readable again.
- The high-water mark only ever rises and lives in the index database and alongside each local project (`high-water.toml` for Markdown, `meta.high_water` for `local-db`), which clearing the cache (`App::clear_index`, which no command calls) deliberately keeps, so once it reaches the ceiling a project is repaired only by editing the project data and removing that mark.
- The renumber floor counts every key number a scan observes, including one under another project's prefix, so a single imported key at the ceiling reports this project's key space as exhausted while its own numbers are still free.

## Markdown scaling and recovery

- NFC path normalization and case-collision handling are incomplete.
- Negative caching for files that are not tasks is not implemented.
- `get`, `put` and `location_of` maintain an in-memory `path_cache` (verified on hit, populated by `scan` and `create`, and seeded from `index.db` during transfers), but on a cold cache miss `path_for` in `crates/backend-markdown/src/backend.rs` still walks and parses the folder.
- Cloud-placeholder detection is macOS-only (`is_placeholder` in `crates/backend-markdown/src/probe.rs`). Elsewhere a placeholder is probed and read like any other file and never marks the snapshot incomplete.
- A task file whose `uid` stops parsing is an adoption candidate in a complete snapshot, so after the grace period its old uid is deleted from the index and adoption stamps a new uid and key with no `renumbered_from` pointing back.
- `cadet undo` starts afresh after an upgrade from a version that did not record a repository's folder, and after a project folder is renamed, replaced or restored from a backup. The earlier history stays under `<cadet home>/repos/`, but only `git` can read it back.
- Adopting a note and renumbering a key cannot be undone with `cadet undo`: undo steps over both reconcile snapshots and shows the change before them. For regular task files in the project folder, the exact bytes from before and after the rewrite are kept in the safety repository and can be recovered with `git` (see `docs/storage.md`); symbolic links and files inside linked folders cannot have their target bytes recorded and warn instead.
- `cadet-desktop` forgets which changes it made when it quits. After a restart, `Cmd+Z` asks before it takes back any of them.
- The Git safety repository does not yet perform the planned 90-day history squash.
- `cadet undo` after `cadet edit`, and `Cmd+Z` after an external editor merge in `cadet-desktop`, restore the file as it was just before the save, and the text of an edit that was refused stays in `<cadet home>/edits/` until someone deletes it.
- A task file that is a symbolic link (or inside a linked folder) stays a link when Cadet writes to it: writes resolve the link and atomically replace the target file, which the Git safety net cannot follow or record. Explicit writes warn and `cadet undo` / `Cmd+Z` refuses at that point unless forced; adoptions and renumberings through links warn that the target edit was not recorded and remain outside the undo sequence.
- Atomic replacement of an existing Markdown task file preserves file permissions, but breaks hard links and does not preserve extended attributes or file creation dates. Before renaming the temporary file over the target, Cadet re-reads the target path and bytes and refuses on a difference, narrowing the window for an intervening external save or deletion; a small residual race remains between that final read and the rename because external editors do not take Cadet's project lock.
- `cadet undo` restores `project.toml` when taking back a `cadet project prefix rename`, but does not restore `project.toml` after `cadet project state rename`/`rm` or `cadet project priority rename`/`rm`, refusing to put tasks back on a state or priority that is gone unless given `--force`. Declare the value again first to undo the move.
- A `cadet add` that was killed counts as not recorded even if it created no file, so `cadet undo` refuses at that point unless given `--force`.
- If a copy of a brand-new task file appears before `cadet add` has recorded it, as from a sync program, the copy can be recorded in its place. `cadet undo` then removes the copy and leaves the task.
- After going back to the previous build, `cadet undo` refuses a change to a file whose name is spelled in decomposed Unicode (NFD). The current build undoes it.
- With `core.autocrlf=true` in the Git configuration, `cadet undo` refuses a change that an older build recorded in a history without `info/attributes`, because the recorded line endings differ from the file.
- If the project folder is replaced by another one while a command writes, the change is noted for the folder the command started with, not for the new one.
- Quarantine and `doctor` cover only part of the planned malformed/conflict states.

## Configuration and commands

- Editing `[project] prefix` by hand in `project.toml` still strands existing tasks on the old prefix until repaired; use `cadet project prefix rename <NEW>` instead, which migrates existing task keys and keeps the old prefix as a lasting alias. Prefix rename runs on local `markdown` and `local-db` stores only (run it on the host machine for remote or source projects).
- Homes that already share a prefix across two projects keep working, and attaching an existing remote project or registering a folder with an existing `project.toml` can bring a shared prefix along (`cadet doctor` reports shared prefixes; use `--project <id>` or `<project>/<key>` to disambiguate).
- On a remote client, `ls --eligible` cannot see prerequisites in projects the server does not serve and keeps those tasks out of the eligible list, while `claim` sends the request to the server so the server decides against all projects there.
- On a standalone server, the check before a deletion covers only the projects the source shows; a task in a project hidden by the source's filter can still lose its prerequisite.
- `cadet transfer` moves tasks between local projects on this machine or from a local project to a project of a source (or standalone remote project); moving away from a remote project, or between two projects of a source from another machine, is refused (run it on the machine that hosts the source). Older `cadet-server` versions without transfer support are refused before writing anything.
- An older Cadet's `undo` right after a transfer ignores the `cadet-transfer` marker and takes the moved task out of the target again (or restores a second copy in the source); move tasks back with `cadet transfer` before downgrading, or do not run `undo` there.
- A second copy of a task UID in another local project is noticed only once Cadet has opened the project that holds it (Cadet does not scan every other project on every claim).
- Offline or cached `show` and `ls` (e.g. an unreachable remote or `cadet-desktop` display) resolve same-source prerequisites from `index.db` (reporting unloaded peers as `not_loaded_yet`), while cached reads of local or standalone remote projects report foreign local prerequisites as `missing` and remote prerequisites as `not_loaded_yet` (never verified from cache).

- `dirs` patterns cannot select a source's project. Use `--project`, `CADET_PROJECT`, `cadet project use` or `<source>/<project>/<key>`. A bare key works once the project has been synced into the local cache (`index.db`), or as soon as the source has listed the project if you set a prefix with `cadet source rename`.
- If two tasks in one source project have the same number and the client prefix matches one of their server prefixes, choose a different client prefix before using the two qualified server keys.
- `cadet-desktop` edits a source's name only by removing the source and adding it again, and has no form for a `[projects.<id>]` entry with `backend = "remote"`; change those with the CLI or in `config.toml`.
- Quitting `cadet-desktop` from its Dock icon, or by logging out, leaves unsaved editor text behind. `Cmd+Q`, `Cmd+W` and the close button ask about that text. Changes saved in the outbox resume sending at the next start. Closing the Preferences window drops what was typed in its source form without asking.
- An open New Task form in `cadet-desktop` keeps the required fields and defaults its project had when it was chosen. A required field declared since then without a `default` makes the form refuse the task until it is reopened; one with a `default` gets it without being shown.
- Nothing on a server announces changes, so `cadet-desktop` shows a change made there up to 60 seconds later.
- `cadet-desktop` checks `local-db` projects for external changes by reading file metadata for all of them in one background pass, so a hung filesystem blocks that check for every `local-db` project until it answers.
- Moving or renaming a subfolder within a Markdown project, or moving or replacing the project folder itself, does not trigger an immediate file-watcher refresh in `cadet-desktop`; the Markdown fallback runs on a 15-second scan interval and refreshes the project after scan and refresh latency (updating paths for a subfolder move, or surfacing a missing-folder error if the project root moved away until `config.toml` points to the new path or the folder returns).
- `cadet-desktop`'s Markdown missed-event fallback runs on a 15-second scan interval (recovery takes up to that 15-second interval plus scan and refresh latency, not a hard end-to-end ceiling) and compares `project.toml` and `TaskPathFilter`-matched `.md` file metadata (device, inode, size, modification time, Unix `ctime`, and macOS cloud-placeholder flags) in one background pass without reading unchanged file bytes, so a hung filesystem blocks that pass until it answers and a same-length in-place edit that leaves every recorded metadata field unchanged (such as two writes within one tick on a coarse-timestamp filesystem, or a non-Unix in-place edit that restores modification time) waits for a filesystem notification or window focus.
- A `local-db` restore can leave a cached description stale if two edits of that task produced different descriptions with the same change number and update timestamp and all other task data matches.

## Backend parity

- Queued writes require a server that enforces configured-project workflow checks. Connect to each project once after upgrading so the desktop can remember that it supports background saving.
- After a lost write response, recovery may repeat an edit if a revert restores the previous timestamp or also changes another field, a deletion if server-side `undo` on a Markdown project restores the original task exactly, or a creation if the task was deleted while its original key reservation still existed.
- The backends round-trip a padded title, an empty tag and a blank `due` differently: Markdown trims every frontmatter scalar, drops an empty list item and reads a blank `due` as none, while `local-db` and `remote` keep all three. The CLI's own trimming hides this, and the conformance suite asserts neither way (`assert_round_trip` in `crates/core/src/conformance.rs`).
- `Backend::save_project` is implemented on `remote`, but still returns `Unsupported` on `markdown` and `local-db` (the CLI rewrites local `project.toml` files directly through `render_project_toml` in `crates/cli/src/project.rs`).
- On `remote` with a standalone server, `claim` and dependency-aware writes verify prerequisite state against a snapshot before issuing a conditional `put` on the target task. A narrow cross-task TOCTOU window remains if another client reopens a prerequisite between the snapshot check and the `put`, because the server's revision check guards only the target task.
- With configured projects, each remote command makes several requests and a Markdown project is scanned for each, so large folders are slower remotely. With 1,000 notes on one machine, a debug build took about 0.75 s for a remote write and 0.3 s for a local one.
- A create whose number was reserved before the project moved to another store is refused; run `cadet add` again.
- A non-Cadet `502`/`503`/`504` or `520`–`524` response without Cadet's JSON error body still reports the server or source as unreachable.
- When a file Cadet has never read is completely unreadable as bytes (e.g. `chmod 000` or a broken symlink), `cadet add` cannot see any key it holds and may mint the same key; once the file becomes readable again, `resolve_collisions` renumbers one of them.
- After the index is rebuilt, Cadet cannot know which of two files with the same `uid` was the original.
- `RemoteBackend` validates TLS certificates against `ureq`'s bundled WebPKI root certificates (`RootCerts::WebPki`) rather than the operating system's trust store, so private or custom OS-installed CA certificates are not trusted by default.
- Remote `undo` is only supported for Markdown-backed projects on configured servers when authenticated with an `individual` identity from `server.toml`. Legacy shared logins (`CADET_SERVER_TOKEN`), `automated` identities, configured `local-db` projects, standalone SQLite servers, and older servers remain ineligible; remote `--force` is not supported, and remote undo cannot step past a prior remote undo commit or any intervening edit to an affected task.

## Desktop accessibility

- Search-and-list modals where keyboard focus stays in a sibling text input (such as the Command Palette and Add Prerequisite picker) do not set `aria_active_descendant` on the option list, because GPUI requires the active descendant to sit inside the currently focused node; `Up`/`Down` and `Enter` navigate rows from the search field in both modals, and `Tab` also traverses each `ListBoxOption` directly in the Add Prerequisite picker (Command Palette rows are not `Tab` stops).
- The main-window shortcut legend (`?` / sidebar `Shortcuts`) is a passive modal (`Escape` closes it). In Preferences → Shortcuts, active shortcut recording captures `Tab` so `Tab` can be bound (`Escape` cancels recording), and the shortcut conflict popover's outer wrapper renders as an unnamed `Dialog` around its named conflict list.
- Automated accessibility tests check the AccessKit tree (roles, names, values, states, live regions, and focus) and do not verify live spoken output under macOS VoiceOver.

## Structural cleanup

Identity resolution still spreads index mutations across several outcome handlers.
A future declarative mutation set should make pending deletions, renumbers, cache rows, and high-water updates apply through one path so the two reconciliation modes cannot drift.

## Todoist

- Reads only for real Todoist sources. Comments, attachments, reminders, collaborators' names, labels' colours and tasks completed before the source was added are not shown.
- Todoist does not offer conditional writes (last-write-wins): a preflight refresh can detect earlier changes, but a same-field edit arriving after preflight can still be overwritten. For labels, Todoist takes only the full list, so that includes a label somebody else adds in that moment. Title-only, description-only, priority-only and labels-only writes remain disabled on real Todoist sources until an explicit write opt-in exists; Cadet never queues ordinary conditional outbox writes for Todoist, persists each Sync command UUID with its account binding, field, and earliest send time before sending, inspects individual `sync_status` entries, keeps legacy pending title journal entries recoverable, refuses cross-field writes while another field's outcome is uncertain, and requires reconciliation instead of automatic replay whenever the outcome is uncertain outside a safe margin of Todoist's 14-day command UUID deduplication window or the remote value, field, intent, account binding, or clock no longer matches.
- A priority Todoist reports outside `1` to `4` is shown as `p4`, and a priority edit of that task is refused.
- With the synthetic label editing, `cadet set` cannot name a label that holds a comma or starts or ends with a space, and refuses a new tag list for a task that has one ([todoist.md](todoist.md#labels-as-tags)).
- Signing in with a browser is not implemented: the source needs a personal API token.
- `cadet-desktop` shows and edits an existing Todoist source, but adding one takes `cadet source add`.
- The Sync API documentation does not say how it answers an expired checkpoint. Cadet starts over only on a `400` that names the sync token; any other wording is shown as an error and the last good tasks stay. `just test-todoist-live` reports the real wording.
- It also does not say how lost access to a shared project appears in an incremental answer. Cadet reads it from the account's own collaborator state or from the project's absence in a complete answer, so until then the project keeps looking current.
- A task missing from a complete answer without a recorded completion is marked `unlisted`. It may have been deleted, or have moved to a project this account cannot see.
- After an expired checkpoint, at most 40 requests look for completions. Tasks not found by then stay `unlisted`, as do all of them when Todoist refuses the lookup.
- Deleting a task, or archiving or deleting a section, also affects its sub-tasks or tasks. Cadet acts only on what Todoist reports for each task, and the documentation does not say whether it reports all of them, so such tasks may stay `open` until the next complete answer.
- While a source is being added, Cadet does not know the account yet, so another attempt sends one request even if Todoist just asked it to wait. While an account has to wait, its source cannot be switched to another account.
- A task with a creation or change time Cadet cannot read stops the refresh of the whole account with an error that names the task; the last good state stays.
- A project id is Todoist's own opaque id, so commands need that id; `cadet source ls` and `cadet project ls` show the name beside it.
