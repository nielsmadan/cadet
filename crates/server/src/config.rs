use crate::auth::{ActorKind, AuthRegistry, IdentitiesPolicy, IdentityRule, shown_env_name};
use crate::http::DEFAULT_MAX_BODY_BYTES;
use cadet_registry::{ProjectFilter, validate_token_env};
use cadet_remote_protocol::validate_actor_id;
use clap::Parser;
use std::collections::{BTreeMap, BTreeSet};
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
    pub identities: IdentitiesPolicy,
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
                    identities: IdentitiesPolicy::default(),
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
                "cadet_config"
                    | "projects"
                    | "exclude"
                    | "allow_project_creation"
                    | "projects_dir"
                    | "retired_identities"
                    | "identities"
            )
        }) {
            return Err(format!(
                "unknown key `{key}` — expected `cadet_config`, `projects`, `exclude`, `allow_project_creation`, `projects_dir`, `retired_identities`, or `identities`"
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
        let identities = parse_identities(doc.get("retired_identities"), doc.get("identities"))?;
        Ok(Self {
            home,
            filter,
            project_creation,
            unused_projects_dir,
            identities,
        })
    }
}

fn parse_identities(
    retired_item: Option<&toml_edit::Item>,
    identities_item: Option<&toml_edit::Item>,
) -> Result<IdentitiesPolicy, String> {
    let mut retired = Vec::new();
    let mut retired_set = BTreeSet::new();
    if let Some(item) = retired_item {
        let arr = item
            .as_array()
            .ok_or("`retired_identities` must be a list of identity ids")?;
        for val in arr.iter() {
            let id = val
                .as_str()
                .ok_or("`retired_identities` must be a list of identity ids")?;
            validate_actor_id(id)?;
            if !retired_set.insert(id.to_string()) {
                return Err(format!("duplicate retired identity `{id}`"));
            }
            retired.push(id.to_string());
        }
    }

    let mut identities = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_vars: BTreeMap<String, String> = BTreeMap::new();
    if let Some(item) = identities_item {
        let tables: Vec<&dyn toml_edit::TableLike> = match item {
            toml_edit::Item::ArrayOfTables(list) => list
                .iter()
                .map(|tbl| tbl as &dyn toml_edit::TableLike)
                .collect(),
            toml_edit::Item::Value(toml_edit::Value::Array(arr)) => arr
                .iter()
                .map(|val| {
                    val.as_inline_table()
                        .map(|tbl| tbl as &dyn toml_edit::TableLike)
                        .ok_or_else(|| "`identities` must be an array of tables".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("`identities` must be an array of tables".into()),
        };
        for tbl in tables {
            if let Some((key, _)) = tbl
                .iter()
                .find(|(key, _)| !matches!(*key, "id" | "kind" | "token_envs"))
            {
                if key == "token" {
                    return Err(
                        "unknown key `token` in `identities` — reference named environment variables via `token_envs`, not inline secrets"
                            .into(),
                    );
                }
                return Err(format!(
                    "unknown key `{key}` in `identities` — expected `id`, `kind`, or `token_envs`"
                ));
            }
            let id = tbl
                .get("id")
                .and_then(toml_edit::Item::as_str)
                .ok_or("each identity entry must set string `id`")?;
            validate_actor_id(id)?;
            if retired_set.contains(id) {
                return Err(format!(
                    "identity `{id}` is retired and cannot be reassigned"
                ));
            }
            if !seen_ids.insert(id.to_string()) {
                return Err(format!("duplicate identity `{id}`"));
            }
            let kind_raw = tbl
                .get("kind")
                .and_then(toml_edit::Item::as_str)
                .ok_or_else(|| format!("identity `{id}` must set string `kind`"))?;
            let kind = ActorKind::parse(kind_raw)?;
            let env_arr = tbl
                .get("token_envs")
                .and_then(toml_edit::Item::as_array)
                .ok_or_else(|| {
                    format!("identity `{id}` must set `token_envs` to a list of environment variable names")
                })?;
            let mut token_envs = Vec::with_capacity(env_arr.len());
            for val in env_arr.iter() {
                let var = val.as_str().ok_or_else(|| {
                    format!("identity `{id}` `token_envs` entries must be strings")
                })?;
                let var = validate_token_env(var)?;
                if var == "CADET_SERVER_TOKEN" {
                    return Err(format!(
                        "identity `{id}` cannot use `CADET_SERVER_TOKEN` — use a dedicated environment variable"
                    ));
                }
                if let Some(other) = seen_vars.insert(var.clone(), id.to_string()) {
                    let shown = shown_env_name(&var);
                    return Err(if other == id {
                        format!("identity `{id}` lists {shown} more than once")
                    } else {
                        format!(
                            "ambiguous identity config: `{other}` and `{id}` both reference {shown}"
                        )
                    });
                }
                token_envs.push(var);
            }
            identities.push(IdentityRule {
                id: id.to_string(),
                kind,
                token_envs,
            });
        }
    }

    Ok(IdentitiesPolicy {
        retired,
        identities,
    })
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
    pub token: Option<String>,
    pub tombstone_retention_secs: u64,
    pub max_body_bytes: usize,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("source", &self.source)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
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
        let source = select_source(self.db, self.config, legacy_db_exists)?;
        let token = match (&source, self.token.as_deref()) {
            (_, Some(raw)) => Some(resolve_token(Some(raw))?),
            (Source::Configured { .. }, None) => None,
            (Source::Standalone { .. } | Source::LegacyStandalone { .. }, None) => {
                Some(resolve_token(None)?)
            }
        };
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

pub fn startup_warnings_for_auth(bind: SocketAddr, auth: &AuthRegistry) -> Vec<String> {
    let mut warnings: Vec<String> = auth
        .weak_token_labels(MIN_RECOMMENDED_TOKEN_LEN)
        .into_iter()
        .map(|label| format!("{label} is shorter than 16 characters — use a longer random token"))
        .collect();
    if !bind.ip().is_loopback() {
        warnings.push(
            "bound to a non-loopback address without TLS — terminate TLS at a reverse proxy or \
             restrict network access"
                .into(),
        );
    }
    warnings
}
