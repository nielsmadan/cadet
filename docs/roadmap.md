# Roadmap and known gaps

These items are current limitations, not implemented behavior.

## Highest priority

- Local-database writes still call a full snapshot refresh and rebuild the complete cache, leaving the stored cursor stale and making writes much slower than reads.
- Read-time normalization reaches only the Markdown backend's parseable `due` scalars, so local-database rows and an unparseable `due` are still compared and sorted as raw text, declared `Date` fields are compared as raw text for equality alone, and all three stay canonical only while every write goes through Cadet.
- Duplicate frontmatter keys use the last value and read-time workflow state is not validated against the project configuration.
- A row the key ceiling holds back is absent from `ls` and `ls --json` while the command still exits 0, so a stderr warning is the only notice that the listing is short.
- Reconciliation runs ahead of every command and a held project can never answer from a stored cursor, so for as long as the hold stands each command replays a delta that only grows.
- Holding the high-water mark and the scan cursor across a pass that refuses at the ceiling is the local-database arm's behaviour alone, where a cached row can sit above the mark until the refusal clears and the held cursor is what makes the next pass re-deliver those rows. The Markdown backend has no cursor and raises the mark to the highest key in the snapshot before any refusal is known, so one refused pass leaves that project's mark at the ceiling.
- `cadet doctor` reads stranded tasks from the same cached listing the ceiling holds back, so a held row in an undeclared state is reported as no stranded tasks at all and nothing points at `repair-state`.
- `cadet doctor repair-state`, `cadet project state rm` and `cadet project state rename` refuse outright while any row is held back from the list or the scan is rejected, because each rewrites task state or the workflow around an enumeration that would be short. State repair is unavailable until the duplicate keys are resolved by hand, or the unreadable files are readable again.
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
