use crate::SourceError;
use cadet_backend_remote::{
    RemoteBackend, is_non_loopback_http, is_same_address, normalize_base_url, uses_proxy,
};
pub use cadet_registry::validate_token_env;
use cadet_registry::{Project, Registry, replace_file};
use std::fmt;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

const GENERAL_VARIABLE: &str = "CADET_REMOTE_TOKEN";

pub fn path(root: &Path) -> PathBuf {
    root.join("credentials.toml")
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("{0}")]
    Missing(String),
    #[error("{0}")]
    Invalid(String),
}

impl From<String> for TokenError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

impl From<TokenError> for String {
    fn from(err: TokenError) -> Self {
        err.to_string()
    }
}

pub struct Token {
    pub(crate) value: String,
    pub(crate) warnings: Vec<String>,
    // Stored without the address it was given for.
    pub(crate) unbound: bool,
}

impl Token {
    pub fn given(raw: &str) -> Result<Self, String> {
        validate_token(raw).map(Self::plain)
    }

    fn plain(value: String) -> Self {
        Self {
            value,
            warnings: Vec::new(),
            unbound: false,
        }
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

enum GivenFor {
    Address(String),
    NotRecorded,
    Unreadable,
}

impl GivenFor {
    fn covers(&self, url: &str) -> bool {
        matches!(self, Self::Address(address) if is_same_address(address, url))
    }
}

impl fmt::Display for GivenFor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(address) => f.write_str(address),
            Self::NotRecorded => f.write_str("no recorded address"),
            Self::Unreadable => f.write_str("an address that cannot be read"),
        }
    }
}

struct StoredToken {
    value: String,
    given_for: GivenFor,
}

pub fn insecure_url_warning(url: &str) -> Option<String> {
    let proxy = match uses_proxy(url) {
        true => " and through the proxy set in the environment, which can read it",
        false => "",
    };
    is_non_loopback_http(url).then(|| {
        format!(
            "⚠ sending remote token over plain HTTP to {url}{proxy} — use HTTPS for non-loopback servers"
        )
    })
}

pub fn validate_token(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "remote token must be non-empty and contain no whitespace or control characters".into(),
        );
    }
    Ok(raw.to_string())
}

pub fn resolve_token_env(var: &str) -> Result<String, TokenError> {
    resolve_token_env_with(var, |k| std::env::var(k).ok())
}

// For the value of `--token-env`, which may be the token by mistake and is never repeated.
pub fn resolve_token_option(var: &str) -> Result<String, TokenError> {
    resolve_token_env(&validate_token_env(var)?).map_err(|err| match err {
        TokenError::Missing(_) => TokenError::Missing(
            "the variable given to --token-env is not set or empty — give the name of a variable, not the token"
                .into(),
        ),
        err => err,
    })
}

// `token_env` may hold the token itself by mistake, so only what looks like a name is repeated.
// The length keeps out a hexadecimal token that starts with a letter.
pub fn shown_variable(var: &str) -> String {
    let is_name = var.len() < 40
        && !var.starts_with(|c: char| c.is_ascii_digit())
        && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    match is_name {
        true => format!("`{var}`"),
        false => "named in `token_env`, which takes a variable's name and not the token,".into(),
    }
}

