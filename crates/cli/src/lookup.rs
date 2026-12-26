use cadet_app::App;
use cadet_core::{TaskFilter, TaskKey};
use cadet_store_sqlite::TaskSummary;

type Error = Box<dyn std::error::Error>;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Titles {
    Match,
    Refuse,
}

pub(crate) fn resolve_keys(
    app: &App,
    raw: &[String],
    titles: Titles,
) -> Result<Vec<TaskKey>, Error> {
    raw.iter().map(|raw| resolve(app, raw, titles)).collect()
}

pub(crate) fn parse_key(app: &App, raw: &str) -> Result<TaskKey, Error> {
    resolve(app, raw, Titles::Match)
}

fn resolve(app: &App, raw: &str, titles: Titles) -> Result<TaskKey, Error> {
    match exact(app, raw)? {
        Some(key) => Ok(key),
        None => {
            if let Some(moved) = lookup_transferred(app, raw)? {
                return match moved.last_known() {
                    Some((dest_project, dest_key)) if moved.from_standalone_remote => Err(format!(
                        "{} moved to project `{dest_project}` ({dest_key}) on that remote server",
                        moved.from_key
                    )
                    .into()),
                    Some((dest_project, dest_key)) => Err(format!(
                        "{} moved to {dest_project}/{dest_key} — run this command in project `{dest_project}` with key {dest_key}",
                        moved.from_key
                    )
                    .into()),
                    None => Err(format!(
                        "{} moved to a project this server does not show",
                        moved.from_key
                    )
                    .into()),
                };
            }
            Ok(find(
                raw,
                &app.load_project()?.prefix,
                &app.list(true)?,
                titles,
            )?)
        }
    }
}

