# Markdown backend

The Markdown backend stores project configuration in `project.toml` and one task per Markdown file with YAML frontmatter.
Folders may also contain ordinary notes; the project task matcher decides which files enter Cadet's model.

## Write contract

Cadet edits only the byte ranges for frontmatter fields it changes.
It preserves comments, field ordering, quoting, unknown and nested fields, and the Markdown body.
It never parses a complete task into a generic YAML value and reserializes the file.

The write path uses a temporary sibling file and rename.
Reconciliation never rewrites a file merely because formatting differs.

Filenames are cosmetic and may change independently of identity.
The immutable `uid` is authoritative; the human-facing key may be renumbered after deterministic collision resolution.

## Git safety

The optional safety repository uses an external Git directory with the project folder as its work tree.
Cadet stages only paths it wrote and snapshots pre-existing user edits before an undo operation.
The Git layer is a recovery aid, not the canonical task store, and does not justify rewriting unrelated files.
