# Source adapters

Cadet discovers and opens external sources through a shared adapter contract in `crates/sources`. Both `cadet` (CLI) and `cadet-desktop` use the same contract so adding a new provider requires only an adapter implementation and one registration entry, without provider-specific branches in commands or views.

## Shared layer vs adapter responsibilities

| Shared layer (`core`, `store-sqlite`, `app`, `registry`, `sources`) | Adapter implementation (`crates/sources/src/*_adapter.rs`) |
|---|---|
| Stable source and account bindings (`SourceBinding`, `AccountBinding`) | Provider connection, discovery, pagination, and listing cursors |
| Deterministic Cadet `TaskUid` derivation and stable display keys (`source_task_keys`) | Mapping provider items, states, priorities, parents, and dependencies into `ProviderTaskRecord` |
| SQLite cache lifecycle (`index.db`), checkpoint commits, and partial/failed refresh preservation | Classifying provider errors into `BackendError` / `SourceError` (`AccessLost`, `ProjectDeleted`, `RateLimited`, `TokenRejected`, `Unavailable`) |
| Explicit capability reporting and fail-closed write gating (`App`, `CadetService`, CLI, desktop UI, outbox) | Provider-specific write execution and retry/conflict semantics (when supported) |

## Contract types

All provider types live in `crates/sources/src/adapter.rs`:

- **`SourceAdapter`**: declares an `AdapterDescriptor` (`kind`, `label`, `requires_url`, `default_url` for a provider with one fixed address, `requires_explicit_account`, `capabilities`) and implements `validate_config` and `connect(&self, ctx: ConnectContext<'_>, warn: &dyn Fn(&str)) -> Result<Arc<dyn SourceConnection>, SourceError>`.
- **`SourceConnection`**: reports `account_id() -> Result<Option<String>, SourceError>`, runs `discover(&self, checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError>`, and opens a project via `open_project(&self, project_id: &str, options: OpenProjectOptions) -> Result<Box<dyn SourceBackend>, SourceError>`.
- **`SourceBackend`**: extends `cadet_core::Backend` with `source_capabilities`, `server_storage`, `server_version`, `server_identity`, `remote_identity`, `cached_supports_remote_undo`, `preview_remote_undo`, `execute_remote_undo`, `load_project_toml`, `save_project_toml`, `with_command`, `with_queued_errors`, `with_cached_read_timeout`, `clone_backend`, `connection`, and `into_backend`.
- **`AdapterRegistry`**: the single registration point (`AdapterRegistry::default()` registers `CadetAdapter` and `TodoistAdapter`). Unrecognized source `type` values fail closed during resolution and never inherit write capabilities.

## Capabilities and fail-closed rules

- `SourceCapabilities` defaults to `SourceCapabilities::read_only()`. Every write capability (`Create`, `Edit`, `EditTitle`, `EditDescription`, `EditPriority`, `EditTags`, `Delete`, `ChangeState`, `ChangeParent`, `ChangeDependencies`, `Claim`, `EditRawText`, `TransferOut`, `TransferIn`, `Outbox`) must be opted into explicitly. `EditTitle`, `EditDescription`, `EditPriority` and `EditTags` each allow an edit of that one field; `Edit` includes them and is needed for any edit that mixes fields. `put` then gets the value Cadet read just before the write as `expected_title`, `expected_body`, `expected_priority` or `expected_tags`; `cadet-desktop` checks separately that a priority is still one the user could see, and applies added and removed tags to the tags it has just read. `Backend::exact_body()` defaults to `false`; adapters whose descriptions store exact text return `true` so CLI `set body=` and `edit --body-file` send raw bytes (including line breaks and empty text to clear) instead of wrapping them in blank lines. `Backend::exact_tags()` also defaults to `false`; adapters whose tags are the provider's own label names return `true`, so that both clients compare them exactly with what they last read and `cadet set tags=…` refuses a list while the task has a tag the list cannot name.
- Offline capability checks (`project_capabilities_with_adapters`) start from the adapter descriptor's capabilities (so a legacy `cadet` source with no saved listing yet retains its descriptor capabilities, whereas a provider with `requires_explicit_account = true` fails closed to read-only whenever `config.account` is unset or a saved listing omits the project) and intersect with any saved source listing and saved project entry. Opening a remote project (`open_remote_with_adapters`) further intersects the descriptor with `SourceConnection::capabilities()`, `Backend::capabilities()`, and the matching saved listing/project capabilities via `ScopedCapabilitiesBackend`. Empty, unknown, or corrupted saved capability columns, `LostAccess`/`Deleted` project states, and unreadable `index.db` state all fail closed to read-only. For write-capable adapters, a legacy empty capability column (`capabilities = ''` written by an older client) stays read-only offline and recovers on online write or sync paths only after a verified fresh listing for the exact same source binding.
- Write checks run before opening a backend or issuing write requests:
  - CLI commands check `require_project_capability_with_adapters` (and `require_remote_undo_capabilities_with_adapters` for remote undo) before opening a project; requests rejected by local descriptor or saved capability checks — such as read-only or restricted-scope adapters — send zero HTTP requests.
  - `CadetService` checks capabilities before locking or opening a project (including `require_remote_undo_capabilities_with_adapters` and `ScopedCapabilitiesBackend` for remote undo), and the desktop UI disables edit and remote undo controls via `AppModel::capability_block` / `AppModel::edit_block` / `AppModel::undo_block`.
  - `App` re-checks `Backend::capabilities()` on every write entry point.
  - `cadet_app::outbox` and `cadet_sources::outbox` check required capabilities before enqueueing and before sending, and refuse replay whenever the resolved account binding does not match the queued change's binding.

