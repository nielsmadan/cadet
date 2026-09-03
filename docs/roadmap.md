# Roadmap and known gaps

These items are current limitations, not implemented behavior.

## Highest priority

- Local-database writes still call a full snapshot refresh and rebuild the complete cache, leaving the stored cursor stale and making writes much slower than reads.
- Read-time due dates are compared and sorted lexically without normalization, so a hand-written non-padded date can sort incorrectly or disappear from a range filter.
- Duplicate frontmatter keys use the last value and read-time workflow state is not validated against the project configuration.
- Key allocation increments an unchecked `u32` and can wrap on adversarial imported data.

## Markdown scaling and recovery

- NFC path normalization and case-collision handling are incomplete.
- Negative caching for files that are not tasks is not implemented.
- Include and exclude globs remain incomplete.
- The Git safety repository does not yet perform the planned 90-day history squash.
- Quarantine and `doctor` cover only part of the planned malformed/conflict states.

## Structural cleanup

Identity resolution still spreads index mutations across several outcome handlers.
A future declarative mutation set should make pending deletions, renumbers, cache rows, and high-water updates apply through one path so the two reconciliation modes cannot drift.
