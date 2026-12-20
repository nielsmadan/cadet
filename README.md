# Cadet

Cadet is a local-first task manager for the command line. Each project keeps its tasks in a
backend chosen when the project is created:

- **markdown**: a folder of notes, one file per task with YAML frontmatter. The files stay
  hand-editable and can sit inside an Obsidian vault or a synced folder.
- **local-db**: a single SQLite file that only Cadet writes.

The backend holds the real data, so it stays recoverable and portable. A local SQLite index
keeps commands fast and can be deleted at any time: the next command rebuilds it from the
backends.

## Install

Cadet needs a Rust toolchain. `git` is optional; Markdown projects use it to record every
change Cadet makes, which is what `cadet undo` reverts.

```bash
just install      # cargo install --path crates/cli --locked --force
cadet --version
```

## Quick start

```bash
cadet project add demo --path ~/notes/demo/tasks
cadet add "[bug] Fix the login redirect | Users land on a blank page" --due tomorrow --priority high
cadet add "Write the release notes"
cadet ls
cadet mv DEMO-1 doing
cadet done DEMO-2
cadet undo
```

`[bug]` in a title becomes a tag, and the text after ` | ` becomes the task body. Tasks get keys
such as `DEMO-1`; a command also accepts the bare number or the start of a title. The first
project added becomes the default; `cadet project use <id>` changes it, `--project <id>` picks
one for a single command, and `cadet project dirs <id> --add <dir>` selects a project whenever
Cadet runs inside that directory.

Run `cadet --help` or `cadet <command> --help` for every command and flag.

## Claiming work

For automated pickup, declare an optional string field named `owner` in the project config:

```toml
[[fields]]
name = "owner"
type = "string"
required = false
```

Use `cadet ls --state ready --unowned --json` to list candidates, then re-read the task
and use its key and UID with the project's own state names. For a workflow with `ready`
and `doing`:

```bash
cadet claim FLEET-1 --uid "$uid" --owner alice --from ready --to doing --json
cadet release FLEET-1 --uid "$uid" --owner alice --from doing --to ready --json
```

Claim succeeds only when the UID and current state match and `owner` is absent. Release
requires the same UID and current state and an exact owner match. Both change state and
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
ambiguous; a cloud placeholder or a failed scan makes the command fail. It performs one
additional backend scan and requires the optional string `owner` field above. A pending
key renumber can still make a listed key fail on re-read; retry after reconciliation.

Success exits 0; `--json` returns the same versioned task object as `show --json` on
stdout. A conflict, invalid input, disallowed transition or backend error exits nonzero,
prints an error to stderr, and does not return a success receipt. Warnings can also appear
on stderr after a successful write. All competing Cadet processes must use the same
`CADET_HOME` and project ID to share the project lock. External editors and separate Cadet
homes do not share that lock.

## Documentation

[docs/overview.md](docs/overview.md) indexes the design docs: architecture, reconciliation,
storage formats and the Markdown file contract, configuration, known limitations, and the
decision records.

## Development

The workspace holds a pure domain crate, application orchestration, two backends, the read
index, and the CLI:

- `crates/core`: tasks, workflows, validation, identity, the `Backend` trait, and the index view identity resolution reads.
- `crates/app`: reconciliation, writes, deletion safety, and the optional git safety net.
- `crates/backend-markdown`: one Markdown file per task.
- `crates/backend-local-db`: canonical SQLite storage with cursor deltas.
- `crates/store-sqlite`: the disposable local read index.
- `crates/cli`: the `cadet` command.

```bash
just setup        # fetch dependencies, install git hooks, run doctor
just check        # tests, clippy with -D warnings, cargo fmt --check
just test         # tests only
just run ls       # run the dev build without installing it
```

Every task command reconciles first and can write to project files, so set `CADET_HOME` to a
scratch directory before `just run`.

## Release tooling

`just release --dry-run` previews the curtains release; publication is performed separately.
`just build-release` builds the four supported Rust targets, assembles a universal macOS binary
and two Linux binaries in `dist/`, and writes `SHA256SUMS`. Pass target triples to build a
subset; both macOS targets are required for the universal binary. The targets and any cross
linkers must already be installed.

For CI, `just check-dist binaries` assembles downloads laid out as
`binaries/binary-<target>/cadet` for `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`aarch64-unknown-linux-gnu`, and `x86_64-unknown-linux-gnu`. Run it on macOS: it needs
`lipo` and checks that the universal binary's `--version` matches the workspace version.
The resulting files are `cadet-macos-universal`, `cadet-linux-aarch64`,
`cadet-linux-x86_64`, and `SHA256SUMS`. A publishing workflow must also compare that
version with the release tag and check each Linux binary on a compatible runner.
