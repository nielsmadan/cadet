use crate::frontmatter::{find_fences, parse_entries, split_lines};
use std::collections::{BTreeMap, BTreeSet};

type Lines<'a> = Vec<&'a str>;

struct Doc<'a> {
    open: (&'a str, &'a str),
    block: Vec<(&'a str, &'a str)>,
    close: (&'a str, &'a str),
    body: &'a str,
    entries: BTreeMap<String, Lines<'a>>,
    loose: Lines<'a>,
}

fn contents<'a>(lines: &[(&'a str, &'a str)]) -> Lines<'a> {
    lines.iter().map(|(content, _)| *content).collect()
}

fn parse(src: &str) -> Option<Doc<'_>> {
    let lines = split_lines(src);
    let (open, close) = find_fences(&lines)?;
    let block = lines[open + 1..close].to_vec();
    let spans = parse_entries(&block);
    let entries: BTreeMap<String, Lines> = spans
        .iter()
        .map(|e| (e.key.clone(), contents(&block[e.header_idx..e.end_idx])))
        .collect();
    if entries.len() != spans.len() {
        return None;
    }
    let loose = block
        .iter()
        .enumerate()
        .filter(|(i, _)| !spans.iter().any(|e| (e.header_idx..e.end_idx).contains(i)))
        .map(|(_, (content, _))| *content)
        .collect();
    let header: usize = lines[..=close].iter().map(|(c, t)| c.len() + t.len()).sum();
    Some(Doc {
        open: lines[open],
        close: lines[close],
        body: &src[header..],
        block,
        entries,
        loose,
    })
}

pub(crate) fn merge(base: &str, current: &str, edited: &str) -> Result<String, Vec<String>> {
    if current == base || current == edited {
        return Ok(edited.to_string());
    }
    if edited == base {
        return Ok(current.to_string());
    }
    let (Some(base), Some(current), Some(edited)) = (parse(base), parse(current), parse(edited))
    else {
        return Err(vec!["the frontmatter".into()]);
    };

    let mut conflicts = Vec::new();
    let keys: BTreeSet<&String> = [&base, &current, &edited]
        .iter()
        .flat_map(|doc| doc.entries.keys())
        .collect();
    let mut merged = BTreeMap::new();
    for key in keys {
        let (was, now, mine) = (
            base.entries.get(key),
            current.entries.get(key),
            edited.entries.get(key),
        );
        if mine != was && now != was && mine != now {
            conflicts.push(format!("`{key}`"));
        }
        merged.insert(key.as_str(), if mine == was { now } else { mine });
    }

    let layout = if current.loose == base.loose || current.loose == edited.loose {
        Some(&edited)
    } else if edited.loose == base.loose {
        Some(&current)
    } else {
        conflicts.push("the comments in the frontmatter".into());
        None
    };
    let body = merge_text(base.body, current.body, edited.body, current.open.1);
    if body.is_none() {
        conflicts.push("the same part of the text".into());
    }
    match (layout, body) {
        (Some(layout), Some(body)) if conflicts.is_empty() => {
            let gap = if layout.close.1.is_empty() && !body.is_empty() {
                layout.open.1
            } else {
                ""
            };
            Ok(format!("{}{gap}{body}", render_header(layout, merged)))
        }
        _ => Err(conflicts),
    }
}

fn render_header(layout: &Doc, mut merged: BTreeMap<&str, Option<&Lines>>) -> String {
    let eol = layout.open.1;
    let spans = parse_entries(&layout.block);
    let mut out = format!("{}{eol}", layout.open.0);
    let mut push = |content: &str, end: &str| {
        out.push_str(content);
        out.push_str(end);
    };
    let mut at = 0;
    for span in &spans {
        for (content, end) in &layout.block[at..span.header_idx] {
            push(content, end);
        }
        at = span.end_idx;
        let lines = merged.remove(span.key.as_str()).flatten();
        if lines == layout.entries.get(&span.key) {
            for (content, end) in &layout.block[span.header_idx..span.end_idx] {
                push(content, end);
            }
        } else {
            for content in lines.into_iter().flatten() {
                push(content, eol);
            }
        }
    }
    for (content, end) in &layout.block[at..] {
        push(content, end);
    }
    for content in merged.into_values().flatten().flatten() {
        push(content, eol);
    }
    push(layout.close.0, layout.close.1);
    out
}

// Line breaks are tokens of their own, so appending does not change a last line that has none.
fn tokens(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .flat_map(|line| match line.strip_suffix('\n') {
            Some("") => vec!["\n"],
            Some(content) => vec![content, "\n"],
            None => vec![line],
        })
        .collect()
}

struct Change<'a> {
    start: usize,
    end: usize,
    new: &'a [&'a str],
}

