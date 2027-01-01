# Cadet

Tasks that live in your files. Cadet is a Rust workspace containing the `cadet` CLI, the
`cadet-desktop` GPUI app, and its core, backend, storage, and app crates. The Markdown
backend reads and writes hand-editable task files; the local-database backend stores tasks
only Cadet writes.

## Commands

| Command | Description |
|---------|-------------|
| `just setup` | Prepare dependencies and hooks, then run doctor. |
| `just doctor` | Verify required tools and Git hooks. |
| `just run <args>` | Run the `cadet` CLI without installing it. |
| `just run-app` | Run the `cadet-desktop` GPUI app without installing it, from an optimised build. |
| `just run-app-debug` | Run `cadet-desktop` from the unoptimised debug build, for debugging. |
| `just check` | Run the full workspace test, clippy, and formatting checks (macOS / GUI). |
| `just check-cli` | Run CLI/core checks excluding `cadet-desktop` (Linux CI). |
| `just test-todoist-live` | Read a real Todoist account; needs `CADET_TODOIST_TEST_TOKEN`. Never part of `just check` or CI. |

`just check` is the gate: tests, clippy with `-D warnings`, and `cargo fmt --check`. Run
it before calling any change done. `just test`, `just lint`, and `just format` run the parts.
`just run ls --all` exercises the dev build without installing.

## Gotchas

- Cadet resolves its registry home in order: `$CADET_HOME`, `$XDG_CONFIG_HOME/cadet`, then `~/.config/cadet`.
- Every task command, `cadet ls` and launching `cadet-desktop` included, reconciles first and can write to a project's files. Set `CADET_HOME` to a scratch directory before `just run`, `just run-app` or `just run-app-debug`, or the dev build works on the real registry.
- `crates/desktop` registers `CadetAssets`, which serves the logo and falls back to `gpui_kit_assets::AllAssets` (not `Assets`) so all Lucide SVG icons resolve, binds `?` as `"shift+/"` (because `gpui-shortcutkit` unshifts `?` on US keyboards) and Delete as `"shift+cmd+backspace"` (leaving `cmd+backspace` free for text inputs), and uses `ProjectWatcher::new_polling` in automated tests while production uses `notify::recommended_watcher`.

## Comments

Default to zero comments. Names and signatures are the documentation.

Never write `///` doc blocks, multi-paragraph docstrings, or multi-line comment blocks. Do
not narrate what a change does, restate what the code already says, or explain why some
alternative was rejected. That belongs in the commit message.

Reserve a single terse `//` line for what a careful reader would otherwise get wrong: a
workaround for a specific bug, a surprising invariant, an ordering that has to hold. Never
comment on what is not there.

This governs new code. Leave existing comments alone unless asked to change them.

## Commits

Three types, no scopes: `feat` when a user notices something new, `fix` when something was
broken, `chore` for everything else. Write `feat: add the json flag`, never `feat(cli):`.

Subject only. Add a body only when asked, and then say what was done, in at most four
sentences.

## Tests

Assert what the code does, not what it does not do. An assertion that some string is
absent passes for every wrong implementation that also happens not to print it. A negative
assertion earns its place only when the absence is the behaviour under test and names the
specific thing that would otherwise have happened.

`crates/core/src/conformance.rs` holds the suite both backends must satisfy. Behaviour that
every backend shares belongs there rather than duplicated per backend.

## Code that writes data

Most data-loss bugs found so far broke one of these rules.

- A write changes only what the command asked for. A value that is unchanged or could not be
  read keeps its text, and only the values the command sets are checked.
- Send a change to a list, a file or a whole task as what to add and what to remove, applied to
  the value read again under the lock. Where that is not possible, send the revision the person
  saw. Never fetch a new revision only to make an old copy pass.
- Every write to a task file is recorded for undo, or says that it was not: the CLI on stderr, a
  server in its log and its answer. If a step after the write fails, record what was written, then
  report the failure.
- Only `NotFound` means that something is not there. Any other error names its path and stops
  the write. Do not use `.ok()`, `unwrap_or_default()` or `Err(_)` on the result of I/O, Git, SQL
  or a parse in code that goes on to write.
  The safety net is the exception: its errors never stop a task write. The command warns, and undo
  treats the change as not recorded.
- Ask people first. Then lock, read again, write, unlock, and print last. No lock is held while
  waiting for a prompt, an editor or a pipe.
- Once a write has landed, a later problem is a warning beside the success. If it is not known
  whether the write landed, say so.

## The Markdown file contract

Reading a task file never changes its bytes, and a write keeps the author's own text for
every key it is not about, whether or not Cadet can read the value. The "Markdown read and write
contract" section of `docs/storage.md` states the contract in full; keep it true and keep it
current when you change the backend.

## Docs

`docs/overview.md` indexes the design docs: architecture, reconciliation, storage formats,
configuration, limitations, and decision records.

`docs/limitations.md` records current limitations, not planned work. When you find a real gap
you are not fixing, add it there in the style of its neighbours.
