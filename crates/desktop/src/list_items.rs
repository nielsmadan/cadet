use std::collections::{BTreeMap, BTreeSet};

use crate::service::{ProjectSnapshot, TaskRow};

const MAX_VALUE_CHARS: usize = 80;
pub const FIELD_CHIP_MAX_WIDTH: f32 = 220.;
pub const ROW_GAP: f32 = 6.;
// The key, tags, due date and priority next to a title that can still be read.
const ONE_LINE_BASE_WIDTH: f32 = 560.;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ListPart {
    Key,
    Progress,
    Prerequisites,
    Tags,
    Due,
    Priority,
}

impl ListPart {
    pub const ALL: [ListPart; 6] = [
        ListPart::Key,
        ListPart::Progress,
        ListPart::Prerequisites,
        ListPart::Tags,
        ListPart::Due,
        ListPart::Priority,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ListPart::Key => "key",
            ListPart::Progress => "progress",
            ListPart::Prerequisites => "prerequisites",
            ListPart::Tags => "tags",
            ListPart::Due => "due",
            ListPart::Priority => "priority",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|part| part.as_str() == raw)
    }

    pub fn label(self) -> &'static str {
        match self {
            ListPart::Key => "Key",
            ListPart::Progress => "Sub-task progress",
            ListPart::Prerequisites => "Prerequisites",
            ListPart::Tags => "Tags",
            ListPart::Due => "Due date",
            ListPart::Priority => "Priority",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListItems {
    pub hidden: BTreeSet<ListPart>,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListChange {
    Part { part: ListPart, shown: bool },
    Field { name: String, shown: bool },
    Reset,
}

impl ListItems {
    pub fn shows(&self, part: ListPart) -> bool {
        !self.hidden.contains(&part)
    }

    pub fn shows_field(&self, name: &str) -> bool {
        self.fields.iter().any(|field| field == name)
    }

    pub fn changed(&self, change: ListChange) -> Self {
        let mut next = self.clone();
        match change {
            ListChange::Part { part, shown: true } => {
                next.hidden.remove(&part);
            }
            ListChange::Part { part, shown: false } => {
                next.hidden.insert(part);
            }
            ListChange::Field { name, shown } => {
                next.fields.retain(|field| *field != name);
                if shown {
                    next.fields.push(name);
                }
            }
            ListChange::Reset => next = Self::default(),
        }
        next
    }

    pub fn values(&self, row: &TaskRow) -> Vec<(String, String)> {
        self.fields
            .iter()
            .filter_map(|name| {
                let value = row.summary.fields.get(name)?;
                let text = one_line(&cadet_app::render_field_value(value));
                (!text.is_empty()).then(|| (name.clone(), text))
            })
            .collect()
    }

    pub fn fields_fit_beside_title(&self, list_width: f32, projects: &[ProjectSnapshot]) -> bool {
        let fields_width =
            (FIELD_CHIP_MAX_WIDTH + ROW_GAP) * self.declared_field_count(projects) as f32;
        list_width >= ONE_LINE_BASE_WIDTH + fields_width
    }

    fn declared_field_count(&self, projects: &[ProjectSnapshot]) -> usize {
        if self.fields.is_empty() {
            return 0;
        }
        let mut remaining: BTreeSet<&str> = self.fields.iter().map(String::as_str).collect();
        let total = remaining.len();
        for field in projects
            .iter()
            .flat_map(|project| project.config.iter().flat_map(|config| &config.fields))
        {
            remaining.remove(field.name.as_str());
            if remaining.is_empty() {
                return total;
            }
        }
        total - remaining.len()
    }
}

fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= MAX_VALUE_CHARS {
        return joined;
    }
    let kept: String = joined.chars().take(MAX_VALUE_CHARS - 1).collect();
    format!("{}…", kept.trim_end())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldChoice {
    pub name: String,
    pub label: String,
    pub projects: Vec<String>,
}

pub fn field_choices(projects: &[ProjectSnapshot], chosen: &[String]) -> Vec<FieldChoice> {
    let mut declared: BTreeMap<&str, (Vec<Option<&str>>, Vec<String>)> = chosen
        .iter()
        .map(|name| (name.as_str(), (Vec::new(), Vec::new())))
        .collect();
    for project in projects {
        for field in project.config.iter().flat_map(|config| &config.fields) {
            let entry = declared.entry(&field.name).or_default();
            entry.0.push(field.label.as_deref());
            entry.1.push(project.display_name());
        }
    }
    let choices: Vec<FieldChoice> = declared
        .into_iter()
        .map(|(name, (labels, projects))| FieldChoice {
            name: name.to_string(),
            label: common_label(name, &labels).to_string(),
            projects,
        })
        .collect();
    let qualified = crate::views::disambiguated_display_names(
        choices
            .iter()
            .map(|choice| (choice.name.as_str(), choice.label.as_str())),
    );
    choices
        .into_iter()
        .map(|mut choice| {
            if let Some(label) = qualified.get(&choice.name) {
                choice.label = label.clone();
            }
            choice
        })
        .collect()
}

fn common_label<'a>(name: &'a str, labels: &[Option<&'a str>]) -> &'a str {
    match labels {
        [Some(only)] => only,
        [first, rest @ ..] if rest.iter().all(|l| *l == *first) => first.unwrap_or(name),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::{FieldValue, Priority, TaskKey};
    use cadet_registry::BackendKind;
    use cadet_store_sqlite::TaskSummary;

    fn row(fields: &[(&str, FieldValue)]) -> TaskRow {
        TaskRow {
            progress: None,
            project_id: "p".into(),
            project_name: "Project".into(),
            project_prefix: "PRJ".into(),
            backend: BackendKind::Markdown,
            summary: TaskSummary {
                uid: "u-1".into(),
                key: TaskKey::new("PRJ", 1),
                title: "Task".into(),
                state: "todo".into(),
                updated: None,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                depends_on: Vec::new(),
                parent: None,
                fields: fields
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone()))
                    .collect(),
            },
            waits: Vec::new(),
            is_eligible: true,
            eligibility_unknown: false,
            is_terminal: false,
            is_overdue: false,
            is_due_today: false,
        }
    }

    fn choosing(fields: &[&str]) -> ListItems {
        ListItems {
            fields: fields.iter().map(|name| name.to_string()).collect(),
            ..ListItems::default()
        }
    }

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.into(), value.into())
    }

    #[test]
    fn values_follow_the_chosen_order_and_skip_fields_the_task_lacks() {
        let row = row(&[
            ("ready", FieldValue::Str("yes".into())),
            ("points", FieldValue::Int(3)),
            ("other", FieldValue::Bool(true)),
        ]);
        assert_eq!(
            choosing(&["points", "missing", "ready"]).values(&row),
            [pair("points", "3"), pair("ready", "yes")]
        );
    }

    #[test]
    fn values_without_text_are_skipped() {
        let row = row(&[
            ("labels", FieldValue::List(Vec::new())),
            ("note", FieldValue::Str(" \n".into())),
        ]);
        assert_eq!(choosing(&["labels", "note"]).values(&row), []);
    }

    #[test]
    fn a_long_multiline_value_becomes_one_shortened_line() {
        let row = row(&[(
            "note",
            FieldValue::Str(format!("first\nline {}", "x".repeat(200))),
        )]);
        let (_, text) = choosing(&["note"]).values(&row).remove(0);
        assert!(text.starts_with("first line xxx"), "{text}");
        assert!(text.ends_with('…'), "{text}");
        assert_eq!(text.chars().count(), MAX_VALUE_CHARS);
    }

    #[test]
    fn choosing_a_field_again_keeps_one_entry_at_the_end() {
        let items = choosing(&["ready", "points"]).changed(ListChange::Field {
            name: "ready".into(),
            shown: true,
        });
        assert_eq!(items.fields, ["points", "ready"]);
    }

    #[test]
    fn a_hidden_part_comes_back_when_it_is_shown() {
        let hidden = ListItems::default().changed(ListChange::Part {
            part: ListPart::Tags,
            shown: false,
        });
        assert!(!hidden.shows(ListPart::Tags));
        let shown = hidden.changed(ListChange::Part {
            part: ListPart::Tags,
            shown: true,
        });
        assert_eq!(shown, ListItems::default());
    }

    fn project_declaring_labelled(id: &str, name: &str, label: Option<&str>) -> ProjectSnapshot {
        let mut toml = format!(
            "[project]\nid = \"{id}\"\nprefix = \"PRJ\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n"
        );
        toml.push_str(&format!(
            "\n[[fields]]\nname = \"{name}\"\ntype = \"str\"\n"
        ));
        if let Some(label) = label {
            toml.push_str(&format!("label = \"{label}\"\n"));
        }
        ProjectSnapshot {
            project: cadet_registry::Project {
                id: id.into(),
                path: None,
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: Vec::new(),
            },
            config: Some(cadet_core::ProjectConfig::parse(&toml).unwrap()),
            tasks: Vec::new(),
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: Default::default(),
            db_stamp: None,
            md_stamp: None,
            remote: None,
        }
    }

    fn project_declaring(id: &str, fields: &[&str]) -> ProjectSnapshot {
        let mut toml = format!(
            "[project]\nid = \"{id}\"\nprefix = \"PRJ\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n"
        );
        for name in fields {
            toml.push_str(&format!(
                "\n[[fields]]\nname = \"{name}\"\ntype = \"str\"\n"
            ));
        }
        ProjectSnapshot {
            project: cadet_registry::Project {
                id: id.into(),
                path: None,
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: Vec::new(),
            },
            config: Some(cadet_core::ProjectConfig::parse(&toml).unwrap()),
            tasks: Vec::new(),
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: Default::default(),
            db_stamp: None,
            md_stamp: None,
            remote: None,
        }
    }

    #[test]
    fn each_chosen_field_needs_more_width_to_stay_beside_the_title() {
        let projects = [project_declaring("p", &["a", "b"])];
        assert!(choosing(&["a"]).fields_fit_beside_title(800., &projects));
        assert!(!choosing(&["a", "b"]).fields_fit_beside_title(800., &projects));
        assert!(choosing(&["a", "b"]).fields_fit_beside_title(1020., &projects));
    }

    #[test]
    fn unavailable_saved_fields_do_not_consume_width() {
        let mut unloaded = project_declaring("unloaded", &[]);
        unloaded.config = None;
        let projects = [project_declaring("p", &["a"]), unloaded];
        assert!(choosing(&["a", "gone"]).fields_fit_beside_title(800., &projects));
        assert!(choosing(&["gone"]).fields_fit_beside_title(560., &projects));
    }

    #[test]
    fn duplicate_chosen_fields_are_counted_once() {
        let projects = [
            project_declaring("p1", &["a"]),
            project_declaring("p2", &["a"]),
        ];
        assert!(choosing(&["a", "a"]).fields_fit_beside_title(800., &projects));
    }

    #[test]
    fn declared_fields_across_projects_keep_their_width_without_tasks() {
        let projects = [
            project_declaring("p1", &["a"]),
            project_declaring("p2", &["b"]),
        ];
        assert!(!choosing(&["a", "b", "gone"]).fields_fit_beside_title(800., &projects));
        assert!(choosing(&["a", "b", "gone"]).fields_fit_beside_title(1020., &projects));
    }
    #[test]
    fn a_shared_label_becomes_the_choice_label_and_collisions_fall_back_to_the_name() {
        let agreeing = [
            project_declaring_labelled("p1", "review_status", Some("Review status")),
            project_declaring_labelled("p2", "review_status", Some("Review status")),
        ];
        assert_eq!(
            field_choices(&agreeing, &[]),
            [FieldChoice {
                name: "review_status".into(),
                label: "Review status".into(),
                projects: vec!["p1".into(), "p2".into()],
            }]
        );

        let disagreeing = [
            project_declaring_labelled("p1", "review_status", Some("Review status")),
            project_declaring_labelled("p2", "review_status", Some("Approval")),
        ];
        assert_eq!(
            field_choices(&disagreeing, &[])[0].label,
            "review_status",
            "two labels for one key are not one label"
        );

        let partly_unlabelled = [
            project_declaring_labelled("p1", "review_status", Some("Review status")),
            project_declaring_labelled("p2", "review_status", None),
        ];
        assert_eq!(
            field_choices(&partly_unlabelled, &[])[0].label,
            "review_status"
        );

        let chosen_only = field_choices(&[], &["gone".to_string()]);
        assert_eq!(
            chosen_only,
            [FieldChoice {
                name: "gone".into(),
                label: "gone".into(),
                projects: Vec::new(),
            }]
        );
    }

    #[test]
    fn colliding_labels_gain_their_keys_in_preferences() {
        let projects = [
            project_declaring_labelled("p", "risk_high", Some("Risk")),
            project_declaring_labelled("p", "risk_low", Some("Risk")),
            project_declaring_labelled("p", "hazard", Some("risk")),
            project_declaring("p", &["risk"]),
        ];
        let choices = field_choices(&projects, &[]);
        let by_name = |name: &str| {
            choices
                .iter()
                .find(|choice| choice.name == name)
                .unwrap()
                .clone()
        };
        assert_eq!(by_name("risk_high").label, "Risk (risk_high)");
        assert_eq!(by_name("risk_low").label, "Risk (risk_low)");
        assert_eq!(by_name("hazard").label, "risk (hazard)");
        assert_eq!(by_name("risk").label, "risk");
    }
}
