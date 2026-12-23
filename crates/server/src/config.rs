use crate::http::DEFAULT_MAX_BODY_BYTES;
use clap::Parser;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

pub const DEFAULT_TOMBSTONE_RETENTION_SECS: u64 = 2_592_000;
pub const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";

#[derive(Parser)]
#[command(name = "cadet-server", version)]
pub struct Cli {
    #[arg(long, env = "CADET_SERVER_BIND")]
    pub bind: Option<String>,
    #[arg(long, env = "CADET_SERVER_DB", default_value = "cadet.db")]
    pub db: PathBuf,
    #[arg(long, env = "CADET_SERVER_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    #[arg(
        long,
        env = "CADET_TOMBSTONE_RETENTION_SECS",
        default_value_t = DEFAULT_TOMBSTONE_RETENTION_SECS
    )]
    pub tombstone_retention_secs: u64,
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
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("tombstone_retention_secs", &self.tombstone_retention_secs)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

#[derive(Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub db: PathBuf,
    pub token: String,
    pub tombstone_retention_secs: u64,
    pub max_body_bytes: usize,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("db", &self.db)
            .field("token", &"[REDACTED]")
            .field("tombstone_retention_secs", &self.tombstone_retention_secs)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

impl Cli {
    pub fn into_config(self, port_env: Option<&str>) -> Result<ServerConfig, String> {
        let token = resolve_token(self.token.as_deref())?;
        let bind = resolve_bind(self.bind.as_deref(), port_env)?;
        if self.max_body_bytes == 0 {
            return Err("max-body-bytes must be greater than 0".into());
        }
        Ok(ServerConfig {
            bind,
            db: self.db,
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

pub fn resolve_bind(bind_arg: Option<&str>, port_env: Option<&str>) -> Result<SocketAddr, String> {
    let raw = if let Some(b) = bind_arg.map(str::trim).filter(|s| !s.is_empty()) {
        b.to_string()
    } else if let Some(p) = port_env.map(str::trim).filter(|s| !s.is_empty()) {
        format!("0.0.0.0:{p}")
    } else {
        DEFAULT_BIND_ADDR.to_string()
    };
    raw.parse::<SocketAddr>()
        .map_err(|e| format!("invalid bind address `{raw}`: {e}"))
}
