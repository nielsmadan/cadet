# 0003: Splice Markdown frontmatter instead of re-serialising it

**Status:** accepted
**Date:** 2026-08-01 (`435d8bc`); amended 2026-12-29

## Context

Markdown task files are the user's own notes. They carry comments, keys Cadet knows nothing
about, the user's formatting, and filenames that other notes link to. Parsing a file into a YAML
value and writing it back would reorder, reformat or drop all of that.

## Decision

- Cadet edits frontmatter line by line: it replaces, appends or removes only the keys it owns
  and the project's declared fields, and leaves every other byte alone
  (`crates/backend-markdown/src/frontmatter.rs`).
- Only declared fields are read into a task, so an undeclared key can never be deleted by a
  write.
- A task file keeps the name it was created with; a later title change does not rename it.

## Consequences

- Hand edits, comments and unknown keys survive every write.
- Only keys a write actually changes take Cadet's formatting (for example, a changed `title` is
  written double-quoted); unchanged keys keep their author-written text, even when Cadet cannot
  read them.
- Cadet reads a subset of YAML: scalars, inline and block lists. Nested maps are preserved but
  never interpreted, and scalars are trimmed.
