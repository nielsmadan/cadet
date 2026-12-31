use crate::config::{FieldDef, FieldType, ProjectConfig, Workflow};
use crate::error::CoreError;
use crate::fieldparse::reject_newlines;
use crate::model::{FieldValue, Task};

pub fn validate_task(task: &Task, cfg: &ProjectConfig) -> Result<(), CoreError> {
    validate_task_change(None, task, cfg)
}

pub fn validate_task_edit(
    previous: &Task,
    next: &Task,
    cfg: &ProjectConfig,
) -> Result<(), CoreError> {
    validate_task_change(Some(previous), next, cfg)
}

pub fn validate_field(
    name: &str,
    value: Option<&FieldValue>,
    cfg: &ProjectConfig,
) -> Result<(), CoreError> {
    let def = cfg
        .fields
        .iter()
        .find(|d| d.name == name)
        .ok_or_else(|| CoreError::UnknownField(name.to_string()))?;
    let Some(value) = value else {
        if def.required {
            return Err(CoreError::FieldType {
                field: def.name.clone(),
                expected: "a value (field is required)".into(),
            });
        }
        return Ok(());
    };
    validate_field_value(def, value)
}

pub(crate) fn validate_field_value(def: &FieldDef, value: &FieldValue) -> Result<(), CoreError> {
    match (&def.ty, value) {
        (FieldType::Str | FieldType::Text, FieldValue::Str(_)) => Ok(()),
        (FieldType::Int, FieldValue::Int(_)) => Ok(()),
        (FieldType::Float, FieldValue::Float(f)) if f.is_finite() => Ok(()),
        (FieldType::Float, FieldValue::Int(_)) => Ok(()),
        (FieldType::Bool, FieldValue::Bool(_)) => Ok(()),
        (FieldType::Date, FieldValue::Date(s)) => s
            .parse::<jiff::civil::Date>()
            .map(|_| ())
            .map_err(|_| CoreError::InvalidDateValue {
                field: def.name.clone(),
                expected: "date".into(),
                value: s.clone(),
            }),
        (FieldType::DateTime, FieldValue::Date(s)) => s
            .parse::<jiff::Timestamp>()
            .map(|_| ())
            .map_err(|_| CoreError::InvalidDateValue {
                field: def.name.clone(),
                expected: "datetime".into(),
                value: s.clone(),
            }),
        (FieldType::ListStr, FieldValue::List(_)) => Ok(()),
        (FieldType::Enum(allowed), FieldValue::Str(s)) if allowed.contains(s) => Ok(()),
        _ => Err(CoreError::FieldType {
            field: def.name.clone(),
            expected: format!(
                "{} (got {})",
                expected_type(&def.ty),
                format_field_value(value)
            ),
        }),
    }
}

fn validate_task_change(
    previous: Option<&Task>,
    task: &Task,
    cfg: &ProjectConfig,
) -> Result<(), CoreError> {
    if task.title.trim().is_empty() {
        return Err(CoreError::EmptyTitle);
    }
    if task.key.prefix != cfg.prefix {
        return Err(CoreError::ForeignKeyPrefix {
            expected: cfg.prefix.clone(),
            found: task.key.prefix.clone(),
        });
    }
    if !cfg.workflow.states.contains(&task.state) {
        return Err(CoreError::UnknownState(task.state.clone()));
    }
    if previous.is_none_or(|old| old.priority != task.priority)
        && !cfg.priorities.contains(&task.priority)
    {
        return Err(CoreError::UnknownPriority {
            value: task.priority.as_str().to_string(),
            declared: cfg.priorities.values.clone(),
        });
    }
    for tag in &task.tags {
        reject_newlines("tags", tag)?;
    }
    for def in &cfg.fields {
        if !task.fields.contains_key(&def.name)
            && previous.is_none_or(|old| old.fields.contains_key(&def.name))
        {
            validate_field(&def.name, None, cfg)?;
        }
    }
    for (name, value) in &task.fields {
        if previous.is_some_and(|old| old.fields.get(name) == Some(value)) {
            continue;
        }
        validate_field(name, Some(value), cfg)?;
    }
    Ok(())
}

