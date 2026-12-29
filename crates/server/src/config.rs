use crate::http::DEFAULT_MAX_BODY_BYTES;
use cadet_registry::ProjectFilter;
use clap::Parser;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_TOMBSTONE_RETENTION_SECS: u64 = 2_592_000;
pub const LEGACY_DB: &str = "cadet.db";
pub const MIN_RECOMMENDED_TOKEN_LEN: usize = 16;
const DEFAULT_PORT: &str = "8080";

#[derive(Parser)]
#[command(name = "cadet-server", version = env!("CADET_VERSION"))]
pub struct Cli {
    /// Socket address to listen on (defaults to 127.0.0.1 for configured projects, or 0.0.0.0 for standalone --db, on $PORT or 8080)
    #[arg(long, env = "CADET_SERVER_BIND")]
    pub bind: Option<String>,
    /// Serve a standalone database instead of this machine's projects
    #[arg(long, env = "CADET_SERVER_DB")]
    pub db: Option<PathBuf>,
    /// Server config file selecting the Cadet home and projects to serve
    #[arg(long, env = "CADET_SERVER_CONFIG")]
    pub config: Option<PathBuf>,
    /// Token that clients must send. Prefer the variable: anyone on this
    /// machine can read an option with `ps`
    #[arg(long, env = "CADET_SERVER_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Seconds a standalone database keeps delete tombstones before pruning (0 retains forever)
    #[arg(
        long,
        env = "CADET_TOMBSTONE_RETENTION_SECS",
        default_value_t = DEFAULT_TOMBSTONE_RETENTION_SECS
    )]
    pub tombstone_retention_secs: u64,
    /// Maximum request body size in bytes (must be > 0)
    #[arg(
        long,
        env = "CADET_MAX_BODY_BYTES",
        default_value_t = DEFAULT_MAX_BODY_BYTES
    )]
    pub max_body_bytes: usize,
}

impl fmt::Debug for Cli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cli")
            .field("bind", &self.bind)
            .field("db", &self.db)
            .field("config", &self.config)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("tombstone_retention_secs", &self.tombstone_retention_secs)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Standalone { db: PathBuf },
    LegacyStandalone { db: PathBuf },
    Configured { server_config: Option<PathBuf> },
}

