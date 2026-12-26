use crate::{jiff_now_ms, local_time, print_note, prompt, terminal_safe};
use cadet_registry::{CadetSource, Registry};
use cadet_sources::{SourceError, credentials};
use clap::Subcommand;
use std::collections::BTreeMap;
use std::io::Read;

#[derive(Subcommand)]
pub enum SourceCmd {
    /// Add another machine's cadet-server. Asks for its token without showing it.
    Add {
        name: String,
        /// Base URL of its cadet-server
        #[arg(long)]
        url: String,
        /// Show only matching projects of the source (supports `*` wildcards). Repeatable.
        #[arg(long = "only", value_name = "PATTERN")]
        only: Vec<String>,
        /// Hide matching projects of the source (supports `*` wildcards). Repeatable.
        #[arg(long = "exclude", value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Read the token from standard input
        #[arg(long, conflicts_with = "token_env")]
        token_stdin: bool,
        /// Environment variable that holds the token
        #[arg(long, value_name = "VAR")]
        token_env: Option<String>,
        /// Replace a source of this name
        #[arg(long)]
        force: bool,
    },
    /// Ask every source for its projects and show what each one answers
    Ls,
    /// Replace the stored token of a source
    Token {
        name: String,
        /// Read the token from standard input
        #[arg(long)]
        token_stdin: bool,
    },
    /// Forget a source, its token and its cached tasks. Changes nothing on the server.
    Rm { name: String },
}

pub(crate) fn read_token(from_stdin: bool, name: &str) -> Result<Option<String>, String> {
    let raw = if from_stdin {
        let mut raw = String::new();
        std::io::stdin()
            .read_to_string(&mut raw)
            .map_err(|e| format!("could not read the token: {e}"))?;
        raw
    } else if prompt::is_interactive() {
        prompt::ask_hidden(&format!("token for `{name}` (not shown)")).map_err(|e| e.to_string())?
    } else {
        return Ok(None);
    };
    credentials::validate_token(raw.trim()).map(Some)
}

pub fn run(cmd: SourceCmd, mut reg: Registry) -> Result<(), String> {
    match cmd {
        SourceCmd::Add {
            name,
            url,
            only,
            exclude,
            token_stdin,
            token_env,
            force,
        } => {
            let config = CadetSource {
                url,
                projects: (!only.is_empty()).then_some(only),
                exclude,
                token_env,
            };
            add(&mut reg, &name, config, token_stdin, force)
        }
        SourceCmd::Ls => list(&reg),
        SourceCmd::Token { name, token_stdin } => {
            if let Some(var) = &reg.source(&name)?.token_env {
                return Err(format!(
                    "source `{name}` reads its token from the variable {} — change that variable, or remove `token_env` from config.toml first",
                    credentials::shown_variable(var)
                ));
            }
            let token = read_token(token_stdin, &name)?
                .ok_or("a token is required — run this in a terminal, or pass --token-stdin")?;
            cadet_sources::replace_source_token(&mut reg, &name, token, jiff_now_ms(), &print_note)
                .map_err(|e| rejected_new_token(&name, e))?;
            crate::output::write_stdout_line(&format!("source `{name}` accepted the new token"))
                .map_err(|e| {
                    crate::output::stdout_write_error(e, crate::output::SAVED).to_string()
                })?;
            Ok(())
        }
        SourceCmd::Rm { name } => {
            let default = reg.default.clone();
            cadet_sources::remove_source(&mut reg, &name, crate::announce_wait)
                .map_err(|e| e.to_string())?;
            let moved = match &reg.default {
                _ if reg.default == default => String::new(),
                Some(id) => format!("; default project is now `{id}`"),
                None => "; no default project is set".to_string(),
            };
            crate::output::write_stdout_line(&format!(
                "removed source `{name}` with its stored token and cached tasks — nothing on the server was touched{moved}"
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())?;
            Ok(())
        }
    }
}

fn rejected_new_token(name: &str, err: SourceError) -> String {
    match err {
        SourceError::TokenRejected(_) => {
            format!("source `{name}` rejected this token — nothing was saved")
        }
        err => format!("{err} — nothing was saved"),
    }
}

fn add(
    reg: &mut Registry,
    name: &str,
    config: CadetSource,
    token_stdin: bool,
    force: bool,
) -> Result<(), String> {
    // Refuse a bad name or URL before asking for a token.
    let mut preview = reg.clone();
    preview.put_source(name, &config, force)?;
    let config = preview.source(name)?.clone();

    let new_token = if token_stdin {
        read_token(true, name)?
    } else if let Some(var) = &config.token_env {
        credentials::resolve_token_option(var)?;
        None
    } else {
        match credentials::resolve_source_token(&reg.root, name, &config.url, None) {
            Ok(_) => None,
            Err(_) => Some(read_token(false, name)?.ok_or(
                "a token is required — run this in a terminal, or pass --token-stdin or --token-env <VAR>",
            )?),
        }
    };
    let existed = reg.has_source(name);
    let checked =
        cadet_sources::check_source(reg, name, config.clone(), new_token, force, &print_note)
            .map_err(|e| rejected_new_token(name, e))?;
    cadet_sources::save_source(reg, &checked, jiff_now_ms()).map_err(|e| e.to_string())?;
    let filter = config.filter()?;
    let ids: Vec<String> = checked
        .projects
        .iter()
        .filter(|id| filter.matches(id))
        .map(|id| format!("{name}/{id}"))
        .collect();
    let action = if existed { "updated" } else { "added" };
    let mut out = String::new();
    crate::output::push_line(
        &mut out,
        format_args!("{action} source `{name}` at {}", config.url),
    );
    if ids.is_empty() {
        let note = if checked.projects.is_empty() {
            "  it serves no project yet"
        } else {
            "  none of its projects match your filter"
        };
        crate::output::push_line(&mut out, format_args!("{note}"));
    }
    for id in ids {
        crate::output::push_line(&mut out, format_args!("  {id}"));
    }
    crate::output::write_stdout(&out)
        .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())?;
    Ok(())
}