pub(crate) fn expected_type(ty: &FieldType) -> String {
    match ty {
        FieldType::Str | FieldType::Text => "text".into(),
        FieldType::Int => "a whole number".into(),
        FieldType::Float => "a finite number".into(),
        FieldType::Bool => "true or false".into(),
        FieldType::Date => "a date such as 2026-08-10".into(),
        FieldType::DateTime => "a datetime such as 2026-08-10T12:00:00Z".into(),
        FieldType::ListStr => "a list of strings".into(),
        FieldType::Enum(allowed) => format!("one of: {}", allowed.join(", ")),
    }
}

fn format_field_value(value: &FieldValue) -> String {
    match value {
        FieldValue::Str(s) | FieldValue::Date(s) => format!("`{s}`"),
        FieldValue::Int(i) => format!("`{i}`"),
        FieldValue::Float(f) => format!("`{f}`"),
        FieldValue::Bool(b) => format!("`{b}`"),
        FieldValue::List(items) => format!("`[{}]`", items.join(", ")),
    }
}

pub fn check_transition(wf: &Workflow, from: &str, to: &str) -> Result<(), CoreError> {
    if !wf.states.iter().any(|s| s == from) {
        return Err(CoreError::UnknownState(from.to_string()));
    }
    if !wf.states.iter().any(|s| s == to) {
        return Err(CoreError::UnknownState(to.to_string()));
    }
    if wf.transitions.is_empty() || from == to {
        return Ok(());
    }
    match wf.transitions.get(from) {
        Some(allowed) if allowed.iter().any(|s| s == to) => Ok(()),
        _ => Err(CoreError::IllegalTransition {
            from: from.to_string(),
            to: to.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use std::collections::BTreeMap;

    fn cfg() -> ProjectConfig {
        ProjectConfig::parse(
            r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
[workflow.transitions]
todo = ["doing"]
doing = ["done"]
done = []
[[fields]]
name = "category"
type = "enum"
values = ["a", "b"]
"#,
        )
        .unwrap()
    }

    fn cfg_with_dates_and_required() -> ProjectConfig {
        ProjectConfig::parse(
            r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
[[fields]]
name = "due_date"
type = "date"
[[fields]]
name = "starts_at"
type = "datetime"
[[fields]]
name = "owner"
type = "str"
required = true
"#,
        )
        .unwrap()
    }

    fn task(state: &str) -> Task {
        Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("P", 1),
            title: "t".into(),
            state: state.into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
        }
    }

    #[test]
    fn accepts_a_valid_task() {
        assert!(validate_task(&task("todo"), &cfg()).is_ok());
    }

    #[test]
    fn rejects_unknown_state() {
        let err = validate_task(&task("banana"), &cfg()).unwrap_err();
        assert!(matches!(err, CoreError::UnknownState(_)));
    }

    #[test]
    fn rejects_a_newline_in_a_tag() {
        let mut t = task("todo");
        t.tags = vec!["bug\nstate: done".into()];
        assert!(matches!(
            validate_task(&t, &cfg()).unwrap_err(),
            CoreError::FieldType { ref field, .. } if field == "tags"
        ));
    }

    #[test]
    fn rejects_unknown_field() {
        let mut t = task("todo");
        t.fields.insert("nope".into(), FieldValue::Str("x".into()));
        assert!(matches!(
            validate_task(&t, &cfg()).unwrap_err(),
            CoreError::UnknownField(_)
        ));
    }

    #[test]
    fn rejects_enum_value_outside_declared_set() {
        let mut t = task("todo");
        t.fields
            .insert("category".into(), FieldValue::Str("zzz".into()));
        assert!(matches!(
            validate_task(&t, &cfg()).unwrap_err(),
            CoreError::FieldType { .. }
        ));
    }

    #[test]
    fn rejects_illegal_transition() {
        let c = cfg();
        assert!(check_transition(&c.workflow, "todo", "done").is_err());
        assert!(check_transition(&c.workflow, "todo", "doing").is_ok());
    }

    #[test]
    fn empty_transition_map_allows_anything() {
        let mut c = cfg();
        c.workflow.transitions.clear();
        assert!(check_transition(&c.workflow, "todo", "done").is_ok());
    }

    #[test]
    fn rejects_unknown_from_state_with_empty_transition_map() {
        let mut c = cfg();
        c.workflow.transitions.clear();
        assert!(matches!(
            check_transition(&c.workflow, "garbage", "todo").unwrap_err(),
            CoreError::UnknownState(ref s) if s == "garbage"
        ));
    }

    #[test]
    fn rejects_unknown_from_state_when_from_equals_to() {
        let c = cfg();
        assert!(matches!(
            check_transition(&c.workflow, "garbage", "garbage").unwrap_err(),
            CoreError::UnknownState(ref s) if s == "garbage"
        ));
    }

    #[test]
    fn rejects_malformed_date_value() {
        let mut t = task("todo");
        t.fields.insert("owner".into(), FieldValue::Str("x".into()));
        t.fields
            .insert("due_date".into(), FieldValue::Date("banana".into()));
        assert!(matches!(
            validate_task(&t, &cfg_with_dates_and_required()).unwrap_err(),
            CoreError::InvalidDateValue { .. }
        ));
    }

    #[test]
    fn accepts_a_well_formed_date_value() {
        let mut t = task("todo");
        t.fields.insert("owner".into(), FieldValue::Str("x".into()));
        t.fields
            .insert("due_date".into(), FieldValue::Date("2026-08-01".into()));
        assert!(validate_task(&t, &cfg_with_dates_and_required()).is_ok());
    }

    #[test]
    fn rejects_datetime_value_that_is_only_a_date() {
        let mut t = task("todo");
        t.fields.insert("owner".into(), FieldValue::Str("x".into()));
        t.fields
            .insert("starts_at".into(), FieldValue::Date("2026-08-01".into()));
        assert!(matches!(
            validate_task(&t, &cfg_with_dates_and_required()).unwrap_err(),
            CoreError::InvalidDateValue { .. }
        ));
    }

    #[test]
    fn rejects_missing_required_field() {
        let t = task("todo");
        assert!(matches!(
            validate_task(&t, &cfg_with_dates_and_required()).unwrap_err(),
            CoreError::FieldType { .. }
        ));
    }

    #[test]
    fn rejects_foreign_key_prefix() {
        let mut t = task("todo");
        t.key = TaskKey::new("OTHER", 1);
        assert!(matches!(
            validate_task(&t, &cfg()).unwrap_err(),
            CoreError::ForeignKeyPrefix { .. }
        ));
    }

    #[test]
    fn rejects_empty_title() {
        let mut t = task("todo");
        t.title = "".into();
        assert!(matches!(
            validate_task(&t, &cfg()).unwrap_err(),
            CoreError::EmptyTitle
        ));
    }

    fn cfg_for_edits() -> ProjectConfig {
        ProjectConfig::parse(
            r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
[[fields]]
name = "estimate"
type = "int"
[[fields]]
name = "score"
type = "float"
[[fields]]
name = "category"
type = "enum"
values = ["a", "b"]
[[fields]]
name = "req"
type = "str"
required = true
[[fields]]
name = "owner"
type = "str"
"#,
        )
        .unwrap()
    }

    #[test]
    fn edit_allows_unchanged_bad_fields_and_missing_required_fields() {
        let c = cfg_for_edits();
        let mut old = task("todo");
        old.fields
            .insert("estimate".into(), FieldValue::Str("3h".into()));
        old.fields
            .insert("category".into(), FieldValue::Str("zzz".into()));
        let mut next = old.clone();
        next.state = "doing".into();
        next.fields
            .insert("owner".into(), FieldValue::Str("alice".into()));

        assert!(validate_task_edit(&old, &next, &c).is_ok());
        assert!(validate_task(&next, &c).is_err());
    }

    #[test]
    fn edit_allows_repairing_one_of_two_bad_fields() {
        let c = cfg_for_edits();
        let mut old = task("todo");
        old.fields
            .insert("estimate".into(), FieldValue::Str("3h".into()));
        old.fields
            .insert("category".into(), FieldValue::Str("zzz".into()));
        let mut next = old.clone();
        next.fields.insert("estimate".into(), FieldValue::Int(5));

        assert!(validate_task_edit(&old, &next, &c).is_ok());
    }

    #[test]
    fn edit_refuses_removing_a_required_field_but_allows_clearing_optional_bad_field() {
        let c = cfg_for_edits();
        let mut old = task("todo");
        old.fields.insert("req".into(), FieldValue::Str("v".into()));
        old.fields
            .insert("estimate".into(), FieldValue::Str("3h".into()));

        let mut drop_req = old.clone();
        drop_req.fields.remove("req");
        let err = validate_task_edit(&old, &drop_req, &c).unwrap_err();
        assert!(
            matches!(err, CoreError::FieldType { ref field, .. } if field == "req"),
            "{err:?}"
        );

        let mut drop_opt = old.clone();
        drop_opt.fields.remove("estimate");
        assert!(validate_task_edit(&old, &drop_opt, &c).is_ok());
    }

    #[test]
    fn edit_refuses_setting_a_wrong_value_naming_field_and_value() {
        let c = cfg_for_edits();
        let old = task("todo");

        let mut bad_int = old.clone();
        bad_int
            .fields
            .insert("estimate".into(), FieldValue::Str("3h".into()));
        let msg = validate_task_edit(&old, &bad_int, &c)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("estimate") && msg.contains("a whole number") && msg.contains("3h"),
            "{msg}"
        );

        let mut bad_enum = old.clone();
        bad_enum
            .fields
            .insert("category".into(), FieldValue::Str("zzz".into()));
        let msg = validate_task_edit(&old, &bad_enum, &c)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("category")
                && msg.contains("one of: a, b")
                && msg.contains("zzz")
                && !msg.contains("Enum("),
            "{msg}"
        );

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad_float = old.clone();
            bad_float
                .fields
                .insert("score".into(), FieldValue::Float(bad));
            let msg = validate_task_edit(&old, &bad_float, &c)
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains("score")
                    && msg.contains("a finite number")
                    && msg.contains(&bad.to_string()),
                "{msg}"
            );
        }

        let mut unknown = old.clone();
        unknown
            .fields
            .insert("mystery".into(), FieldValue::Str("x".into()));
        assert!(matches!(
            validate_task_edit(&old, &unknown, &c).unwrap_err(),
            CoreError::UnknownField(ref f) if f == "mystery"
        ));
    }

    #[test]
    fn edit_allows_unchanged_unknown_and_invalid_dates_but_rejects_changing_to_invalid_dates() {
        let c = cfg_with_dates_and_required();
        let mut old = task("todo");
        old.fields
            .insert("legacy".into(), FieldValue::Str("x".into()));
        old.fields
            .insert("due_date".into(), FieldValue::Date("banana".into()));
        old.fields
            .insert("starts_at".into(), FieldValue::Date("2026-08-01".into()));

        let mut moved = old.clone();
        moved.state = "doing".into();
        assert!(validate_task_edit(&old, &moved, &c).is_ok());

        let mut bad_date = old.clone();
        bad_date
            .fields
            .insert("due_date".into(), FieldValue::Date("nope".into()));
        assert!(matches!(
            validate_task_edit(&old, &bad_date, &c).unwrap_err(),
            CoreError::InvalidDateValue { ref field, ref value, .. }
                if field == "due_date" && value == "nope"
        ));

        let mut bad_dt = old.clone();
        bad_dt
            .fields
            .insert("starts_at".into(), FieldValue::Date("2026-09-01".into()));
        assert!(matches!(
            validate_task_edit(&old, &bad_dt, &c).unwrap_err(),
            CoreError::InvalidDateValue { ref field, ref value, .. }
                if field == "starts_at" && value == "2026-09-01"
        ));
    }

    #[test]
    fn edit_still_checks_state_prefix_title_and_tags() {
        let c = cfg_for_edits();
        let old = task("todo");

        let mut bad_state = old.clone();
        bad_state.state = "nope".into();
        assert!(matches!(
            validate_task_edit(&old, &bad_state, &c).unwrap_err(),
            CoreError::UnknownState(_)
        ));

        let mut bad_prefix = old.clone();
        bad_prefix.key = TaskKey::new("OTHER", 1);
        assert!(matches!(
            validate_task_edit(&old, &bad_prefix, &c).unwrap_err(),
            CoreError::ForeignKeyPrefix { .. }
        ));

        let mut bad_title = old.clone();
        bad_title.title = "   ".into();
        assert!(matches!(
            validate_task_edit(&old, &bad_title, &c).unwrap_err(),
            CoreError::EmptyTitle
        ));

        let mut bad_tag = old.clone();
        bad_tag.tags = vec!["a\nb".into()];
        assert!(matches!(
            validate_task_edit(&old, &bad_tag, &c).unwrap_err(),
            CoreError::FieldType { ref field, .. } if field == "tags"
        ));
    }
}