## Account binding, credential routing, identity, and outbox safety

Stored source tokens in `credentials.toml` record `(url, provider, account)` metadata and are checked locally by `resolve_source_token_for_binding` before HTTP requests. Explicitly configured `token_env` variables bypass `credentials.toml` binding checks and are read directly from the environment. For providers with `requires_explicit_account = true`, connecting with either a stored token or `token_env` then performs live account validation via `SourceConnection::account_id()` and `resolve_account_binding` against `config.account`, cached `account_id`, and any stored `bound_account`; absent, blank, or mismatched accounts fail closed before reading, caching, or replaying task writes.

`SourceBinding::key()` encodes `(provider, canonical_endpoint, account_tag, account_id)` with unambiguous length-prefixed framing (`v1:<len>=<val>...`), tagging `LegacyEndpoint` separately from `Explicit` so endpoints containing colons or empty strings never collide. `SourceBinding::key()` intentionally omits the local source alias so task UIDs stay stable if a source entry is renamed locally; `SourceBinding::scoped_key()` and `OutboxProject::for_binding` include the configured source name.

`crates/sources/src/identity.rs` distinguishes account-wide provider IDs (`ProviderTaskId::AccountWide`) from project-scoped IDs (`ProviderTaskId::ProjectScoped`) for both task records and relationship targets (`parent_id`, `depends_on`). Account-wide IDs retain the same permanent `TaskUid` when a task moves between projects on the same source while display keys remain project-local in `source_task_keys`. Mapping display keys requires a local index path and fails closed rather than guessing keys from enumeration order.

Outbox targets are keyed by `OutboxProject::for_binding(source, provider, endpoint, account_id, project)`. Changing the source name, provider type, or endpoint produces a distinct binding; for adapters that report a verified `account_id()` (`requires_explicit_account = true`), swapping credentials to a different account at the same URL or enabling explicit account identity on a source with legacy queued writes also produces a distinct binding or fails closed with `AccountMismatch`, preventing queued changes from replaying against the wrong verified account even if `index.db` has been deleted. `CadetConnection::account_id()` returns `None`, so legacy shared-token `cadet` logins keep their endpoint-based binding hash and cannot isolate shared-token swaps at the same URL; `cadet-server` instances with configured `[[identities]]` instead bind outbox targets per verified `SourceBackend::server_identity()` via `OutboxProject::for_identity()`, clear active targets on credential changes, and verify live identity before replay.

## Authoritative provider write results

Provider results are authoritative after a confirmed write. When an authoritative post-write refresh succeeds, `App` returns the reconciled task state from the provider rather than assuming a single-row local edit, and `CadetService` preserves that refreshed cache without overwriting it with optimistic pre-refresh state. Single operations that advance a recurring task in place or modify/restore multiple rows (such as reopening ancestors) settle cleanly through the provider's authoritative snapshot or delta; if the post-write refresh fails after a confirmed write, `CadetService` falls back to caching the written task so the UI does not show stale pre-write state.

## Refresh states and checkpoint safety

Discovery and task reconciliation represent degraded states distinctly:

