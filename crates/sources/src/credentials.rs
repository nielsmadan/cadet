use cadet_backend_remote::{is_non_loopback_http, normalize_base_url};
pub use cadet_registry::validate_token_env;
use std::io::Write;
use std::path::{Path, PathBuf};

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
}

impl Token {
    pub fn given(raw: &str) -> Result<Self, String> {
        validate_token(raw).map(Self::plain)
    }

    fn plain(value: String) -> Self {
        Self {
            value,
            warnings: Vec::new(),
        }
    }

    pub fn into_parts(self) -> (String, Vec<String>) {
        (self.value, self.warnings)
    }
}

pub fn insecure_url_warning(url: &str) -> Option<String> {
    is_non_loopback_http(url).then(|| {
        format!(
            "⚠ sending remote token over plain HTTP to {url} — use HTTPS for non-loopback servers"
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

fn resolve_token_env_with(
    var: &str,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<String, TokenError> {
    let raw = get_env(var).ok_or_else(|| {
        TokenError::Missing(format!(
            "remote token environment variable `{var}` is not set"
        ))
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TokenError::Missing(format!(
            "remote token environment variable `{var}` is empty"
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

fn resolve_token_with_env(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
    token_env: Option<&str>,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<Token, TokenError> {
    if let Some(var) = token_env {
        return resolve_token_env_with(var, get_env).map(Token::plain);
    }
    if let Some(raw) = get_env("CADET_REMOTE_TOKEN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(Token::plain(validate_token(trimmed)?));
        }
    }
    if let Some((doc, warning)) = load_doc(root)? {
        let stored = |token: &str| {
            Ok(Token {
                value: validate_token(token)?,
                warnings: warning.iter().cloned().collect(),
            })
        };
        if let Some(id) = project_id
            && let Some(item) = doc
                .get("projects")
                .and_then(|p| p.as_table_like())
                .and_then(|p| p.get(id))
                .and_then(|item| item.get("token"))
        {
            let token = item.as_str().ok_or_else(|| {
                format!(
                    "malformed credentials at {}: `projects.{id}.token` must be a string",
                    path(root).display()
                )
            })?;
            return stored(token);
        }
        if let Some(token) = server_token(root, &doc, url)? {
            return stored(&token);
        }
    }
    Err(TokenError::Missing(format!(
        "no remote token found for `{}` — set CADET_REMOTE_TOKEN, configure `token_env`, or store a token in {}",
        project_id.unwrap_or(url),
        path(root).display()
    )))
}

fn server_token(
    root: &Path,
    doc: &toml_edit::DocumentMut,
    url: &str,
) -> Result<Option<String>, String> {
    let normalized = normalize_base_url(url)?;
    let Some(servers) = doc.get("servers").and_then(|s| s.as_table_like()) else {
        return Ok(None);
    };
    for (server_url, item) in servers.iter() {
        if normalize_base_url(server_url).ok().as_deref() == Some(normalized.as_str())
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
    let stored = |token: &str| {
        Ok(Token {
            value: validate_token(token)?,
            warnings: warning.iter().cloned().collect(),
        })
    };
    let entry = doc
        .get("sources")
        .and_then(|s| s.as_table_like())
        .and_then(|s| s.get(source));
    let Some(item) = entry.and_then(|entry| entry.get("token")) else {
        return stored(&server_token(root, &doc, url)?.ok_or_else(missing)?);
    };
    let token = item.as_str().ok_or_else(|| {
        format!(
            "malformed credentials at {}: `sources.{source}.token` must be a string",
            path(root).display()
        )
    })?;
    let given_for = stored_url(&doc, source);
    if given_for.as_deref() != Some(normalize_base_url(url)?.as_str()) {
        return Err(TokenError::Missing(format!(
            "the token stored for source `{source}` was given for {}, not {url} — run `cadet source token {source}` to give one for this address",
            given_for.as_deref().unwrap_or("no recorded address")
        )));
    }
    stored(token)
}

fn stored_url(doc: &toml_edit::DocumentMut, source: &str) -> Option<String> {
    let raw = doc.get("sources")?.get(source)?.get("url")?.as_str()?;
    normalize_base_url(raw).ok()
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
    if token_env.is_none() && stored_url(&doc, source).as_deref() == Some(url) {
        return Ok(());
    }
    remove_source_token(root, source)
}

pub fn save_project_token(root: &Path, project_id: &str, token: &str) -> Result<(), String> {
    let token = validate_token(token)?;
    save_entry(root, "projects", project_id, &[("token", &token)])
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
    write_atomic(root, &doc.to_string())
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
    write_atomic(root, &doc.to_string())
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

fn tmp_file(root: &Path) -> PathBuf {
    path(root).with_extension(format!("toml.tmp.{}", std::process::id()))
}

fn write_atomic(root: &Path, content: &str) -> Result<(), String> {
    let target = path(root);
    let tmp = tmp_file(root);
    let _ = std::fs::remove_file(&tmp);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    drop(file);
    match std::fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e.to_string())
        }
    }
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
    fn token_precedence_prefers_token_env_then_global_env_then_project_then_server() {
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
        assert_eq!(got, "global-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "proj-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("other"),
            "HTTPS://EXAMPLE.COM",
            None,
            env_from(&[]),
        )
        .unwrap()
        .value;
        assert_eq!(got, "server-token");
    }

    #[test]
    fn unset_or_blank_token_env_fails_loudly_without_fallthrough() {
        let dir = tempfile::tempdir().unwrap();
        save_project_token(dir.path(), "work", "proj-token").unwrap();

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
        save_project_token(dir.path(), "work", "proj-token").unwrap();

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
        save_project_token(dir.path(), "work", "proj-token").unwrap();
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
            save_project_token(dir.path(), "work", "t").err(),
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
        save_project_token(dir.path(), "q", "tok-q").unwrap();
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
        save_project_token(dir.path(), "work", "tok-p").unwrap();
        save_source_token(dir.path(), "a", "http://a", "tok-a").unwrap();
        save_source_token(dir.path(), "b", "http://b", "tok-b").unwrap();
        remove_source_token(dir.path(), "a").unwrap();
        let text = std::fs::read_to_string(path(dir.path())).unwrap();
        assert!(!text.contains("tok-a"), "{text}");
        assert!(text.contains("tok-b") && text.contains("tok-p"), "{text}");
    }
}