fn list(reg: &Registry) -> Result<(), String> {
    if let Some(error) = &reg.sources_error {
        return Err(error.clone());
    }
    if reg.sources.is_empty() {
        crate::output::write_stdout_line("no sources — run `cadet source add <name> --url <url>`")
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
        return Ok(());
    }
    let answers: BTreeMap<_, _> = cadet_sources::refresh_sources(reg, jiff_now_ms(), &print_note)
        .into_iter()
        .collect();
    let mut out = String::new();
    for source in cadet_sources::known_sources(reg).map_err(|e| e.to_string())? {
        let url = source.config.as_ref().map_or("", |c| c.url.as_str());
        let answered = match answers.get(&source.name) {
            Some(Ok(())) => {
                crate::output::push_line(&mut out, format_args!("{:<12} {url}", source.name));
                true
            }
            Some(Err(err)) => {
                crate::output::push_line(&mut out, format_args!("{:<12} {url}", source.name));
                crate::output::push_line(
                    &mut out,
                    format_args!("  ✗ {}", terminal_safe(&err.to_string())),
                );
                false
            }
            None => false,
        };
        if !answered && source.config.is_ok() {
            match source.synced_ms {
                Some(ms) => crate::output::push_line(
                    &mut out,
                    format_args!("  last answered {}", local_time(ms)),
                ),
                None => crate::output::push_line(&mut out, format_args!("  never answered")),
            }
        }
        for known in &source.projects {
            let listed = if known.listed { "" } else { "  not listed now" };
            let synced = match known.synced_ms {
                Some(ms) => format!("  tasks as of {}", local_time(ms)),
                None => String::new(),
            };
            crate::output::push_line(
                &mut out,
                format_args!("  {}{listed}{synced}", known.project.id),
            );
        }
        for id in &source.hidden {
            crate::output::push_line(
                &mut out,
                format_args!("  {id}  hidden by the local project of the same id"),
            );
        }
        if answered {
            for pattern in &source.unmatched_excludes {
                crate::output::push_line(
                    &mut out,
                    format_args!("  exclude `{pattern}` matched no project"),
                );
            }
        }
        if let Ok(config) = &source.config
            && let Ok(filter) = config.filter()
            && let Some(patterns) = &filter.projects
        {
            for pattern in patterns
                .iter()
                .filter(|pattern| !pattern.is_wildcard() && filter.matches(pattern.as_str()))
            {
                let id = format!("{}/{}", source.name, pattern.as_str());
                let seen = source.projects.iter().any(|known| known.project.id == id);
                if answered && !seen && !source.hidden.contains(&id) {
                    crate::output::push_line(&mut out, format_args!("  {id}  not served"));
                }
            }
        }
    }
    crate::output::write_stdout(&out)
        .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
    Ok(())
}