pub fn select_source(
    db: Option<PathBuf>,
    server_config: Option<PathBuf>,
    legacy_db_exists: impl FnOnce() -> Result<bool, String>,
) -> Result<Source, String> {
    match (db, server_config) {
        (Some(_), Some(_)) => Err(
            "--db (CADET_SERVER_DB) serves a standalone database and --config \
             (CADET_SERVER_CONFIG) serves configured projects — set only one of them"
                .into(),
        ),
        (Some(db), None) => Ok(Source::Standalone { db }),
        (None, Some(path)) => Ok(Source::Configured {
            server_config: Some(path),
        }),
        (None, None) if legacy_db_exists()? => Ok(Source::LegacyStandalone {
            db: LEGACY_DB.into(),
        }),
        (None, None) => Ok(Source::Configured {
            server_config: None,
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCreation {
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub home: PathBuf,
    pub filter: ProjectFilter,
    pub project_creation: Option<ProjectCreation>,
    pub unused_projects_dir: bool,
}

impl Selection {
    pub fn load(server_config: Option<&Path>, default_home: PathBuf) -> Result<Self, String> {
        let default_file = default_home.join("server.toml");
        let path = server_config.unwrap_or(&default_file);
        match std::fs::read_to_string(path) {
            Ok(src) => Self::parse(&src, path, default_home)
                .map_err(|err| format!("{}: {err}", path.display())),
            Err(err) if server_config.is_none() && err.kind() == std::io::ErrorKind::NotFound => {
                Ok(Self {
                    home: default_home,
                    filter: ProjectFilter::default(),
                    project_creation: None,
                    unused_projects_dir: false,
                })
            }
            Err(err) => Err(format!("could not read {}: {err}", path.display())),
        }
    }

    pub fn allows_empty_start(&self) -> bool {
        self.project_creation.is_some()
            || !self.filter.exclude.is_empty()
            || self
                .filter
                .projects
                .as_ref()
                .is_some_and(|list| list.iter().any(|p| p.is_wildcard()))
    }

    fn parse(src: &str, path: &Path, default_home: PathBuf) -> Result<Self, String> {
        let doc: toml_edit::DocumentMut = src.parse().map_err(|err| format!("{err}"))?;
        if let Some((key, _)) = doc.iter().find(|(key, _)| {
            !matches!(
                *key,
                "cadet_config" | "projects" | "exclude" | "allow_project_creation" | "projects_dir"
            )
        }) {
            return Err(format!(
                "unknown key `{key}` — expected `cadet_config`, `projects`, `exclude`, `allow_project_creation`, or `projects_dir`"
            ));
        }
        let home = match doc.get("cadet_config") {
            None => default_home,
            Some(item) => {
                let raw = item.as_str().ok_or("`cadet_config` must be a string")?;
                cadet_home_of(&path.parent().unwrap_or(Path::new("")).join(raw))?
            }
        };
        let filter = ProjectFilter::parse_toml(doc.get("projects"), doc.get("exclude"))?;
        let allow_project_creation = match doc.get("allow_project_creation") {
            None => false,
            Some(item) => item
                .as_bool()
                .ok_or("`allow_project_creation` must be a boolean")?,
        };
        let projects_dir = match doc.get("projects_dir") {
            None => None,
            Some(item) => {
                let raw = item.as_str().ok_or("`projects_dir` must be a string")?;
                if raw.trim().is_empty() {
                    return Err("`projects_dir` must not be empty".into());
                }
                let joined = path.parent().unwrap_or(Path::new("")).join(raw);
                let abs = std::path::absolute(&joined)
                    .map_err(|err| format!("could not resolve `projects_dir` `{raw}`: {err}"))?;
                Some(abs)
            }
        };
        let (project_creation, unused_projects_dir) = if allow_project_creation {
            let dir =
                projects_dir.ok_or("`allow_project_creation = true` requires `projects_dir`")?;
            let meta = std::fs::metadata(&dir).map_err(|err| {
                format!("`projects_dir` `{}` cannot be opened: {err}", dir.display())
            })?;
            if !meta.is_dir() {
                return Err(format!(
                    "`projects_dir` `{}` is not a directory",
                    dir.display()
                ));
            }
            let canonical = std::fs::canonicalize(&dir).map_err(|err| {
                format!(
                    "`projects_dir` `{}` cannot be resolved: {err}",
                    dir.display()
                )
            })?;
            (Some(ProjectCreation { root: canonical }), false)
        } else {
            (None, projects_dir.is_some())
        };
        Ok(Self {
            home,
            filter,
            project_creation,
            unused_projects_dir,
        })
    }
}

fn cadet_home_of(path: &Path) -> Result<PathBuf, String> {
    if path.is_dir() {
        return Ok(path.to_path_buf());
    }
    match (path.file_name(), path.parent()) {
        (Some(name), Some(home)) if name == "config.toml" => Ok(home.to_path_buf()),
        _ => Err(format!(
            "`cadet_config` must name a Cadet `config.toml` or the directory holding one, not `{}`",
            path.display()
        )),
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub source: Source,
    pub token: String,
    pub tombstone_retention_secs: u64,
    pub max_body_bytes: usize,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("source", &self.source)
            .field("token", &"[REDACTED]")
            .field("tombstone_retention_secs", &self.tombstone_retention_secs)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

impl Cli {
    pub fn into_config(
        self,
        port_env: Option<&str>,
        legacy_db_exists: impl FnOnce() -> Result<bool, String>,
    ) -> Result<ServerConfig, String> {
        let token = resolve_token(self.token.as_deref())?;
        let source = select_source(self.db, self.config, legacy_db_exists)?;
        let default_host = match source {
            Source::Configured { .. } => "127.0.0.1",
            Source::Standalone { .. } | Source::LegacyStandalone { .. } => "0.0.0.0",
        };
        let bind = resolve_bind(self.bind.as_deref(), port_env, default_host)?;
        if self.max_body_bytes == 0 {
            return Err("max-body-bytes must be greater than 0".into());
        }
        Ok(ServerConfig {
            bind,
            source,
            token,
            tombstone_retention_secs: self.tombstone_retention_secs,
            max_body_bytes: self.max_body_bytes,
        })
    }
}

pub fn resolve_token(raw: Option<&str>) -> Result<String, String> {
    match raw {
        Some(tok) if tok.trim().is_empty() => {
            Err("CADET_SERVER_TOKEN (or --token) must be set and non-empty".into())
        }
        Some(tok) if tok != tok.trim() => Err(
            "CADET_SERVER_TOKEN (or --token) must not have leading or trailing whitespace".into(),
        ),
        Some(tok) => Ok(tok.to_string()),
        None => Err("CADET_SERVER_TOKEN (or --token) must be set and non-empty".into()),
    }
}

pub fn resolve_bind(
    bind_arg: Option<&str>,
    port_env: Option<&str>,
    default_host: &str,
) -> Result<SocketAddr, String> {
    let raw = if let Some(b) = bind_arg.map(str::trim).filter(|s| !s.is_empty()) {
        b.to_string()
    } else {
        let port = port_env.map(str::trim).filter(|s| !s.is_empty());
        format!("{default_host}:{}", port.unwrap_or(DEFAULT_PORT))
    };
    raw.parse::<SocketAddr>()
        .map_err(|e| format!("invalid bind address `{raw}`: {e}"))
}

pub fn startup_warnings(bind: SocketAddr, token: &str) -> Vec<&'static str> {
    let mut warnings = Vec::new();
    if token.chars().count() < MIN_RECOMMENDED_TOKEN_LEN {
        warnings.push(
            "CADET_SERVER_TOKEN (or --token) is shorter than 16 characters — use a longer random \
             token",
        );
    }
    if !bind.ip().is_loopback() {
        warnings.push(
            "bound to a non-loopback address without TLS — terminate TLS at a reverse proxy or \
             restrict network access",
        );
    }
    warnings
}
