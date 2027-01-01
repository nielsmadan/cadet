use crate::{jiff_now_ms, local_time, print_note, prompt, terminal_safe};
use cadet_registry::{CADET_SOURCE, ProjectRename, Registry, SourceConfig};
use cadet_sources::{SourceError, StorageKind, credentials};
use clap::{Args, Subcommand};
use std::collections::BTreeMap;
use std::io::Read;

#[derive(Subcommand)]
pub enum SourceCmd {
    /// Add another machine's cadet-server or an account elsewhere. Asks for its token without showing it.
    Add {
        /// Local name for this source (projects appear as `<name>/<project>`)
        name: String,
        /// Source provider type: `cadet` or `todoist` (read-only)
        #[arg(long = "type", default_value = CADET_SOURCE)]
        kind: String,
        /// Base URL of the source. Needed unless its type has a fixed one
        #[arg(long)]
        url: Option<String>,
        /// Account identity for providers that scope sources to an account
        #[arg(long)]
        account: Option<String>,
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
    #[command(
        about = "Set a server project's key prefix or display name on this client",
        long_about = "Set a server project's key prefix or display name on this client. Each option changes just that setting. The project id and the keys on the server stay the same.\n\nExample\n  cadet source rename studio/work --prefix SWORK --name \"Studio work\"\n  cadet show SWORK-4\n  cadet show studio/work/WORK-4\n  cadet source rename studio/work --clear"
    )]
    Rename {
        /// Project as listed by `cadet source ls`, e.g. studio/work
        #[arg(value_name = "SOURCE/PROJECT")]
        id: String,
        #[command(flatten)]
        change: RenameOptions,
    },
    /// Replace the stored token of a source
    Token {
        /// Source name
        name: String,
        /// Read the token from standard input
        #[arg(long)]
        token_stdin: bool,
    },
    /// Forget a source, its token and its cached tasks. Changes nothing on the server.
    Rm {
        /// Source name
        name: String,
    },
}

#[derive(Args)]
#[group(required = true, multiple = true)]
pub struct RenameOptions {
    /// Key prefix on this client, without slashes, whitespace or control characters
    #[arg(long, conflicts_with = "clear_prefix")]
    prefix: Option<String>,
    /// Display name for this project on this client
    #[arg(long, conflicts_with = "clear_name")]
    name: Option<String>,
    /// Use the server's prefix again
    #[arg(long)]
    clear_prefix: bool,
    /// Use the server's display name again
    #[arg(long)]
    clear_name: bool,
    /// Use both the server's prefix and its display name again
    #[arg(long, conflicts_with_all = ["prefix", "name", "clear_prefix", "clear_name"])]
    clear: bool,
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
            kind,
            url,
            account,
            only,
            exclude,
            token_stdin,
            token_env,
            force,
        } => {
            let default_url = crate::adapters()
                .get(&kind)
                .and_then(|adapter| adapter.descriptor().default_url);
            if url.is_none() && default_url.is_none() && kind == CADET_SOURCE {
                return Err("--url is required for a source of type `cadet`".into());
            }
            let config = SourceConfig {
                kind,
                url: url.or(default_url),
                account,
                projects: (!only.is_empty()).then_some(only),
                exclude,
                token_env,
                renames: Default::default(),
            };
            add(&mut reg, &name, config, token_stdin, force)
        }
        SourceCmd::Ls => list(&reg),
        SourceCmd::Rename { id, change } => rename(&mut reg, &id, change),
        SourceCmd::Token { name, token_stdin } => {
            if let Some(var) = &reg.source(&name)?.token_env {
                return Err(format!(
                    "source `{name}` reads its token from the variable {} — change that variable, or remove `token_env` from config.toml first",
                    credentials::shown_variable(var)
                ));
            }
            let token = read_token(token_stdin, &name)?
                .ok_or("a token is required — run this in a terminal, or pass --token-stdin")?;
            let adapters = crate::adapters();
            cadet_sources::replace_source_token_with_adapters(
                &mut reg,
                &name,
                token,
                jiff_now_ms(),
                &adapters,
                &print_note,
            )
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

fn rename(reg: &mut Registry, id: &str, change: RenameOptions) -> Result<(), String> {
    let (source, project) = id.split_once('/').ok_or("expected <source>/<project>")?;
    if let Some(prefix) = &change.prefix {
        ProjectRename::validate_prefix(prefix)
            .map_err(|e| format!("--prefix `{}`: {e}", terminal_safe(prefix)))?;
    }
    if change
        .name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err("--name must not be empty".into());
    }
    let rename = reg.update(|reg| {
        let config = reg.source(source)?;
        let mut rename = config.renames.get(project).cloned().unwrap_or_default();
        if change.clear || change.clear_prefix {
            rename.prefix = None;
        } else if let Some(prefix) = change.prefix {
            rename.prefix = Some(prefix);
        }
        if change.clear || change.clear_name {
            rename.name = None;
        } else if let Some(name) = change.name {
            rename.name = Some(name.trim().to_string());
        }
        reg.put_rename(id, &rename)?;
        Ok(rename)
    })?;
    let details = rename_details(&rename);
    if !details.is_empty() {
        note_unlisted(reg, source, project);
    }
    warn_prefixes(reg);
    let line = if details.is_empty() {
        format!("using the server's prefix and name for `{id}`")
    } else {
        format!("on this client, `{id}`{details}")
    };
    crate::output::write_stdout_line(&line)
        .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
}

