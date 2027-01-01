<h1 align="center">Cadet</h1>

<p align="center">
  <img src="assets/logo.svg" alt="Cadet logo" width="320" height="320">
</p>

<p align="center">
  <a href="https://github.com/nielsmadan/cadet/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/nielsmadan/cadet/ci.yml?branch=main&label=CI" alt="CI"></a>
  <a href="https://github.com/nielsmadan/cadet/releases/latest"><img src="https://img.shields.io/github/v/release/nielsmadan/cadet" alt="Latest release"></a>
</p>

Cadet is a local-first task manager for the command line and macOS desktop. Each project keeps
its tasks in a backend chosen when the project is created:

- **markdown**: a folder of notes, one file per task with YAML frontmatter. The files stay
  hand-editable and can sit inside an Obsidian vault or a synced folder.
- **local-db**: a single SQLite file that only Cadet writes.
- **remote**: projects served by `cadet-server` on another machine, with a local read cache
  in `index.db` for offline `ls` and `show`. Add the machine once as a source to work on all of
  its projects.

A Todoist account can be added as a source too. Cadet only reads it; see
[docs/todoist.md](docs/todoist.md).

The backend holds the real data, so it stays recoverable and portable. A local SQLite index
keeps commands fast and can be deleted at any time: the next command rebuilds it from the
backends.

## Install

Cadet needs a Rust toolchain. `git` is optional; Markdown projects use it to record task
changes so `cadet undo` can revert them.

```bash
just install      # cargo install --path crates/cli --locked --force
cadet --version
# For cadet-server:
cargo install --path crates/server --locked --force
```

Development builds include the short source commit in their version. Checkouts add `.dirty`
when tracked files have changed. Builds from `git archive` use the exported commit and the
tags visible when Git created the archive. The archive includes Git's ref names for that
commit in `crates/server/archive-version.txt`. Clean builds at the matching release tag
and sources without revision metadata show the plain version.

## Quick start

```bash
cadet project add demo --path ~/notes/demo/tasks
cadet add "[bug] Fix the login redirect | Users land on a blank page" --due tomorrow --priority high
printf 'First line\nSecond line\n' | cadet add "Write the release notes" --body-file -
cadet ls
cadet mv DEMO-1 doing
cadet done DEMO-2
cadet undo        # shows the last change and asks before taking it back
```

`[bug]` in a title becomes a tag when preceded by the start of the title, whitespace, or another tag and followed by the end of the title, whitespace, or another tag (so `[bug][frontend] text` makes two tags, while `Fix arr[i] overflow` keeps its brackets). The text after ` | ` becomes the task body; scripts passing untrusted titles can pass `--literal` to disable shorthand.

Use `cadet add --body-file <path>` to set a multi-line description. An unconditional replacement
can overwrite changes made since your read, so use `cadet edit DEMO-1 --append-body-file <path>`
to add a note or `cadet edit DEMO-1 --body-file <path> --if-revision <revision>` to guard a
replacement. Read the top-level `revision` from `cadet show DEMO-1 --json`. A change of state or
any other change to the task's revision makes the condition fail. The file options accept `-` for
standard input and up to 1 MiB of UTF-8 text without shorthand. They work on Markdown, local
database, remote, and source projects.

