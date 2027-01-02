# Todoist

Cadet can read the projects and active tasks of a Todoist account, in the CLI and in `cadet-desktop`. It never changes anything there. Cadet is not made by, affiliated with or supported by Doist.

## Setup

Copy the API token from Todoist's integration settings, then:

```bash
cadet source add todo --type todoist                        # asks for the token, not shown
cadet source add todo --type todoist --token-stdin < token-file
cadet source add todo --type todoist --token-env TODOIST_TOKEN
```

The token gives full access to the account, although Cadet only reads with it. It is stored like any other source token ([configuration.md](configuration.md#sources)) and sent only to `https://api.todoist.com`. Another address is refused.

`source add` asks Todoist which account the token belongs to and saves that id as `account`. A token for a different account is refused from then on, and the cached tasks of one account are never shown for another. To switch, run `cadet source add todo --type todoist --account <id> --force`.

Each project is `todo/<Todoist's project id>`. `cadet source ls` shows the names. `--only` and `--exclude` select projects as for any source.

## What is shown

| Todoist | Cadet |
|---|---|
| Active, completed | `open`, `done` |
| No longer reported, reason unknown | `unlisted` |
| Priority 1 to 4 as shown in Todoist | `p1` to `p4` |
| Due date | `due`, as the day in the task's own time zone |
| Due time, recurrence, deadline, duration, section, assignee | fields `due_at`, `repeats`, `deadline`, `duration`, `section`, `assignee` |
| Labels, description | tags, body |
| Sub-task | sub-task of the same parent |

Task keys such as `HOME-3` are Cadet's own. The prefix comes from the project's name when Cadet first sees it and stays when the project is renamed. A task keeps its identity and its parent when it moves to another project, but gets a key of that project.

- **Completing** a task marks it `done`. Tasks completed before the source was added are not imported.
- **Completing one occurrence** of a recurring task moves the same task to its next date.
- **Deleting** a task removes it.
- **Deleting or archiving** a project keeps its last known tasks readable and marks the project, until you run `cadet project rm`.
- **Losing access** to a project, or a task that is missing from an answer, deletes nothing. The last known tasks stay readable and are marked.

## Staying current

Cadet keeps one checkpoint per account and asks only for what has changed since. All projects and the checkpoint are saved together, so an interrupted refresh leaves the previous state as it was and the next one repeats it. Without a connection both clients show the last saved state.

A command that opens a project within 10 seconds of the last refresh uses the saved state. `cadet source ls` and the refresh button in `cadet-desktop` always ask.

If Todoist asks Cadet to slow down, no process sends a request for that account until that time has passed. If it no longer accepts the checkpoint, Cadet reads everything once, checks that the answer is for the same account, and matches the tasks by their Todoist ids.

What is missing or uncertain is in [limitations.md](limitations.md#todoist).

## Labels as tags

Real sources are read-only, so these rules apply only to the synthetic test adapter for now. A task's labels are its tags, and the usual tag controls edit them: `cadet set <key> tags=…` and, in `cadet-desktop`, `T`, the picker and the `x` on a tag. An edit of the labels changes nothing else on the task, and cannot be combined with a change to another field.

```bash
cadet set todo/p-A/HOME-3 tags=home,errand   # exactly these two
cadet set todo/p-A/HOME-3 tags=              # none
```

- Names are kept exactly as Todoist sends them: Cadet treats `Home` and `home` as two labels, and also `home` and `home` with a space after it.
- Labels are a set. Another order or a repeated name is no change and sends nothing. A write keeps Todoist's order for the labels that stay, adds new ones at the end and sends each name once.
- A comma-separated list cannot name a label that holds a comma or starts or ends with a space. While a task has such a label, `tags=` with a list is refused, because it would split or drop that label. `tags=` without a value still removes all labels, and `tags=,` is refused. `cadet-desktop` keeps such a label and can remove it, but a name typed there follows the same rule.
- `cadet set` replaces the whole list. `cadet-desktop` applies what was added and removed to the labels it has just read, so a label somebody else added before that stays. Todoist only takes full lists, so one added in the moment of sending is lost.
- After a lost reply, repeating the same edit sends the same command again, also after a restart. If the labels changed in between, or already show the result, Cadet stops and reports it.

Label definitions, such as colours, names and order in Todoist's label list, are not managed.

## Checking against a real account

`just check` uses only synthetic data. It also exercises single-field title, description, priority and label edits against a local fake server (keeping exact text including line breaks, clearing with empty text, sending `p1` to `p4` as Todoist's `4` to `1`, following the [label rules](#labels-as-tags), rejecting stale, mixed or invalid edits, retrying lost replies inside the deduplication window, and refusing writes after account rebinding). Real Todoist sources stay read-only. To see whether the real service still answers as Cadet expects:

```bash
CADET_TODOIST_TEST_TOKEN=… just test-todoist-live
```

It reads the account twice into a temporary folder, removes the folder, and prints counts of projects, active tasks, sub-tasks and recurring tasks, never their content. It also sends a checkpoint that Todoist never gave out and prints how that is refused. The token is not written to disk. Without the variable it stops with exit code 2.

A separate opt-in example, `todoist_live_write` (behind the `fixture-adapter` feature), exercises creating a uniquely marked synthetic task, editing its title through Cadet's title write path, checking preserved fields and unrelated tasks, and deleting only that run's task after verifying its ID, marker, description, project eligibility, and absence of attached child tasks. Build it separately without credentials, then pass `CADET_TODOIST_TEST_TOKEN` only to the finished binary (never to `cargo`, on the command line, or in shell history):

```bash
(
  unset CADET_TODOIST_TEST_TOKEN
  cargo build --locked -p cadet-sources --example todoist_live_write --features fixture-adapter || exit 1
  token=
  IFS= read -r token < /path/to/private-token-file || exit 2
  [ -n "$token" ] || exit 2
  CADET_TODOIST_TEST_TOKEN="$token" timeout 900 ./target/debug/examples/todoist_live_write --write
)
```

(If you set `CARGO_TARGET_DIR`, run the binary from that directory instead of `./target`. The token file should end with a newline so `read` succeeds.)

It requires the sole argument `--write`, exits `1` on usage, verification, or cleanup failures, exits `2` when `CADET_TODOIST_TEST_TOKEN` is missing or empty, and prints only counts and outcomes. It runs its phases synchronously against a 13-minute-30-second deadline budget (reserving 3 minutes 30 seconds for cleanup; each HTTP request has a 30-second timeout, and an already in-flight adapter call can finish after a phase check). Wrapping the run in `timeout 900` adds a 15-minute outer timeout; if it stops the process early, remove any leftover `cadet-todoist-write-*` directory from your temp folder and inspect the test account manually. Otherwise it deletes its private temporary directory only after all work returns. Real Todoist sources remain read-only; this example has been verified against synthetic fixtures only, and should only be pointed at a dedicated non-shared test account because uncertain outcomes or refused cleanup intentionally leave the synthetic fixture behind rather than guessing.