fn note_unlisted(reg: &Registry, source: &str, project: &str) {
    if let Err(error) = reg.source_project(source, project) {
        print_note(&error);
        return;
    }
    let adapters = crate::adapters();
    match cadet_sources::known_sources_with_adapters(reg, &adapters) {
        Ok(sources) => {
            let id = format!("{source}/{project}");
            if !sources
                .iter()
                .any(|s| s.projects.iter().any(|p| p.listed && p.project.id == id))
            {
                print_note(&format!(
                    "project `{id}` is not in the known list for source `{source}` — run `cadet source ls` to refresh it"
                ));
            }
        }
        Err(error) => print_note(&format!(
            "could not check the projects of source `{source}`: {error}"
        )),
    }
}

fn warn_prefixes(reg: &Registry) {
    let adapters = crate::adapters();
    match cadet_sources::prefix_warnings_with_adapters(reg, &adapters) {
        Ok(warnings) => crate::print_notes(&warnings),
        Err(err) => crate::print_note(&format!("could not check prefixes: {err}")),
    }
}

pub(crate) fn rename_details(rename: &ProjectRename) -> String {
    let mut details = String::new();
    if let Some(prefix) = &rename.prefix {
        details.push_str(&format!("  prefix `{}`", terminal_safe(prefix)));
    }
    if let Some(name) = &rename.name {
        details.push_str(&format!("  name `{}`", terminal_safe(name)));
    }
    details
}

// The name the source gives a project, unless it only repeats the id or this client renamed it.
pub(crate) fn project_details(
    id: &str,
    given_name: Option<&str>,
    rename: Option<&ProjectRename>,
) -> String {
    let given = given_name
        .filter(|given| *given != id && rename.is_none_or(|rename| rename.name.is_none()))
        .map(|given| format!("  name `{}`", terminal_safe(given)))
        .unwrap_or_default();
    format!("{}{given}", rename.map(rename_details).unwrap_or_default())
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
    config: SourceConfig,
    token_stdin: bool,
    force: bool,
) -> Result<(), String> {
    let adapters = crate::adapters();
    // Refuse a bad name, unknown type, or bad URL before asking for a token.
    let mut preview = reg.clone();
    preview.put_source(name, &config, force)?;
    let config = preview.source(name)?.clone();
    adapters.resolve(name, &config).map_err(|e| e.to_string())?;

    let new_token = if token_stdin {
        read_token(true, name)?
    } else if let Some(var) = &config.token_env {
        credentials::resolve_token_option(var)?;
        None
    } else {
        match credentials::resolve_source_token_for_binding(
            &reg.root,
            name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
            None,
        ) {
            Ok(_) => None,
            Err(credentials::TokenError::Missing(_)) => Some(read_token(false, name)?.ok_or(
                "a token is required — run this in a terminal, or pass --token-stdin or --token-env <VAR>",
            )?),
            Err(err) => return Err(err.to_string()),
        }
    };
    let existed = reg.has_source(name);
    let checked = cadet_sources::check_source_with_adapters(
        reg,
        name,
        config.clone(),
        new_token,
        force,
        &adapters,
        &print_note,
    )
    .map_err(|e| rejected_new_token(name, e))?;
    cadet_sources::save_source(reg, &checked, jiff_now_ms()).map_err(|e| e.to_string())?;
    warn_prefixes(reg);
    let filter = config.filter()?;
    let is_cadet = config.kind == CADET_SOURCE;
    let ids: Vec<String> = checked
        .discovery()
        .projects
        .iter()
        .filter(|project| project.access == cadet_sources::ProjectAccess::Listed)
        .filter(|project| filter.matches(&project.id))
        .map(|project| {
            let storage = if is_cadet {
                format!(
                    "  {}",
                    project.storage.map_or("unknown", StorageKind::as_str)
                )
            } else {
                project
                    .storage
                    .map(|kind| format!("  {}", kind.as_str()))
                    .unwrap_or_default()
            };
            let details = project_details(
                &project.id,
                project.display_name.as_deref(),
                config.renames.get(&project.id),
            );
            format!("{name}/{}{storage}{details}", project.id)
        })
        .collect();
    let action = if existed { "updated" } else { "added" };
    let version = if is_cadet {
        let shown = checked.server_version().unwrap_or("unknown");
        format!("  version {}", terminal_safe(shown))
    } else {
        checked
            .server_version()
            .map(|v| format!("  version {}", terminal_safe(v)))
            .unwrap_or_default()
    };
    let mut out = String::new();
    let ro = if checked.discovery().capabilities.is_read_only() {
        "  [read-only]"
    } else {
        ""
    };
    crate::output::push_line(
        &mut out,
        format_args!(
            "{action} source `{name}` at {}{version}{ro}",
            config.endpoint()
        ),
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
    for pat in filter
        .exclude
        .iter()
        .filter(|pat| !checked.projects.iter().any(|id| pat.matches(id)))
    {
        crate::output::push_line(
            &mut out,
            format_args!("  exclude `{}` matched no project", pat.as_str()),
        );
    }
    if let Some(patterns) = &filter.projects {
        for pattern in patterns
            .iter()
            .filter(|pattern| !pattern.is_wildcard() && filter.matches(pattern.as_str()))
        {
            let project = pattern.as_str();
            if !checked.projects.iter().any(|id| id == project) {
                crate::output::push_line(&mut out, format_args!("  {name}/{project}  not served"));
            }
        }
    }
    crate::output::write_stdout(&out)
        .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())?;
    Ok(())
}

