# 0008: Keep queued task changes in a private SQLite database

**Status:** accepted
**Date:** 2026-12-27

## Context

An offline task change is user data as soon as the client reports it saved. The
index is a disposable view of the last server snapshot. Two processes sharing a
home need to see the same saved changes and agree on which one sends each request.

## Decision

Keep the outbox at `<cadet home>/outbox/changes.sqlite3`, with format version 1 and
fully synchronized SQLite commits. Each record names the source, a fingerprint of
its configured address, the server project ID and the task UID. The store holds
task values and send state. Credentials are resolved for each connection through
the source's existing configuration.

An outbox lock per project covers sending and recovery across processes. Each
step explicitly unlocks the file on exit so a child between fork and exec
cannot keep the project busy. SQLite transactions cover the local state
transitions and finish before network I/O.
The sender commits the conditional request before writing to the server and
records a confirmed write before publishing its new state to the disposable index.

## Consequences

Rebuilding the index preserves waiting changes and problems. Older clients ignore
the separate database. A client reports damaged or unsupported formats and leaves
the database in place. A lost key-reservation response or an abandoned creation can
leave a gap in server numbering. The sender reuses a recorded reservation on retry.
