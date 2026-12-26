pub mod credentials;
mod discover;
mod edit;
mod error;
mod open;

pub use cadet_backend_remote::RemoteBackend;
pub use discover::{
    KnownProject, KnownSource, find_project, known_source_projects_with_index, known_sources,
    refresh_source, refresh_sources,
};
pub use edit::{
    CheckedSource, check_source, forget_project, remove_source, replace_source_token, save_source,
};
pub use error::{OpenError, SourceError};
pub use open::{OpenedProject, OpenedRemote, open_cached, open_project, open_remote};
