# Configuration

Where Cadet keeps its local state, how a command picks a project, and what `project.toml`
declares.

## Contents

- [Cadet home](#cadet-home)
- [Registry: `config.toml`](#registry-configtoml)
- [Sources](#sources)
- [Remote credentials: `credentials.toml`](#remote-credentials-credentialstoml)
- [Desktop preferences and shortcuts](#desktop-preferences-and-shortcuts)
- [Project selection](#project-selection)
- [Naming a task](#naming-a-task)
- [Project config: `project.toml`](#project-config-projecttoml)
- [Due dates and defaults](#due-dates-and-defaults)
- [Changing a workflow](#changing-a-workflow)
- [Changing priorities](#changing-priorities)
- [Renaming a project prefix](#renaming-a-project-prefix)

## Cadet home

Resolved by `Registry::home` (`crates/registry/src/config.rs`), first match wins:

1. `$CADET_HOME`
2. `$XDG_CONFIG_HOME/cadet`
3. `~/.config/cadet`
4. `.cadet` relative to the working directory, only when there is no home directory

A variable that is empty or whitespace counts as unset. The Justfile's `conf` recipe repeats
this order to open the registry in `$EDITOR`; keep the two in step.

`~/.config` is used on macOS too, not `~/Library/Application Support`, because that is where
command-line tools such as `git` and `gh` keep files a user edits by hand.

| Path under the home | Contents | Disposable |
|---|---|---|
| `config.toml` | The registry (secret-free) | No: it is how Cadet finds every project |
| `credentials.toml` | Remote bearer tokens (Unix mode `0600`) | No, if you store remote tokens here instead of env vars |
| `server.toml` | Which projects `cadet-server` serves ([server.md](server.md#serving-configured-projects)) | No, if you use it |
| `index.db` | The index and offline read cache for all projects ([storage.md](storage.md#index)) | Yes — rebuilt from the backends (keep it when restoring an older backup so newer issued key numbers stay reserved) |
| `locks/` | Per-project and `parent-links` lock files and wait queues ([storage.md](storage.md#git-safety-net)) | No while Cadet is running: deleting it lets a second command in |
| `unrecorded/` | Notes about changes the git safety net could not record, while its repository cannot be written to ([storage.md](storage.md#changes-that-were-not-recorded)) | Yes, but `undo` may then take back an older change |
| `migrations/` | Durable prefix-rename journals and undo history per local project ([Renaming a project prefix](#renaming-a-project-prefix)) | No, while a rename is open or undoable |
| `repos/<id>.git`, `repos/by-source/` | Git safety net per Markdown project folder ([storage.md](storage.md#git-safety-net)) | Yes, but `undo` history goes with it |
| `projects/<id>.db`, `projects/<id>.toml` | Default location of a local-db project | No: this is the project's data |
| `desktop.toml` | Desktop UI preferences (optional) | No, if you want to keep UI settings |
| `desktop-shortcuts.toml` | Desktop keyboard shortcut overrides (optional) | No, if you want to keep custom bindings |

Set `CADET_HOME` to a scratch directory to try a dev build without touching real projects.

## Registry: `config.toml`

```toml
default = "work"
project_root = "/home/me/notes/projects"

[defaults]
due = "+7d"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[projects.work]
path = "/home/me/notes/projects/work/tasks"
backend = "markdown"
dirs = ["/home/me/code/work-app"]

[projects.shared]
backend = "remote"
url = "https://cadet.example.com"
remote_project = "team"
token_env = "CADET_TEAM_TOKEN"
dirs = ["/home/me/code/team-app"]

[sources.studio]
type = "cadet"
url = "https://studio.example.com"
```

| Key | Meaning |
|---|---|
| `default` | Project used when nothing else selects one. The first project added becomes the default; removing the default promotes another project |
| `project_root` | `cadet project add` offers `<project_root>/<id>/tasks` as the path of a new Markdown project |
| `[defaults] due` | Due specification for new tasks in every project; a project's own `[defaults]` wins |
| `[workflow]` | Workflow copied into projects created from now on (`cadet project state set-default`). Existing projects are not affected |
| `[projects.<id>] path` | Markdown: the project folder. Local-db: the `.db` file. Omitted for `remote` |
| `[projects.<id>] backend` | `markdown` (the default when absent), `local-db`, or `remote`; any other value is an error |
| `[projects.<id>] url` | Normalized base URL (`http://` or `https://`, no trailing slash) for `remote` projects |
| `[projects.<id>] remote_project` | Optional project id on the remote server when it differs from the local `<id>` |
| `[projects.<id>] token_env` | Optional environment variable name holding the bearer token for this remote project |
| `[projects.<id>] dirs` | Directory patterns that select this project |
| `[sources.<name>]` | Another machine whose projects are used as `<name>/<project>` ([Sources](#sources)) |

Cadet edits this file with `toml_edit`: keys and comments it does not know survive a save, and
the save goes through a temp file and a rename. A registry that does not parse, or an invalid
`[workflow]` or `[defaults]` in it, stops every command with an error naming the file.
`config.toml` never stores bearer tokens.

Paths given to `cadet project add` and `cadet project dirs` are tilde-expanded and stored
absolute. `cadet project rm` forgets a project, purges its local index entries, and removes
its `[projects.<id>]` entry from `credentials.toml` if present; it never deletes task files or
remote server data.

`cadet project add <id> --force` registers an id or a place that is already in use:

- Without `--backend`, `--path` or `--url` it stays at the place where the id is registered and
  changes only what you name. If the folder, database or `project.toml` is missing there, as when a
  drive is not mounted, the command stops and creates nothing; name the place with `--path` to
  create it. `dirs` stays unless you pass `--dir`. A remote project also keeps `remote_project`
  and `token_env` unless you pass `--remote-project`, `--token-env` or `--token`.
- At another place (another path, backend, server or remote project) it points the id there and
  prints where it was. Nothing is changed or moved at the old place. Without `--force` this is
  refused.
- An existing `project.toml` keeps everything but its `id`, `name` and `prefix`. If Cadet cannot
  read it, or it is not valid, the command stops, names the file with the line or the field, and
  changes nothing. When registering a folder or database that already has a config and keeping its
  prefix, Cadet allows it even if another project of this home uses that prefix, prints a note, and
  reports the shared prefix in `cadet doctor`.

## Sources

A source is another machine's `cadet-server`, or a Todoist account that Cadet only reads
([todoist.md](todoist.md)). Add it once:

```bash
cadet source add studio --url https://studio.example.com     # asks for the token, not shown
cadet source add studio --url https://studio.example.com --token-stdin < token-file
cadet source add studio --url https://studio.example.com --token-env STUDIO_TOKEN
cadet source add todo --type todoist
```

`source add` asks the server for its projects first, and saves nothing if that fails. Each
project is then named `<source>/<project>` in `--project`, `CADET_PROJECT`, `cadet project use`
and JSON output, without an entry of its own in `config.toml`.

| Key | Meaning |
|---|---|
| `[sources.<name>] type` | Required source adapter type (`cadet` for a Cadet server, `todoist` for a Todoist account; `cadet source add --type` defaults to `cadet`). An unknown type fails closed and is left out |
| `[sources.<name>] url` | Base URL of the source. `source add --url` may be left out for a type with one fixed address |
| `[sources.<name>] account` | Optional account identifier required by multi-account adapters; mismatched accounts fail closed |
| `[sources.<name>] projects` | Optional list of project ids or `*` patterns to show (`source add --only <pattern>`). Missing means all |
| `[sources.<name>] exclude` | Optional list of project ids or `*` patterns to hide (`source add --exclude <pattern>`). Exclusions always win |
| `[sources.<name>] token_env` | Optional environment variable name holding the token |

In both `projects` and `exclude`, `*` matches any run of characters and everything else is literal
and case-sensitive; an invalid pattern is a config error naming the file and entry. Naming a project
that the client hides refuses with an error saying whether `projects` or `exclude` hides it.
`cadet source ls` warns when an `exclude` entry matches no project the server lists.

An older Cadet (before wildcard and exclusion support) silently ignores `exclude` (so excluded
projects remain visible there) and rejects a source whose `projects` contains `*` as an invalid
project id, leaving local projects and other sources usable.

A name has up to 64 ASCII letters, digits, `-`, `_` or `.`. Other projects stay usable if a source
has a bad configuration. If that source has a `rename` table, name the project explicitly with
`--project` or `<project>/<key>` until the configuration is readable again.

| Command | Effect |
|---|---|
| `cadet source ls` | Asks every source for its projects; shows Cadet server version and each Cadet project's storage type (`markdown`, `sqlite`, or `unknown`), the name the source gives a project when it differs from its id, errors, when it last answered, and when each project's tasks were last read |
| `cadet source token <name>` | Replaces the stored token after checking it |
| `cadet source add <name> --force …` | Replaces the source's settings |
| `cadet project add <source>/<id> …` | Creates a new project on the source's server (when the server allows remote project creation) |
| `cadet source rename <source>/<project> …` | Sets or clears a project's prefix and display name on this client |
| `cadet source rm <name>` | Forgets the source, its token, its project list and its cached tasks. Changes nothing on the server |

To create a project on a source from a client, run `cadet project add <source>/<id>` (with optional
`--prefix` and `--name`). Configured servers refuse creation until `allow_project_creation = true`
and `projects_dir` are set in `server.toml`; standalone servers allow it by default. If `<id>` does
not match this client's source filter or the server's sharing filter, the command refuses before
creating anything and says which filter blocked it. Pass `--force` to create it anyway:

- When created outside this client's `projects` filter in a terminal, Cadet offers to add `<id>` to
  `[sources.<source>].projects` in `config.toml`; accepting makes `<source>/<id>` appear straight
  away, while declining leaves `config.toml` unchanged. Without a terminal, Cadet prints the
  `cadet source add … --force` command instead.
- When an `exclude` pattern on this client hides `<id>`, Cadet names that exclusion rather than
  offering to add `<id>` to `projects`, because exclusions always win over `projects`.
- When created outside the server's sharing filter with `--force`, the project exists on the server
  but no client sees it; Cadet notes this and names the `server.toml` setting to update on the
  server. A client can never change the server's filter, delete projects, or edit an existing
  project's server settings.
- Names with `..`, slashes, or a leading `.`, as well as ids or prefixes already in use on the
  server (or when another local project's config on the server cannot be read to verify prefix
  uniqueness), are refused even with `--force`.

The CLI asks a source for its projects only in `source add`, `source ls`, `source token`,
`project add <source>/<id>` (when the created project is visible on this client),
`ls --all-projects`, and when a command names a project the source has not listed before
(the desktop app also refreshes sources on start, focus, and every 60 seconds; see
[Sources in the desktop app](#sources-in-the-desktop-app)). Commands
on local projects never contact a source, and neither does `project ls`: it shows the projects each
source listed last and when that was. `ls --all-projects` asks all sources at the same time,
shows cached tasks for one that is unreachable, names each one it leaves out, and still succeeds.
A source that accepts the connection but does not answer its project list counts as unreachable
after 15 seconds; each project read or write after that can take up to 30 seconds.
With `--unowned` or `--eligible` an unreachable source is left out. With `--all-projects`,
a broken or missing project is named on stderr and in JSON `warnings`, the remaining projects
are listed, and the command exits 1 so callers know the list is not complete.

A project that a source stops listing keeps its cached tasks and is marked in `project ls`,
because the server also omits a project it cannot read at that moment.
`cadet project rm <source>/<project>` forgets such a project.

A registered project whose id contains `/` keeps working, and hides a source's project of the same
id; `source ls` says so. Cadet refuses to create a new overlap.

### Renaming a source project

If a local project and `studio/work` both use `WORK`, give the studio project a prefix of its own.
The display name is optional. Each command changes just the settings you pass.

```bash
cadet source rename studio/work --prefix SWORK --name "Studio work"
cadet source rename studio/work --name "Studio notes"
cadet source rename studio/work --clear-name
cadet source rename studio/work --clear-prefix
cadet source rename studio/work --clear       # reset both
```

The first command writes this table in the client's `config.toml`. Use a nonempty prefix without
slashes, whitespace or control characters. Cadet trims the display name and requires at least one
character. Quote a source or project id containing a dot in the table header.

```toml
[sources.studio.rename.work]
prefix = "SWORK"
name = "Studio work"
```

The project id stays `studio/work`. The rename belongs to that id on this source and survives
`source add --force`, edits in Preferences and hiding the project with a filter. The CLI and
desktop app use it for the project's tasks, including cached tasks. The server and the cache
store the server's keys.
If the project is hidden or missing from the source's last list, `source rename` saves the setting
and tells you which project it could not find.

With the rename in effect, `SWORK-4` selects `studio/work` and `WORK-4` selects the local task,
even when `studio/work` is the current project. Both `studio/work/WORK-4` and `studio/work/SWORK-4`
work. So does `cadet --project studio/work show WORK-4`. Use `cadet depends add SWORK-5 4` for
a prerequisite in the same project. The same rules apply to `add --parent` and `parent set`.
For a parent or prerequisite in another project on the same server, use that project's prefix
on this client. A local task on this machine can also depend on a server task (using its client
prefix, `<source>/<project>/<key>`, or `<remote-project>/<key>`), in that direction only; server
prerequisites are verified live against their configured source or remote project and follow moves
across projects on the same source by stable UID. If the server is unreachable or the prerequisite
was deleted, the local task stays ineligible and `claim` is refused until verified or explicitly
removed (including offline with `cadet depends remove <KEY> <UID>`). Each task in a tree uses the
prefix of its own project.

`show` also gives the server's key. Where JSON has a changed key, including a parent or child,
it gives the client's key in the usual field and the server's in `server_key`. For `renumbered_from` the extra field is
`server_renumbered_from`. Tasks from a project with a custom display name also carry `project_name`.
When you set a client prefix, messages from the server are marked with “the server says” and
use its own keys. Text in titles and descriptions stays as written.
New transfer notices on the client give the full server key, such as `studio/work/WORK-4`.
Older notices give the server's key and name the project alongside it.

`source add`, `source ls`, `source rename` and `doctor` warn about shared prefixes and suggest
`source rename`. If a key matches multiple projects, use the full `<project>/<key>` form.
A new local project needs a free prefix.

Older versions of Cadet ignore the rename table and keep it when saving the source with
`source add --force`. On those clients, use `studio/work/WORK-4`.

### Sources in the desktop app

Preferences (`Cmd+,`) > Sources adds, edits and removes the same `[sources.<name>]` entries and
tokens as `cadet source`, including both `Only projects` and `Exclude projects` with `*` wildcards,
and for Cadet server sources shows server version and listed projects' storage types (`Markdown`,
`SQLite`, or `unknown`). Project list and task detail headers show Cadet remote projects' storage
type (`Remote · Markdown`, `Remote · SQLite`, or `Remote · unknown`), while non-Cadet adapters
omit Cadet-only version and storage metadata. The app looks at both files every two seconds, so a
change made by the
CLI or by hand appears without a restart. A name cannot be changed in the form.
Use `cadet source rename` to change a project's display name or prefix. The app uses those names
in the sidebar, task list, detail, search, prerequisite picker and copied keys.

When the address is plain HTTP to another machine, the form says so and sends the token only after
you press "Send Token over HTTP". For a source that was added elsewhere the app connects and shows
a standing warning in Preferences.

The app draws each source's projects from the last known state and then asks the source: at start,
when the window becomes active (at most every 10 seconds), on a manual refresh, and every 60
seconds while the window is active. Each time it makes one request for the list and reads each
listed project. A server that serves Markdown folders scans the whole folder for that.

| Shown | Meaning | What to do |
|---|---|---|
| unreachable | The server does not answer, or not within 15 seconds | Start it or check the network. The app keeps asking |
| token rejected | The server refuses the token | Enter a new one in Preferences |
| no token | No token is stored for this address, or the `token_env` variable is not set in the app. An app opened from the Dock or Finder does not see variables set in your shell | Store a token, or start `cadet-desktop` from a terminal |
| config error | The entry in `config.toml` cannot be used | Correct it there |
| not available, not served | The source answers, but not for this one project | Look at the project on its server. The other projects are not affected |
| access lost | The source no longer grants access to this project | Check permissions on the source; cached tasks remain readable |
| deleted on source | The source reported that this project was deleted | Cached tasks remain readable until the project is forgotten |
| rate limited | The source is throttling requests | Wait for it to recover; cached tasks remain readable |
| account mismatch | The credentials resolved to a different account than configured | Check the source's settings or credentials |

Once the desktop has read a project that supports background saving, you can keep editing it
through connection and token errors. Saved changes wait on this Mac and appear in **Task sync**
in the title bar. Projects without support for background saving require a connection to edit.
Adopting notes and opening the file in an editor work only on local Markdown projects; remote undo
works only on Markdown-backed projects served by a configured server with an individual server
identity while the source is online and no queued changes are waiting for that project.

## Remote credentials: `credentials.toml`

A single remote project registers with:

```bash
cadet project add work --backend remote --url https://cadet.example.com
# in a script:
cadet project add work --backend remote --url https://cadet.example.com --token-stdin < token.txt
# or name an environment variable instead of storing the token on disk:
cadet project add work --backend remote --url https://cadet.example.com --token-env CADET_WORK_TOKEN
```

If the remote project does not exist on the server yet, `project add` creates it on a standalone
server, or on a configured server that has opted in with `allow_project_creation = true` and
`projects_dir` in `server.toml` (otherwise a configured server refuses; with `--force` outside a
configured server's sharing filter, the project is created on the server without registering a
broken local entry because no client sees it until `server.toml` is updated). If the project
already exists and is served, `project add` attaches to it (pass `--force` with `--name`/`--prefix`
to update an existing project's metadata on a standalone server; configured servers refuse remote
config edits). Pass `--remote-project <remote-id>` when the local alias differs from the server's
project id.

Without either option Cadet uses a token it already has for this address, or asks for one without
showing it. `--token <token>` works too, but anyone on the machine can read it with `ps` while the
command runs, and the shell keeps it in its history.

Cadet stores the token in `<cadet home>/credentials.toml`, written atomically with Unix mode
`0600`. If that file is a symbolic link, the file it leads to is replaced and the link stays:

```toml
[projects.work]
url = "https://cadet.example.com"
token = "..."

[servers."https://cadet.example.com"]
token = "..."

[sources.studio]
url = "https://studio.example.com"
token = "..."
```

Token resolution order for a remote project:

1. `project.token_env` in `config.toml` (if configured, fails loudly when unset or empty; never
   falls through)
2. `credentials.toml` `[projects.<id>]`, only while its `url` matches the project's
3. `credentials.toml` `[servers."<normalized_url>"]`
4. `CADET_REMOTE_TOKEN` (if set and non-empty)

`CADET_REMOTE_TOKEN` names no server, so it goes to every remote project that has no token of its
own. When it is set and another token is used instead, Cadet says so on stderr. In versions up to
0.1.0 it came before the stored tokens.

After the address of a project in `config.toml` changes, its stored token is refused until you run
`cadet project add <id> --backend remote --url <url>`, which asks for one for the new address. A
different spelling of the same address (upper case, a trailing slash, the default port) changes
nothing. An entry without `url`, as versions up to 0.1.0 wrote it, gets the project's address the
first time the server accepts the token, with a note on stderr. A token from `token_env` is sent
to whatever address `url` names.

For a source:

1. `token_env` of the source (fails loudly when unset or empty)
2. `credentials.toml` `[sources.<name>]`, only while its `url` matches the source's. After the
   address in `config.toml` changes, or when `url` is missing here, the token is refused until
   you run `cadet source token <name>`. This holds only for a stored token: one from `token_env`
   is sent to whatever address `url` names, so check the variable when you edit `url` by hand
3. `credentials.toml` `[servers."<normalized_url>"]`

`CADET_REMOTE_TOKEN` is not used for sources: it names no server, so it would be sent to all of
them.

Cadet warns on stderr if an existing `credentials.toml` exposes group or other permissions
(`mode & 0o077 != 0`) or if a token is sent over non-loopback `http://`.

Cadet uses the proxy set in `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY`, except for a loopback
address, which it always reaches directly. A proxy can read a token sent over `http://`, and the
warning says when one is used. It cannot read one sent over `https://`.

## Desktop preferences and shortcuts

`cadet-desktop` stores its own configuration under the same Cadet home directory:

- **`desktop.toml`** (`crates/desktop/src/prefs.rs`): edited with `toml_edit` so unknown keys
  survive saves, and written via temp file and rename. Keys: `theme_mode` (`"system"`,
  `"dark"`, or `"light"`), `sidebar_collapsed` (bool), `sidebar_width` (integer pixels,
  clamped to `160..=440`), `last_nav` (`"smart:<view>"` or
  `"project:<id>"`), `hints_enabled` (bool), `list_hidden` and `list_fields` (see
  [What a list item shows](#what-a-list-item-shows)). If `desktop.toml` fails to parse, the app
  falls back to defaults, surfaces a banner, and blocks saving so a malformed file is never
  overwritten.
- **`desktop-shortcuts.toml`** (`crates/desktop/src/shortcuts.rs`): stores user overrides
  managed by `gpui-shortcutkit` and configured in Preferences (`Cmd+,`). Global quick capture
  (`QuickCapture` in `cadet.global`) is unbound by default and can be assigned there.
- **`CADET_GUI_EDITOR`**: overrides the command used by "Open in External Editor" in
  `cadet-desktop` (falling back to `open` on macOS or `xdg-open` elsewhere). Because the app opens
  a copy under `<cadet home>/edits/` outside the project folder and merges each save back into the
  task, an editor that only opens files inside its own folder (such as a vault-based notes app)
  will not find it.

### What a list item shows

Choose it in Preferences (`Cmd+,`) under **List**. The choice belongs to this user on this
computer and applies to the task list of every project and view, local or served by a source. It
is not part of a project and is not sent to a server. The sub-tasks and prerequisites on a task
page look the same with any choice.

```toml
list_hidden = ["tags", "priority"]
list_fields = ["review_ready", "points"]
```

- `list_hidden` names the built-in parts to leave out: `key`, `progress` (sub-task count),
  `prerequisites`, `tags`, `due` and `priority`. State, title and sync marks always stay,
  including the diamond of a new task that has no number yet.
- `list_fields` names custom fields to add, in the order they appear. Preferences offers every
  field that a loaded project declares and adds a newly chosen one at the end.

A field is shown as `name: value` with the name from `project.toml`. A task without a value, or
in a project without that field, shows nothing for it. Long names and values are shortened. When
the list is too narrow for the chosen fields that loaded projects declare, they move to a line
below the title. The row's accessible name has the same parts as the row.

Both keys are absent by default, and then the list shows every built-in part and no custom field.
Edit them by hand while the app is closed: it reads the file when it starts, and a later choice in
Preferences writes both lists as the app knows them.

## Project selection

`dirmatch::resolve` (`crates/cli/src/dirmatch.rs`) selects the current project; `cadet
project which` prints its answer and the reason.

1. `--project <id>` (pins the command to that project alone)
2. `CADET_PROJECT` (empty counts as unset; sets the current project)
3. A `dirs` pattern matching the working directory
4. The registry `default` (only when the working directory exists and can be read; from a removed
   or unreadable directory, Cadet refuses rather than falling back to the default)

Patterns: `*` matches within one path component and `**` across components. A pattern that
does not end in `**` also covers everything below it. Symlinks are resolved on both sides where
possible (so `/tmp/x` matches `/private/tmp/x` on macOS). When several projects match, the
pattern with more literal leading components wins; a tie between two projects is an error.

Commands that take a task key (`show`, `set`, `mv`, `done`, `claim`, `release`, `edit`, `rm`,
`depends`, `parent`, `tree`, and `transfer`) resolve the target project through `lookup::resolve_project_for_key`
(`crates/cli/src/lookup.rs`) using the rules in [Naming a task](#naming-a-task).

`cadet ls --all-projects` ignores selection and lists every registered project (projects that
lack a requested `--state`, `--field`, or `owner` field have no matches unless no project
knows it; a broken or missing project is named on stderr and in JSON `warnings`, and the
command exits 1 because the list is not complete).

## Naming a task

A command that takes a task acts on the one you named, or fails and changes nothing:

| You type | Meaning |
|---|---|
| `DEMO-12` | The task with exactly this key, or a kept old-prefix alias in `[project] prefix_aliases`. Without `--project`, resolves in the current project if `DEMO` is its own prefix, one of its aliases, or it holds a transfer record for `DEMO-12`; otherwise selects the single other local or cached remote/source project with prefix or alias `DEMO` (even from a folder with no project). `demo-12` is refused, and the error names `DEMO-12`. |
| `work/DEMO-12` or `studio/work/DEMO-12` | Explicitly selects `work` (or `studio/work`) and resolves `DEMO-12` there. Refused if `--project` names another project. |
| `12` | The key number 12 under the current project's own prefix, never a title. |
| `DEMO-`, `DEMO-12:`, `OTHER-3 x` | Refused: text that starts like a key is never matched against titles. |
| `Fix the lo` | The one task in the current project whose title starts with this text, in any case. More than one is an error. `cadet rm` and `cadet transfer` refuse titles. |
| an empty or blank argument | Always an error, so an unset variable in a script picks nothing. |

Additional project-lookup rules:

- With `--project <id>`, a command runs directly in `<id>` without refusing beforehand; if a bare full key is missing there and its prefix belongs to another known project, the error names that project and a working command.
- Without `--project`, `CADET_PROJECT`, directory matching, and the default all act as the current project. If the current project's config or transfer records cannot be read, Cadet refuses rather than guessing another project; pass `<project>/<key>` or `--project <id>` to name the target explicitly.
- When the current project is remote and a bare key matches another project's prefix, Cadet checks the current project's server (config, transfer record, and live tasks) before leaving it; if the server is unreachable, writes are refused naming `<project>/<key>`, while `show` may proceed from cache with the usual unreachable warning (which names the unreachable project, since the shown task may come from another one).
- A bare key is checked on the server only for the current project and the one the command then uses. A third project that took the key's prefix, or moved the key away, since your last sync is not noticed.
- Remote and source projects are discovered from `index.db` without extra network calls. A listed source project with a client prefix can match a bare key before its first sync. Otherwise a project with no cached config counts as unchecked. After syncing a remote target chosen by bare key alone, Cadet checks the prefix again and refuses the write if the prefix moved, naming `<project>/<key>` and `cadet ls --all-projects`.
- If multiple projects share a prefix (including an unreadable project whose prefix is known from `index.db`), Cadet refuses bare keys and lists `<project>/<key>` for each. The current project wins when it owns the prefix and none of the matches uses a client prefix override. Cadet also refuses and lists every match when the current project holds a live task with that exact key (freshly checked) or when another known project holds that exact key in `index.db` (using what Cadet last saw).
- If a write by bare key alone leaves the current project while another project could not be read or had no cached config, the write proceeds and warns on stderr which project(s) could not be checked for that prefix (reads print no warning; missing-key errors still name unreadable projects).
- When `depends add` or `depends remove` targets a task outside the current project (without `--project`), use a full key for the prerequisite or a UID for `remove`. If the task's project has a client prefix, a number selects a prerequisite in that project.
- Multi-key commands (`done`, `rm`, `transfer`) refuse before changing anything when keys belong to different projects.
- Plain-text output of a write outside the current project prefixes the key with `<project>/` (for example `work/DEMO-12 done`); JSON output keeps its existing schema, and plain-text output for the current project stays unchanged.
- `cadet undo` after a write outside the current project still offers the current project's last change; pass `cadet --project <id> undo` to take back a write in another project. On a remote Markdown project backed by a configured server with individual identities, `cadet undo` previews and confirms only your own most recent recorded change (and refuses `--force`).

A key's prefix counts here if a task or the project uses it, in any case, or if it is written in
capitals before a number.

## Project config: `project.toml`

Markdown projects keep it in the project folder; local-db projects next to the `.db` file;
remote projects store it on `cadet-server` (and cache the last reconciled copy in `index.db`
for offline `ls`/`show`). Parsed by `ProjectConfig::parse` (`crates/core/src/config.rs`).

```toml
[project]
id = "work"
name = "Work"
prefix = "WORK"

[tasks]
include = ["tasks/**/*.md"]
exclude = ["tasks/archive/**"]

[workflow]
states = ["todo", "doing", "blocked", "done"]
initial = "todo"
terminal = ["done"]

[workflow.transitions]
todo = ["doing"]
doing = ["blocked", "done"]
blocked = ["doing"]

[defaults]
due = "+7d"

[[fields]]
name = "size"
type = "enum"
values = ["s", "m", "l"]
required = true
default = "m"
```

- **`[project] prefix`** and **`[project] prefix_aliases`** form the keys (`WORK-12`). `prefix` is trimmed and must not be empty.
  `cadet project add` derives it from the first four ASCII letters and digits of the id,
  uppercased, unless `--prefix` is given. Creating a new project or renaming an existing
  project's prefix refuses any prefix already used (case-insensitively) as an active prefix or alias by another project of this
  Cadet home, including the known prefixes of visible source projects on this client.
  `cadet doctor` reports shared prefixes. Use `cadet project prefix rename` to change a project's
  prefix without stranding existing tasks ([Renaming a project prefix](#renaming-a-project-prefix));
  editing `prefix` by hand still leaves existing tasks on the old prefix
  ([limitations.md](limitations.md#configuration-and-commands)). `prefix_aliases` lists previous
  prefixes kept by `cadet project prefix rename` so old keys continue to resolve across commands,
  transfers, and index rebuilds.
- **`[tasks]`** *(optional, Markdown backend)*: `include` and `exclude` lists of `/`‑separated glob patterns relative to the project folder ([storage.md](storage.md#which-files-are-tasks)). Omitting `include` (or setting `include = []`) includes all `.md` files; exclusions always win over inclusions. Malformed patterns (empty, absolute, `..`, trailing `/`, backslashes, or invalid glob syntax) fail to load and name `project.toml`. The legacy `match` key is accepted and ignored for compatibility with existing configurations. Filtered files stay untouched on disk and disappear from task lists; removing the filter brings them back with their original `uid` and `key`. Creating a new task refuses if the top-level `<slug>.md` filename is filtered out by `[tasks]`.
- **`[workflow]`**: `states` in display order (`cadet ls` groups by it); `initial` for new
  tasks; `terminal` states are hidden from `cadet ls` unless `--all` or `--state` is given.
  Without a `[workflow.transitions]` table any move is allowed; with one, a state missing
  from it can move nowhere. Creating a task in a declared state is allowed, subject to project rules.
- **`[priorities]`** *(optional)*: `values` (highest first) and `default` (must appear in
  `values`). Omitting the table gives `values = ["high", "normal", "low"]` with
  `default = "normal"`. Names follow the same rules as state names and must be unique ignoring
  case; input ignores case and stores the declared spelling. Unknown priority values in task files
  or databases read as the project's default and stay untouched until priority is explicitly set.
  Across projects (such as the desktop app's cross-project views), priorities order
  by distance from each project's own default (`high` one step above default ties across projects,
  and a value two steps above default sorts above both). An invalid `[priorities]` table fails to
  load and names the config file.
- **`[rules] require_hold_reason = true`** *(off by default)* requires a nonblank `hold_reason`
  whenever a task is created in, transferred into, or moves into the state named `blocked`.

  Declare `hold_reason` as a `string` or `text` custom field (typically `required = false`).
  Provide the reason with `--set hold_reason=...` when creating a blocked task, or run
  `cadet set <key> hold_reason=...` before moving an existing task into `blocked`.

  Tasks already in `blocked` can still be edited and moved out of `blocked` without a reason.
  Administrative batch moves (`state rm --move-to`, `state rename`, `doctor repair-state`) check
  all affected tasks before writing.

  ```toml
  [rules]
  require_hold_reason = true

  [[fields]]
  name = "hold_reason"
  type = "text"
  required = false
  ```

- **`[[fields]]`**: `type` is one of `string` (or `str`), `text`, `int`, `float`, `bool`,
  `date`, `datetime`, `enum` and `list<string>`; it defaults to `string`. `datetime` values
  require an RFC 3339 timestamp with a UTC offset (such as `2026-08-10T14:30:00Z` or
  `2026-08-10T14:30:00+02:00`). An `enum` lists its
  options under `values` (or `choices`). A field name may not repeat or reuse a built-in name:
  `uid`, `key`, `title`, `state`, `created`, `updated`, `due`, `priority`, `tags`, `body`,
  `renumbered_from`, `possible_duplicate_of`, `depends_on`, `parent`. Existing projects that declared
  a custom `depends_on` or `parent` must rename that field before upgrading ([`depends_on`](storage.md#upgrading-a-custom-depends_on-field), [`parent`](storage.md#upgrading-a-custom-parent-field)).
  Creating a task or transferring one into a project checks every declared and required field in
  full (`validate_task`). Editing an existing task checks title, key prefix, workflow state, and
  tags, and of the declared fields only those that changed between the old and new task, including
  a removed required field (`validate_task_edit`), so a pre-existing invalid value or newly added
  required field does not block claiming, moving, completing, linking, or repairing one field at a
  time.

  `default` *(optional)* is the value a new task gets when none is given. Cadet writes it into the
  task, so a later change of the default leaves existing tasks as they are. It has the type of the
  field: a string for `string`, `text` and `enum`, a number, `true` or `false`, a list of strings,
  or a fixed date (`2026-08-10`, quoted or not; relative dates such as `+7d` work only for
  `[defaults] due`). A default that is empty, has another type or is not among the `values` of an
  `enum` stops the project from loading and names the field.

  - `cadet add` needs no `--set` for a required field with a default, and `cadet add --interactive`
    offers it. The desktop app's New Task form shows required fields with their default selected.
    Optional fields get their default without being shown; clear one afterwards with
    `cadet set <key> <field>=`.
  - Only new tasks get defaults. Edits, hand-written files that Cadet adopts, and transfers do
    not: a transfer into a project whose required field the task lacks is refused, also when the
    field has a default.
  - `cadet-server` adds missing defaults to tasks created by older clients
    ([server.md](server.md#client-versions)). Earlier versions of Cadet ignore `default` and leave
    it in the file.

  `label` *(optional)* is the name the desktop app shows people: task rows, task details,
  New Task / Quick Create, Preferences and accessible names use it, while keys, commands
  (`cadet show`, `--field`, `--set`), JSON output and task files keep the `name`. It is trimmed
  and must be one line without control characters; a blank `label` counts as absent, and so
  does no `label` at all, in which case the app shows the `name`. Each task uses its own
  project's label, also in combined lists. When several loaded projects declare the same field,
  Preferences shows the label only while they agree on it, otherwise the stable `name`. A label
  never has to be unique: when two offered fields would show the same text — in Preferences or
  in one project's own editors — Cadet appends the key in parentheses (`Risk (risk_high)`), and
  a label that collides with another field's bare `name` is qualified the same way. Projects
  served from another machine carry their label with the rest of the config, and older versions
  of Cadet that do not know `label` keep reading and editing a project that has one.

`cadet done` (and marking a task done in `cadet-desktop`) uses `done` when `done` is in
`workflow.terminal`, otherwise the sole terminal state. When several terminal states remain,
interactive CLI and desktop sessions ask which one to use, while non-interactive scripts get an
error pointing to `cadet mv <key> <state>`. When `workflow.terminal` is empty, completion reports
that no terminal states are configured. Transition rules and open sub-task checks still apply.

A new project starts from the registry `[workflow]` if one is set, otherwise from the built-in
template (`TEMPLATE` in `crates/cli/src/main.rs`: `todo`, `doing`, `blocked`, `done`).
`cadet project add --force` on an existing config rewrites only `id`, `name` and `prefix` and
keeps everything else in the file, comments included (`render_project_toml` in
`crates/cli/src/project.rs`). Cadet replaces `project.toml` in one step and keeps its mode, so a
command that dies while writing leaves the old text. A link to it stays, and the file it leads to
is replaced.
A Markdown folder already holding more than 50 `.md` files needs `--yes` or a confirmation at
the prompt, since every task-shaped note in it becomes a task, and a folder the scan cannot
read completely is refused.

## Due dates and defaults

Wherever a due date is typed (`add --due`, `--set due=`, `set <key> due=`, `[defaults] due`),
Cadet accepts `2026-08-10`, `today`, `tomorrow`, `10d`, `+10d`, `1w`, or a month and day such
as `aug10` (the next such date on or after today). Other ISO 8601 spellings `jiff` parses,
such as `20260810`, are accepted too; the unpadded `2026-8-10` is refused, although a file that
already holds it reads as a date ([storage.md](storage.md#read)). Every form is stored as its
canonical spelling, `YYYY-MM-DD` for an ordinary year (`resolve_due` and `validate_due`).
Relative forms resolve against the local calendar day. A default stays relative: `+7d` in a
config means seven days from whenever the task is created.

`--due-before` and `--due-after` take a date and read it as leniently as a file does.

A new task's due date is the first of: `--due` or `--set due=`, the project's `[defaults] due`,
the registry's `[defaults] due`. `--no-due` skips all of them (`select_due_for_new_task` in
`crates/core/src/due.rs`). A default that does not parse fails when the config is loaded.

## Changing a workflow

Use `cadet project state add|rm|rename|set-default` rather than editing `[workflow]` by hand.
`rm --move-to <state>` and `rename` move the tasks first. A task whose state is no longer
declared is stranded: every ordinary write refuses it. `cadet doctor` lists stranded tasks and
`cadet doctor repair-state <from> <to>` moves them.

`state rm`, `state rename` and `repair-state` enumerate the tasks to move from a fresh
reconcile, and refuse when that reconcile held any row back from the list or rejected the scan
([reconcile.md](reconcile.md#running-out-of-key-numbers)): moving around a short listing would
strand the rows it missed. `rename` enumerates before it declares the new state, so a refusal
leaves the workflow unchanged. Within one Cadet home, a workflow edit holds the project lock while it
checks the workflow, finds and moves affected tasks, and writes the final state list.
Interactive removal releases the lock while asking for a destination and checks the
workflow and tasks again after the answer.

## Changing priorities

Use `cadet project priority ls|add|rm|rename|set-default` to manage a project's `[priorities]`
table:

- `add <value> [--after <p> | --before <p>]` inserts a priority value in the list (defaulting to
  last / lowest).
- `rm <value> [--move-to <p>]` refuses while tasks hold `<value>` unless `--move-to` is given
  (or answered at a terminal). The project's default priority cannot be removed until another
  default is set.
- `rename <from> <to>` updates every task that holds `<from>` (leaving Markdown files without a
  `priority:` line and tasks with undeclared priorities untouched).
- `set-default <value>` changes this project's default priority for new tasks and for tasks with an
  omitted or undeclared priority (unlike `cadet project state set-default`, it affects only this
  project, not future projects).

As with states, priority commands run on the machine that stores the project (local backends and
standalone servers; configured servers refuse remote config edits). `cadet undo` does not take back
changes to `project.toml`, so after `rename` or `rm --move-to` it refuses to put tasks on a priority
the project no longer has; declare the priority again first (or pass `--force` as the message says)
to undo the move.

## Renaming a project prefix

Use `cadet project prefix show|rename|undo` to change a local project's actual key prefix without
stranding existing tasks:

```bash
cadet project prefix show [id]
cadet project prefix rename <NEW_PREFIX> [id]
cadet project prefix undo [id]
```

- **Local stores only**: works on `markdown` and `local-db` projects. Remote and source projects
  refuse prefix rename and undo — run the command on the machine that stores the project. Client
  display overrides (`cadet source rename <source>/<project> --prefix <prefix>`) are separate and
  only change how keys are shown on that client without changing the project's stored prefix or
  tasks.
- **Stable identity and lasting aliases**: every existing task keeps its `uid`, numeric key
  number, relationships (`depends_on`, `parent`), filename, and `updated` timestamp; only its key
  prefix changes, and the old prefix is appended to `[project] prefix_aliases` in `project.toml`.
  Old keys keep working in `show`, `set`, `mv`, `done`, `rm`, `claim`, `release`, `edit`,
  `depends`, `parent`, `tree`, and `transfer` (bare, `<project>/<key>`, and `--project`), and
  survive deleting and rebuilding `index.db`. Future task numbering continues above all live and
  transferred numbers across both the active prefix and its aliases.
- **Avoiding partial migrations**: Cadet checks for prefix collisions (against other projects'
  active prefixes and aliases as well as intra-project live keys and transfer records), open
  transfers, unreadable or incomplete files, duplicate task copies, and writability before writing
  any task or config change.
- **Recovery and undo**: a durable journal under `<cadet home>/migrations/` tracks an in-flight
  rename so normal writes, transfers, `project rm`, and workflow/priority config edits stop cleanly
  if a rename is interrupted. `cadet doctor` reports an open rename with commands to either finish
  it (`cadet project prefix rename <NEW> <id>`) or roll it back (`cadet project prefix undo <id>`).
  After completion, `cadet project prefix undo` reverses the last rename (on both `markdown` and
  `local-db`, preserving later edits to existing tasks, and refusing if new tasks or transfers were
  created under the new prefix). On `markdown`, a freshly completed prefix rename is also recorded
  in one Git safety-net commit (including `project.toml`), so plain `cadet undo` reverts it too.
