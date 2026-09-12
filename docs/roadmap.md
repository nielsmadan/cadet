# Roadmap and known gaps

These items are current limitations, not implemented behavior.

## Highest priority

- Local-database writes still call a full snapshot refresh and rebuild the complete cache, leaving the stored cursor stale and making writes much slower than reads.
- Read-time normalization reaches only the Markdown backend's parseable `due` scalars, so local-database rows and an unparseable `due` are still compared and sorted as raw text, declared `Date` fields are compared as raw text for equality alone, and all three stay canonical only while every write goes through Cadet.
- Duplicate frontmatter keys use the last value and read-time workflow state is not validated against the project configuration.
- Reconciliation returns a hard error when the key space is exhausted, and it runs ahead of every command, so at the ceiling a duplicate key makes reads fail too, `ls` and `doctor` included. This departs from the warn-and-hold that `assemble_cache` applies to an unresolvable duplicate.
- The high-water mark only ever rises and lives in the index database, which clearing the cache deliberately keeps, so once it reaches the ceiling a project is repaired only by editing the files and deleting that database.
- The renumber floor counts every key number a scan observes, including one under another project's prefix, so a single imported key at the ceiling reports this project's key space as exhausted while its own numbers are still free.

## Markdown scaling and recovery

- NFC path normalization and case-collision handling are incomplete.
- Negative caching for files that are not tasks is not implemented.
- Include and exclude globs remain incomplete.
- The Git safety repository does not yet perform the planned 90-day history squash.
- Quarantine and `doctor` cover only part of the planned malformed/conflict states.

## Structural cleanup

Identity resolution still spreads index mutations across several outcome handlers.
A future declarative mutation set should make pending deletions, renumbers, cache rows, and high-water updates apply through one path so the two reconciliation modes cannot drift.