fn resolve_token_env_with(
    var: &str,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<String, TokenError> {
    let raw = get_env(var).ok_or_else(|| {
        TokenError::Missing(format!(
            "remote token environment variable {} is not set",
            shown_variable(var)
        ))
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TokenError::Missing(format!(
            "remote token environment variable {} is empty",
            shown_variable(var)
        )));
    }
    Ok(validate_token(trimmed)?)
}

pub fn resolve_token(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
    token_env: Option<&str>,
) -> Result<Token, TokenError> {
    resolve_token_with_env(root, project_id, url, token_env, |k| std::env::var(k).ok())
}

// For registering a project at `url`: a stored token given for another address is passed over.
pub fn resolve_token_to_register(
    root: &Path,
    project_id: &str,
    url: &str,
    is_registered_here: bool,
) -> Result<Token, TokenError> {
    let usable = match load_doc(root)? {
        Some((doc, _)) => stored_token(root, &doc, "projects", project_id)?
            .is_some_and(|stored| may_be_used(&stored, url, is_registered_here)),
        None => false,
    };
    resolve_token(root, usable.then_some(project_id), url, None)
}

fn may_be_used(stored: &StoredToken, url: &str, is_registered_here: bool) -> bool {
    match stored.given_for {
        GivenFor::NotRecorded => is_registered_here,
        _ => stored.given_for.covers(url),
    }
}

fn resolve_token_with_env(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
    token_env: Option<&str>,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<Token, TokenError> {
    let general = get_env(GENERAL_VARIABLE)
        .map(|raw| raw.trim().to_string())
        .filter(|general| !general.is_empty());
    let own = match token_env {
        Some(var) => Some(Token::plain(resolve_token_env_with(var, get_env)?)),
        None => resolve_stored_token(root, project_id, url)?,
    };
    match (own, general) {
        (Some(mut token), general) => {
            token.warnings.extend(unused_note(general, &token.value));
            Ok(token)
        }
        (None, Some(general)) => Ok(Token::plain(validate_token(&general)?)),
        (None, None) => Err(TokenError::Missing(match project_id {
            Some(id) => format!(
                "no remote token found for `{id}` — give it one with `{}`, or set {GENERAL_VARIABLE}",
                register_command(id, url)
            ),
            None => format!("no remote token found for {url}"),
        })),
    }
}

pub fn unused_variable_note(used: &str) -> Option<String> {
    unused_note(std::env::var(GENERAL_VARIABLE).ok(), used)
}

fn unused_note(general: Option<String>, used: &str) -> Option<String> {
    let general = general?;
    let is_unused = !general.trim().is_empty() && general.trim() != used;
    is_unused.then(|| {
        format!(
            "note: {GENERAL_VARIABLE} is set but not used: a stored token and `token_env` come first"
        )
    })
}

fn register_command(id: &str, url: &str) -> String {
    format!("cadet project add {id} --backend remote --url {url}")
}

fn resolve_stored_token(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
) -> Result<Option<Token>, TokenError> {
    let Some((doc, warning)) = load_doc(root)? else {
        return Ok(None);
    };
    let own = match project_id {
        Some(id) => stored_token(root, &doc, "projects", id)?.map(|stored| (id, stored)),
        None => None,
    };
    let (value, unbound) = match own {
        Some((id, stored)) => match &stored.given_for {
            GivenFor::NotRecorded => (stored.value, true),
            given_for if given_for.covers(url) => (stored.value, false),
            given_for => {
                return Err(TokenError::Missing(format!(
                    "the token stored for project `{id}` was given for {given_for}, not {url} — run `{}` to give one for this address",
                    register_command(id, url)
                )));
            }
        },
        None => match server_token(root, &doc, url)? {
            Some(token) => (token, false),
            None => return Ok(None),
        },
    };
    Ok(Some(Token {
        value: validate_token(&value)?,
        warnings: Vec::from_iter(warning),
        unbound,
    }))
}

fn stored_token(
    root: &Path,
    doc: &DocumentMut,
    group: &str,
    id: &str,
) -> Result<Option<StoredToken>, String> {
    let entry = doc
        .get(group)
        .and_then(|entries| entries.as_table_like())
        .and_then(|entries| entries.get(id));
    let Some(token) = entry.and_then(|entry| entry.get("token")) else {
        return Ok(None);
    };
    let value = token.as_str().ok_or_else(|| {
        format!(
            "malformed credentials at {}: `{group}.{id}.token` must be a string",
            path(root).display()
        )
    })?;
    let given_for = match entry.and_then(|entry| entry.get("url")) {
        None => GivenFor::NotRecorded,
        Some(url) => url
            .as_str()
            .and_then(|url| normalize_base_url(url).ok())
            .map_or(GivenFor::Unreadable, GivenFor::Address),
    };
    Ok(Some(StoredToken {
        value: value.to_string(),
        given_for,
    }))
}

// Records that the token a server accepted belongs to `url`. The note says what was done.
fn bind_project_token(reg: &Registry, id: &str, url: &str, accepted: &str) -> Option<String> {
    let bound = reg.with_current(|reg| {
        let Some((doc, _)) = load_doc(&reg.root)? else {
            return Ok(false);
        };
        let is_unbound = stored_token(&reg.root, &doc, "projects", id)?.is_some_and(|stored| {
            matches!(stored.given_for, GivenFor::NotRecorded) && stored.value == accepted
        });
        if reg.find(id).is_none() || !is_unbound {
            return Ok(false);
        }
        save_entry(&reg.root, "projects", id, &[("url", url)]).map(|()| true)
    });
    match bound {
        Ok(true) => Some(format!(
            "the token stored for project `{id}` now belongs to {url} and is sent nowhere else"
        )),
        Ok(false) => None,
        Err(err) => Some(format!(
            "the token stored for project `{id}` could not be tied to {url}, so a changed address would still get it: {err}"
        )),
    }
}

pub fn connect_project(
    reg: &Registry,
    project: &Project,
    url: &str,
    token: Token,
) -> Result<RemoteBackend, SourceError> {
    let backend = RemoteBackend::new(url, project.remote_id(), token.value.as_str())
        .map_err(|err| SourceError::Config(err.to_string()))?;
    if !token.unbound {
        return Ok(backend);
    }
    let (reg, id, url) = (reg.clone(), project.id.clone(), url.to_string());
    Ok(backend.on_accepted(move || bind_project_token(&reg, &id, &url, &token.value)))
}

fn server_token(
    root: &Path,
    doc: &toml_edit::DocumentMut,
    url: &str,
) -> Result<Option<String>, String> {
    let Some(servers) = doc.get("servers").and_then(|s| s.as_table_like()) else {
        return Ok(None);
    };
    for (server_url, item) in servers.iter() {
        if is_same_address(server_url, url)
            && let Some(val) = item.get("token")
        {
            let token = val.as_str().ok_or_else(|| {
                format!(
                    "malformed credentials at {}: `servers.\"{server_url}\".token` must be a string",
                    path(root).display()
                )
            })?;
            return Ok(Some(token.to_string()));
        }
    }
    Ok(None)
}

// CADET_REMOTE_TOKEN names no server, so using it here would send one token to every source.
pub fn resolve_source_token(
    root: &Path,
    source: &str,
    url: &str,
    token_env: Option<&str>,
) -> Result<Token, TokenError> {
    if let Some(var) = token_env {
        return resolve_token_env(var).map(Token::plain);
    }
    let missing = || {
        TokenError::Missing(format!(
            "no token found for source `{source}` — give it one with `cadet source token {source}`"
        ))
    };
    let (doc, warning) = load_doc(root)?.ok_or_else(missing)?;
    let value = match stored_token(root, &doc, "sources", source)? {
        Some(stored) if stored.given_for.covers(url) => stored.value,
        Some(stored) => {
            return Err(TokenError::Missing(format!(
                "the token stored for source `{source}` was given for {}, not {url} — run `cadet source token {source}` to give one for this address",
                stored.given_for
            )));
        }
        None => server_token(root, &doc, url)?.ok_or_else(missing)?,
    };
    Ok(Token {
        value: validate_token(&value)?,
        warnings: Vec::from_iter(warning),
        unbound: false,
    })
}

// Callers of these hold the registry lock (`Registry::update`), or two saves lose one token.
pub fn save_source_token(root: &Path, source: &str, url: &str, token: &str) -> Result<(), String> {
    let token = validate_token(token)?;
    save_entry(root, "sources", source, &[("url", url), ("token", &token)])
}

pub fn remove_source_token(root: &Path, source: &str) -> Result<(), String> {
    remove_entry(root, "sources", source)
}

pub(crate) fn drop_unused_source_token(
    root: &Path,
    source: &str,
    url: &str,
    token_env: Option<&str>,
) -> Result<(), String> {
    let Some((doc, _)) = load_doc(root)? else {
        return Ok(());
    };
    let stored = stored_token(root, &doc, "sources", source)?;
    if token_env.is_none() && stored.is_some_and(|stored| stored.given_for.covers(url)) {
        return Ok(());
    }
    remove_source_token(root, source)
}

pub fn save_project_token(
    root: &Path,
    project_id: &str,
    url: &str,
    token: &str,
) -> Result<(), String> {
    let token = validate_token(token)?;
    let values = [("url", url), ("token", &token)];
    save_entry(root, "projects", project_id, &values)
}

pub fn drop_unusable_project_token(
    root: &Path,
    project_id: &str,
    url: &str,
    is_registered_here: bool,
) -> Result<(), String> {
    let Some((doc, _)) = load_doc(root)? else {
        return Ok(());
    };
    match stored_token(root, &doc, "projects", project_id)? {
        Some(stored) if !may_be_used(&stored, url, is_registered_here) => {
            remove_project_token(root, project_id)
        }
        _ => Ok(()),
    }
}

pub fn remove_project_token(root: &Path, project_id: &str) -> Result<(), String> {
    remove_entry(root, "projects", project_id)
}

fn save_entry(root: &Path, group: &str, id: &str, values: &[(&str, &str)]) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut doc = load_doc(root)?.map(|(doc, _)| doc).unwrap_or_default();
    if !doc.get(group).is_some_and(|item| item.is_table_like()) {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc[group] = toml_edit::Item::Table(t);
    }
    let entries = doc[group]
        .as_table_like_mut()
        .expect("just ensured this is a table");
    if !entries.get(id).is_some_and(|item| item.is_table_like()) {
        entries.insert(id, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let entry = entries
        .get_mut(id)
        .and_then(|entry| entry.as_table_like_mut())
        .expect("just ensured this is a table");
    for (key, value) in values {
        entry.insert(key, toml_edit::value(*value));
    }
    write(root, &doc.to_string())
}

fn remove_entry(root: &Path, group: &str, id: &str) -> Result<(), String> {
    let Some((mut doc, _)) = load_doc(root)? else {
        return Ok(());
    };
    let Some(entries) = doc.get_mut(group).and_then(|g| g.as_table_like_mut()) else {
        return Ok(());
    };
    if entries.remove(id).is_none() {
        return Ok(());
    }
    if entries.is_empty() {
        doc.remove(group);
    }
    write(root, &doc.to_string())
}

fn load_doc(root: &Path) -> Result<Option<(toml_edit::DocumentMut, Option<String>)>, String> {
    let file = path(root);
    let meta = match std::fs::metadata(&file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", file.display())),
    };
    let src = std::fs::read_to_string(&file)
        .map_err(|e| format!("could not read {}: {e}", file.display()))?;
    // The parser's own message quotes the line, which can hold a token.
    let doc: toml_edit::DocumentMut = src.parse().map_err(|e: toml_edit::TomlError| {
        let at = e
            .span()
            .and_then(|span| src.get(..span.start))
            .map(|before| format!(" near line {}", before.matches('\n').count() + 1))
            .unwrap_or_default();
        format!(
            "malformed credentials at {}: not valid TOML{at}",
            file.display()
        )
    })?;
    Ok(Some((doc, loose_mode_warning(&file, &meta))))
}

#[cfg(unix)]
fn loose_mode_warning(file: &Path, meta: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;

    let mode = meta.permissions().mode();
    (mode & 0o077 != 0).then(|| {
        format!(
            "⚠ {} has permissive mode {:o} — run `chmod 600 {}`",
            file.display(),
            mode & 0o777,
            file.display()
        )
    })
}

#[cfg(not(unix))]
fn loose_mode_warning(_file: &Path, _meta: &std::fs::Metadata) -> Option<String> {
    None
}

fn write(root: &Path, text: &str) -> Result<(), String> {
    let file = path(root);
    if file.is_symlink() && !file.exists() {
        return Err(format!(
            "{} is a link to a file that does not exist",
            file.display()
        ));
    }
    replace_file(&file, text, true).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from<'a>(pairs: &[(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: BTreeMap<&str, &str> = pairs.iter().copied().collect();
        move |k| map.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn a_token_comes_from_token_env_then_the_project_then_the_server_then_the_general_variable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            r#"
[projects.work]
token = "proj-token"

[servers."https://example.com/"]
token = "server-token"
"#,
        )
        .unwrap();

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            Some("MY_TOKEN"),
            env_from(&[
                ("MY_TOKEN", "env-token"),
                ("CADET_REMOTE_TOKEN", "global-token"),
            ]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "env-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "proj-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("other"),
            "HTTPS://EXAMPLE.COM:443",
            None,
            env_from(&[("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "server-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("other"),
            "https://elsewhere.example",
            None,
            env_from(&[("CADET_REMOTE_TOKEN", " global-token\n")]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "global-token");
    }

    #[test]
    fn a_general_variable_that_is_passed_over_is_named_without_its_value() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "https://h", "tok-p").unwrap();
        let warnings = |general| {
            let env = env_from(&[("CADET_REMOTE_TOKEN", general), ("MINE", "tok-e")]);
            [None, Some("MINE")].map(|var| {
                resolve_token_with_env(dir.path(), Some("work"), "https://h", var, &env)
                    .unwrap()
                    .warnings
            })
        };
        let note = "note: CADET_REMOTE_TOKEN is set but not used: a stored token and `token_env` come first";
        assert_eq!(warnings("tok-g"), [vec![note], vec![note]]);
        assert_eq!(warnings("tok-p"), [vec![], vec![note]]);
        assert_eq!(warnings("  "), [Vec::<String>::new(), vec![]]);
    }

    #[test]
    fn a_project_token_is_used_only_for_the_address_it_was_given_for() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "https://h", "tok-1").unwrap();
        let resolve = |url: &str| {
            let env = env_from(&[("CADET_REMOTE_TOKEN", "tok-g")]);
            resolve_token_with_env(dir.path(), Some("work"), url, None, env)
        };
        for same in ["https://h", "HTTPS://H/", "https://h:443/"] {
            assert_eq!(resolve(same).unwrap().value, "tok-1", "{same}");
        }
        for moved in [
            "http://h",
            "https://h:8443",
            "https://other",
            "https://h/api",
        ] {
            let err = resolve(moved).err().unwrap().to_string();
            assert!(err.contains("was given for https://h, not"), "{err}");
            assert!(
                err.contains(&format!(
                    "cadet project add work --backend remote --url {moved}"
                )),
                "{err}"
            );
            assert!(!err.contains("tok-"), "{err}");
        }
    }

    #[test]
    fn registering_passes_over_a_token_given_for_another_address() {
        let dir = tempfile::tempdir().unwrap();
        let resolve = |url: &str, is_registered_here| {
            resolve_token_to_register(dir.path(), "work", url, is_registered_here)
                .map(|token| token.value)
        };
        save_project_token(dir.path(), "work", "https://h", "tok-1").unwrap();
        assert_eq!(resolve("https://h", false).unwrap(), "tok-1");
        assert!(matches!(
            resolve("https://other", true),
            Err(TokenError::Missing(_))
        ));

        std::fs::write(path(dir.path()), "[projects.work]\ntoken = \"tok-2\"\n").unwrap();
        assert_eq!(resolve("https://h", true).unwrap(), "tok-2");
        assert!(matches!(
            resolve("https://h", false),
            Err(TokenError::Missing(_))
        ));
    }

    #[test]
    fn a_token_without_an_address_is_tied_once_to_the_one_that_accepted_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[projects.work]\nbackend = \"remote\"\nurl = \"https://h\"\n",
        )
        .unwrap();
        let old = "# mine\n[projects.work]\ntoken = \"tok-1\" # rotated in May\n";
        std::fs::write(path(dir.path()), old).unwrap();
        let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let text = || std::fs::read_to_string(path(dir.path())).unwrap();

        for (id, accepted) in [("gone", "tok-1"), ("work", "tok-0")] {
            assert_eq!(bind_project_token(&reg, id, "https://h", accepted), None);
            assert_eq!(text(), old);
        }
        let note = bind_project_token(&reg, "work", "https://h", "tok-1").unwrap();
        assert!(note.contains("now belongs to https://h"), "{note}");
        assert!(!note.contains("tok-1"), "{note}");
        assert_eq!(text(), format!("{old}url = \"https://h\"\n"));
        for url in ["https://h", "https://other"] {
            assert_eq!(bind_project_token(&reg, "work", url, "tok-1"), None);
        }
        assert_eq!(text(), format!("{old}url = \"https://h\"\n"));
    }

    #[test]
    fn a_variable_is_named_only_when_it_looks_like_a_name() {
        let hex = "deadbeef".repeat(8);
        for (var, is_shown) in [
            ("CADET_WORK_TOKEN", true),
            ("my_token2", true),
            ("hush-hush", false),
            ("2hush", false),
            (hex.as_str(), false),
        ] {
            for env in [env_from(&[]), env_from(&[(var, " ")])] {
                let err = resolve_token_env_with(var, env).unwrap_err().to_string();
                assert_eq!(err.contains(var), is_shown, "{err}");
                assert_eq!(err.contains("not the token"), !is_shown, "{err}");
            }
        }
    }

    #[test]
    fn an_option_that_holds_the_token_itself_is_not_repeated() {
        for typed in ["hush-hush-token", "HUSH_HUSH_TOKEN"] {
            let err = resolve_token_option(typed).err().unwrap().to_string();
            assert!(err.contains("not the token"), "{err}");
            assert!(!err.to_lowercase().contains("hush"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_token_file_is_private_and_stays_behind_its_link() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let real = kept.path().join("tokens");
        std::fs::write(&real, "").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, path(home.path())).unwrap();

        save_project_token(home.path(), "work", "https://h", "tok-1").unwrap();
        assert!(path(home.path()).is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("tok-1"));
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        std::fs::remove_file(&real).unwrap();
        let err = save_project_token(home.path(), "work", "https://h", "tok-2").unwrap_err();
        assert!(
            err.contains("is a link to a file that does not exist"),
            "{err}"
        );
        assert!(!err.contains("tok-2"), "{err}");
    }

    #[test]
    fn unset_or_blank_token_env_fails_loudly_without_fallthrough() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "https://example.com", "proj-token").unwrap();

        let err = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            Some("MISSING_VAR"),
            env_from(&[("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("MISSING_VAR"));
        assert!(err.to_string().contains("not set"));

        let err = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            Some("BLANK_VAR"),
            env_from(&[("BLANK_VAR", "   "), ("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("BLANK_VAR"));
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn blank_global_env_falls_through_to_credentials_file() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "https://example.com", "proj-token").unwrap();

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[("CADET_REMOTE_TOKEN", "   ")]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "proj-token");
    }

    #[test]
    fn non_string_token_in_credentials_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            r#"
[projects.work]
token = 123

[servers."https://example.com"]
token = "server-token"
"#,
        )
        .unwrap();

        let err = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[]),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("projects.work.token"));
        assert!(err.to_string().contains("must be a string"));

        std::fs::write(
            path(dir.path()),
            r#"
[servers."https://example.com"]
token = 456
"#,
        )
        .unwrap();

        let err = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[]),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("must be a string"));
    }

    #[test]
    fn insecure_url_warning_flags_non_loopback_http_only() {
        let warn = insecure_url_warning("http://tasks.example.com").unwrap();
        assert!(warn.contains("plain HTTP"));
        assert_eq!(insecure_url_warning("https://tasks.example.com"), None);
        assert_eq!(insecure_url_warning("http://127.0.0.1:8080"), None);
        assert_eq!(insecure_url_warning("http://localhost:8080"), None);
    }

    #[cfg(unix)]
    #[test]
    fn loose_mode_warning_flags_group_or_world_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "https://example.com", "proj-token").unwrap();
        let file = path(dir.path());

        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(loose_mode_warning(&file, &meta), None);

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let warn = loose_mode_warning(&file, &meta).unwrap();
        assert!(warn.contains("644"));
        assert!(warn.contains("chmod 600"));
    }

    #[test]
    fn a_malformed_file_is_reported_without_quoting_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            "[projects.work]\ntoken = hush-hush-token\n",
        )
        .unwrap();
        for err in [
            resolve_token_with_env(dir.path(), None, "http://h", None, env_from(&[]))
                .err()
                .map(String::from),
            resolve_source_token(dir.path(), "studio", "http://h", None)
                .err()
                .map(String::from),
            save_project_token(dir.path(), "work", "http://h", "t").err(),
        ] {
            let err = err.unwrap();
            assert!(
                err.to_string().contains("not valid TOML near line 2"),
                "{err}"
            );
            assert!(!err.to_string().contains("hush"), "{err}");
        }
    }

    #[test]
    fn a_source_token_is_used_only_for_the_address_it_was_given_for() {
        let dir = tempfile::tempdir().unwrap();
        let resolve = |url: &str| resolve_source_token(dir.path(), "studio", url, None);
        assert!(
            resolve("http://h")
                .err()
                .unwrap()
                .to_string()
                .contains("no token found for source `studio`")
        );

        save_source_token(dir.path(), "studio", "https://h", "tok-1").unwrap();
        assert_eq!(resolve("HTTPS://H/").unwrap().value, "tok-1");
        for moved in ["http://h", "https://h:8443", "https://other"] {
            let err = resolve(moved).err().unwrap();
            assert!(
                err.to_string().contains("was given for https://h, not"),
                "{err}"
            );
            assert!(!err.to_string().contains("tok-1"), "{err}");
        }

        std::fs::write(path(dir.path()), "[sources.studio]\ntoken = \"tok-2\"\n").unwrap();
        let err = resolve("https://h").err().unwrap();
        assert!(err.to_string().contains("no recorded address"), "{err}");

        std::fs::write(
            path(dir.path()),
            "[servers.\"https://h\"]\ntoken = \"tok-3\"\n",
        )
        .unwrap();
        assert_eq!(resolve("https://h").unwrap().value, "tok-3");
        assert!(resolve("https://other").is_err());
    }

    #[test]
    fn saving_a_token_keeps_others_written_inline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            "sources = { a = { url = \"http://a\", token = \"tok-a\" } }\nprojects = { p = { token = \"tok-p\" } }\n",
        )
        .unwrap();
        save_source_token(dir.path(), "b", "http://b", "tok-b").unwrap();
        save_project_token(dir.path(), "q", "http://h", "tok-q").unwrap();
        for (source, token) in [("a", "tok-a"), ("b", "tok-b")] {
            let url = format!("http://{source}");
            let got = resolve_source_token(dir.path(), source, &url, None).unwrap();
            assert_eq!(got.value, token);
        }
        for (project, token) in [("p", "tok-p"), ("q", "tok-q")] {
            let got =
                resolve_token_with_env(dir.path(), Some(project), "http://h", None, env_from(&[]))
                    .unwrap();
            assert_eq!(got.value, token);
        }
    }

    #[test]
    fn removing_a_source_token_keeps_the_others() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "http://h", "tok-p").unwrap();
        save_source_token(dir.path(), "a", "http://a", "tok-a").unwrap();
        save_source_token(dir.path(), "b", "http://b", "tok-b").unwrap();
        remove_source_token(dir.path(), "a").unwrap();
        let text = std::fs::read_to_string(path(dir.path())).unwrap();
        assert!(!text.contains("tok-a"), "{text}");
        assert!(text.contains("tok-b") && text.contains("tok-p"), "{text}");
    }
}
