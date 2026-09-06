# Markdown backend

The Markdown backend stores project configuration in `project.toml` and one task per Markdown file with YAML frontmatter.
Folders may also contain ordinary notes; the project task matcher decides which files enter Cadet's model.

## Read contract

Cadet reads a `due` scalar that names a calendar date as that date's canonical spelling in the task model.
That covers the extended, basic, and expanded-year ISO 8601 calendar-date spellings — `2026-08-10`, `20260810`, `+002026-08-10` — unpadded forms such as `2026-8-10`, and the time-bearing and zoned spellings `jiff::civil::Date` parses: `2026-08-10T14:30`, `2026-08-10 14:30`, `2026-08-10[America/New_York]`, and `2026-08-10T00:00:00+02:00`.
A trailing `Z` is the exception: `jiff::civil::Date` rejects a Zulu offset where it accepts the numeric `+02:00`, so `2026-08-10T00:00:00Z` is not read as a date at all.
That is the exact shape of Cadet's own `created:` and `updated:` lines, so copying one of those into `due:` is the realistic way to hit it, and the value falls through to raw text with no error and no date ordering.
Cadet's model is date-granular, so a time or zone in the file is not part of the task and does not survive into a `--due-before` comparison; the file keeps those bytes under the same rule as any other preserved `due`.
The canonical spelling is `YYYY-MM-DD` for an ordinary year, but a negative expanded year is its own canonical form, so `cadet set P-1 due=-002026-08-10` writes `-002026-08-10` and keeps its sign and width.
The write path only requires a `due` to be its own canonical form, not to be fixed-width, so expanded-year values sort by ASCII against each other rather than by calendar date.
Reading a Markdown task never changes the file's bytes.
A later write that does not itself set `due` keeps the author's original value text, including quotes, while that text still names the task's date.
A write that explicitly sets `due` writes the canonical form, even when the calendar date it names is the one already in the file.
A `due` scalar that does not parse is read through unchanged and written back as that same text, so a quoted unparseable value loses its quotes on the next write.

## Write contract

Cadet edits only the byte ranges for frontmatter fields it changes.
It preserves comments, field ordering, unknown and nested fields, and the Markdown body.
Quoting survives on the fields Cadet never rewrites and on a `due` the write path takes from the file rather than from the task model, though a value taken from the file comes back with the whitespace around it normalized.
A value Cadet re-renders loses the author's quoting: `title` comes back in Cadet's own quoting, and an unparseable `due` is written bare.
It never parses a complete task into a generic YAML value and reserializes the file.

The write path uses a temporary sibling file and rename.
Reconciliation never rewrites a file merely because formatting differs.

Filenames are cosmetic and may change independently of identity.
The immutable `uid` is authoritative; the human-facing key may be renumbered after deterministic collision resolution.

## Git safety

The optional safety repository uses an external Git directory with the project folder as its work tree.
Cadet stages only paths it wrote and snapshots pre-existing user edits before an undo operation.
The Git layer is a recovery aid, not the canonical task store, and does not justify rewriting unrelated files.