pub(crate) fn lookup_transferred(
    app: &App,
    raw: &str,
) -> Result<Option<cadet_app::ResolvedTransfer>, Error> {
    let named = raw.trim();
    let resolved = if let Some(key) = TaskKey::parse(named) {
        app.resolve_transferred_key(&key)?
    } else if let Some(num_str) = number(named)
        && let Ok(num) = num_str.parse::<u32>()
    {
        app.resolve_transferred_number(num)?
    } else {
        None
    };
    if let Some(moved) = resolved {
        match app.get_by_key(&moved.from_key) {
            Ok(_) => return Ok(None),
            Err(cadet_app::AppError::NoSuchKey(_)) => return Ok(Some(moved)),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

pub(crate) fn parse_number(named: &str) -> Option<&str> {
    number(named)
}

pub(crate) fn parse_key_refusing_titles(
    raw: &str,
    prefix: &str,
    tasks: &[TaskSummary],
) -> Result<TaskKey, String> {
    check_not_blank(raw)?;
    let named = raw.trim();
    if let Some(num_str) = number(named) {
        let own = num_str.parse::<u32>().ok().map(|n| TaskKey::new(prefix, n));
        if let Some(own_key) = own {
            if tasks.iter().any(|t| t.key == own_key) {
                return Ok(own_key);
            }
            if let Some(other) = tasks.iter().find(|t| t.key.number == own_key.number) {
                return Err(format!(
                    "no task with key {own_key}; did you mean {}?",
                    other.key
                ));
            }
            return Ok(own_key);
        }
        return Err(format!("no task with key {prefix}-{num_str}"));
    }
    find(raw, prefix, tasks, Titles::Refuse)
}

pub(crate) fn parse_key_cached(app: &App, raw: &str) -> Result<TaskKey, Error> {
    match exact(app, raw)? {
        Some(key) => Ok(key),
        None => {
            let prefix = app.load_cached_project()?.prefix;
            let tasks = app.list_cached_filtered(true, &TaskFilter::default())?;
            Ok(find(raw, &prefix, &tasks, Titles::Match)?)
        }
    }
}

fn exact(app: &App, raw: &str) -> Result<Option<TaskKey>, Error> {
    check_not_blank(raw)?;
    Ok(match TaskKey::parse(raw.trim()) {
        Some(key) if app.has_key(&key)? => Some(key),
        _ => None,
    })
}

pub(crate) fn check_not_blank(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("a task argument is empty; name a task by its key".into());
    }
    Ok(())
}

fn find(raw: &str, prefix: &str, tasks: &[TaskSummary], titles: Titles) -> Result<TaskKey, String> {
    let named = raw.trim();
    let unknown = |key: &str, other: Option<&TaskSummary>| {
        let hint = other.map(|t| format!("; did you mean {}?", t.key));
        format!("no task with key {key}{}", hint.unwrap_or_default())
    };

    if let Some(number) = number(named) {
        let own = number.parse().ok().map(|n| TaskKey::new(prefix, n));
        if let Some(task) = tasks.iter().find(|t| Some(&t.key) == own.as_ref()) {
            return Ok(task.key.clone());
        }
        let other = own.and_then(|own| tasks.iter().find(|t| t.key.number == own.number));
        return Err(unknown(&format!("{prefix}-{number}"), other));
    }

    if let Some(key) = TaskKey::parse(named) {
        let same = |t: &&TaskSummary| {
            t.key.number == key.number && t.key.prefix.to_lowercase() == key.prefix.to_lowercase()
        };
        // Without a hint the command itself reports the missing key.
        return match tasks.iter().find(same) {
            Some(task) if task.key != key => Err(unknown(&key.to_string(), Some(task))),
            _ => Ok(key),
        };
    }

    let start = raw.to_lowercase();
    let titled: Vec<_> = tasks
        .iter()
        .filter(|t| t.title.to_lowercase().starts_with(&start))
        .collect();
    let prefixes = tasks.iter().map(|t| t.key.prefix.as_str());
    let refused = if starts_like_a_key(named, prefixes.chain([prefix])) {
        format!("`{raw}` starts like a key but is not one")
    } else if titles == Titles::Refuse {
        format!("`{raw}` is not a key or a key number, and this command does not take titles")
    } else {
        return match titled.as_slice() {
            [task] => Ok(task.key.clone()),
            [] => Err(format!("no task matching `{raw}`")),
            many => Err(format!(
                "`{raw}` matches {} tasks — be more specific",
                many.len()
            )),
        };
    };
    Err(match titled.as_slice() {
        [] => refused,
        [task] => format!("{refused}; it is the start of the title of {}", task.key),
        many => format!("{refused}; it is the start of {} titles", many.len()),
    })
}

fn number(named: &str) -> Option<&str> {
    let value = named.strip_prefix('+').unwrap_or(named);
    let digits = value.strip_prefix('-').unwrap_or(value);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(value)
}

fn starts_like_a_key<'a>(named: &str, mut prefixes: impl Iterator<Item = &'a str>) -> bool {
    let lower = named.to_lowercase();
    if prefixes.any(|p| lower.starts_with(&format!("{}-", p.to_lowercase()))) {
        return true;
    }
    let end = named.find(|c: char| !(c.is_uppercase() || c.is_ascii_digit() || c == '-'));
    let head = &named[..end.unwrap_or(named.len())];
    head.match_indices('-').any(|(at, _)| {
        head[..at].contains(char::is_uppercase)
            && head[at + 1..].starts_with(|c: char| c.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::Priority;

    fn tasks(rows: &[(&str, &str)]) -> Vec<TaskSummary> {
        rows.iter()
            .map(|(key, title)| TaskSummary {
                uid: key.to_string(),
                key: TaskKey::parse(key).unwrap(),
                title: title.to_string(),
                state: "todo".into(),
                due: None,
                priority: Priority::Normal,
                updated: None,
                tags: vec![],
                depends_on: vec![],
                fields: Default::default(),
            })
            .collect()
    }

    fn look(raw: &str, prefix: &str, rows: &[(&str, &str)], titles: Titles) -> String {
        match find(raw, prefix, &tasks(rows), titles) {
            Ok(key) => key.to_string(),
            Err(error) => error,
        }
    }

    #[test]
    fn a_number_is_only_ever_the_projects_own_key_number() {
        let rows = [
            ("OTHER-1", "carried in"),
            ("DEMO-1", "first"),
            ("DEMO-2", "3 wishes"),
            ("DEMO-4", "4"),
            ("OTHER-7", "old prefix"),
        ];
        for titles in [Titles::Match, Titles::Refuse] {
            let look = |raw: &str| look(raw, "DEMO", &rows, titles);
            assert_eq!(look("1"), "DEMO-1");
            assert_eq!(look("001"), "DEMO-1");
            assert_eq!(look("+1"), "DEMO-1");
            assert_eq!(look(" 1\n"), "DEMO-1");
            assert_eq!(look("4"), "DEMO-4");
            assert_eq!(look("3"), "no task with key DEMO-3");
            assert_eq!(look("7"), "no task with key DEMO-7; did you mean OTHER-7?");
            assert_eq!(look("99999999999"), "no task with key DEMO-99999999999");
        }
    }

    #[test]
    fn a_minus_number_names_no_task() {
        let look = |raw: &str| look(raw, "DEMO", &[("DEMO-1", "-1 is a title")], Titles::Match);
        assert_eq!(look("-1"), "no task with key DEMO--1");
    }

    #[test]
    fn a_missing_key_names_the_one_in_another_case() {
        let look = |raw: &str| look(raw, "DEMO", &[("DEMO-1", "first")], Titles::Match);
        assert_eq!(
            look("demo-1"),
            "no task with key demo-1; did you mean DEMO-1?"
        );
        assert_eq!(look("demo-2"), "demo-2");
    }

    #[test]
    fn text_that_starts_like_a_key_never_picks_a_title() {
        for prefix in ["DEMO", "V2", "A-B", "low"] {
            let first = format!("{prefix}-1");
            let second = format!("{prefix}-2");
            let title = format!("{prefix}-1: write the tests");
            let rows = [(first.as_str(), "first"), (second.as_str(), title.as_str())];
            for raw in [
                format!("{prefix}-"),
                format!("{prefix}-1:"),
                title.to_lowercase(),
            ] {
                assert_eq!(
                    look(&raw, prefix, &rows, Titles::Match),
                    format!(
                        "`{raw}` starts like a key but is not one; it is the start of the title of {second}"
                    )
                );
            }
        }
        let rows = [("DEMO-1", "OTHER-1: ask them"), ("DEMO-2", "X-Y-12 part")];
        for raw in ["OTHER-1:", "X-Y-12 p"] {
            assert!(look(raw, "DEMO", &rows, Titles::Match).contains("starts like a key"));
        }
    }

    #[test]
    fn an_ordinary_title_with_a_dash_is_still_found() {
        let rows = [
            ("DEMO-1", "Follow-up 2 calls"),
            ("DEMO-2", "2026-12 report"),
            ("DEMO-3", "Demonstrate it"),
            ("DEMO-4", "X-ray"),
        ];
        let look = |raw: &str| look(raw, "DEMO", &rows, Titles::Match);
        assert_eq!(look("follow-up 2"), "DEMO-1");
        assert_eq!(look("2026-12 r"), "DEMO-2");
        assert_eq!(look("demo"), "DEMO-3");
        assert_eq!(look("X-r"), "DEMO-4");
    }

    #[test]
    fn a_command_without_titles_names_the_task_that_was_meant() {
        let rows = [("DEMO-1", "Fix login"), ("DEMO-2", "Fix logout")];
        let look = |raw: &str| look(raw, "DEMO", &rows, Titles::Refuse);
        let refused = |raw: &str, end: &str| {
            format!(
                "`{raw}` is not a key or a key number, and this command does not take titles{end}"
            )
        };
        assert_eq!(
            look("fix logi"),
            refused("fix logi", "; it is the start of the title of DEMO-1")
        );
        assert_eq!(look("Fix"), refused("Fix", "; it is the start of 2 titles"));
        assert_eq!(look("Nothing"), refused("Nothing", ""));
    }
}