Tasks get keys
such as `DEMO-1`; a full key finds its project in every task command (`show`, `set`, `mv`, `done`,
`claim`, `release`, `edit`, `rm`, `depends`, `parent`, `tree`, `transfer`) from any directory without `--project`,
including cached remote and source projects (`<project>/DEMO-1` or `<source>/<project>/DEMO-1`
disambiguates when a prefix is shared; writes outside the current project print `<project>/<key>`,
and `cadet undo` still offers the current project's last change, so use `cadet --project <id> undo`
to revert a write in another project). A command
also accepts a bare number in the current project and, except for `rm` and `transfer`, the start of
a title (see [Naming a task](docs/configuration.md#naming-a-task)). The first project added becomes
the default; `cadet project use <id>` changes it, `--project <id>` pins a single command to one
project, `CADET_PROJECT` sets the current project, and `cadet project dirs <id> --add <dir>` selects
a project whenever Cadet runs inside that directory. Each project in a Cadet home uses its own key
prefix (pass `--prefix` to `cadet project add` if the derived prefix is already taken, or change a
local project's prefix later with `cadet project prefix rename <NEW>` and reverse it with
`cadet project prefix undo` while keeping old keys working as lasting aliases).

Run `cadet --help` or `cadet <command> --help` for every command and flag.

## Desktop app

`cadet-desktop` is a GPUI desktop app that reads and writes the same `CADET_HOME` registry and
project backends as the CLI:

```bash
just run-app        # cargo run -q --release -p cadet-desktop
just run-app-debug  # cargo run -q -p cadet-desktop, the unoptimised build for debugging
```

Set `CADET_HOME` to a scratch directory before `just run-app` to try a build from source without
touching real projects. "Open in External Editor" (`Cmd+Shift+E`, overridden with
`CADET_GUI_EDITOR`) opens a copy under `<cadet home>/edits/` and merges each save back into the
task; because the copy lies outside the project folder, an editor that only opens files inside its
own folder (such as a vault-based notes app) will not find it.

To work on another machine's tasks, add it under Preferences (`Cmd+,`) > Sources with the address
and token of its `cadet-server`. Its projects then appear in the sidebar under its name. While it
cannot be reached, you can keep editing projects that support background saving. Changes appear
immediately, are saved on this Mac, and are sent in the background when the server is available.
The clock marks a change waiting to be sent. A diamond marks a new task until the server gives it
a number. You can close the app and sending resumes when you open it again.

Open **Task sync** from the title bar to see what is waiting or could not be saved on the server.
**Try now** resumes a paused project. **Take back** is available while an edit is still unsent.
For a conflict, review both values before choosing **Use mine** or **Keep the server’s**. Changes
to different fields are combined automatically. Older servers require a connection to save. See
[Sources in the desktop app](docs/configuration.md#sources-in-the-desktop-app).

On a task page, choose **Set parent** or **Add sub-task**. The parent picker accepts a key
or `project/key` on the same machine or server. A new sub-task starts in the parent's
project. Remove the parent in the form to create a separate task, or remove the link from
either page later. Select a parent or a direct sub-task to open it.

The list shows progress next to the title, such as **3 of 5**. The count includes all
descendants. Hover over an incomplete count to see what Cadet could not check. Closing a
task with open sub-tasks names them and asks whether to close anyway. Closing the last
sub-task leaves its parent open.

Choose what each task in a list shows under Preferences (`Cmd+,`) > List. You can hide built-in
details and add custom fields, which appear with their name and value. The choice applies to every
project on this computer. See
[What a list item shows](docs/configuration.md#what-a-list-item-shows).

| Shortcut | Action |
|---|---|
| `Cmd+K` | Command palette |
| `c` | Quick create task (supports `[tag] title \| body` shorthand) |
| `/` | Filter tasks |
| `j` / `k`, `Enter` / `o`, `Esc` | Navigate list, open detail, return to list |
| `s` / `p` / `d` / `t` / `x` | Set state, priority, due date, tags, or mark done. If the selected task left the list without your doing, select one first |
| `Cmd+Shift+Backspace` | Delete selected task (list or task page only, inactive while typing in a field) |
| `e`, `Cmd+Shift+E` | Toggle Markdown body editor, open task file in external editor |
| `Cmd+Z` | Undo your last change in a Markdown project, one for each press; asks before it undoes any other change |
| `Cmd+R` | Refresh projects |
| `Cmd+\` | Toggle sidebar |
| `g` then `a` / `e` / `o` / `l` | Go to Active / Eligible / Overdue / All Tasks |
| `g` then `1`–`9` | Go to project 1–9 |
| `Cmd+Shift+L` | Cycle theme (`System` / `Dark` / `Light`) |
| `?` (`Shift+/`) | Keyboard shortcuts legend |
| `Cmd+W` / `Cmd+Q` | Close the window, quit. Text that has yet to be saved still prompts |
| `Cmd+,` | Preferences (theme and rebindable shortcuts) |

## Task prerequisites

Link two tasks by key — either in the same project or in another local project on the same machine (pass `<project>/<key>` when a prefix is shared):

```bash
cadet depends add DEMO-71 DEMO-52
cadet depends add DEMO-71 WORK-4
cadet show DEMO-71
cadet depends remove DEMO-71 DEMO-52
```

A task waits until every direct prerequisite is in a state listed in the prerequisite's owning project's
`workflow.terminal`. Closing or reopening the prerequisite changes the wait on the next
read. Workflow states and existing assignments stay as they are. Add is idempotent, and
Cadet rejects missing targets, self-links, remote prerequisites and cycles (including cycles
across projects). Remove the inbound links before deleting a referenced task, including when
deleting a batch or when another local project depends on it.

`show` and `ls` display the prerequisites and waits, including hand-edited missing or
invalid links. Their existing versioned JSON envelopes include `depends_on` and `waits`
arrays on each task. Each entry has `uid`, `key`, `title`, `state` and `reason` (plus `project`
when the prerequisite lives in another project); unresolved metadata is `null`. `reason` is
`null` for a satisfied prerequisite. Waits are entries with an `unfinished`, `missing`,
`invalid_uid`, `ambiguous_uid`, `invalid_dependency`, `cycle`, `incomplete_snapshot`,
`not_loaded_yet`, `not_found_in_source` or `unreadable_project` reason. Invalid links reachable through a prerequisite withhold the
dependent even if that prerequisite is terminal. A missing target can be removed by its UID
shown in `waits`. Use `cadet edit` to correct a malformed Markdown prerequisite field.

`ls --json` includes `updated` on each task, a timestamp string matching `show --json`. A retained task whose source could not be read during an index upgrade has `updated: null` until its timestamp can be recovered. When a response is not fresh and complete from its source, `ls --json` and `show --json` include optional envelope fields that are omitted otherwise: `cached: true` with `as_of` (RFC 3339 timestamp of the last successful refresh, omitted if unknown) when served from cache, and `warnings` for incomplete scans or partial `--all-projects` lists.

`ls --eligible` restricts the inventory to tasks with satisfied prerequisites. Combine it
with the desired workflow state and other filters to select pickup candidates.

When `done` or `mv` clears the last wait on another task in the same project, the command prints `unblocked KEY`
with its title (dependents in other projects see the change on their next read). The dependent keeps its current state, owner and manual hold. With `--json`,
both commands return `{"schema_version":1,"tasks":[...],"unblocked":[...]}`; each task in either
array has `uid`, `key`, `title` and `state`. Reopening a prerequisite or completing only one
of several outstanding prerequisites produces no newly unblocked tasks. An unavailable
snapshot produces `unblocked: null` and a warning. A partial batch failure reports the tasks
that were written and exits nonzero.

## Sub-tasks

Any task can have one parent, at any depth, in the same project or in another project on the same machine or server:

```bash
cadet add "Write migration" --parent EPIC-1
cadet parent set DEMO-2 EPIC-1
cadet parent remove DEMO-2
cadet tree
cadet tree EPIC-1 --all
cadet tree --all-projects --json
```

A parent is a grouping relation, never a prerequisite: it does not change `--eligible`, `waits`, or `claim`. `ls` shows `[done/total]` beside tasks that have sub-tasks (counting all levels), and `show` displays `parent:` and `sub-tasks:` with the direct children. When another project cannot be read, or when a server has unshared projects, tasks with known sub-tasks show `[done/total+]` (`incomplete: true` in JSON), childless tasks show no count, and the listing emits one notice without naming unshared projects.

Closing a parent (`done`, or `mv` to a terminal state) while any sub-task at any depth is still open is refused and lists the open sub-tasks; pass `--force` to close it anyway. Closing the last open sub-task notes that all sub-tasks of the parent are done without closing the parent automatically, and adding a sub-task to a finished parent is allowed with a note without reopening it. Deleting a task that has sub-tasks is refused until those sub-tasks are unlinked or deleted. Loops are refused across projects and concurrent commands; hand-edited loops never hang or crash reads, and a missing parent (deleted by hand) shows `(missing)` and can be removed with `cadet parent remove`. In Markdown projects, a `parent:` line whose value is not a bare ULID (such as a note link, text, or number) is left untouched as user data and is not treated as a task parent. `cadet undo` reverts setting, changing, and removing a parent, and refuses if undoing would create a loop.

## Transferring tasks

Move one or more tasks to another project on this machine or to a project of a configured source
(`<source>/<project>` or a standalone remote project) while preserving each task's `uid`, `created`
timestamp, and prerequisites (`cadet mv` changes a task's workflow state; `cadet transfer` moves
tasks between projects):

```bash
cadet transfer DEMO-1 DEMO-2 --to work --dry-run
cadet transfer DEMO-1 DEMO-2 --to work
cadet transfer EPIC-1 --with-sub-tasks --to work
cadet transfer DEMO-1 --to studio/work
cadet transfer DEMO-3 --to work --state todo --drop-fields
```

Every named task is checked before the first is moved. Markdown-to-Markdown transfers keep
unmanaged frontmatter keys, nested maps, comments, and undeclared priorities intact (and refuse
duplicate or quoted built-in frontmatter keys, or any file whose spliced Markdown would not round-trip
to the planned task). When moving to `local-db` or to a remote project (or from `local-db` with
undeclared fields), every frontmatter entry must be readable without loss (one-line scalars,
one-line or single-line-item block lists, each key once, parseable timestamps for `created`/`updated`,
and valid `depends_on` lists); unreadable or undeclared custom fields are listed and refused until
`--drop-fields` is passed, while unreadable built-in keys (`title`, `created`, `state`, `uid`, `key`,
`tags`, `depends_on`, `due`) are refused even with `--drop-fields` until rewritten. If a task's
state, priority, fields, or unmanaged data do not fit the target project, the command lists the mismatches by
task and refuses until you pass `--state <state>`, `--priority <priority>`, and/or `--drop-fields`. Claimed tasks keep their
`owner`, and the preview says so. Pass `--with-sub-tasks` to include all same-project sub-tasks of the named task(s) at any depth (including those below a sub-task in another project) as one transfer operation (covered by `--dry-run`, unfinished transfer resume/cancel, and undo refusal; sub-tasks in other projects stay where they are and keep pointing to the moved parent by UID). Links across machines — both prerequisites and parent links, in either direction (moving a sub-task while its parent stays, or moving a parent while a sub-task stays) — are refused (naming both tasks) unless the
linked tasks are moved together or the link is removed first; moving from a remote project or between two projects of a source
must be run on the machine that hosts that source.

The moved task gets the next key in the target project. Its old key stays recorded in the source
project's own data (`transferred/<KEY>.toml` in Markdown projects, or the `transfers` table in
`local-db`) and is never handed out to a new task, even after deleting `index.db`. `cadet show
<old key>` follows single or multi-hop transfers (including across a configured source, refusing
without leaking names if the server hides the destination project), prints `<OLD> is now
<project>/<NEW>`, and shows the live task (and `depends add`/`remove` follows old keys too);
mutating commands on an old key refuse and name its new location (and the new key alone when its prefix is unique).

Each transfer writes a crash-safe intent under `<cadet home>/transfers/` before modifying the
target or source. Moving tasks to a server goes task by task (printing progress to stderr for
multi-task moves), so each task is verified on the server before its local copy is removed. If
interrupted or disconnected at any point, re-running the same `cadet transfer` command finishes it
without creating duplicate copies or overwriting unrelated tasks; while open, the source task cannot be changed or claimed, `cadet doctor` reports the open transfer, and `cadet
transfer --cancel <KEY>` rolls back an unfinished move whose source is still intact and whose target
copy has not been edited (pass `--cancel --leave-copy <KEY>` if the target project or server is
gone or unreachable and you need to close the transfer and keep the source). `cadet undo` refuses
to revert a transfer (which would otherwise leave a second copy), naming the reverse `cadet
transfer` command for local transfers or instructing manual cleanup for remote ones.

## Claiming work

For automated pickup, declare an optional string field named `owner` in the project config:

```toml
[[fields]]
name = "owner"
type = "string"
required = false
```

Use `cadet ls --state ready --unowned --eligible --json` to list candidates, then re-read the task
and use its key and UID with the project's own state names. For a workflow with `ready`
and `doing` (add `ready` first with `cadet project state add ready --before doing` if your project uses the default states):

```bash
cadet claim DEMO-1 --uid "$uid" --owner alice --from ready --to doing --json
cadet release DEMO-1 --uid "$uid" --owner alice --from doing --to ready --json
```

Claim succeeds only when the UID and current state match, `owner` is absent, and the task
currently has no prerequisite waits. Release
requires the same UID and current state and an exact owner match, and remains available
while prerequisites are pending. Both change state and
owner in one write and obey the configured transition table. State names must differ and
the owner must be nonempty, single-line and have no leading or trailing whitespace. A consumer starts work only after a
successful claim; it must treat stale notices and all other failures as no claim. Re-read
the task and check its area, tags and scope before claiming: a release makes the same UID
eligible again, so the UID alone does not distinguish an old notice from a fresh one.
Only an absent `owner` means unowned; empty, null, and non-scalar values must be
corrected before claiming. Duplicate or quoted identity, state or owner keys, multiple
Markdown files with the same UID, and cloud placeholders prevent claim and release until repaired.
`cadet set` remains an ordinary edit and does not check claim preconditions.
`ls --unowned` omits tasks whose owner is present or whose identity, state or owner is
ambiguous; a cloud placeholder or a failed scan makes the command fail (with `--all-projects`,
that project is left out, named on stderr and in JSON `warnings`, the rest are listed, and
the command exits 1; a project that merely lacks the `owner` field has no matches unless
no project has it). It performs one
additional backend scan and requires the optional string `owner` field above. A pending
key renumber can still make a listed key fail on re-read; retry after reconciliation.

Success exits 0. With `--json`, the receipt includes the same nested `task` object as
`show --json`. Use `show --json` to read the task revision. A conflict, invalid input,
disallowed transition or backend error exits nonzero,
prints an error to stderr, and does not return a success receipt. Warnings can also appear
on stderr after a successful write. All competing Cadet processes must use the same
`CADET_HOME` and project ID to share the project lock. External editors and separate Cadet
homes do not share that lock.

## Remote server

`cadet-server` serves the Markdown and local-db projects configured on its machine, so local and
remote commands edit the same tasks (install it with `cargo install --path crates/server --locked --force`,
or run `CADET_SERVER_TOKEN=dev-secret just serve` from a checkout):

```bash
CADET_SERVER_TOKEN=dev-secret cadet-server
```

On the other machine, add it as a source. Cadet asks for the token without showing it, and every
project the server serves is then available as `<source>/<project>`:

```bash
cadet source add studio --url http://127.0.0.1:8080 --only '*' --exclude 'private-*'
cadet project ls                       # local projects, then studio/work, studio/notes, …
cadet --project studio/work add "Written from here"
cadet ls --all-projects
```

If both machines have a `WORK-4`, give the server's project a prefix and a display name on this
client. Either setting works on its own.

```bash
cadet source rename studio/work --prefix SWORK --name "Studio work"
cadet show SWORK-4                   # studio/work
cadet show WORK-4                    # local
cadet depends add SWORK-4 SWORK-2
cadet parent set SWORK-4 SWORK-1
cadet tree SWORK-1
cadet source rename studio/work --clear
```

The CLI and desktop app use the new names, including in search and prerequisites. `show` also
prints the server's key. Both `studio/work/WORK-4` and `studio/work/SWORK-4` work while the
rename is in effect. See [Renaming a source project](docs/configuration.md#renaming-a-source-project).

Both `cadet-server` (`server.toml`) and client sources (`[sources.<name>]`, `--only` / `--exclude`,
and Preferences > Sources) accept `projects` and `exclude` lists with `*` wildcards (exclusions
always win). New matching projects added on the server appear on clients at the next refresh
without restarting `cadet-server`. `cadet project ls` shows the projects each source listed last,
without contacting it.
`cadet source ls` asks every source again and shows whether it answers. `cadet source rm studio`
forgets it here and changes nothing on the server. To attach a single project under an id of your
own, use `cadet project add <id> --backend remote --url <url>`. See
[docs/configuration.md](docs/configuration.md#sources).

It listens on loopback unless you pass `--bind`. With `--db <file>`, with `CADET_SERVER_DB`, or
when `./cadet.db` exists, it serves a standalone database instead, which is what `Dockerfile`,
`railway.toml` and `render.yaml` deploy. It then listens on every network interface (`0.0.0.0`)
over plain HTTP, with only the token to protect it: put TLS in front, or pass `--bind`.

When the server is unreachable, `cadet ls` and `cadet show` warn on stderr and serve from the
local `index.db` cache; writes, `--unowned`, and `--eligible` fail rather than falling back to
cache (waiting up to 30 seconds if the server hangs). If many task files are
moved or deleted outside Cadet at once, Cadet holds the scan and names the missing tasks; run
`cadet doctor accept-missing` on the machine that holds the files to confirm their removal (`--count
<n>` without a terminal; `cadet undo` cannot take it back). See
[docs/server.md](docs/server.md) for deployment, configuration, backups, and security.

## Documentation

[docs/overview.md](docs/overview.md) indexes the design docs: architecture, reconciliation,
storage formats and the Markdown file contract, `cadet-server`, configuration, known
limitations, and the decision records.

## Development

The workspace holds a pure domain crate, application orchestration, three backends, the HTTP
protocol and server, the read index, the registry, sources, the CLI, and the desktop app:

- `crates/core`: tasks, workflows, validation, identity, the `Backend` trait, and the index view identity resolution reads.
- `crates/remote-protocol`: HTTP wire DTOs shared by `cadet-server` and `cadet-backend-remote`.
- `crates/app`: reconciliation, writes, deletion safety, offline cache reads, shorthand parsing, and the optional git safety net.
- `crates/backend-markdown`: one Markdown file per task.
- `crates/backend-local-db`: canonical SQLite storage with cursor deltas.
- `crates/backend-remote`: synchronous HTTP client (`ureq` + `rustls`/`ring`) for `cadet-server`.
- `crates/store-sqlite`: the disposable local read index.
- `crates/registry`: `config.toml`, the project lock, and opening local projects for the CLI, server, and desktop app.
- `crates/sources`: other machines' projects: discovery, stored tokens, and opening any project.
- `crates/cli`: the `cadet` command.
- `crates/server`: the `cadet-server` HTTP server, serving configured projects or a standalone SQLite database.
- `crates/desktop`: the `cadet-desktop` GPUI application.

```bash
just setup        # fetch dependencies, install git hooks, run doctor
just check        # tests, clippy with -D warnings, cargo fmt --check
just check-cli    # CLI-only checks (used on Linux CI)
just test         # tests only
just run ls       # run the CLI dev build without installing it
just run-app      # run the desktop app, optimised, without installing it
just run-app-debug # run the desktop debug build without installing it, for debugging
CADET_SERVER_TOKEN=dev just serve   # run cadet-server locally
```

Every task command and desktop refresh reconciles first and can write to project files, so set
`CADET_HOME` to a scratch directory before `just run` or `just run-app`. `just setup` installs
`lefthook` Git hooks; `pre-push` wraps `just check` in `curtains run --`, so `lefthook` and
`curtains` must be on `PATH` when pushing.

## Release tooling

`just release --dry-run` previews the curtains release; publication is performed separately.
`just build-release` builds both `cadet` and `cadet-server` for the four supported Rust
targets, assembles universal macOS binaries and Linux binaries in `dist/`, and writes
`SHA256SUMS`. Pass target triples to build a subset; both macOS targets are required for the
universal binaries. The targets and any cross linkers must already be installed.

For CI, `just check-dist binaries` assembles downloads laid out as
`binaries/binary-<target>/{cadet,cadet-server}` for `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `aarch64-unknown-linux-gnu`, and `x86_64-unknown-linux-gnu`. Run it on
macOS: it needs `lipo` and checks that both universal binaries' `--version` outputs match the
workspace version. The resulting files are `cadet-macos-universal`, `cadet-linux-aarch64`,
`cadet-linux-x86_64`, `cadet-server-macos-universal`, `cadet-server-linux-aarch64`,
`cadet-server-linux-x86_64`, and `SHA256SUMS`. A publishing workflow must also compare those
versions with the release tag and check each Linux binary on a compatible runner.

## License

Licensed under the [MIT License](LICENSE).
