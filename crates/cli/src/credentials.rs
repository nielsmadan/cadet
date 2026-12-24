use cadet_backend_remote::{is_non_loopback_http, normalize_base_url};
pub use cadet_registry::validate_token_env;
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn path(root: &Path) -> PathBuf {
    root.join("credentials.toml")
}

pub fn exists(root: &Path) -> bool {
    path(root).exists()
}

pub fn warn_if_insecure_url(url: &str) {
    if let Some(msg) = insecure_url_warning(url) {
        eprintln!("{msg}");
    }
}

fn insecure_url_warning(url: &str) -> Option<String> {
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

pub fn resolve_token_env(var: &str) -> Result<String, String> {
    resolve_token_env_with(var, |k| std::env::var(k).ok())
}

fn resolve_token_env_with(
    var: &str,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let raw = get_env(var)
        .ok_or_else(|| format!("remote token environment variable `{var}` is not set"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "remote token environment variable `{var}` is empty"
        ));
    }
    validate_token(trimmed)
}

pub fn resolve_token(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
    token_env: Option<&str>,
) -> Result<String, String> {
    resolve_token_with_env(root, project_id, url, token_env, |k| std::env::var(k).ok())
}

fn resolve_token_with_env(
    root: &Path,
    project_id: Option<&str>,
    url: &str,
    token_env: Option<&str>,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    if let Some(var) = token_env {
        return resolve_token_env_with(var, get_env);
    }
    if let Some(raw) = get_env("CADET_REMOTE_TOKEN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return validate_token(trimmed);
        }
    }
    if let Some(doc) = load_doc(root)? {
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
            return validate_token(token);
        }
        let normalized = normalize_base_url(url)?;
        if let Some(servers) = doc.get("servers").and_then(|s| s.as_table_like()) {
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
                    return validate_token(token);
                }
            }
        }
    }
    Err(format!(
        "no remote token found for `{}` — set CADET_REMOTE_TOKEN, configure `token_env`, or store a token in {}",
        project_id.unwrap_or(url),
        path(root).display()
    ))
}

pub fn save_project_token(root: &Path, project_id: &str, token: &str) -> Result<(), String> {
    let token = validate_token(token)?;
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut doc = load_doc(root)?.unwrap_or_default();
    if !matches!(doc.get("projects"), Some(item) if item.is_table()) {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc["projects"] = toml_edit::Item::Table(t);
    }
    let projects = doc["projects"]
        .as_table_mut()
        .expect("just ensured this is a table");
    if !matches!(projects.get(project_id), Some(item) if item.is_table()) {
        projects.insert(project_id, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    projects[project_id]["token"] = toml_edit::value(token);
    write_atomic(root, &doc.to_string())
}

pub fn remove_project_token(root: &Path, project_id: &str) -> Result<(), String> {
    let Some(mut doc) = load_doc(root)? else {
        return Ok(());
    };
    let removed = if let Some(projects) = doc.get_mut("projects").and_then(|p| p.as_table_mut()) {
        let existed = projects.remove(project_id).is_some();
        let empty = projects.is_empty();
        if empty {
            doc.remove("projects");
        }
        existed
    } else {
        false
    };
    if !removed {
        return Ok(());
    }
    write_atomic(root, &doc.to_string())
}

fn load_doc(root: &Path) -> Result<Option<toml_edit::DocumentMut>, String> {
    let file = path(root);
    let meta = match std::fs::metadata(&file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", file.display())),
    };
    warn_if_loose_mode(&file, &meta);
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
    Ok(Some(doc))
}

#[cfg(unix)]
fn warn_if_loose_mode(file: &Path, meta: &std::fs::Metadata) {
    if let Some(msg) = loose_mode_warning(file, meta) {
        eprintln!("{msg}");
    }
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
fn warn_if_loose_mode(_file: &Path, _meta: &std::fs::Metadata) {}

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
        .unwrap();
        assert_eq!(got, "env-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .unwrap();
        assert_eq!(got, "global-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            None,
            env_from(&[]),
        )
        .unwrap();
        assert_eq!(got, "proj-token");

        let got = resolve_token_with_env(
            dir.path(),
            Some("other"),
            "HTTPS://EXAMPLE.COM",
            None,
            env_from(&[]),
        )
        .unwrap();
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
        .unwrap_err();
        assert!(err.contains("MISSING_VAR"));
        assert!(err.contains("not set"));

        let err = resolve_token_with_env(
            dir.path(),
            Some("work"),
            "https://example.com",
            Some("BLANK_VAR"),
            env_from(&[("BLANK_VAR", "   "), ("CADET_REMOTE_TOKEN", "global-token")]),
        )
        .unwrap_err();
        assert!(err.contains("BLANK_VAR"));
        assert!(err.contains("empty"));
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
        .unwrap();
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
        .unwrap_err();
        assert!(err.contains("projects.work.token"));
        assert!(err.contains("must be a string"));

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
        .unwrap_err();
        assert!(err.contains("must be a string"));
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
        let err = save_project_token(dir.path(), "work", "t").unwrap_err();
        assert!(err.contains("not valid TOML near line 2"), "{err}");
        assert!(!err.contains("hush"), "{err}");
    }
}