- **Partial listing / partial refresh**: `ListingCompleteness::Partial { reason }` merges received projects without removing unlisted cached projects or advancing the stored discovery checkpoint. `ChangeSet::Partial { upserts, deletes, reason }` does not infer deletion from omission, but passes any explicit `deletes` alongside `upserts` into `apply_delta` / `commit_delta` while holding back the stored task cursor.
- **Failed refresh**: network, rate-limit, auth, or server errors leave cached tasks and stored checkpoints intact.
- **Lost access vs explicit deletion vs unlisted**: `ProjectAccess::{Listed, Unlisted, LostAccess, Deleted}` and `BackendError::{AccessLost, ProjectDeleted, NotFound}` are stored and displayed distinctly on both clients while keeping cached tasks readable.

## One change stream for a whole account

A provider may report the changes of all projects in one answer with one checkpoint. Storing each project and the checkpoint separately could then show a task in two projects, or in none, after an interruption. Such an adapter keeps the provider's records in `source_streams` and `source_stream_records` and commits with `SqliteIndex::commit_source_stream`:

- One transaction writes the changed records, the project list, the rows of every affected project and, last, the checkpoint.
- The commit names the generation it started from. If another process has moved the stream on since, it changes nothing and reports `Superseded`, and the adapter starts again from the newer state. This also covers two first syncs at once and a provider that repeats a checkpoint.
- `is_wanted` is asked while the index is locked. When the source was removed or given to another account meanwhile, the commit changes nothing and reports `Unwanted`, and the adapter stops.
- The adapter returns `is_stored: true` from `discover`, so the listing is not saved a second time after a newer one.
- The stream belongs to one `SourceBinding::key()`. Another account under the same source name starts from nothing.
- `scan_for_reconcile` answers `None` for a project whose rows the commit already wrote, so a project view never moves the checkpoint by itself.
- `source_waits` keeps the time until which the provider asked to be left alone, for every process and every source that uses the account.

`crates/sources/src/todoist/` is the example: `api.rs` holds requests and error classes, `mirror.rs` applies answers to the records without I/O, `projection.rs` turns records into Cadet tasks and holds the one table that maps `p1` to `p4` to Todoist's `4` to `1`, `writes.rs` persists pre-send Sync command journals and retry decisions for single-field title, description, priority and label edits, with labels stored as a JSON list and compared as a set (with an additive schema migration that keeps legacy title rows recoverable and refuses cross-field writes without clearing pending state), and `mod.rs` connects them.

## Minimal steps to add an adapter

1. **Implement the adapter** in `crates/sources/src/<provider>_adapter.rs`:
   - Implement `SourceAdapter`, `SourceConnection`, and `SourceBackend`.
   - Use `crates/sources/src/identity.rs` (`map_provider_tasks`, `derive_task_uid`) to produce deterministic `TaskUid`s, stable display keys, and mapped parent/dependency links.
   - Return explicit `SourceCapabilities` on both `AdapterDescriptor` and `Backend::capabilities()`.
   - Set `requires_explicit_account = true` and return a verified `account_id()` whenever credentials determine the account at a shared endpoint.
   - Classify `401`, `403`, `404`/`410`, `429`, and partial responses into the corresponding `SourceError` / `BackendError` / `ListingCompleteness` / `ChangeSet` variants.
2. **Register it once** in `AdapterRegistry` (`crates/sources/src/adapter.rs`).
3. **Add tests** verifying discovery, caching, capability gating (zero requests on disabled writes), partial/failed refresh checkpoint safety, and outbox binding isolation. No CLI command or desktop view code needs provider-specific branches.

## Read-only test fixture adapter

`crates/sources/src/fixture_adapter.rs` provides a deterministic read-only HTTP fixture adapter (`type = "fixture"`) used to test multi-adapter behavior on both the CLI and desktop clients. It is gated behind the opt-in Cargo feature `fixture-adapter` (off by default) so normal builds ship only the built-in `cadet` and `todoist` adapters. The same feature gives tests `FakeTodoist`, a local server with synthetic data, `TodoistAdapter::for_test(TestOptions)` for read-only or title-only synthetic tests, and `TodoistAdapter::for_test_with_description(TestOptions, bool)` to opt synthetic tests into description-only or title-and-description writes. `TodoistAdapter::for_test_with_fields(TestOptions, fields)` and `FakeTodoist::adapters_with_fields` take any set of `WriteField`s.
