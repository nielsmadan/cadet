use cadet_app::AppError;
use cadet_core::BackendError;
use cadet_registry::{CadetSource, Project};
use cadet_sources::{OpenError, SourceError, StorageKind};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    Unreachable,
    // The source answers, but not for this one project.
    ProjectUnavailable,
    NotServed,
    TokenRejected,
    NoToken,
    Config,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProblem {
    pub kind: ProblemKind,
    pub detail: String,
    pub may_be_saved: bool,
}

impl RemoteProblem {
    pub fn new(kind: ProblemKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            may_be_saved: false,
        }
    }

    pub fn with_may_be_saved(mut self, may_be_saved: bool) -> Self {
        self.may_be_saved = may_be_saved;
        self
    }

    // Problems of the connection or its settings, which every project of a source shares.
    pub fn concerns_source(&self) -> bool {
        !matches!(
            self.kind,
            ProblemKind::ProjectUnavailable | ProblemKind::NotServed
        )
    }

    pub fn needs_settings(&self) -> bool {
        matches!(
            self.kind,
            ProblemKind::TokenRejected | ProblemKind::NoToken | ProblemKind::Config
        )
    }

    pub fn label(&self) -> &'static str {
        match self.kind {
            ProblemKind::Unreachable => "unreachable",
            ProblemKind::ProjectUnavailable => "not available",
            ProblemKind::NotServed => "not served",
            ProblemKind::TokenRejected => "token rejected",
            ProblemKind::NoToken => "no token",
            ProblemKind::Config => "config error",
            ProblemKind::Failed => "server error",
        }
    }

    pub fn from_backend(
        project: &Project,
        err: &BackendError,
        about_project: bool,
    ) -> Option<Self> {
        let kind = match err {
            BackendError::Unavailable(_) | BackendError::WriteUncertain(_) => {
                ProblemKind::Unreachable
            }
            BackendError::ProjectUnavailable(_) => ProblemKind::ProjectUnavailable,
            BackendError::TokenRejected => ProblemKind::TokenRejected,
            BackendError::NotFound if about_project => ProblemKind::NotServed,
            _ if about_project => ProblemKind::Failed,
            _ => return None,
        };
        Some(
            Self::new(
                kind,
                match err {
                    BackendError::Unavailable(reason)
                    | BackendError::WriteUncertain(reason)
                    | BackendError::ProjectUnavailable(reason) => reason.clone(),
                    BackendError::NotFound => {
                        format!("the server has no project `{}`", project.remote_id())
                    }
                    err => err.to_string(),
                },
            )
            .with_may_be_saved(matches!(err, BackendError::WriteUncertain(_))),
        )
    }

    pub fn from_open(project: &Project, err: &OpenError) -> Option<Self> {
        match err {
            OpenError::Source(err) => Some(err.clone().into()),
            OpenError::App(AppError::Backend(err)) => Self::from_backend(project, err, true),
            OpenError::App(_) => None,
        }
    }
}

impl From<SourceError> for RemoteProblem {
    fn from(err: SourceError) -> Self {
        let kind = match err {
            SourceError::Config(_)
            | SourceError::AccountMismatch(_)
            | SourceError::Unsupported(_) => ProblemKind::Config,
            SourceError::NoToken(_) => ProblemKind::NoToken,
            SourceError::TokenRejected(_) => ProblemKind::TokenRejected,
            SourceError::Unreachable(_) | SourceError::RateLimited { .. } => {
                ProblemKind::Unreachable
            }
            SourceError::ProjectUnavailable(_) => ProblemKind::ProjectUnavailable,
            SourceError::AccessLost(_) | SourceError::ProjectDeleted(_) => ProblemKind::NotServed,
            SourceError::NotServed(_) => ProblemKind::NotServed,
            SourceError::Failed(_) => ProblemKind::Failed,
        };
        Self::new(kind, err.to_string())
    }
}

// What the user reads about a problem. `name` is the source, or the project that has none.
#[derive(Debug, Clone, Copy)]
pub struct ProblemContext<'a> {
    pub name: &'a str,
    pub token_env: Option<&'a str>,
}

impl RemoteProblem {
    pub fn what_to_do(&self, context: ProblemContext<'_>) -> String {
        let ProblemContext { name, token_env } = context;
        match (self.kind, token_env) {
            (ProblemKind::Unreachable, _) => {
                format!("{name} is unreachable. Editing is off until it answers.")
            }
            (ProblemKind::ProjectUnavailable, _) => format!(
                "{name} cannot read this project right now. Editing it is off until it can; the other projects are not affected."
            ),
            (ProblemKind::NotServed, _) => {
                format!("{name} does not serve this project right now. Editing it is off.")
            }
            (ProblemKind::TokenRejected, Some(var)) => {
                format!(
                    "{name} rejected the token in ${var}. Set a new one, or store a token instead."
                )
            }
            (ProblemKind::TokenRejected, None) => {
                format!("{name} rejected its token. Give it a new one.")
            }
            (ProblemKind::NoToken, Some(var)) => format!(
                "{name} reads its token from ${var}, which is not set in this app. Apps opened from the Dock or Finder do not see variables set in your shell: start cadet-desktop from a terminal, or store a token instead."
            ),
            (ProblemKind::NoToken, None) => {
                format!("{name} has no token for its address. Give it one.")
            }
            (ProblemKind::Config, _) => {
                format!(
                    "{name} has no usable settings: {}. Correct them in config.toml.",
                    self.detail
                )
            }
            (ProblemKind::Failed, _) => format!("{name} answered with an error: {}.", self.detail),
        }
    }
}

// "14:02" today, "Dec 22, 14:02" before that.
pub fn format_synced(
    synced_ms: i64,
    today: jiff::civil::Date,
    zone: &jiff::tz::TimeZone,
) -> String {
    let Ok(at) = jiff::Timestamp::from_millisecond(synced_ms) else {
        return "an unknown time".into();
    };
    let at = at.to_zoned_datetime(zone.clone());
    if at.date() == today {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%b %-d, %H:%M").to_string()
    }
}

// One thing that is wrong, for all the projects it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNotice {
    pub problem: RemoteProblem,
    pub message: String,
    pub synced_ms: Option<i64>,
    pub source: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteState {
    pub queue: crate::service::TaskQueue,
    pub names: cadet_sources::ProjectNames,
    pub synced_ms: Option<i64>,
    pub listed: bool,
    pub storage: Option<StorageKind>,
    pub problem: Option<RemoteProblem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSnapshot {
    pub name: String,
    pub config: Result<CadetSource, String>,
    pub synced_ms: Option<i64>,
    pub server_version: Option<String>,
    pub hidden: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn reveal(self) -> String {
        self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceForm {
    pub name: String,
    pub url: String,
    pub token: Option<Secret>,
    pub token_env: Option<String>,
    pub projects: Option<Vec<String>>,
    pub exclude: Vec<String>,
    pub replace: bool,
}

const OPEN: u8 = 0;
const SAVING: u8 = 1;
const CANCELLED: u8 = 2;

// Decides between saving a source and cancelling it: whichever comes first shuts out the other.
#[derive(Debug, Clone, Default)]
pub struct SaveClaim(Arc<AtomicU8>);

impl SaveClaim {
    fn take(&self, next: u8) -> bool {
        self.0
            .compare_exchange(OPEN, next, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn begin_saving(&self) -> bool {
        self.take(SAVING)
    }

    // `false` when the source is being saved already.
    pub fn cancel(&self) -> bool {
        self.take(CANCELLED)
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == CANCELLED
    }
}
