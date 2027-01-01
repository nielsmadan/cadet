use crate::error::CoreError;
use crate::fieldparse::reject_newlines;
use crate::model::{FieldValue, Priority, TaskKey};
use crate::pathfilter::TaskPathFilter;
use crate::validate::{expected_type, validate_field_value};
use std::collections::BTreeMap;

pub const RESERVED_FIELDS: &[&str] = &[
    "uid",
    "key",
    "title",
    "state",
    "created",
    "updated",
    "due",
    "priority",
    "tags",
    "body",
    "renumbered_from",
    "possible_duplicate_of",
    "depends_on",
    "parent",
];

#[derive(Debug, Clone, PartialEq)]
pub enum FieldType {
    Str,
    Text,
    Int,
    Float,
    Bool,
    Date,
    DateTime,
    Enum(Vec<String>),
    ListStr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDef {
    pub name: String,
    pub ty: FieldType,
    pub required: bool,
    pub default: Option<FieldValue>,
    pub label: Option<String>,
}

impl FieldDef {
    pub fn display_name(&self) -> &str {
        self.label
            .as_deref()
            .filter(|label| !label.is_empty())
            .unwrap_or(&self.name)
    }

    fn with_default(self, item: Option<&toml_edit::Item>) -> Result<Self, CoreError> {
        let Some(item) = item else {
            return Ok(self);
        };
        let default = self
            .parse_default(item)
            .map_err(|e| CoreError::ConfigParse(format!("invalid `default`: {e}")))?;
        Ok(Self {
            default: Some(default),
            ..self
        })
    }

    fn with_label(self, item: Option<&toml_edit::Item>) -> Result<Self, CoreError> {
        let Some(item) = item else {
            return Ok(self);
        };
        let label = self
            .parse_label(item)
            .map_err(|e| CoreError::ConfigParse(format!("invalid `label`: {e}")))?;
        Ok(Self { label, ..self })
    }

