use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskUid(String);

impl TaskUid {
    pub fn generate() -> Self {
        // ulid 3.0 exposes `generate()`, not `new()`.
        Self(ulid::Ulid::generate().to_string())
    }
    pub fn parse(s: &str) -> Option<Self> {
        ulid::Ulid::from_string(s).ok().map(|u| Self(u.to_string()))
    }
    pub fn derived(parts: &[&str]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"cadet-source-uid-v1\0");
        for part in parts {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        let hash = hasher.finalize();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&hash.as_bytes()[..16]);
        Self(ulid::Ulid::from(u128::from_be_bytes(bytes)).to_string())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskKey {
    pub prefix: String,
    pub number: u32,
}

impl TaskKey {
    pub fn new(prefix: impl Into<String>, number: u32) -> Self {
        Self {
            prefix: prefix.into(),
            number,
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        let (prefix, num) = s.rsplit_once('-')?;
        if prefix.is_empty() {
            return None;
        }
        Some(Self::new(prefix, num.parse().ok()?))
    }
}

impl fmt::Display for TaskKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.prefix, self.number)
    }
}

pub type State = String;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Priority(Cow<'static, str>);

impl Priority {
    #[allow(non_upper_case_globals)]
    pub const High: Self = Self(Cow::Borrowed("high"));
    #[allow(non_upper_case_globals)]
    pub const Normal: Self = Self(Cow::Borrowed("normal"));
    #[allow(non_upper_case_globals)]
    pub const Low: Self = Self(Cow::Borrowed("low"));

    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        match name.as_str() {
            "high" => Self::High,
            "normal" => Self::Normal,
            "low" => Self::Low,
            _ => Self(Cow::Owned(name)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self.as_str(), "high" | "normal" | "low")
    }
}

impl Default for Priority {
    fn default() -> Self {
        Self::Normal
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<String> for Priority {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for Priority {
    fn from(s: &str) -> Self {
        match s {
            "high" => Self::High,
            "normal" => Self::Normal,
            "low" => Self::Low,
            other => Self(Cow::Owned(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Date(String),
    List(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub uid: TaskUid,
    pub key: TaskKey,
    pub title: String,
    pub state: State,
    pub created: jiff::Timestamp,
    pub updated: jiff::Timestamp,
    pub due: Option<String>,
    pub priority: Priority,
    pub tags: Vec<String>,
    pub renumbered_from: Option<TaskKey>,
    pub possible_duplicate_of: Option<TaskUid>,
    pub depends_on: Vec<String>,
    pub parent: Option<TaskUid>,
    pub fields: BTreeMap<String, FieldValue>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRecord {
    pub from_key: TaskKey,
    pub uid: TaskUid,
    pub to_project: String,
    pub to_key: TaskKey,
    pub transferred_at: jiff::Timestamp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferRecords {
    pub records: Vec<TransferRecord>,
    pub malformed: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferExtra {
    pub name: String,
    pub value: String,
    pub reason: String,
    pub frontmatter_key: Option<String>,
    pub non_droppable: bool,
    pub blocks_markdown_target: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteTransferLookup {
    Live {
        uid: TaskUid,
        from_key: TaskKey,
        project: String,
        key: TaskKey,
        task: Box<Task>,
        hops: Vec<(String, TaskKey)>,
    },
    Hidden {
        uid: TaskUid,
        from_key: TaskKey,
    },
    Deleted {
        uid: TaskUid,
        from_key: TaskKey,
        project: String,
        key: TaskKey,
        hops: Vec<(String, TaskKey)>,
    },
    Unreadable {
        uid: TaskUid,
        from_key: TaskKey,
        project: String,
        key: TaskKey,
        reason: String,
        hops: Vec<(String, TaskKey)>,
    },
    RecordedOnly {
        uid: TaskUid,
        from_key: TaskKey,
        project: String,
        key: TaskKey,
        hops: Vec<(String, TaskKey)>,
    },
}

pub fn has_unsafe_transfer_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
}

pub fn is_valid_transfer_from(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !has_unsafe_transfer_chars(s)
}

pub fn is_safe_transfer_key_raw(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !has_unsafe_transfer_chars(s)
        && !s.contains('/')
        && !s.contains('\\')
}

impl TransferRecord {
    pub fn render_toml(&self) -> String {
        let mut doc = toml_edit::DocumentMut::new();
        doc["key"] = toml_edit::value(self.from_key.to_string());
        doc["uid"] = toml_edit::value(self.uid.as_str());
        doc["to_project"] = toml_edit::value(self.to_project.as_str());
        doc["to_key"] = toml_edit::value(self.to_key.to_string());
        doc["transferred_at"] = toml_edit::value(self.transferred_at.to_string());
        doc.to_string()
    }

    pub fn parse_toml(src: &str) -> Result<Self, String> {
        let doc: toml_edit::DocumentMut = src.parse().map_err(|e| format!("invalid toml: {e}"))?;
        let req = |name: &str| -> Result<&str, String> {
            let val = doc
                .get(name)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("missing `{name}`"))?;
            if has_unsafe_transfer_chars(val) {
                return Err(format!(
                    "`{name}` contains control or formatting characters"
                ));
            }
            Ok(val)
        };
        let from_key_raw = req("key")?;
        let from_key = TaskKey::parse(from_key_raw)
            .ok_or_else(|| format!("invalid `key`: `{from_key_raw}`"))?;
        let uid_raw = req("uid")?;
        let uid = TaskUid::parse(uid_raw).ok_or_else(|| format!("invalid `uid`: `{uid_raw}`"))?;
        let to_project = req("to_project")?.to_string();
        let to_key_raw = req("to_key")?;
        let to_key = TaskKey::parse(to_key_raw)
            .ok_or_else(|| format!("invalid `to_key`: `{to_key_raw}`"))?;
        let at_raw = req("transferred_at")?;
        let transferred_at = at_raw
            .parse()
            .map_err(|e| format!("invalid `transferred_at`: {e}"))?;
        Ok(Self {
            from_key,
            uid,
            to_project,
            to_key,
            transferred_at,
        })
    }
}

pub fn render_high_water_toml(value: u32) -> String {
    let mut doc = toml_edit::DocumentMut::new();
    doc["high_water"] = toml_edit::value(i64::from(value));
    doc.to_string()
}

pub fn parse_high_water_toml(src: &str) -> Result<u32, String> {
    let doc: toml_edit::DocumentMut = src.parse().map_err(|e| format!("invalid toml: {e}"))?;
    for (key, _) in doc.iter() {
        if key != "high_water" {
            return Err(format!("unexpected key `{key}`"));
        }
    }
    let raw = doc
        .get("high_water")
        .and_then(|item| item.as_integer())
        .ok_or_else(|| "missing integer `high_water`".to_string())?;
    u32::try_from(raw).map_err(|_| format!("invalid `high_water`: `{raw}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_water_toml_round_trips_and_rejects_invalid() {
        for value in [0, 1, 42, u32::MAX] {
            let rendered = render_high_water_toml(value);
            assert_eq!(parse_high_water_toml(&rendered).unwrap(), value);
        }
        assert_eq!(
            parse_high_water_toml("# comment\nhigh_water = 7\n").unwrap(),
            7
        );
        for bad in [
            "",
            "high_water = -1\n",
            "high_water = 4294967296\n",
            "high_water = \"7\"\n",
            "high_water = 7\nextra = 1\n",
            "<<<<<<< HEAD\nhigh_water = 7\n=======\nhigh_water = 8\n>>>>>>> branch\n",
        ] {
            assert!(parse_high_water_toml(bad).is_err(), "accepted: {bad:?}");
        }
    }

    #[test]
    fn task_key_round_trips() {
        let k = TaskKey::new("PERS", 4);
        assert_eq!(k.to_string(), "PERS-4");
        assert_eq!(TaskKey::parse("PERS-4").unwrap(), k);
    }

    #[test]
    fn task_key_rejects_malformed() {
        assert!(TaskKey::parse("PERS").is_none());
        assert!(TaskKey::parse("PERS-").is_none());
        assert!(TaskKey::parse("PERS-x").is_none());
    }

    // ULIDs are time-ordered only at millisecond granularity — two generated in
    // the same millisecond have random suffixes and sort arbitrarily. Uniqueness
    // is what Cadet depends on: `uid` is an identity, never a sort key.
    #[test]
    fn uid_is_unique_per_call() {
        let a = TaskUid::generate();
        let b = TaskUid::generate();
        assert_ne!(a.as_str(), b.as_str());
    }

    #[test]
    fn derived_uid_is_deterministic_valid_ulid_and_domain_separated() {
        let a1 = TaskUid::derived(&["fixture", "acct-1", "proj-a", "item-1"]);
        let a2 = TaskUid::derived(&["fixture", "acct-1", "proj-a", "item-1"]);
        let diff_account = TaskUid::derived(&["fixture", "acct-2", "proj-a", "item-1"]);
        let boundary = TaskUid::derived(&["fixture", "acct-1proj-a", "item-1"]);
        assert_eq!(a1, a2);
        assert_eq!(TaskUid::parse(a1.as_str()), Some(a1.clone()));
        assert_ne!(a1, diff_account);
        assert_ne!(a1, boundary);
    }
}
