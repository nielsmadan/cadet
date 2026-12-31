use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::list_items::{ListItems, ListPart};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_SIDEBAR_WIDTH: u16 = 224;
pub const MIN_SIDEBAR_WIDTH: u16 = 160;
pub const MAX_SIDEBAR_WIDTH: u16 = 440;

pub fn clamp_sidebar_width(width: f32) -> u16 {
    if !width.is_finite() {
        return DEFAULT_SIDEBAR_WIDTH;
    }
    width
        .round()
        .clamp(f32::from(MIN_SIDEBAR_WIDTH), f32::from(MAX_SIDEBAR_WIDTH)) as u16
}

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
    pub sidebar_width: u16,
    pub last_nav: Option<String>,
    pub hints_enabled: bool,
    pub list: ListItems,
    pub list_edited: bool,
    pub save_blocked: bool,
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            sidebar_collapsed: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            last_nav: None,
            hints_enabled: true,
            list: ListItems::default(),
            list_edited: false,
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
        doc["sidebar_width"] = toml_edit::value(i64::from(clamp_sidebar_width(f32::from(
            self.sidebar_width,
        ))));
        match &self.last_nav {
            Some(nav) => doc["last_nav"] = toml_edit::value(nav.as_str()),
            None => {
                doc.remove("last_nav");
            }
        }
        doc["hints_enabled"] = toml_edit::value(self.hints_enabled);
        if self.list_edited {
            let hidden = self.list.hidden.iter().map(|part| part.as_str());
            set_string_list(&mut doc, "list_hidden", hidden.collect());
            let fields = self.list.fields.iter().map(String::as_str);
            set_string_list(&mut doc, "list_fields", fields.collect());
        }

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

    if let Some(item) = doc.get("sidebar_width") {
        let raw = item
            .as_integer()
            .map(|v| v as f32)
            .or_else(|| item.as_float().map(|v| v as f32))
            .ok_or_else(|| {
                format!(
                    "invalid `sidebar_width` in {}: expected number",
                    path.display()
                )
            })?;
        prefs.sidebar_width = clamp_sidebar_width(raw);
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

    for raw in string_list(doc, "list_hidden", path)? {
        let part = ListPart::parse(&raw).ok_or_else(|| {
            let known = ListPart::ALL.map(ListPart::as_str).join("`, `");
            format!(
                "unknown `list_hidden` entry `{raw}` in {}: expected `{known}`",
                path.display()
            )
        })?;
        prefs.list.hidden.insert(part);
    }

    for name in string_list(doc, "list_fields", path)? {
        if !prefs.list.shows_field(&name) {
            prefs.list.fields.push(name);
        }
    }

    Ok(prefs)
}

fn string_list(
    doc: &toml_edit::DocumentMut,
    key: &str,
    path: &Path,
) -> Result<Vec<String>, String> {
    let Some(item) = doc.get(key) else {
        return Ok(Vec::new());
    };
    strings(item)
        .map(|values| values.into_iter().map(str::to_string).collect())
        .ok_or_else(|| {
            format!(
                "invalid `{key}` in {}: expected a list of strings",
                path.display()
            )
        })
}

fn strings(item: &toml_edit::Item) -> Option<Vec<&str>> {
    item.as_array()?
        .iter()
        .map(|value| value.as_str())
        .collect()
}

fn set_string_list(doc: &mut toml_edit::DocumentMut, key: &str, values: Vec<&str>) {
    if values.is_empty() {
        doc.remove(key);
    } else if doc.get(key).and_then(strings).as_ref() != Some(&values) {
        doc[key] = toml_edit::value(values.into_iter().collect::<toml_edit::Array>());
    }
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
        prefs.sidebar_width = 310;
        prefs.last_nav = Some("project:work".to_string());
        prefs.hints_enabled = false;
        prefs.list = ListItems {
            hidden: [ListPart::Tags, ListPart::Priority].into(),
            fields: vec!["review_ready".into(), "points".into()],
        };
        prefs.list_edited = true;
        prefs.save_to(dir.path()).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("future_flag = \"keep-me\""), "raw:\n{raw}");

        let (reloaded, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        prefs.list_edited = false;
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

    #[test]
    fn sidebar_width_clamps_on_load_and_rejects_non_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());

        std::fs::write(&path, "sidebar_width = 999\n").unwrap();
        let (prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        assert_eq!(prefs.sidebar_width, MAX_SIDEBAR_WIDTH);

        std::fs::write(&path, "sidebar_width = 40\n").unwrap();
        let (prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        assert_eq!(prefs.sidebar_width, MIN_SIDEBAR_WIDTH);

        std::fs::write(&path, "sidebar_width = \"wide\"\n").unwrap();
        let (prefs, err) = DesktopPrefs::load_from(dir.path());
        assert!(prefs.save_blocked);
        assert!(err.unwrap().contains("sidebar_width"));
    }
    #[test]
    fn default_list_items_leave_no_keys_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        std::fs::write(
            &path,
            "list_hidden = [\"tags\"]\nlist_fields = [\"points\"]\n",
        )
        .unwrap();
        let (mut prefs, err) = DesktopPrefs::load_from(dir.path());
        assert_eq!(err, None);
        prefs.list = ListItems::default();
        prefs.list_edited = true;
        prefs.save_to(dir.path()).unwrap();

        let saved: toml_edit::DocumentMut =
            std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert!(!saved.contains_key("list_hidden"));
        assert!(!saved.contains_key("list_fields"));
    }

    #[test]
    fn a_save_without_a_list_change_keeps_the_text_of_the_list_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        let (mut prefs, _) = DesktopPrefs::load_from(dir.path());
        let by_hand = "list_fields = [\n  \"points\", # first\n]\n";
        std::fs::write(&path, by_hand).unwrap();
        prefs.sidebar_collapsed = true;
        prefs.save_to(dir.path()).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains(by_hand), "{saved}");
        assert!(saved.contains("sidebar_collapsed = true"), "{saved}");
    }

    #[test]
    fn a_list_change_keeps_the_text_of_the_key_it_did_not_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = DesktopPrefs::path(dir.path());
        let by_hand = "list_fields = [\n  \"points\", # first\n]\n";
        std::fs::write(&path, by_hand).unwrap();
        let (mut prefs, _) = DesktopPrefs::load_from(dir.path());
        prefs.list.hidden.insert(ListPart::Tags);
        prefs.list_edited = true;
        prefs.save_to(dir.path()).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains(by_hand), "{saved}");
        assert!(saved.contains("list_hidden = [\"tags\"]"), "{saved}");
    }

    #[test]
    fn unusable_list_settings_block_overwrite_and_name_the_key() {
        for (original, named) in [
            ("list_hidden = [\"tagz\"]\n", "tagz"),
            ("list_hidden = \"tags\"\n", "list_hidden"),
            ("list_fields = [1]\n", "list_fields"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(DesktopPrefs::path(dir.path()), original).unwrap();
            let (prefs, err) = DesktopPrefs::load_from(dir.path());
            assert!(prefs.save_blocked, "{original}");
            assert!(err.unwrap().contains(named), "{original}");
        }
    }
}
