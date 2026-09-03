# Cadet

Cadet is a local-first task manager whose canonical data lives in a project-selected backend.
It keeps a disposable SQLite read index so commands stay fast while backend data remains recoverable and portable.

The workspace contains a pure domain crate, application orchestration, two backends, the read index, and a CLI:

- `crates/core` — tasks, workflows, validation, identity, and backend/index contracts.
- `crates/app` — reconciliation, writes, deletion safety, and optional Git safety.
- `crates/backend-markdown` — one Markdown file per task.
- `crates/backend-local-db` — canonical SQLite storage with cursor deltas.
- `crates/store-sqlite` — disposable local read index.
- `crates/cli` — the `cadet` command.

Start with [the architecture](docs/architecture.md), then read the relevant [Markdown](docs/backends/markdown.md) or [local database](docs/backends/local-db.md) backend contract.
Deletion and collision protections are documented in [sync safety](docs/sync-safety.md); known gaps are in [the roadmap](docs/roadmap.md).

## Development

```bash
just check
just test
```
