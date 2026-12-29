pub mod adapter;
mod cadet_adapter;
pub mod credentials;
mod discover;
mod edit;
mod error;
#[cfg(feature = "fixture-adapter")]
pub mod fixture_adapter;
pub mod identity;
mod names;
mod open;
pub mod outbox;
pub mod todoist;

pub use adapter::{
    AccountBinding, AdapterDescriptor, AdapterRegistry, ConnectContext, DiscoveredProject,
    DisplayKeyFn, ListingCompleteness, OpenProjectOptions, ProjectAccess, SourceAdapter,
    SourceBackend, SourceBinding, SourceConnection, SourceDiscovery, resolve_account_binding,
};
pub use cadet_adapter::{CadetAdapter, CadetSourceBackend};
pub use cadet_backend_remote::{
    ActorKindDto, CreatedProject, ListedProject, RemoteBackend, RemoteIdentity, RemoteUndoEffect,
    RemoteUndoOutcome, RemoteUndoPreview, RemoteUndoStatus, RemoteUndoTask, ServerListing,
    StorageKind,
};
pub use discover::{
    KnownProject, KnownSource, SourcePrefixes, find_project, find_project_with_adapters,
    known_source_projects_with_index, known_source_projects_with_index_and_adapters, known_sources,
    known_sources_with_adapters, prefix_warnings, prefix_warnings_with_adapters, refresh_source,
    refresh_source_with_adapters, refresh_sources, refresh_sources_with_adapters, source_prefixes,
    source_prefixes_with_adapters,
};
pub use edit::{
    CheckedSource, check_source, check_source_with_adapters, create_source_project,
    create_source_project_with_adapters, forget_project, forget_project_with_adapters,
    remove_source, replace_source_token, replace_source_token_with_adapters, save_source,
};
pub use error::{OpenError, SourceError};
pub use identity::{ProviderTaskId, ProviderTaskRecord, derive_task_uid, map_provider_tasks};
pub use names::{ProjectNames, ServerKeys};
pub use open::{
    OpenedProject, OpenedRemote, RemoteMetadata, TokenFingerprint, check_project_access,
    check_project_access_with_adapters, open_cached, open_cached_with_adapters,
    open_cached_with_source_error, open_local_markdown_read_only,
    open_local_markdown_read_only_with_adapters, open_project, open_project_with_adapters,
    open_remote, open_remote_with_adapters, project_capabilities,
    project_capabilities_with_adapters, require_project_capability,
    require_project_capability_with_adapters, require_remote_undo_capabilities_with_adapters,
    supports_remote_undo_capabilities, token_fingerprint,
};