fn change<'a>(base: &[&str], side: &'a [&'a str]) -> Change<'a> {
    let start = base.iter().zip(side).take_while(|(a, b)| a == b).count();
    let kept = base[start..]
        .iter()
        .rev()
        .zip(side[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Change {
        start,
        end: base.len() - kept,
        new: &side[start..side.len() - kept],
    }
}

fn merge_text(base: &str, current: &str, edited: &str, eol: &str) -> Option<String> {
    if current == base || current == edited {
        return Some(edited.to_string());
    }
    if edited == base {
        return Some(current.to_string());
    }
    let (base_t, current_t, edited_t) = (tokens(base), tokens(current), tokens(edited));
    let (theirs, mine) = (change(&base_t, &current_t), change(&base_t, &edited_t));
    if mine.start == mine.end
        && ((theirs.start == mine.start && theirs.new.starts_with(mine.new))
            || (theirs.end == mine.end && theirs.new.ends_with(mine.new)))
    {
        return Some(current.to_string());
    }
    if theirs.start == theirs.end
        && ((mine.start == theirs.start && mine.new.starts_with(theirs.new))
            || (mine.end == theirs.end && mine.new.ends_with(theirs.new)))
    {
        return Some(edited.to_string());
    }
    let (first, second) = if theirs.end <= mine.start {
        (theirs, mine)
    } else if mine.end <= theirs.start {
        (mine, theirs)
    } else {
        return None;
    };
    let mut out: Vec<&str> = [
        &base_t[..first.start],
        first.new,
        &base_t[first.end..second.start],
    ]
    .concat();
    let next = second.new.first().or(base_t.get(second.end));
    if out.last().is_some_and(|t| *t != "\n") && next.is_some_and(|t| *t != "\n") {
        out.push(eol);
    }
    out.extend(second.new);
    out.extend(&base_t[second.end..]);
    Some(out.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "---\nkey: T-1\n# mine\nstate: todo\nupdated: 1\n---\n\none\ntwo\nthree\n";

    fn both(theirs: (&str, &str), mine: (&str, &str)) -> Result<String, Vec<String>> {
        let apply = |(from, to): (&str, &str)| {
            assert!(BASE.contains(from), "{from:?}");
            BASE.replacen(from, to, 1)
        };
        merge(BASE, &apply(theirs), &apply(mine))
    }

    #[test]
    fn changes_to_different_keys_and_text_are_all_kept() {
        assert_eq!(
            both(
                (
                    "state: todo\nupdated: 1\n",
                    "state: doing\nupdated: 2\nowner: alice\n"
                ),
                (
                    "updated: 1\n---\n\none\n",
                    "updated: 1\ndue: 3\n---\n\nONE\n"
                ),
            )
            .unwrap(),
            "---\nkey: T-1\n# mine\nstate: doing\nupdated: 2\ndue: 3\nowner: alice\n---\n\nONE\ntwo\nthree\n"
        );
    }

    #[test]
    fn a_key_changed_differently_on_both_sides_is_a_conflict() {
        assert_eq!(
            both(
                ("state: todo", "state: doing"),
                ("state: todo", "state: done")
            ),
            Err(vec!["`state`".to_string()])
        );
        assert_eq!(
            both(("state: todo\n", ""), ("state: todo", "state: done")),
            Err(vec!["`state`".to_string()])
        );
    }

    #[test]
    fn the_same_change_on_both_sides_is_kept_once() {
        assert_eq!(
            both(
                ("state: todo\nupdated: 1", "state: doing\nupdated: 2"),
                ("state: todo", "state: doing")
            )
            .unwrap(),
            BASE.replace("state: todo\nupdated: 1", "state: doing\nupdated: 2")
        );
    }

    #[test]
    fn a_removed_key_stays_removed() {
        assert_eq!(
            both(("updated: 1", "updated: 2"), ("state: todo\n", "")).unwrap(),
            BASE.replace("state: todo\nupdated: 1", "updated: 2")
        );
    }

    #[test]
    fn a_comment_changed_on_either_side_is_kept() {
        for (theirs, mine) in [
            (("updated: 1", "updated: 2"), ("# mine", "# ours")),
            (("# mine", "# ours"), ("updated: 1", "updated: 2")),
        ] {
            assert_eq!(
                both(theirs, mine).unwrap(),
                BASE.replace("# mine", "# ours")
                    .replace("updated: 1", "updated: 2")
            );
        }
        assert_eq!(
            both(("# mine", "# a"), ("# mine", "# b")),
            Err(vec!["the comments in the frontmatter".to_string()])
        );
    }

    #[test]
    fn text_changed_in_different_places_is_merged() {
        assert_eq!(
            both(("one", "ONE"), ("three", "THREE")).unwrap(),
            BASE.replace("one", "ONE").replace("three", "THREE")
        );
        assert_eq!(
            both(("three", "THREE"), ("one\n", "")).unwrap(),
            BASE.replace("one\n", "").replace("three", "THREE")
        );
    }

    #[test]
    fn the_same_line_changed_differently_is_a_conflict() {
        assert_eq!(
            both(("two", "2"), ("two", "zwei")),
            Err(vec!["the same part of the text".to_string()])
        );
    }

    #[test]
    fn text_added_at_the_end_by_both_is_kept_with_the_saved_text_first() {
        for (base, theirs, mine, merged) in [
            ("a\n", "a\nb\n", "a\nc\n", "a\nb\nc\n"),
            ("a", "a\nb", "a\nc", "a\nb\nc"),
            ("", "b", "c", "b\nc"),
        ] {
            assert_eq!(
                merge_text(base, theirs, mine, "\n").as_deref(),
                Some(merged)
            );
        }
    }

    #[test]
    fn text_added_under_a_fence_saved_without_a_line_break_starts_on_its_own_line() {
        let base = "---\nuid: U\nstate: todo\n---\n";
        assert_eq!(
            merge(
                base,
                &format!("{base}Repro: run foo twice\n"),
                base.trim_end()
            )
            .unwrap(),
            format!("{base}Repro: run foo twice\n")
        );
    }

    #[test]
    fn text_written_where_a_blank_line_was_removed_stays_on_its_own_line() {
        let (base, note, removed) = (
            "para one\n\npara two\n",
            "para one\nother note\npara two\n",
            "para one\npara two\n",
        );
        for (theirs, mine) in [(note, removed), (removed, note)] {
            assert_eq!(merge_text(base, theirs, mine, "\n").as_deref(), Some(note));
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % end
        }

        fn edit(&mut self, text: &str, tag: &str) -> String {
            let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
            for i in 0..=self.below(2) {
                let at = self.below(lines.len() + 1);
                match self.below(4) {
                    1 if at < lines.len() => drop(lines.remove(at)),
                    2 if at < lines.len() => {
                        let end = if lines[at].ends_with('\n') { "\n" } else { "" };
                        lines[at] = format!("{tag}{i}{end}");
                    }
                    3 => {
                        let trimmed = lines.concat().trim_end_matches('\n').to_string();
                        lines = trimmed.split_inclusive('\n').map(String::from).collect();
                    }
                    _ => lines.insert(at, format!("{tag}{i}\n")),
                }
            }
            lines.concat()
        }
    }

    #[test]
    fn random_merges_keep_every_added_line_whole() {
        let mut random = Random(88172645463325252);
        let mut merges = 0;
        for _ in 0..60_000 {
            let body: String = (0..random.below(6))
                .map(|_| ["a\n", "b\n", "\n", "c\n"][random.below(4)])
                .collect();
            let head = "---\nuid: U\nstate: todo\n---";
            let doc = |head: &str, body: &str| match body {
                "" => head.to_string(),
                body => format!("{head}\n{body}"),
            };
            let (theirs, mine) = (random.edit(&body, "T"), random.edit(&body, "M"));
            let base = doc(head, &body);
            let theirs = doc(&head.replace("todo", "doing\nowner: alice"), &theirs);
            let mine = doc(head, &mine);
            let Ok(merged) = merge(&base, &theirs, &mine) else {
                continue;
            };
            merges += 1;
            let lines = |text: &str| -> BTreeSet<String> {
                text.lines()
                    .map(String::from)
                    .filter(|l| !l.is_empty())
                    .collect()
            };
            let (was, now) = (lines(&base), lines(&merged));
            let known: BTreeSet<String> = &lines(&theirs) | &lines(&mine);
            let added = &known - &was;
            assert!(
                now.is_subset(&known) && added.is_subset(&now) && parse(&merged).is_some(),
                "base {base:?}\ntheirs {theirs:?}\nmine {mine:?}\nmerged {merged:?}"
            );
        }
        assert!(merges > 10_000, "{merges}");
    }

    #[test]
    fn a_key_given_twice_is_a_conflict() {
        assert_eq!(
            both(
                ("updated: 1", "updated: 2"),
                ("state: todo", "state: a\nstate: b")
            ),
            Err(vec!["the frontmatter".to_string()])
        );
    }

    #[test]
    fn an_unchanged_file_takes_the_edit_as_typed() {
        assert_eq!(
            merge(BASE, BASE, "no frontmatter\n").unwrap(),
            "no frontmatter\n"
        );
    }

    #[test]
    fn existing_line_endings_are_kept() {
        let crlf = BASE.replace('\n', "\r\n");
        assert_eq!(
            merge(
                &crlf,
                &crlf.replace("updated: 1", "updated: 2\r\nowner: a"),
                &crlf.replace("one", "ONE"),
            )
            .unwrap(),
            crlf.replace("updated: 1", "updated: 2\r\nowner: a")
                .replace("one", "ONE")
        );
    }

    #[test]
    fn pure_insertion_already_in_current_is_not_duplicated() {
        let edited = BASE.replace("one\n", "one\ninserted\n");
        assert_eq!(merge(BASE, &edited, &edited).unwrap(), edited);

        let with_other_change = edited
            .replace("state: todo", "state: doing")
            .replace("three", "THREE");
        assert_eq!(
            merge(BASE, &with_other_change, &edited).unwrap(),
            with_other_change
        );
    }

    #[test]
    fn two_different_notes_appended_at_the_same_place_are_both_kept() {
        let theirs = BASE.replace("three\n", "three\nnote A\n");
        let mine = BASE.replace("three\n", "three\nnote B\n");
        let merged = merge(BASE, &theirs, &mine).unwrap();
        assert!(merged.contains("note A"), "merged: {merged:?}");
        assert!(merged.contains("note B"), "merged: {merged:?}");
    }
}
