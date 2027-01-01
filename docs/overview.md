# Cadet docs

Current gaps in the code are listed in [limitations.md](limitations.md).

| To understand | Read |
|---|---|
| The source-of-truth boundary, the crates, and how commands and desktop requests run | [architecture.md](architecture.md) |
| How the index converges with a backend: identity, safety guards, collisions, the key ceiling, undo | [reconcile.md](reconcile.md) |
| The Markdown task file and its read and write contract, the git safety net, local-db, remote and index schemas | [storage.md](storage.md) |
| The `cadet-server` HTTP server: deployment, config, WAL backups, security, API and `Storage` trait | [server.md](server.md) |
| The source adapter contract, capabilities, account bindings, and minimal steps to add a provider | [source-adapters.md](source-adapters.md) |
| Reading a Todoist account: setup, what is shown and how it stays current | [todoist.md](todoist.md) |
| The Cadet home, the registry, sources, `credentials.toml`, desktop preferences and shortcuts, project selection, `project.toml`, due dates | [configuration.md](configuration.md) |
| What the code does not handle yet | [limitations.md](limitations.md) |
| Why the core design choices were made | [decisions/](#decisions) |
| External task managers Cadet may map to | [reference/](#reference) |

## Decisions

Append-only. A replaced decision keeps its body; only its status line changes to point at the
record that supersedes it.

- [0001](decisions/0001-disposable-index.md): the backend is canonical; the local index is disposable
- [0002](decisions/0002-uid-identity-and-display-key.md): a permanent uid for identity, a renumberable key for display
- [0003](decisions/0003-splice-markdown-frontmatter.md): splice Markdown frontmatter instead of re-serialising it
- [0004](decisions/0004-git-safety-net-outside-the-project.md): a git safety net outside the project folder
- [0005](decisions/0005-wait-before-destructive-reconcile.md): reconcile waits before any destructive or unrequested write
- [0006](decisions/0006-serve-configured-projects.md): the server can serve the machine's own projects
- [0007](decisions/0007-sources-of-projects.md): another machine's Cadet is a named source
- [0008](decisions/0008-private-task-outbox.md) gives queued task changes a durable store

## Reference

Verified findings about other products, kept for future connectors.

- [jira.md](reference/jira.md): Jira's default workflows, work types and hierarchy
- [task-manager-survey.md](reference/task-manager-survey.md): structural models of Trello, Todoist, Linear, GitHub Issues and others