    fn parse_label(&self, item: &toml_edit::Item) -> Result<Option<String>, CoreError> {
        let raw = item.as_str().ok_or_else(|| CoreError::FieldType {
            field: self.name.clone(),
            expected: format!("a string (got `{}`)", item.type_name()),
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        reject_newlines(&self.name, trimmed)?;
        if trimmed.chars().any(char::is_control) {
            return Err(CoreError::FieldType {
                field: self.name.clone(),
                expected: "text without control characters".into(),
            });
        }
        Ok(Some(trimmed.to_string()))
    }

    fn parse_default(&self, item: &toml_edit::Item) -> Result<FieldValue, CoreError> {
        let expects = |expected: String| CoreError::FieldType {
            field: self.name.clone(),
            expected,
        };
        let mismatch = || {
            let found = item.as_value().map_or_else(
                || item.type_name().to_string(),
                |value| value.clone().decorated("", "").to_string(),
            );
            expects(format!("{} (got `{found}`)", expected_type(&self.ty)))
        };
        let value = match &self.ty {
            FieldType::Str | FieldType::Text | FieldType::Enum(_) => {
                item.as_str().map(|s| FieldValue::Str(s.to_string()))
            }
            FieldType::Int => item.as_integer().map(FieldValue::Int),
            FieldType::Float => item
                .as_float()
                .or_else(|| item.as_integer().map(|n| n as f64))
                .map(FieldValue::Float),
            FieldType::Bool => item.as_bool().map(FieldValue::Bool),
            FieldType::Date | FieldType::DateTime => item
                .as_str()
                .map(str::to_string)
                .or_else(|| item.as_datetime().map(ToString::to_string))
                .map(FieldValue::Date),
            FieldType::ListStr => item
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .map(|entry| entry.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .map(FieldValue::List),
        }
        .ok_or_else(mismatch)?;
        let texts: Option<&[String]> = match &value {
            FieldValue::Str(s) => Some(std::slice::from_ref(s)),
            FieldValue::List(items) => Some(items),
            _ => None,
        };
        if let Some(texts) = texts {
            if texts.is_empty() || texts.iter().any(|s| s.trim().is_empty()) {
                return Err(expects("a default that is not empty".into()));
            }
            if self.ty != FieldType::Text {
                for text in texts {
                    reject_newlines(&self.name, text)?;
                }
            }
        }
        validate_field_value(self, &value)?;
        Ok(value)
    }
}

fn default_to_toml(value: &FieldValue) -> toml_edit::Item {
    match value {
        FieldValue::Str(s) | FieldValue::Date(s) => toml_edit::value(s.as_str()),
        FieldValue::Int(n) => toml_edit::value(*n),
        FieldValue::Float(n) => toml_edit::value(*n),
        FieldValue::Bool(b) => toml_edit::value(*b),
        FieldValue::List(items) => toml_edit::value(to_array(items)),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Workflow {
    pub states: Vec<String>,
    pub initial: String,
    pub terminal: Vec<String>,
    /// Empty map means anything-to-anything.
    pub transitions: std::collections::BTreeMap<String, Vec<String>>,
}

impl Workflow {
    /// Parse and validate a `[workflow]` table. The registry and every
    /// `project.toml` share this one implementation: two copies of the state
    /// rules is exactly the divergence this codebase keeps producing.
    pub fn from_toml_item(item: &toml_edit::Item) -> Result<Self, CoreError> {
        let wf = Workflow {
            states: str_vec(item, "states"),
            initial: item
                .get("initial")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            terminal: str_vec(item, "terminal"),
            transitions: item
                .get("transitions")
                .and_then(|t| t.as_table_like())
                .map(|t| {
                    t.iter()
                        .map(|(k, v)| {
                            let allowed = v
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|x| x.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            (k.to_string(), allowed)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        wf.validate()?;
        Ok(wf)
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.states.is_empty() {
            return Err(CoreError::EmptyWorkflow);
        }
        if !self.states.contains(&self.initial) {
            return Err(CoreError::UnknownState(self.initial.clone()));
        }
        for state in &self.terminal {
            if !self.states.contains(state) {
                return Err(CoreError::UnknownState(state.clone()));
            }
        }
        for (from, allowed) in &self.transitions {
            if !self.states.contains(from) {
                return Err(CoreError::UnknownState(from.clone()));
            }
            for to in allowed {
                if !self.states.contains(to) {
                    return Err(CoreError::UnknownState(to.clone()));
                }
            }
        }
        Ok(())
    }

    /// Write into an existing table, leaving every key this type does not own
    /// (comments, unknown keys) exactly where it was.
    pub fn write_into(&self, tbl: &mut toml_edit::Table) {
        tbl["states"] = toml_edit::value(to_array(&self.states));
        tbl["initial"] = toml_edit::value(self.initial.as_str());
        tbl["terminal"] = toml_edit::value(to_array(&self.terminal));
        if self.transitions.is_empty() {
            tbl.remove("transitions");
        } else {
            let mut t = toml_edit::Table::new();
            for (from, allowed) in &self.transitions {
                t[from.as_str()] = toml_edit::value(to_array(allowed));
            }
            t.set_implicit(false);
            tbl["transitions"] = toml_edit::Item::Table(t);
        }
    }
}

/// The `[defaults]` table: what a new task gets when the command line says
/// nothing. Lives in both the registry and every `project.toml`, parsed and
/// written by this one type so the two spellings cannot drift.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Defaults {
    /// A due specification, not a date — `+7d` stays correct tomorrow.
    pub due: Option<String>,
}

impl Defaults {
    pub fn from_toml_item(item: &toml_edit::Item) -> Result<Self, CoreError> {
        let d = Defaults {
            due: item
                .get("due")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty()),
        };
        d.validate()?;
        Ok(d)
    }

    /// A due specification is date-independent, so validating it against any
    /// day proves it for every day. Checked on load rather than on first use:
    /// a typo that only surfaces the next time a task is created is a typo
    /// discovered by a task with the wrong due date.
    pub fn validate(&self) -> Result<(), CoreError> {
        if let Some(spec) = &self.due {
            crate::due::resolve_due(spec, jiff::civil::date(2000, 1, 1))?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.due.is_none()
    }

    pub fn write_into(&self, tbl: &mut toml_edit::Table) {
        match &self.due {
            Some(d) => tbl["due"] = toml_edit::value(d.as_str()),
            None => {
                tbl.remove("due");
            }
        }
    }
}

fn to_array(v: &[String]) -> toml_edit::Array {
    v.iter().map(String::as_str).collect()
}

fn parse_glob_list(tbl: &dyn toml_edit::TableLike, key: &str) -> Result<Vec<String>, CoreError> {
    let Some(item) = tbl.get(key) else {
        return Ok(Vec::new());
    };
    let arr = item.as_array().ok_or_else(|| {
        CoreError::ConfigParse(format!("tasks.{key} must be an array of strings"))
    })?;
    arr.iter()
        .map(|entry| {
            entry.as_str().map(str::to_string).ok_or_else(|| {
                CoreError::ConfigParse(format!("tasks.{key} must contain only strings"))
            })
        })
        .collect()
}

fn str_vec(item: &toml_edit::Item, k: &str) -> Vec<String> {
    item.get(k)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Priorities {
    pub values: Vec<String>,
    pub default: String,
}

impl Default for Priorities {
    fn default() -> Self {
        Self {
            values: vec!["high".into(), "normal".into(), "low".into()],
            default: "normal".into(),
        }
    }
}

pub fn validate_priority_name(name: &str) -> Result<(), CoreError> {
    if name.trim().is_empty() {
        return Err(CoreError::ConfigParse(
            "priority name must not be empty".into(),
        ));
    }
    if name.trim() != name {
        return Err(CoreError::ConfigParse(format!(
            "priority name `{name}` must not have leading or trailing whitespace"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(CoreError::ConfigParse(format!(
            "priority name `{name}` must not contain control characters"
        )));
    }
    Ok(())
}

pub const UNSUPPORTED_CUSTOM_PRIORITIES_MESSAGE: &str =
    "this server does not support custom priority values; update `cadet-server` on the server";

pub const UNSUPPORTED_PARENT_MESSAGE: &str =
    "this server does not support task parents; update `cadet-server` on the server";

pub fn priority_to_legacy_i64(p: &Priority, priorities: &Priorities) -> i64 {
    match priorities.legacy_priority(p).as_str() {
        "high" => 0,
        "low" => 2,
        _ => 1,
    }
}

pub fn priority_from_legacy_i64(v: i64) -> Priority {
    match v {
        0 => Priority::High,
        2 => Priority::Low,
        _ => Priority::Normal,
    }
}

pub fn raw_stored_priority(legacy_col: i64, side: Option<(&str, i64)>) -> Priority {
    match side {
        Some((name, recorded_legacy)) if recorded_legacy == legacy_col => Priority::from(name),
        _ => priority_from_legacy_i64(legacy_col),
    }
}

pub fn resolve_stored_priority(
    legacy_col: i64,
    side: Option<(&str, i64)>,
    priorities: &Priorities,
) -> Priority {
    let raw = raw_stored_priority(legacy_col, side);
    priorities
        .resolve(raw.as_str())
        .unwrap_or_else(|| priorities.default_priority())
}

impl Priorities {
    pub fn standard() -> &'static Self {
        static STANDARD: std::sync::OnceLock<Priorities> = std::sync::OnceLock::new();
        STANDARD.get_or_init(Self::default)
    }

    pub fn eq_name(a: &str, b: &str) -> bool {
        if a.is_ascii() && b.is_ascii() {
            a.eq_ignore_ascii_case(b)
        } else {
            a.to_lowercase() == b.to_lowercase()
        }
    }

    pub fn from_toml_item(item: &toml_edit::Item) -> Result<Self, CoreError> {
        let Some(tbl) = item.as_table_like() else {
            return Err(CoreError::ConfigParse("priorities must be a table".into()));
        };
        let values_item = tbl
            .get("values")
            .ok_or_else(|| CoreError::ConfigParse("priorities.values is required".into()))?;
        let arr = values_item.as_array().ok_or_else(|| {
            CoreError::ConfigParse("priorities.values must be an array of strings".into())
        })?;
        let values: Vec<String> = arr
            .iter()
            .map(|entry| {
                entry.as_str().map(str::to_string).ok_or_else(|| {
                    CoreError::ConfigParse("priorities.values must contain only strings".into())
                })
            })
            .collect::<Result<_, _>>()?;
        let default = tbl
            .get("default")
            .ok_or_else(|| CoreError::ConfigParse("priorities.default is required".into()))?
            .as_str()
            .ok_or_else(|| CoreError::ConfigParse("priorities.default must be a string".into()))?
            .to_string();
        let priorities = Self { values, default };
        priorities.validate()?;
        Ok(priorities)
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.values.is_empty() {
            return Err(CoreError::ConfigParse(
                "priorities.values must not be empty".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for value in &self.values {
            validate_priority_name(value)?;
            let folded = value.to_lowercase();
            if !seen.insert(folded) {
                return Err(CoreError::ConfigParse(format!(
                    "duplicate priority `{value}` (names must be unique ignoring case)"
                )));
            }
        }
        validate_priority_name(&self.default)?;
        if !self.values.contains(&self.default) {
            return Err(CoreError::ConfigParse(format!(
                "priorities.default `{}` is not listed in priorities.values ({})",
                self.default,
                self.values.join(", ")
            )));
        }
        Ok(())
    }

    pub fn is_default(&self) -> bool {
        self.values == ["high", "normal", "low"] && self.default == "normal"
    }

    pub fn default_priority(&self) -> Priority {
        Priority::from(self.default.as_str())
    }

    pub fn resolve(&self, input: &str) -> Option<Priority> {
        self.values
            .iter()
            .find(|v| Self::eq_name(v, input))
            .map(|v| Priority::from(v.as_str()))
    }

    pub fn position_ignore_case(&self, input: &str) -> Option<usize> {
        self.values.iter().position(|v| Self::eq_name(v, input))
    }

    pub fn contains(&self, p: &Priority) -> bool {
        self.values.iter().any(|v| v == p.as_str())
    }

    pub fn contains_str(&self, name: &str) -> bool {
        self.values.iter().any(|v| v == name)
    }

    pub fn position(&self, p: &Priority) -> Option<usize> {
        self.values.iter().position(|v| v == p.as_str())
    }

    pub fn default_index(&self) -> usize {
        self.values
            .iter()
            .position(|v| v == &self.default)
            .unwrap_or(0)
    }

    pub fn rank(&self, p: &Priority) -> i64 {
        let default_idx = self.default_index() as i64;
        match self.position(p) {
            Some(idx) => (idx as i64) - default_idx,
            None => 0,
        }
    }

    pub fn legacy_priority(&self, p: &Priority) -> Priority {
        match self.rank(p).cmp(&0) {
            std::cmp::Ordering::Less => Priority::High,
            std::cmp::Ordering::Equal => Priority::Normal,
            std::cmp::Ordering::Greater => Priority::Low,
        }
    }

    pub fn write_into(&self, tbl: &mut toml_edit::Table) {
        tbl["values"] = toml_edit::value(to_array(&self.values));
        tbl["default"] = toml_edit::value(self.default.as_str());
    }
}

pub fn validate_prefix(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::EmptyPrefix);
    }
    if trimmed != raw
        || trimmed
            .chars()
            .any(|c| c == '/' || c.is_whitespace() || c.is_control())
    {
        return Err(CoreError::ConfigParse(format!(
            "invalid prefix `{raw}`: use a prefix without `/`, whitespace or control characters"
        )));
    }
    let sample = format!("{trimmed}-1");
    if TaskKey::parse(&sample).is_none_or(|k| k.prefix != trimmed || k.number != 1) {
        return Err(CoreError::ConfigParse(format!("invalid prefix `{raw}`")));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectConfig {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub prefix_aliases: Vec<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub workflow: Workflow,
    pub priorities: Priorities,
    pub defaults: Defaults,
    pub fields: Vec<FieldDef>,
    pub require_hold_reason: bool,
}

impl ProjectConfig {
    pub fn parse(src: &str) -> Result<Self, CoreError> {
        let doc: toml_edit::DocumentMut = src
            .parse()
            .map_err(|e| CoreError::ConfigParse(format!("{e}")))?;
        let get = |t: &toml_edit::Item, k: &str| -> String {
            t.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let project = doc
            .get("project")
            .ok_or_else(|| CoreError::ConfigParse("missing [project] table".into()))?;
        let wf_item = doc
            .get("workflow")
            .ok_or_else(|| CoreError::ConfigParse("missing [workflow] table".into()))?;

        let workflow = Workflow::from_toml_item(wf_item)?;
        let priorities = match doc.get("priorities") {
            Some(item) => Priorities::from_toml_item(item)?,
            None => Priorities::default(),
        };
        let defaults = match doc.get("defaults") {
            Some(item) => Defaults::from_toml_item(item)?,
            None => Defaults::default(),
        };

        // Trimmed before the check, and stored trimmed: a whitespace-only
        // prefix passes `is_empty` and then renders keys as `" -1"`, and the
        // prefix is load-bearing for identity.
        let prefix = get(project, "prefix").trim().to_string();
        if prefix.is_empty() {
            return Err(CoreError::EmptyPrefix);
        }
        let prefix_aliases = match project.get("prefix_aliases") {
            None => Vec::new(),
            Some(item) => {
                let arr = item.as_array().ok_or_else(|| {
                    CoreError::ConfigParse(
                        "project.prefix_aliases must be an array of strings".into(),
                    )
                })?;
                let mut aliases = Vec::with_capacity(arr.len());
                for entry in arr {
                    let raw = entry.as_str().ok_or_else(|| {
                        CoreError::ConfigParse(
                            "project.prefix_aliases must contain only strings".into(),
                        )
                    })?;
                    let alias = validate_prefix(raw)?;
                    if alias == prefix {
                        return Err(CoreError::ConfigParse(format!(
                            "project.prefix_aliases must not repeat active prefix `{prefix}`"
                        )));
                    }
                    if aliases.contains(&alias) {
                        return Err(CoreError::ConfigParse(format!(
                            "duplicate prefix alias `{alias}` in project.prefix_aliases"
                        )));
                    }
                    aliases.push(alias);
                }
                aliases
            }
        };

        let mut fields = Vec::new();
        let mut seen_field_names = std::collections::HashSet::new();
        if let Some(arr) = doc.get("fields").and_then(|f| f.as_array_of_tables()) {
            for t in arr {
                let name = t
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if name == "depends_on" {
                    return Err(CoreError::LegacyDependencyField);
                }
                if name == "parent" {
                    return Err(CoreError::LegacyParentField);
                }
                if RESERVED_FIELDS.contains(&name.as_str()) {
                    return Err(CoreError::ReservedFieldName(name));
                }
                if !seen_field_names.insert(name.clone()) {
                    return Err(CoreError::DuplicateFieldName(name));
                }
                let ty_name = t.get("type").and_then(|v| v.as_str()).unwrap_or("string");
                let ty = match ty_name {
                    "str" | "string" => FieldType::Str,
                    "text" => FieldType::Text,
                    "int" => FieldType::Int,
                    "float" => FieldType::Float,
                    "bool" => FieldType::Bool,
                    "date" => FieldType::Date,
                    "datetime" => FieldType::DateTime,
                    "list<string>" => FieldType::ListStr,
                    // Both spellings are accepted: `choices` is what a user
                    // reaches for unprompted, and reading only `values`
                    // turned that into an enum with no options — one that
                    // rejects every value with an empty `expects one of:`
                    // list rather than saying the declaration is wrong.
                    "enum" => {
                        let options: Vec<String> = ["values", "choices"]
                            .iter()
                            .find_map(|k| t.get(k).and_then(|v| v.as_array()))
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if options.is_empty() {
                            return Err(CoreError::EmptyEnum(name));
                        }
                        FieldType::Enum(options)
                    }
                    other => {
                        return Err(CoreError::UnknownFieldType {
                            field: name,
                            ty: other.to_string(),
                        });
                    }
                };
                let def = FieldDef {
                    name,
                    ty,
                    required: t.get("required").and_then(|v| v.as_bool()).unwrap_or(false),
                    default: None,
                    label: None,
                };
                let def = def.with_default(t.get("default"))?;
                fields.push(def.with_label(t.get("label"))?);
            }
        }

        let (include, exclude) = match doc.get("tasks") {
            None => (Vec::new(), Vec::new()),
            Some(tasks) => {
                let Some(tbl) = tasks.as_table_like() else {
                    return Err(CoreError::ConfigParse("tasks must be a table".into()));
                };
                let include = parse_glob_list(tbl, "include")?;
                let exclude = parse_glob_list(tbl, "exclude")?;
                TaskPathFilter::compile(&include, &exclude)?;
                (include, exclude)
            }
        };

        if let Some(rules) = doc.get("rules")
            && !rules.is_table_like()
        {
            return Err(CoreError::ConfigParse("rules must be a table".into()));
        }
        let require_hold_reason = match doc.get("rules").and_then(|r| r.get("require_hold_reason"))
        {
            None => false,
            Some(value) => value.as_bool().ok_or_else(|| {
                CoreError::ConfigParse("rules.require_hold_reason must be a boolean".into())
            })?,
        };
        if require_hold_reason
            && !fields.iter().any(|f| {
                f.name == "hold_reason" && matches!(f.ty, FieldType::Str | FieldType::Text)
            })
        {
            return Err(CoreError::ConfigParse(
                "rules.require_hold_reason needs a string or text hold_reason field".into(),
            ));
        }

        Ok(ProjectConfig {
            id: get(project, "id"),
            name: get(project, "name"),
            prefix,
            prefix_aliases,
            include,
            exclude,
            workflow,
            priorities,
            defaults,
            fields,
            require_hold_reason,
        })
    }

    pub fn all_prefixes(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.prefix.as_str()).chain(self.prefix_aliases.iter().map(String::as_str))
    }

    pub fn has_prefix(&self, prefix: &str) -> bool {
        self.all_prefixes().any(|p| p == prefix)
    }

    pub fn has_prefix_ignore_case(&self, prefix: &str) -> bool {
        self.all_prefixes().any(|p| p.eq_ignore_ascii_case(prefix))
    }

    pub fn resolve_alias_key(&self, key: &TaskKey) -> Option<TaskKey> {
        self.prefix_aliases
            .iter()
            .any(|alias| alias == &key.prefix)
            .then(|| TaskKey::new(self.prefix.clone(), key.number))
    }

    pub fn with_field_defaults(
        &self,
        given: BTreeMap<String, FieldValue>,
    ) -> BTreeMap<String, FieldValue> {
        self.fields
            .iter()
            .filter_map(|def| Some((def.name.clone(), def.default.clone()?)))
            .chain(given)
            .collect()
    }

    pub fn render_toml(&self) -> String {
        let mut doc = toml_edit::DocumentMut::new();

        let mut project = toml_edit::Table::new();
        project["id"] = toml_edit::value(self.id.as_str());
        project["name"] = toml_edit::value(self.name.as_str());
        project["prefix"] = toml_edit::value(self.prefix.as_str());
        if !self.prefix_aliases.is_empty() {
            project["prefix_aliases"] = toml_edit::value(to_array(&self.prefix_aliases));
        }
        doc["project"] = toml_edit::Item::Table(project);

        if !self.include.is_empty() || !self.exclude.is_empty() {
            let mut tasks = toml_edit::Table::new();
            if !self.include.is_empty() {
                tasks["include"] = toml_edit::value(to_array(&self.include));
            }
            if !self.exclude.is_empty() {
                tasks["exclude"] = toml_edit::value(to_array(&self.exclude));
            }
            doc["tasks"] = toml_edit::Item::Table(tasks);
        }

        let mut workflow = toml_edit::Table::new();
        self.workflow.write_into(&mut workflow);
        doc["workflow"] = toml_edit::Item::Table(workflow);

        if !self.priorities.is_default() {
            let mut priorities = toml_edit::Table::new();
            self.priorities.write_into(&mut priorities);
            doc["priorities"] = toml_edit::Item::Table(priorities);
        }

        if !self.defaults.is_empty() {
            let mut defaults = toml_edit::Table::new();
            self.defaults.write_into(&mut defaults);
            doc["defaults"] = toml_edit::Item::Table(defaults);
        }

        if self.require_hold_reason {
            let mut rules = toml_edit::Table::new();
            rules["require_hold_reason"] = toml_edit::value(true);
            doc["rules"] = toml_edit::Item::Table(rules);
        }

        if !self.fields.is_empty() {
            let mut arr = toml_edit::ArrayOfTables::new();
            for def in &self.fields {
                let mut t = toml_edit::Table::new();
                t["name"] = toml_edit::value(def.name.as_str());
                if let Some(label) = &def.label {
                    t["label"] = toml_edit::value(label.as_str());
                }
                match &def.ty {
                    FieldType::Str => t["type"] = toml_edit::value("str"),
                    FieldType::Text => t["type"] = toml_edit::value("text"),
                    FieldType::Int => t["type"] = toml_edit::value("int"),
                    FieldType::Float => t["type"] = toml_edit::value("float"),
                    FieldType::Bool => t["type"] = toml_edit::value("bool"),
                    FieldType::Date => t["type"] = toml_edit::value("date"),
                    FieldType::DateTime => t["type"] = toml_edit::value("datetime"),
                    FieldType::ListStr => t["type"] = toml_edit::value("list<string>"),
                    FieldType::Enum(values) => {
                        t["type"] = toml_edit::value("enum");
                        t["values"] = toml_edit::value(to_array(values));
                    }
                }
                if def.required {
                    t["required"] = toml_edit::value(true);
                }
                if let Some(default) = &def.default {
                    t["default"] = default_to_toml(default);
                }
                arr.push(t);
            }
            doc["fields"] = toml_edit::Item::ArrayOfTables(arr);
        }

        doc.to_string()
    }

    pub fn task_path_filter(&self) -> Result<TaskPathFilter, CoreError> {
        TaskPathFilter::compile(&self.include, &self.exclude)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[project]
id = "personal"
name = "Personal"
prefix = "PERS"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "category"
type = "enum"
values = ["shopping", "admin"]
"#;

    #[test]
    fn parses_a_project() {
        let cfg = ProjectConfig::parse(SAMPLE).unwrap();
        assert_eq!(cfg.prefix, "PERS");
        assert_eq!(cfg.workflow.initial, "todo");
        assert_eq!(cfg.fields.len(), 1);
        assert!(matches!(cfg.fields[0].ty, FieldType::Enum(ref v) if v.len() == 2));
    }

    #[test]
    fn rejects_custom_field_shadowing_reserved_name() {
        let src = SAMPLE.replace("name = \"category\"", "name = \"title\"");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::ReservedFieldName(ref n) if n == "title"));
    }

    #[test]
    fn rejects_custom_field_shadowing_body() {
        let src = SAMPLE.replace("name = \"category\"", "name = \"body\"");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::ReservedFieldName(ref n) if n == "body"));
    }

    #[test]
    fn rejects_initial_state_not_in_states() {
        let src = SAMPLE.replace("initial = \"todo\"", "initial = \"nope\"");
        assert!(ProjectConfig::parse(&src).is_err());
    }

    #[test]
    fn legacy_tasks_match_setting_is_accepted_and_omitted_on_render() {
        for legacy in ["frontmatter", "all"] {
            let src = format!("{SAMPLE}\n[tasks]\nmatch = \"{legacy}\"\n");
            let cfg = ProjectConfig::parse(&src).unwrap();
            assert!(cfg.include.is_empty());
            assert!(cfg.exclude.is_empty());
            let rendered = cfg.render_toml();
            assert!(!rendered.contains("[tasks]"), "{rendered}");
            assert!(!rendered.contains("match"), "{rendered}");
        }
    }

    #[test]
    fn tasks_table_validates_types_and_globs() {
        let non_table = format!("tasks = \"nope\"\n{SAMPLE}");
        assert!(matches!(
            ProjectConfig::parse(&non_table),
            Err(CoreError::ConfigParse(_))
        ));
        for bad in [
            "[tasks]\ninclude = \"tasks/*.md\"",
            "[tasks]\ninclude = [1]",
            "[tasks]\nexclude = \"archive/**\"",
            "[tasks]\nexclude = [true]",
            "[tasks]\ninclude = [\"\"]",
            "[tasks]\ninclude = [\"/abs/*.md\"]",
            "[tasks]\ninclude = [\"../escape.md\"]",
            "[tasks]\nexclude = [\"archive/\"]",
            "[tasks]\nexclude = [\"tasks/[unclosed.md\"]",
        ] {
            let src = format!("{SAMPLE}\n{bad}\n");
            let err = ProjectConfig::parse(&src).unwrap_err();
            assert!(
                matches!(err, CoreError::ConfigParse(_)),
                "expected ConfigParse for `{bad}`, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_empty_prefix() {
        let src = SAMPLE.replace("prefix = \"PERS\"", "prefix = \"\"");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::EmptyPrefix));
    }

    #[test]
    fn rejects_whitespace_only_prefix() {
        for raw in ["prefix = \" \"", "prefix = \"\\t \""] {
            let src = SAMPLE.replace("prefix = \"PERS\"", raw);
            let err =
                ProjectConfig::parse(&src).expect_err("a whitespace prefix renders keys as ` -1`");
            assert!(matches!(err, CoreError::EmptyPrefix), "{raw}: {err:?}");
        }
    }

    #[test]
    fn a_padded_prefix_is_stored_trimmed() {
        let src = SAMPLE.replace("prefix = \"PERS\"", "prefix = \"  PERS  \"");
        assert_eq!(ProjectConfig::parse(&src).unwrap().prefix, "PERS");
    }

    #[test]
    fn rejects_terminal_state_not_in_states() {
        let src = SAMPLE.replace(
            "terminal = [\"done\"]",
            "terminal = [\"done\", \"archived\"]",
        );
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::UnknownState(ref s) if s == "archived"));
    }

    #[test]
    fn rejects_transition_referencing_unknown_state() {
        let src = SAMPLE.replace(
            "terminal = [\"done\"]",
            "terminal = [\"done\"]\n\n[workflow.transitions]\ntodo = [\"ghost\"]",
        );
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::UnknownState(ref s) if s == "ghost"));
    }

    #[test]
    fn rejects_unknown_field_type() {
        let src = SAMPLE.replace("type = \"enum\"", "type = \"sting\"");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(
            err,
            CoreError::UnknownFieldType { ref field, ref ty }
            if field == "category" && ty == "sting"
        ));
    }

    #[test]
    fn rejects_duplicate_field_names() {
        let src = format!("{SAMPLE}\n[[fields]]\nname = \"category\"\ntype = \"str\"\n");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::DuplicateFieldName(ref n) if n == "category"));
    }

    #[test]
    fn a_field_label_parses_is_trimmed_and_display_name_prefers_it() {
        let src = SAMPLE.replace(
            "values = [\"shopping\", \"admin\"]",
            "values = [\"shopping\", \"admin\"]\nlabel = \"  Shopping category  \"",
        );
        let cfg = ProjectConfig::parse(&src).unwrap();
        assert_eq!(cfg.fields[0].label.as_deref(), Some("Shopping category"));
        assert_eq!(cfg.fields[0].display_name(), "Shopping category");
        let rendered = cfg.render_toml();
        assert!(
            rendered.contains("label = \"Shopping category\""),
            "{rendered}"
        );
        assert_eq!(ProjectConfig::parse(&rendered).unwrap(), cfg);
    }

    #[test]
    fn without_a_label_the_display_name_is_the_technical_name() {
        let cfg = ProjectConfig::parse(SAMPLE).unwrap();
        assert_eq!(cfg.fields[0].label, None);
        assert_eq!(cfg.fields[0].display_name(), "category");
        let rendered = cfg.render_toml();
        assert!(!rendered.contains("label"), "{rendered}");
    }

    #[test]
    fn a_blank_label_is_treated_as_absent() {
        for raw in ["label = \"\"", "label = \" \""] {
            let src = SAMPLE.replace(
                "values = [\"shopping\", \"admin\"]",
                format!("values = [\"shopping\", \"admin\"]\n{raw}").as_str(),
            );
            let cfg = ProjectConfig::parse(&src).unwrap();
            assert_eq!(cfg.fields[0].label, None, "{raw}");
            assert_eq!(cfg.fields[0].display_name(), "category", "{raw}");
        }
    }

    #[test]
    fn a_label_that_is_not_a_string_names_the_field() {
        let src = SAMPLE.replace(
            "values = [\"shopping\", \"admin\"]",
            "values = [\"shopping\", \"admin\"]\nlabel = 7",
        );
        let err = ProjectConfig::parse(&src).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("category"), "{msg}");
        assert!(msg.contains("string"), "{msg}");
    }

    #[test]
    fn a_label_refuses_line_breaks_and_control_characters() {
        for raw in [
            "label = \"two\\nlines\"",
            "label = \"two\\rlines\"",
            "label = \"beep\\u0007boop\"",
        ] {
            let src = SAMPLE.replace(
                "values = [\"shopping\", \"admin\"]",
                format!("values = [\"shopping\", \"admin\"]\n{raw}").as_str(),
            );
            let err = ProjectConfig::parse(&src).expect_err("a label must stay on one line");
            let msg = err.to_string();
            assert!(msg.contains("category"), "{raw}: {msg}");
        }
    }

    /// `choices` is the spelling a user reaches for unprompted. Reading only
    /// `values` turned it into an enum with no options — one that rejects
    /// every value with `expects one of:` and an empty list.
    #[test]
    fn an_enum_may_spell_its_options_choices() {
        let src = SAMPLE.replace("values = ", "choices = ");
        let cfg = ProjectConfig::parse(&src).unwrap();
        assert!(
            matches!(cfg.fields[0].ty, FieldType::Enum(ref v) if v == &["shopping", "admin"]),
            "{:?}",
            cfg.fields[0].ty
        );
    }

    #[test]
    fn rejects_an_enum_with_no_options() {
        let src = SAMPLE.replace(r#"values = ["shopping", "admin"]"#, "");
        let err =
            ProjectConfig::parse(&src).expect_err("an enum with no options can never be satisfied");
        assert!(
            matches!(err, CoreError::EmptyEnum(ref n) if n == "category"),
            "{err:?}"
        );
    }

    #[test]
    fn rejects_an_enum_whose_options_list_is_empty() {
        let src = SAMPLE.replace(r#"values = ["shopping", "admin"]"#, "values = []");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(
            matches!(err, CoreError::EmptyEnum(ref n) if n == "category"),
            "{err:?}"
        );
    }

    #[test]
    fn rejects_empty_states_list() {
        let src = SAMPLE.replace("states = [\"todo\", \"doing\", \"done\"]", "states = []");
        let err = ProjectConfig::parse(&src).unwrap_err();
        assert!(matches!(err, CoreError::EmptyWorkflow));
    }

    fn workflow_of(src: &str) -> Result<Workflow, CoreError> {
        let doc: toml_edit::DocumentMut = src.parse().unwrap();
        Workflow::from_toml_item(doc.get("workflow").unwrap())
    }

    #[test]
    fn a_standalone_workflow_table_is_validated() {
        let err = workflow_of("[workflow]\nstates = []\ninitial = \"todo\"\n").unwrap_err();
        assert!(matches!(err, CoreError::EmptyWorkflow));
        let err = workflow_of("[workflow]\nstates = [\"todo\"]\ninitial = \"nope\"\n").unwrap_err();
        assert!(
            matches!(err, CoreError::UnknownState(ref s) if s == "nope"),
            "{err:?}"
        );
        let err = workflow_of(
            "[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = [\"x\"]\n",
        )
        .unwrap_err();
        assert!(
            matches!(err, CoreError::UnknownState(ref s) if s == "x"),
            "{err:?}"
        );
    }

    const WITH_TRANSITIONS: &str = r#"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[workflow.transitions]
todo = ["doing"]
doing = ["done"]
"#;

    #[test]
    fn write_into_round_trips_through_the_parser() {
        let wf = workflow_of(WITH_TRANSITIONS).unwrap();
        let mut doc = toml_edit::DocumentMut::new();
        doc["workflow"] = toml_edit::Item::Table(toml_edit::Table::new());
        wf.write_into(doc["workflow"].as_table_mut().unwrap());
        assert_eq!(workflow_of(&doc.to_string()).unwrap(), wf);
    }

    #[test]
    fn write_into_drops_an_emptied_transitions_table() {
        let mut wf = workflow_of(WITH_TRANSITIONS).unwrap();
        wf.transitions.clear();
        let mut doc: toml_edit::DocumentMut = WITH_TRANSITIONS.parse().unwrap();
        wf.write_into(doc["workflow"].as_table_mut().unwrap());
        let out = doc.to_string();
        assert!(!out.contains("transitions"), "{out}");
        assert_eq!(workflow_of(&out).unwrap(), wf);
    }

    #[test]
    fn write_into_leaves_unrelated_keys_and_comments_alone() {
        let src = "# keep me\n[workflow]\n# and me\nstates = [\"todo\"]\ninitial = \"todo\"\nmystery = 7\n";
        let mut doc: toml_edit::DocumentMut = src.parse().unwrap();
        let wf = Workflow {
            states: vec!["todo".into(), "done".into()],
            initial: "todo".into(),
            terminal: vec!["done".into()],
            transitions: Default::default(),
        };
        wf.write_into(doc["workflow"].as_table_mut().unwrap());
        let out = doc.to_string();
        assert!(out.contains("# keep me"), "{out}");
        assert!(out.contains("# and me"), "{out}");
        assert!(out.contains("mystery = 7"), "{out}");
        assert_eq!(workflow_of(&out).unwrap(), wf);
    }

    #[test]
    fn render_toml_round_trips_all_field_types_workflow_tasks_and_defaults() {
        let mut transitions = std::collections::BTreeMap::new();
        transitions.insert("todo".to_string(), vec!["doing".to_string()]);
        transitions.insert("doing".to_string(), vec!["done".to_string()]);
        transitions.insert("done".to_string(), vec![]);

        let cfg = ProjectConfig {
            id: "work".into(),
            name: "Work".into(),
            prefix: "WRK".into(),
            prefix_aliases: vec![],
            include: vec!["tasks/**/*.md".into()],
            exclude: vec!["archive/**".into()],
            workflow: Workflow {
                states: vec!["todo".into(), "doing".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
                transitions,
            },
            priorities: Priorities::default(),
            defaults: Defaults {
                due: Some("+7d".into()),
            },
            fields: vec![
                FieldDef {
                    name: "s".into(),
                    ty: FieldType::Str,
                    required: true,
                    default: None,
                    label: Some("Short note".into()),
                },
                FieldDef {
                    name: "t".into(),
                    ty: FieldType::Text,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "i".into(),
                    ty: FieldType::Int,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "f".into(),
                    ty: FieldType::Float,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "b".into(),
                    ty: FieldType::Bool,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "d".into(),
                    ty: FieldType::Date,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "dt".into(),
                    ty: FieldType::DateTime,
                    required: false,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "e".into(),
                    ty: FieldType::Enum(vec!["alpha".into(), "beta".into()]),
                    required: true,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "l".into(),
                    ty: FieldType::ListStr,
                    required: true,
                    default: None,
                    label: None,
                },
                FieldDef {
                    name: "hold_reason".into(),
                    ty: FieldType::Text,
                    required: false,
                    default: None,
                    label: None,
                },
            ],
            require_hold_reason: true,
        };

        let rendered = cfg.render_toml();
        assert_eq!(ProjectConfig::parse(&rendered).unwrap(), cfg);
    }

    #[test]
    fn render_toml_omits_defaults_and_fields_when_empty() {
        let cfg = ProjectConfig {
            id: "minimal".into(),
            name: "Minimal".into(),
            prefix: "MIN".into(),
            prefix_aliases: vec![],
            include: vec![],
            exclude: vec![],
            workflow: Workflow {
                states: vec!["open".into(), "closed".into()],
                initial: "open".into(),
                terminal: vec!["closed".into()],
                transitions: Default::default(),
            },
            priorities: Priorities::default(),
            defaults: Defaults::default(),
            fields: vec![],
            require_hold_reason: false,
        };

        let rendered = cfg.render_toml();
        assert!(!rendered.contains("[defaults]"), "{rendered}");
        assert!(!rendered.contains("[[fields]]"), "{rendered}");
        assert!(!rendered.contains("[rules]"), "{rendered}");
        assert!(!rendered.contains("[priorities]"), "{rendered}");
        assert_eq!(ProjectConfig::parse(&rendered).unwrap(), cfg);
    }

    #[test]
    fn priorities_config_parses_ranks_projects_and_validates() {
        let cfg = ProjectConfig::parse(
            r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "done"]
initial = "todo"
terminal = ["done"]
[priorities]
values = ["max", "high", "normal", "low", "someday"]
default = "normal"
"#,
        )
        .unwrap();
        assert!(!cfg.priorities.is_default());
        assert_eq!(cfg.priorities.default_priority(), Priority::Normal);
        assert_eq!(cfg.priorities.resolve("MAX"), Some(Priority::from("max")));
        assert_eq!(cfg.priorities.resolve("unknown"), None);

        let three = Priorities::default();
        assert_eq!(cfg.priorities.rank(&Priority::from("max")), -2);
        assert_eq!(cfg.priorities.rank(&Priority::High), -1);
        assert_eq!(three.rank(&Priority::High), -1);
        assert_eq!(cfg.priorities.rank(&Priority::Normal), 0);
        assert_eq!(cfg.priorities.rank(&Priority::Low), 1);
        assert_eq!(cfg.priorities.rank(&Priority::from("someday")), 2);

        assert_eq!(
            cfg.priorities.legacy_priority(&Priority::from("max")),
            Priority::High
        );
        assert_eq!(
            cfg.priorities.legacy_priority(&Priority::Normal),
            Priority::Normal
        );
        assert_eq!(
            cfg.priorities.legacy_priority(&Priority::from("someday")),
            Priority::Low
        );

        let rendered = cfg.render_toml();
        assert!(rendered.contains("[priorities]"), "{rendered}");
        assert_eq!(ProjectConfig::parse(&rendered).unwrap(), cfg);

        for bad in [
            "values = []\ndefault = \"normal\"",
            "values = [\"high\", \"HIGH\"]\ndefault = \"high\"",
            "values = [\"Höchste\", \"HÖCHSTE\"]\ndefault = \"Höchste\"",
            "values = [\"high\", \"low\"]\ndefault = \"normal\"",
            "values = [\" high \"]\ndefault = \" high \"",
            "values = [\"high\\nlow\"]\ndefault = \"high\\nlow\"",
        ] {
            let src = format!(
                "[project]\nid = \"p\"\nprefix = \"P\"\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\n[priorities]\n{bad}\n"
            );
            assert!(
                ProjectConfig::parse(&src).is_err(),
                "expected invalid priorities to fail: {bad}"
            );
        }

        let unicode = Priorities {
            values: vec!["Höchste".into(), "Normal".into()],
            default: "Normal".into(),
        };
        assert_eq!(unicode.resolve("HÖCHSTE"), Some(Priority::from("Höchste")));
        assert_eq!(unicode.position_ignore_case("höchste"), Some(0));
        assert!(Priorities::eq_name("Höchste", "HÖCHSTE"));
    }

    #[test]
    fn prefix_aliases_parse_validate_and_resolve() {
        let src = SAMPLE.replace(
            "prefix = \"PERS\"",
            "prefix = \"PERS\"\nprefix_aliases = [\"OLD\", \"LEGACY\"]",
        );
        let cfg = ProjectConfig::parse(&src).unwrap();
        assert_eq!(cfg.prefix_aliases, vec!["OLD", "LEGACY"]);
        assert!(cfg.has_prefix("PERS"));
        assert!(cfg.has_prefix("OLD"));
        assert!(!cfg.has_prefix("old"));
        assert!(cfg.has_prefix_ignore_case("old"));
        assert_eq!(
            cfg.resolve_alias_key(&TaskKey::new("OLD", 7)),
            Some(TaskKey::new("PERS", 7))
        );
        assert_eq!(cfg.resolve_alias_key(&TaskKey::new("PERS", 7)), None);
        let rendered = cfg.render_toml();
        assert!(rendered.contains("prefix_aliases"), "{rendered}");
        assert_eq!(ProjectConfig::parse(&rendered).unwrap(), cfg);

        let no_aliases = ProjectConfig::parse(SAMPLE).unwrap().render_toml();
        assert!(!no_aliases.contains("prefix_aliases"), "{no_aliases}");

        for bad in [
            "prefix_aliases = [\"\"]",
            "prefix_aliases = [\"BAD/KEY\"]",
            "prefix_aliases = [\"OLD\", \"OLD\"]",
            "prefix_aliases = [\"PERS\"]",
        ] {
            let src = SAMPLE.replace("prefix = \"PERS\"", &format!("prefix = \"PERS\"\n{bad}"));
            assert!(
                ProjectConfig::parse(&src).is_err(),
                "expected invalid aliases to fail: {bad}"
            );
        }
    }

    fn with_field(field: &str) -> Result<ProjectConfig, CoreError> {
        ProjectConfig::parse(&format!("{SAMPLE}\n[[fields]]\nname = \"f\"\n{field}\n"))
    }

    #[test]
    fn field_defaults_of_every_type_are_read_and_survive_rendering() {
        let text = |s: &str| FieldValue::Str(s.into());
        for (field, expected) in [
            ("type = \"str\"\ndefault = \"a: b\"", text("a: b")),
            ("type = \"text\"\ndefault = \"one\\ntwo\"", text("one\ntwo")),
            (
                "type = \"enum\"\nvalues = [\"yes\", \"no\"]\ndefault = \"no\"",
                text("no"),
            ),
            ("type = \"int\"\ndefault = 3", FieldValue::Int(3)),
            ("type = \"float\"\ndefault = 2", FieldValue::Float(2.0)),
            ("type = \"bool\"\ndefault = false", FieldValue::Bool(false)),
            (
                "type = \"date\"\ndefault = 2026-08-10",
                FieldValue::Date("2026-08-10".into()),
            ),
            (
                "type = \"datetime\"\ndefault = \"2026-08-10T12:00:00Z\"",
                FieldValue::Date("2026-08-10T12:00:00Z".into()),
            ),
            (
                "type = \"list<string>\"\ndefault = [\"a\", \"b, c\"]",
                FieldValue::List(vec!["a".into(), "b, c".into()]),
            ),
        ] {
            let cfg = with_field(field).unwrap_or_else(|e| panic!("{field}: {e}"));
            assert_eq!(cfg.fields[1].default, Some(expected), "{field}");
            assert_eq!(
                ProjectConfig::parse(&cfg.render_toml()).unwrap(),
                cfg,
                "{field}"
            );
        }
    }

    #[test]
    fn a_field_default_that_does_not_fit_its_field_is_refused() {
        for (field, reason) in [
            (
                "type = \"enum\"\nvalues = [\"yes\", \"no\"]\ndefault = \"maybe\"",
                "field `f` expects one of: yes, no (got `maybe`)",
            ),
            (
                "type = \"bool\"\ndefault = \"yes\" # note",
                "field `f` expects true or false (got `\"yes\"`)",
            ),
            (
                "type = \"int\"\ndefault = 1.5",
                "field `f` expects a whole number (got `1.5`)",
            ),
            (
                "type = \"float\"\ndefault = nan",
                "field `f` expects a finite number",
            ),
            (
                "type = \"date\"\ndefault = \"+7d\"",
                "field `f` is not a valid date: `+7d`",
            ),
            (
                "type = \"str\"\ndefault = \"a\\nb\"",
                "field `f` expects text without newlines",
            ),
            (
                "type = \"str\"\ndefault = \" \"",
                "field `f` expects a default that is not empty",
            ),
            (
                "type = \"list<string>\"\ndefault = []",
                "field `f` expects a default that is not empty",
            ),
            (
                "type = \"list<string>\"\ndefault = [\"a\", 1]",
                "field `f` expects a list of strings",
            ),
        ] {
            let error = with_field(field).unwrap_err().to_string();
            assert!(
                error.contains("invalid `default`") && error.contains(reason),
                "{field}: {error}"
            );
        }
    }

    #[test]
    fn field_defaults_fill_only_values_that_were_not_given() {
        let cfg = ProjectConfig::parse(&format!(
            "{SAMPLE}default = \"admin\"\n[[fields]]\nname = \"points\"\ntype = \"int\"\ndefault = 1\n\
             [[fields]]\nname = \"note\"\ntype = \"str\"\n"
        ))
        .unwrap();
        let given = BTreeMap::from([("category".to_string(), FieldValue::Str("shopping".into()))]);
        assert_eq!(
            cfg.with_field_defaults(given),
            BTreeMap::from([
                ("category".to_string(), FieldValue::Str("shopping".into())),
                ("points".to_string(), FieldValue::Int(1)),
            ])
        );
    }
}
