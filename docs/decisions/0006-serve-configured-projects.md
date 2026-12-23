# 0006: The server can serve the machine's own projects

**Status:** accepted
**Date:** 2026-12-23

## Context

`cadet-server` kept its own database, so tasks in a machine's Markdown folders and local-db files
could be reached from another machine only by moving them into the server. People working on
two machines need to edit the same tasks, in the place they already live, while local commands
keep working on that machine.

## Decision

- A new installation serves the projects in the machine's Cadet registry. The server opens them
  through the same registry, project lock, index and `App` as the CLI.
- Every request takes the project lock, reconciles, and then acts. A project that cannot be
  read completely answers `503`; clients never receive a partial list.
- The server repeats the checks a local command makes: revision, workflow, fields,
  prerequisites, ownership and deletion references. A client names its operation (edit, claim or
  release) so the server knows which checks apply, and an update that names none is refused.
- A new task must use a key number the server reserved for it.
- Projects are created, removed and configured only on the machine that stores them.
- The set of served projects is fixed at startup, and the default address is loopback.
- `--db` still selects a standalone database, and an existing `./cadet.db` keeps being served
  when nothing is selected.

## Consequences

- Local and remote commands can run at the same time without sharing keys or losing writes.
- Clients older than this change can read, add and delete on such a server, but not edit.
- A remote command on a Markdown project costs several folder scans.
- An editor or sync tool does not take the project lock, so the limits on external edits are the
  same as for local commands.
