use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "system" => Some(ThemeMode::System),
            "dark" => Some(ThemeMode::Dark),
            "light" => Some(ThemeMode::Light),
            _ => None,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            ThemeMode::System => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::System,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopPrefs {
    pub theme_mode: ThemeMode,
    pub sidebar_collapsed: bool,
    pub last_nav: Option<String>,
    pub hints_enabled: bool,
    pub save_blocked: bool,
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            sidebar_collapsed: false,
            last_nav: None,
            hints_enabled: true,
            save_blocked: false,
        }
    }
}

impl DesktopPrefs {
    pub fn path(cadet_home: &Path) -> PathBuf {
        cadet_home.join("desktop.toml")
    }

    pub fn load_from(cadet_home: &Path) -> (Self, Option<String>) {
        let path = Self::path(cadet_home);
        let src = match std::fs::read_to_string(&path) {
            Ok(src) => src,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return (Self::default(), None),
            Err(err) => {
                return (
                    Self::blocked(),
                    Some(format!(
                        "failed to read desktop preferences at {}: {err}",
                        path.display()
                    )),
                );
            }
        };

        let doc: toml_edit::DocumentMut = match src.parse() {
            Ok(doc) => doc,
            Err(err) => {
                return (
                    Self::blocked(),
                    Some(format!(
                        "malformed desktop preferences at {}: {err}",
                        path.display()
                    )),
                );
            }
        };

        match parse_document(&doc, &path) {
            Ok(prefs) => (prefs, None),
            Err(msg) => (Self::blocked(), Some(msg)),
        }
    }

    pub fn save_to(&self, cadet_home: &Path) -> io::Result<()> {
        let path = Self::path(cadet_home);
        if self.save_blocked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "refusing to overwrite malformed desktop preferences at {}",
                    path.display()
                ),
            ));
        }

        let mut doc = match std::fs::read_to_string(&path) {
            Ok(src) => src.parse::<toml_edit::DocumentMut>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("malformed desktop preferences at {}: {err}", path.display()),
                )
            })?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
            Err(err) => return Err(err),
        };

        doc["theme_mode"] = toml_edit::value(self.theme_mode.as_str());
        doc["sidebar_collapsed"] = toml_edit::value(self.sidebar_collapsed);
        match &self.last_nav {
            Some(nav) => doc["last_nav"] = toml_edit::value(nav.as_str()),
            None => {
                doc.remove("last_nav");
            }
        }
        doc["hints_enabled"] = toml_edit::value(self.hints_enabled);

        std::fs::create_dir_all(cadet_home)?;
        let tmp = tmp_file(&path);
        std::fs::write(&tmp, doc.to_string())?;
        match std::fs::rename(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                Err(err)
            }
        }
    }

    fn blocked() -> Self {
        Self {
            save_blocked: true,
            ..Self::default()
        }
    }
}

fn parse_document(doc: &toml_edit::DocumentMut, path: &Path) -> Result<DesktopPrefs, String> {
    let mut prefs = DesktopPrefs::default();

    if let Some(item) = doc.get("theme_mode") {
        let raw = item.as_str().ok_or_else(|| {
            format!(
                "invalid `theme_mode` in {}: expected string",
                path.display()
            )
        })?;
        prefs.theme_mode = ThemeMode::parse(raw).ok_or_else(|| {
            format!(
                "unknown `theme_mode` `{raw}` in {}: expected `system`, `dark`, or `light`",
                path.display()
            )
        })?;
    }

    if let Some(item) = doc.get("sidebar_collapsed") {
        prefs.sidebar_collapsed = item.as_bool().ok_or_else(|| {
            format!(
                "invalid `sidebar_collapsed` in {}: expected bool",
                path.display()
            )
        })?;
    }

    if let Some(item) = doc.get("last_nav") {
        let nav = item
            .as_str()
            .ok_or_else(|| format!("invalid `last_nav` in {}: expected string", path.display()))?;
        prefs.last_nav = Some(nav.to_string());
    }

    if let Some(item) = doc.get("hints_enabled") {
        prefs.hints_enabled = item.as_bool().ok_or_else(|| {
            format!(
                "invalid `hints_enabled` in {}: expected bool",
                path.display()
            )
        })?;
    }

    Ok(prefs)
}

fn tmp_file(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("toml.tmp.{}.{}", std::process::id(), seq))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_returns_defaults_unblocked() {
        let dir = tempfile::tempdir().unwrap();
        let (prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(prefs, DesktopPrefs::default());
        assert!(!prefs.save_blocked);
        assert_eq!(err, None);
    }

    #[test]
    fn round_trip_preserves_unknown_keys_and_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        std::fs::write(&path, "future_flag = \"keep-me\"\ntheme_mode = \"dark\"\n").unwrap();

        let (mut prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        assert_eq!(prefs.theme_mode, ThemeMode::Dark);
        assert!(prefs.hints_enabled);

        prefs.theme_mode = ThemeMode::Light;
        prefs.sidebar_collapsed = true;
        prefs.last_nav = Some("project:work".to_string());
        prefs.hints_enabled = false;
        prefs.save_to(dir.path()).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("future_flag = \"keep-me\""), "raw:\n{raw}");

        let (reloaded, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        assert_eq!(reloaded, prefs);

        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");
    }

    #[test]
    fn malformed_file_blocks_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        let original = "theme_mode = \"dark\n";
        std::fs::write(&path, original).unwrap();

        let (mut prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(prefs.theme_mode, ThemeMode::System);
        assert!(prefs.save_blocked);
        assert!(err.is_some());

        prefs.theme_mode = ThemeMode::Light;
        let save_err = prefs.save_to(dir.path()).unwrap_err();
        assert_eq!(save_err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn unknown_theme_mode_blocks_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        let original = "theme_mode = \"neon\"\n";
        std::fs::write(&path, original).unwrap();

        let (prefs, err) = DesktopPrefs::load_from(dir.path());
        assert!(prefs.save_blocked);
        assert!(err.unwrap().contains("neon"));
        assert!(prefs.save_to(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn save_removes_cleared_last_nav() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefs = DesktopPrefs {
            last_nav: Some("smart:active".to_string()),
            ..DesktopPrefs::default()
        };
        prefs.save_to(dir.path()).unwrap();

        prefs.last_nav = None;
        prefs.save_to(dir.path()).unwrap();

        let (reloaded, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        assert_eq!(reloaded.last_nav, None);
    }
}
