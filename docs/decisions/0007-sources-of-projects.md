# 0007: Another machine's Cadet is a named source

**Status:** accepted
**Date:** 2026-12-24

## Context

Since [0006](0006-serve-configured-projects.md) a machine can serve its own projects, but every
other machine had to attach each of them by hand and choose a local id for it. A project added on
the serving machine stayed invisible until someone attached it too. Other kinds of task store,
such as Todoist, are expected later and will also bring many projects at once.

## Decision

- A source is one `[sources.<name>]` entry in `config.toml` with a `type`. The only type is
  `cadet`. Each project it serves is called `<name>/<project>` wherever a project id is used.
- A source's projects are never written to the registry. They are kept apart from the local ones,
  so `cadet-server` cannot serve them onward.
- A source is asked for its projects only by `cadet source add`, `cadet source ls`,
  `cadet source token`, `cadet ls --all-projects`, and by a command that names a project the
  source has not listed before. Every other command, `cadet project ls` included, uses the list
  saved in `index.db`.
- A source that is unreachable, rejects its token, or has a `type` this version does not know
  is reported by name and leaves local projects and other sources working.
- A project missing from a listing keeps its cached tasks, because a server also leaves out a
  project it cannot read for a moment. `cadet project rm <name>/<project>` forgets it.
- A stored token is tied to the address it was given for and is refused for any other. A token
  from `token_env` follows the configured address, as the user manages both. The general
  `CADET_REMOTE_TOKEN` variable is not used for sources, since it names no server.
- An id containing `/` that is already in the registry keeps working and wins over a source's
  project. Creating a new overlap is refused.
- Opening, discovery, tokens and edits live in `crates/sources`, which reports warnings and typed
  errors to its caller and prints nothing, so the desktop app can use it.

## Consequences

- A project added on the serving machine appears here after that server restarts, with no change
  on this machine.
- `[projects.<id>] backend = "remote"` entries keep working beside sources, and are still the way
  to create a project on a standalone server or to choose its local id.
- Changing a source's `url` means giving its token again.
- Directory patterns (`dirs`) cannot select a source's project.
