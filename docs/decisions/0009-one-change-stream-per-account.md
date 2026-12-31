# 0009: A provider account has one change stream

**Status:** accepted
**Date:** 2026-12-31

## Context

[0007](0007-sources-of-projects.md) expected sources other than Cadet servers. Todoist reports the
changes of a whole account in one answer with one checkpoint. Cadet stores rows and cursors per
project, so saving such an answer project by project could leave a moved task in two projects or in
none, and a checkpoint ahead of the rows it stands for.

## Decision

- The provider's records and the checkpoint are kept once per source in `index.db`. A project's
  rows are computed from them.
- One transaction writes the records, the project list, all affected projects and then the
  checkpoint. It applies only if no other process has moved the stream on since the request began.
- A task that is missing from an answer is not deleted. Only an explicit deletion removes it, and
  only a recorded completion marks it `done`; anything else is `unlisted`.
- The first such source, Todoist, is read-only and accepts only the official address.

## Consequences

- The records are stored twice, as the provider sent them and as Cadet's rows. `index.db` stays
  disposable: without it the next refresh reads the account once in full.
- Every project of an account is refreshed together, also when a command needs one of them. A
  refresh from the last few seconds is reused.
- Writing to Todoist will need its own decision on how a sent change and the stream are reconciled.
