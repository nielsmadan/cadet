use cadet_core::{FieldValue, Priorities, Priority, ProjectConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTarget<'a> {
    Resolved(&'a str),
    Choose(Vec<&'a str>),
    NoneConfigured,
}

pub fn resolve_completion_target(cfg: &ProjectConfig) -> CompletionTarget<'_> {
    let mut unique: Vec<&str> = Vec::new();
    for state in &cfg.workflow.terminal {
        let state = state.as_str();
        if state == "done" {
            return CompletionTarget::Resolved("done");
        }
        if !unique.contains(&state) {
            unique.push(state);
        }
    }
    match unique.as_slice() {
        [] => CompletionTarget::NoneConfigured,
        [only] => CompletionTarget::Resolved(only),
        _ => CompletionTarget::Choose(unique),
    }
}

pub fn parse_message(
    joined: &str,
    literal: bool,
) -> Result<(String, String, Vec<String>, Vec<String>), String> {
    if literal {
        return Ok((
            joined.trim().to_string(),
            String::new(),
            Vec::new(),
            Vec::new(),
        ));
    }
    let (title, description) = joined.split_once(" | ").unwrap_or((joined, ""));
    let (title, title_tags) = extract_tags(title)?;
    let (description, description_tags) = extract_description_tags(description)?;
    cadet_core::reject_newlines("description", &description).map_err(|e| e.to_string())?;
    Ok((title, description, title_tags, description_tags))
}

#[cfg(test)]
pub fn parse_priority(s: &str) -> Result<Priority, String> {
    parse_priority_for(s, &Priorities::default())
}

pub fn parse_priority_for(s: &str, priorities: &Priorities) -> Result<Priority, String> {
    priorities.resolve(s.trim()).ok_or_else(|| {
        format!(
            "unknown priority `{}` — declared priority values: {}",
            s.trim(),
            priorities.values.join(", ")
        )
    })
}

pub fn render_field_value(v: &FieldValue) -> String {
    use FieldValue as V;
    match v {
        V::Str(s) | V::Date(s) => s.clone(),
        V::Int(i) => i.to_string(),
        V::Float(f) => f.to_string(),
        V::Bool(b) => b.to_string(),
        V::List(items) => items.join(", "),
    }
}

pub fn check_title(title: &str) -> Result<(), String> {
    cadet_core::reject_newlines("title", title).map_err(|e| e.to_string())
}

pub fn parse_tag(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    cadet_core::reject_newlines("tags", t).map_err(|e| e.to_string())?;
    if t.contains(',') {
        return Err(format!(
            "tag `{raw}` contains a comma — repeat --tag instead of joining tags with a comma"
        ));
    }
    if t.is_empty() {
        return Err("tag is empty — a tag needs a name".to_string());
    }
    Ok(t.to_string())
}

pub fn extract_tags(joined: &str) -> Result<(String, Vec<String>), String> {
    extract_tags_with_mode(joined, false)
}

pub fn extract_description_tags(joined: &str) -> Result<(String, Vec<String>), String> {
    extract_tags_with_mode(joined, true)
}

fn extract_tags_with_mode(
    joined: &str,
    preserve_adjacent_brackets: bool,
) -> Result<(String, Vec<String>), String> {
    let s = joined.trim();

    let mut groups: Vec<(usize, usize, String)> = Vec::new();
    let mut open = None;
    let mut in_code = false;
    for (i, c) in s.char_indices() {
        if c == '`' && !escaped_at(s, i) {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        match c {
            '[' if !escaped_at(s, i) => open = Some(i),
            ']' => {
                if let Some(start) = open.take()
                    && !markdown_bracket_group(s, start, i, preserve_adjacent_brackets)
                {
                    groups.push((start, i + 1, s[start + 1..i].to_string()));
                }
            }
            _ => {}
        }
    }
    let groups = filter_tag_runs(s, groups);
    if groups.is_empty() {
        return Ok((unescape_tag_brackets(s), Vec::new()));
    }

    let mut leading = vec![false; groups.len()];
    let mut pos = 0usize;
    for (idx, &(start, end, _)) in groups.iter().enumerate() {
        if s[pos..start].chars().all(char::is_whitespace) {
            leading[idx] = true;
            pos = end;
        } else {
            break;
        }
    }

    let mut trailing = vec![false; groups.len()];
    let mut pos = s.len();
    for idx in (0..groups.len()).rev() {
        let (start, end, _) = groups[idx];
        if s[end..pos].chars().all(char::is_whitespace) {
            trailing[idx] = true;
            pos = start;
        } else {
            break;
        }
    }

    let mut tags = Vec::new();
    let mut out = String::new();
    let mut cursor = 0usize;
    for (idx, &(start, end, ref content)) in groups.iter().enumerate() {
        let tag = parse_tag(content)?;
        tags.push(tag.clone());
        out.push_str(&s[cursor..start]);
        if !(leading[idx] || trailing[idx]) {
            out.push_str(&tag);
        }
        cursor = end;
    }
    out.push_str(&s[cursor..]);
    Ok((unescape_tag_brackets(out.trim()), tags))
}

fn filter_tag_runs(s: &str, groups: Vec<(usize, usize, String)>) -> Vec<(usize, usize, String)> {
    let mut kept = Vec::with_capacity(groups.len());
    let mut i = 0;
    while i < groups.len() {
        let mut end_idx = i;
        while end_idx + 1 < groups.len() && groups[end_idx].1 == groups[end_idx + 1].0 {
            end_idx += 1;
        }
        let start = groups[i].0;
        let end = groups[end_idx].1;
        let valid_before = start == 0
            || s[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        let valid_after =
            end == s.len() || s[end..].chars().next().is_some_and(char::is_whitespace);
        if valid_before && valid_after {
            kept.extend(groups[i..=end_idx].iter().cloned());
        }
        i = end_idx + 1;
    }
    kept
}

fn escaped_at(s: &str, index: usize) -> bool {
    s[..index]
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'\\')
        .count()
        % 2
        == 1
}

fn markdown_bracket_group(
    s: &str,
    start: usize,
    close: usize,
    preserve_adjacent_brackets: bool,
) -> bool {
    let content = &s[start + 1..close];
    let before = start
        .checked_sub(1)
        .and_then(|index| s.as_bytes().get(index));
    let after = s.as_bytes().get(close + 1);
    let checkbox = (!content.is_empty() && content.trim().is_empty())
        || (matches!(content, "x" | "X")
            && (start == 0 || s[..start].ends_with("- "))
            && after.is_some_and(u8::is_ascii_whitespace));
    checkbox
        || content.starts_with('^')
        || matches!(after, Some(b'(' | b':'))
        || (preserve_adjacent_brackets
            && (matches!(before, Some(b'[' | b']')) || matches!(after, Some(b'[' | b']'))))
}

fn unescape_tag_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'[') {
            chars.next();
            out.push('[');
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_tag_is_removed_and_added() {
        assert_eq!(
            extract_tags("some task [bug]").unwrap(),
            ("some task".to_string(), vec!["bug".to_string()])
        );
    }

    #[test]
    fn a_leading_tag_is_removed_and_added() {
        assert_eq!(
            extract_tags("[bug] some task").unwrap(),
            ("some task".to_string(), vec!["bug".to_string()])
        );
    }

    #[test]
    fn consecutive_leading_tags_without_spaces() {
        assert_eq!(
            extract_tags("[bug][frontend] some task").unwrap(),
            (
                "some task".to_string(),
                vec!["bug".to_string(), "frontend".to_string()]
            )
        );
    }

    #[test]
    fn consecutive_leading_tags_ignore_whitespace_between() {
        assert_eq!(
            extract_tags("[bug] [frontend] task").unwrap(),
            (
                "task".to_string(),
                vec!["bug".to_string(), "frontend".to_string()]
            )
        );
    }

    #[test]
    fn a_middle_tag_keeps_its_text_and_becomes_a_tag() {
        assert_eq!(
            extract_tags("this [bug] is about clicking a button").unwrap(),
            (
                "this bug is about clicking a button".to_string(),
                vec!["bug".to_string()]
            )
        );
    }

    #[test]
    fn multiple_middle_tags_all_become_tags() {
        assert_eq!(
            extract_tags("this [bug] says [frontend] here").unwrap(),
            (
                "this bug says frontend here".to_string(),
                vec!["bug".to_string(), "frontend".to_string()]
            )
        );
    }

    #[test]
    fn leading_middle_and_trailing_tags_combine() {
        assert_eq!(
            extract_tags("[bug] [x] then [foo]").unwrap(),
            (
                "then".to_string(),
                vec!["bug".to_string(), "x".to_string(), "foo".to_string()]
            )
        );
    }

    #[test]
    fn a_leading_trailing_and_middle_mix_drops_edges_keeps_middle() {
        assert_eq!(
            extract_tags("[a] [b] mid [c] [d]").unwrap(),
            (
                "mid".to_string(),
                vec![
                    "a".to_string(),
                    "b".to_string(),
                    "c".to_string(),
                    "d".to_string()
                ]
            )
        );
    }

    #[test]
    fn a_whole_string_of_tags_strips_to_empty() {
        assert_eq!(
            extract_tags("[bug][frontend]").unwrap(),
            (
                String::new(),
                vec!["bug".to_string(), "frontend".to_string()]
            )
        );
    }

    #[test]
    fn a_title_without_brackets_passes_through_unchanged() {
        assert_eq!(
            extract_tags("plain title").unwrap(),
            ("plain title".to_string(), Vec::new())
        );
    }

    #[test]
    fn a_markdown_link_is_left_unchanged() {
        assert_eq!(
            extract_tags("read [the docs](https://example.com)").unwrap(),
            (
                "read [the docs](https://example.com)".to_string(),
                Vec::new()
            )
        );
    }

    #[test]
    fn other_markdown_brackets_are_left_unchanged() {
        for input in [
            "read [the docs][guide]",
            "open [[Project notes]]",
            "run `array[index]`",
            "- [ ] unfinished",
            "- [x] finished",
            "cite [^source]",
            "[guide]: https://example.com",
        ] {
            assert_eq!(
                extract_description_tags(input).unwrap(),
                (input.to_string(), Vec::new())
            );
        }
    }

    #[test]
    fn an_escaped_tag_bracket_becomes_literal_text() {
        assert_eq!(
            extract_tags(r"keep \[backend]").unwrap(),
            ("keep [backend]".to_string(), Vec::new())
        );
    }

    #[test]
    fn bare_brackets_around_whitespace_is_an_empty_tag() {
        assert_eq!(
            extract_tags("[ ] x").unwrap(),
            ("[ ] x".to_string(), Vec::new())
        );
        assert!(matches!(extract_tags("[] x"), Err(e) if e.contains("empty")));
    }

    #[test]
    fn a_tag_with_a_comma_is_rejected_like_the_flag() {
        assert!(matches!(extract_tags("[a,b] x"), Err(e) if e.contains("comma")));
    }

    #[test]
    fn a_tag_with_a_newline_is_rejected() {
        assert!(matches!(
            extract_tags("[bug\nstate: done] task"),
            Err(e) if e.contains("without newlines")
        ));
    }

    #[test]
    fn an_unclosed_bracket_is_left_as_literal_text() {
        assert_eq!(
            extract_tags("an unclosed [tag").unwrap(),
            ("an unclosed [tag".to_string(), Vec::new())
        );
    }

    #[test]
    fn an_unclosed_bracket_does_not_consume_a_later_tag() {
        assert_eq!(
            extract_tags("an unclosed [note then [bug]").unwrap(),
            (
                "an unclosed [note then".to_string(),
                vec!["bug".to_string()]
            )
        );
    }

    #[test]
    fn glued_brackets_and_empty_or_comma_groups_glued_to_words_stay_plain_text() {
        for input in [
            "Fix arr[i] overflow",
            "Regex ^[a-z]+$ fails",
            "foo[] bar",
            "[]foo",
            "foo[a,b]",
            "arr[i][j]",
        ] {
            assert_eq!(
                extract_tags(input).unwrap(),
                (input.to_string(), Vec::new())
            );
        }
    }

    #[test]
    fn parse_message_splits_title_and_description_tags() {
        assert_eq!(
            parse_message("[bug] Ship | Read [docs](url) [backend]", false).unwrap(),
            (
                "Ship".to_string(),
                "Read [docs](url)".to_string(),
                vec!["bug".to_string()],
                vec!["backend".to_string()],
            )
        );
        assert_eq!(
            parse_message("[bug] Ship | Read [docs](url) [backend]", true).unwrap(),
            (
                "[bug] Ship | Read [docs](url) [backend]".to_string(),
                String::new(),
                Vec::new(),
                Vec::new(),
            )
        );
    }

    #[test]
    fn parse_priority_and_render_field_value_cover_all_variants() {
        assert_eq!(parse_priority("HIGH").unwrap(), Priority::High);
        assert_eq!(parse_priority("normal").unwrap(), Priority::Normal);
        assert_eq!(parse_priority("Low").unwrap(), Priority::Low);
        assert!(parse_priority("urgent").is_err());

        assert_eq!(render_field_value(&FieldValue::Str("a".into())), "a");
        assert_eq!(
            render_field_value(&FieldValue::Date("2026-08-10".into())),
            "2026-08-10"
        );
        assert_eq!(render_field_value(&FieldValue::Int(7)), "7");
        assert_eq!(render_field_value(&FieldValue::Float(1.5)), "1.5");
        assert_eq!(render_field_value(&FieldValue::Bool(true)), "true");
        assert_eq!(
            render_field_value(&FieldValue::List(vec!["x".into(), "y".into()])),
            "x, y"
        );
    }

    #[test]
    fn resolve_completion_target_follows_terminal_precedence() {
        let cfg = |states: &[&str], terminal: &[&str]| {
            let states = states
                .iter()
                .map(|s| format!("{s:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let terminal = terminal
                .iter()
                .map(|s| format!("{s:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            ProjectConfig::parse(&format!(
                "[project]\nid = \"p\"\nprefix = \"P\"\n[workflow]\nstates = [{states}]\ninitial = \"open\"\nterminal = [{terminal}]\n"
            ))
            .unwrap()
        };

        let prefer_done = cfg(&["open", "shipped", "done"], &["shipped", "done"]);
        assert_eq!(
            resolve_completion_target(&prefer_done),
            CompletionTarget::Resolved("done")
        );

        let non_terminal_done = cfg(&["open", "done", "closed"], &["closed"]);
        assert_eq!(
            resolve_completion_target(&non_terminal_done),
            CompletionTarget::Resolved("closed")
        );

        let duplicate_sole = cfg(&["open", "closed"], &["closed", "closed"]);
        assert_eq!(
            resolve_completion_target(&duplicate_sole),
            CompletionTarget::Resolved("closed")
        );

        let multiple = cfg(
            &["open", "done", "shipped", "wontfix"],
            &["shipped", "wontfix", "shipped"],
        );
        assert_eq!(
            resolve_completion_target(&multiple),
            CompletionTarget::Choose(vec!["shipped", "wontfix"])
        );

        let empty = cfg(&["open", "active"], &[]);
        assert_eq!(
            resolve_completion_target(&empty),
            CompletionTarget::NoneConfigured
        );
    }
}
