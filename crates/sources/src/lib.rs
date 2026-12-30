pub mod credentials;
mod discover;
mod edit;
mod error;
mod names;
mod open;
pub mod outbox;

pub use cadet_backend_remote::{
    CreatedProject, ListedProject, RemoteBackend, ServerListing, StorageKind,
};
pub use discover::{
    KnownProject, KnownSource, SourcePrefixes, find_project, known_source_projects_with_index,
    known_sources, prefix_warnings, refresh_source, refresh_sources, source_prefixes,
};
pub use edit::{
    CheckedSource, check_source, create_source_project, forget_project, remove_source,
    replace_source_token, save_source,
};
pub use error::{OpenError, SourceError};
pub use names::{ProjectNames, ServerKeys};
pub use open::{
    OpenedProject, OpenedRemote, open_cached, open_local_markdown_read_only, open_project,
    open_remote,
};
