use crate::credentials::TokenError;
use cadet_app::AppError;
use cadet_core::BackendError;
use cadet_registry::Project;
use cadet_store_sqlite::IndexError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("{0}")]
    Config(String),
    // No token is stored or set, as opposed to one the server refuses.
    #[error("{0}")]
    NoToken(String),
    #[error("{0}")]
    TokenRejected(String),
    #[error("{0}")]
    AccessLost(String),
    #[error("{0}")]
    ProjectDeleted(String),
    #[error("{message}")]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },
    #[error("{0}")]
    AccountMismatch(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Unreachable(String),
    #[error("{0}")]
    ProjectUnavailable(String),
    #[error("{0}")]
    NotServed(String),
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    App(#[from] AppError),
}

impl From<TokenError> for SourceError {
    fn from(err: TokenError) -> Self {
        match err {
            TokenError::Missing(message) => Self::NoToken(message),
            TokenError::Invalid(message) => Self::Config(message),
        }
    }
}

impl From<IndexError> for SourceError {
    fn from(err: IndexError) -> Self {
        Self::Failed(format!("could not use the local index: {err}"))
    }
}

impl SourceError {
    pub fn from_backend(source: &str, err: &BackendError) -> Self {
        match err {
            BackendError::Unavailable(reason) | BackendError::WriteUncertain(reason) => {
                Self::Unreachable(format!("source `{source}` is unreachable: {reason}"))
            }
            BackendError::ProjectUnavailable(reason) => {
                Self::ProjectUnavailable(format!("source `{source}`: {reason}"))
            }
            BackendError::TokenRejected => Self::TokenRejected(format!(
                "source `{source}` rejected its token — run `cadet source token {source}`"
            )),
            BackendError::AccessLost(reason) => {
                Self::AccessLost(format!("source `{source}` lost access: {reason}"))
            }
            BackendError::ProjectDeleted(reason) => {
                Self::ProjectDeleted(format!("source `{source}` deleted this project: {reason}"))
            }
            BackendError::RateLimited {
                reason,
                retry_after_ms,
            } => Self::RateLimited {
                message: format!("source `{source}` is rate limited: {reason}"),
                retry_after_ms: *retry_after_ms,
            },
            BackendError::Unsupported { capability } => {
                Self::Unsupported(format!("source `{source}` does not support {capability}"))
            }
            BackendError::NotFound => {
                Self::Failed(format!("source `{source}`: no server answers at its `url`"))
            }
            other => Self::Failed(format!("source `{source}`: {other}")),
        }
    }

    // For a request about the project itself, where "not found" means the project.
    pub fn from_project(project: &Project, err: &BackendError) -> Option<Self> {
        let source = project.source.as_deref()?;
        Some(match err {
            BackendError::NotFound => Self::NotServed(format!(
                "source `{source}` does not serve `{}` — cached tasks are kept until you run `cadet source ls` and then `cadet project rm {}`",
                project.remote_id(),
                project.id
            )),
            BackendError::AccessLost(reason) => Self::AccessLost(format!(
                "access to `{}` on source `{source}` was lost ({reason}) — cached tasks are kept",
                project.remote_id()
            )),
            BackendError::ProjectDeleted(reason) => Self::ProjectDeleted(format!(
                "project `{}` was deleted on source `{source}` ({reason}) — cached tasks are kept until `cadet project rm {}`",
                project.remote_id(),
                project.id
            )),
            err => Self::from_backend(source, err),
        })
    }
}