pub(crate) fn known_project_details(reg: &Registry, known: &cadet_sources::KnownProject) -> String {
    let id = known.project.id.as_str();
    let bare = id.split_once('/').map_or(id, |(_, bare)| bare);
    project_details(bare, known.display_name.as_deref(), reg.project_rename(id))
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
    let adapters = crate::adapters();
    let answers: BTreeMap<_, _> =
        cadet_sources::refresh_sources_with_adapters(reg, jiff_now_ms(), &adapters, &print_note)
            .into_iter()
            .collect();
    warn_prefixes(reg);
    let mut out = String::new();
    for source in
        cadet_sources::known_sources_with_adapters(reg, &adapters).map_err(|e| e.to_string())?
    {
        let url = source.config.as_ref().map_or("", SourceConfig::endpoint);
        let is_cadet = source
            .config
            .as_ref()
            .is_ok_and(|config| config.kind == CADET_SOURCE);
        let version = if source.config.is_ok() && source.synced_ms.is_some() {
            if is_cadet {
                let shown = source.server_version.as_deref().unwrap_or("unknown");
                format!("  version {}", terminal_safe(shown))
            } else {
                source
                    .server_version
                    .as_deref()
                    .map(|v| format!("  version {}", terminal_safe(v)))
                    .unwrap_or_default()
            }
        } else {
            String::new()
        };
        let ro_badge = if source.config.is_ok() && source.capabilities.is_read_only() {
            "  [read-only]"
        } else {
            ""
        };
        let answered = match answers.get(&source.name) {
            Some(Ok(())) => {
                crate::output::push_line(
                    &mut out,
                    format_args!("{:<12} {url}{version}{ro_badge}", source.name),
                );
                true
            }
            Some(Err(err)) => {
                crate::output::push_line(
                    &mut out,
                    format_args!("{:<12} {url}{version}{ro_badge}", source.name),
                );
                crate::output::push_line(
                    &mut out,
                    format_args!("  ✗ {}", terminal_safe(&err.to_string())),
                );
                false
            }
            None => false,
        };
        if source.completeness.is_partial() {
            let detail = source
                .completeness
                .reason()
                .map(|r| format!(": {}", terminal_safe(r)))
                .unwrap_or_default();
            crate::output::push_line(
                &mut out,
                format_args!("  ⚠ partial listing{detail} — cached projects kept"),
            );
        }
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
            let storage = if is_cadet {
                format!("  {}", known.storage.map_or("unknown", StorageKind::as_str))
            } else {
                known
                    .storage
                    .map(|kind| format!("  {}", kind.as_str()))
                    .unwrap_or_default()
            };
            let details = known_project_details(reg, known);
            let status = known
                .access
                .status_label()
                .map(|label| format!("  {label}"))
                .unwrap_or_default();
            let proj_ro = if !source.capabilities.is_read_only()
                && known.listed
                && known.capabilities.is_read_only()
            {
                "  [read-only]"
            } else {
                ""
            };
            let synced = match known.synced_ms {
                Some(ms) => format!("  tasks as of {}", local_time(ms)),
                None => String::new(),
            };
            crate::output::push_line(
                &mut out,
                format_args!(
                    "  {}{storage}{details}{status}{proj_ro}{synced}",
                    known.project.id
                ),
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
