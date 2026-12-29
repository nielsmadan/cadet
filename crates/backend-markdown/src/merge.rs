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

fn convert_eol(text: &str, eol: &str) -> String {
    if eol == "\r\n" {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text.replace("\r\n", "\n")
    }
}

pub(crate) fn merge(
    base_src: &str,
    current_src: &str,
    edited_src: &str,
) -> Result<String, Vec<String>> {
    if current_src == base_src || current_src == edited_src {
        return Ok(edited_src.to_string());
    }
    if edited_src == base_src {
        return Ok(current_src.to_string());
    }
    let (Some(mut base), Some(current), Some(mut edited)) =
        (parse(base_src), parse(current_src), parse(edited_src))
    else {
        return Err(vec!["the frontmatter".into()]);
    };
    let file_eol = current.open.1;
    let base_norm = (base.open.1 != file_eol).then(|| convert_eol(base_src, file_eol));
    let edited_norm = (edited.open.1 != file_eol).then(|| convert_eol(edited_src, file_eol));
    if let Some(norm) = base_norm.as_deref() {
        base = parse(norm).ok_or_else(|| vec!["the frontmatter".into()])?;
    }
    if let Some(norm) = edited_norm.as_deref() {
        edited = parse(norm).ok_or_else(|| vec!["the frontmatter".into()])?;
    }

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

#[derive(Clone, Copy, Debug)]
struct Line<'a> {
    text: &'a str,
    eol: &'a str,
}

impl PartialEq for Line<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Line<'_> {}

fn split_merge_lines(text: &str) -> (Vec<Line<'_>>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let lines = text
        .split_inclusive('\n')
        .map(|chunk| {
            if let Some(stripped) = chunk.strip_suffix("\r\n") {
                Line {
                    text: stripped,
                    eol: "\r\n",
                }
            } else if let Some(stripped) = chunk.strip_suffix('\n') {
                Line {
                    text: stripped,
                    eol: "\n",
                }
            } else {
                Line {
                    text: chunk,
                    eol: "",
                }
            }
        })
        .collect();
    (lines, text.ends_with('\n'))
}

const MAX_DIFF_DISTANCE: usize = 2048;

#[derive(Clone, Copy)]
struct Change<'a> {
    start: usize,
    end: usize,
    new: &'a [Line<'a>],
}

#[derive(Clone, Copy)]
struct RawHunk {
    a_start: usize,
    a_end: usize,
    b_start: usize,
    b_end: usize,
}

fn slide_hunks(base: &[Line<'_>], side: &[Line<'_>], hunks: Vec<RawHunk>) -> Vec<RawHunk> {
    let mut out: Vec<RawHunk> = Vec::with_capacity(hunks.len());
    for mut h in hunks.into_iter().rev() {
        loop {
            let limit = out.last().map_or(base.len(), |next| next.a_start);
            if h.b_start == h.b_end {
                while h.a_end < limit && base[h.a_start] == base[h.a_end] {
                    h.a_start += 1;
                    h.a_end += 1;
                    h.b_start += 1;
                    h.b_end += 1;
                }
            } else if h.a_start == h.a_end {
                while h.a_end < limit && side[h.b_start] == base[h.a_end] {
                    h.a_start += 1;
                    h.a_end += 1;
                    h.b_start += 1;
                    h.b_end += 1;
                }
            }
            if let Some(next) = out.pop_if(|next| h.a_end == next.a_start) {
                h.a_end = next.a_end;
                h.b_end = next.b_end;
                if h.b_start == h.b_end || h.a_start == h.a_end {
                    continue;
                }
            }
            break;
        }
        out.push(h);
    }
    out.reverse();
    out
}

fn diff_hunks<'a>(base: &[Line<'_>], side: &'a [Line<'a>]) -> Vec<Change<'a>> {
    let prefix = base.iter().zip(side).take_while(|(a, b)| a == b).count();
    let kept = base[prefix..]
        .iter()
        .rev()
        .zip(side[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a_end = base.len() - kept;
    let b_end = side.len() - kept;
    let a = &base[prefix..a_end];
    let b = &side[prefix..b_end];
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    let raw = if n == 0 || m == 0 {
        vec![RawHunk {
            a_start: prefix,
            a_end,
            b_start: prefix,
            b_end,
        }]
    } else {
        let max_d = MAX_DIFF_DISTANCE.min(n + m);
        let offset = max_d as isize;
        let mut v = vec![0isize; 2 * max_d + 1];
        let mut trace: Vec<Vec<isize>> = Vec::new();
        let mut found_d = None;

        for d in 0..=max_d {
            let di = d as isize;
            for k in (-di..=di).step_by(2) {
                let down = k == -di
                    || (k != di && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize]);
                let mut x = if down {
                    v[(k + 1 + offset) as usize]
                } else {
                    v[(k - 1 + offset) as usize] + 1
                };
                let mut y = x - k;
                while x < n as isize && y < m as isize && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                }
                v[(k + offset) as usize] = x;
                if x >= n as isize && y >= m as isize {
                    found_d = Some(d);
                    break;
                }
            }
            if found_d.is_some() {
                break;
            }
            trace.push(v[(max_d - d)..=(max_d + d)].to_vec());
        }

        if let Some(final_d) = found_d {
            let mut eq_blocks: Vec<(usize, usize, usize, usize)> = Vec::new();
            let mut x = n as isize;
            let mut y = m as isize;
            for d in (1..=final_d).rev() {
                let di = d as isize;
                let prev = &trace[d - 1];
                let prev_off = (d - 1) as isize;
                let k = x - y;
                let down = k == -di
                    || (k != di
                        && prev[(k - 1 + prev_off) as usize] < prev[(k + 1 + prev_off) as usize]);
                let prev_k = if down { k + 1 } else { k - 1 };
                let prev_x = prev[(prev_k + prev_off) as usize];
                let x_mid = if down { prev_x } else { prev_x + 1 };
                let y_mid = x_mid - k;
                if x > x_mid {
                    eq_blocks.push((x_mid as usize, x as usize, y_mid as usize, y as usize));
                }
                x = prev_x;
                y = prev_x - prev_k;
            }
            if x > 0 {
                eq_blocks.push((0, x as usize, 0, y as usize));
            }
            eq_blocks.reverse();

            let mut hunks = Vec::new();
            let mut cur_a = 0;
            let mut cur_b = 0;
            for (ea_start, ea_end, eb_start, eb_end) in eq_blocks {
                if cur_a < ea_start || cur_b < eb_start {
                    hunks.push(RawHunk {
                        a_start: prefix + cur_a,
                        a_end: prefix + ea_start,
                        b_start: prefix + cur_b,
                        b_end: prefix + eb_start,
                    });
                }
                cur_a = ea_end;
                cur_b = eb_end;
            }
            if cur_a < n || cur_b < m {
                hunks.push(RawHunk {
                    a_start: prefix + cur_a,
                    a_end: prefix + n,
                    b_start: prefix + cur_b,
                    b_end: prefix + m,
                });
            }
            hunks
        } else {
            vec![RawHunk {
                a_start: prefix,
                a_end,
                b_start: prefix,
                b_end,
            }]
        }
    };

    slide_hunks(base, side, raw)
        .into_iter()
        .map(|h| Change {
            start: h.a_start,
            end: h.a_end,
            new: &side[h.b_start..h.b_end],
        })
        .collect()
}

fn merge_text(base: &str, current: &str, edited: &str, eol: &str) -> Option<String> {
    if current == base || current == edited {
        return Some(edited.to_string());
    }
    if edited == base {
        return Some(current.to_string());
    }
    let (base_l, base_eol) = split_merge_lines(base);
    let (current_l, current_eol) = split_merge_lines(current);
    let (edited_l, edited_eol) = split_merge_lines(edited);
    let theirs = diff_hunks(&base_l, &current_l);
    let mine = diff_hunks(&base_l, &edited_l);

    let mut out: Vec<Line<'_>> = Vec::with_capacity(base_l.len());
    let mut pos = 0;
    let mut ti = 0;
    let mut mi = 0;

    while ti < theirs.len() && mi < mine.len() {
        let t = theirs[ti];
        let m = mine[mi];
        if t.start == m.start
            && t.end == m.end
            && (t.new == m.new
                || ((t.new.is_empty() || m.new.is_empty())
                    && base_l[t.start..t.end]
                        .iter()
                        .all(|l| l.text.trim().is_empty())))
        {
            let chosen = if t.new.is_empty() { m.new } else { t.new };
            out.extend_from_slice(&base_l[pos..t.start]);
            out.extend_from_slice(chosen);
            pos = t.end;
            ti += 1;
            mi += 1;
        } else if m.start == m.end
            && ((t.start == m.start && t.new.starts_with(m.new))
                || (t.end == m.end && t.new.ends_with(m.new)))
        {
            mi += 1;
        } else if t.start == t.end
            && ((m.start == t.start && m.new.starts_with(t.new))
                || (m.end == t.end && m.new.ends_with(t.new)))
        {
            ti += 1;
        } else if t.end <= m.start {
            out.extend_from_slice(&base_l[pos..t.start]);
            out.extend_from_slice(t.new);
            pos = t.end;
            ti += 1;
        } else if m.end <= t.start {
            out.extend_from_slice(&base_l[pos..m.start]);
            out.extend_from_slice(m.new);
            pos = m.end;
            mi += 1;
        } else {
            return None;
        }
    }

    while ti < theirs.len() {
        let t = theirs[ti];
        out.extend_from_slice(&base_l[pos..t.start]);
        out.extend_from_slice(t.new);
        pos = t.end;
        ti += 1;
    }
    while mi < mine.len() {
        let m = mine[mi];
        out.extend_from_slice(&base_l[pos..m.start]);
        out.extend_from_slice(m.new);
        pos = m.end;
        mi += 1;
    }
    if pos < base_l.len() {
        out.extend_from_slice(&base_l[pos..]);
    }

    if out.is_empty() {
        return Some(String::new());
    }
    let trailing_eol = if current_eol == base_eol {
        edited_eol
    } else {
        current_eol
    };
    let mut rendered = String::with_capacity(base.len().max(current.len()).max(edited.len()));
    for (i, line) in out.iter().enumerate() {
        rendered.push_str(line.text);
        let is_last = i + 1 == out.len();
        if !is_last || trailing_eol {
            rendered.push_str(if line.eol.is_empty() { eol } else { line.eol });
        }
    }
    Some(rendered)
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

    #[test]
    fn deleting_a_non_blank_line_against_a_change_conflicts() {
        let (base, changed, deleted) = (
            "para one\nold note\npara two\n",
            "para one\nnew note\npara two\n",
            "para one\npara two\n",
        );
        for (theirs, mine) in [(changed, deleted), (deleted, changed)] {
            assert_eq!(merge_text(base, theirs, mine, "\n"), None);
        }
    }

    #[test]
    fn two_saves_with_different_line_endings_keep_file_ending_and_mixed_untouched_lines() {
        for (file_eol, editor_eol) in [("\r\n", "\n"), ("\n", "\r\n")] {
            let base1 = BASE.replace('\n', file_eol);
            let current1 = base1.replace("one", "ONE");
            let save1 = BASE.replace('\n', editor_eol).replace("two", "TWO");
            let merged1 = merge(&base1, &current1, &save1).unwrap();
            let expected1 = base1.replace("one", "ONE").replace("two", "TWO");
            assert_eq!(merged1, expected1);

            let save2 = save1.replace("three", "THREE");
            let merged2 = merge(&save1, &merged1, &save2).unwrap();
            let expected2 = expected1.replace("three", "THREE");
            assert_eq!(merged2, expected2);
        }

        let mixed = "---\r\nkey: T-1\r\nstate: todo\r\n---\r\n\r\nfirst\nsecond\r\nthird\r\n";
        let current = mixed.replace("first\n", "FIRST\n");
        let edited = mixed.replace("third\r\n", "THIRD\r\n");
        let merged = merge(mixed, &current, &edited).unwrap();
        assert_eq!(
            merged,
            "---\r\nkey: T-1\r\nstate: todo\r\n---\r\n\r\nFIRST\nsecond\r\nTHIRD\r\n"
        );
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

    #[test]
    fn five_line_middle_and_outer_stretches_merge_both_ways() {
        let base = "L1\nL2\nL3\nL4\nL5\n";
        let outer = "L1_outer\nL2\nL3\nL4\nL5_outer\n";
        let middle = "L1\nL2\nL3_middle\nL4\nL5\n";
        let expected = "L1_outer\nL2\nL3_middle\nL4\nL5_outer\n";
        assert_eq!(
            merge_text(base, outer, middle, "\n").as_deref(),
            Some(expected)
        );
        assert_eq!(
            merge_text(base, middle, outer, "\n").as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn touching_lines_and_adjacent_insertion_are_kept() {
        let base = "line 1\nline 2\nline 3\n";
        let theirs = "LINE 1\nline 2\nline 3\n";
        let mine = "line 1\nLINE 2\nline 3\n";
        assert_eq!(
            merge_text(base, theirs, mine, "\n").as_deref(),
            Some("LINE 1\nLINE 2\nline 3\n")
        );

        let ins = "line 1\ninserted\nline 2\nline 3\n";
        assert_eq!(
            merge_text(base, ins, mine, "\n").as_deref(),
            Some("line 1\ninserted\nLINE 2\nline 3\n")
        );
        assert_eq!(
            merge_text(base, mine, ins, "\n").as_deref(),
            Some("line 1\ninserted\nLINE 2\nline 3\n")
        );
    }

    #[test]
    fn several_interleaved_stretches_merge_cleanly() {
        let base = "a\nb\nc\nd\ne\nf\ng\n";
        let theirs = "A\nb\nc\nD\ne\nf\nG\n";
        let mine = "a\nB\nc\nd\nE\nf\ng\n";
        assert_eq!(
            merge_text(base, theirs, mine, "\n").as_deref(),
            Some("A\nB\nc\nD\nE\nf\nG\n")
        );
    }

    #[test]
    fn deleted_stretch_changed_by_other_side_is_a_conflict() {
        let base = "keep\ndel 1\ndel 2\nend\n";
        let deleted = "keep\nend\n";
        let changed = "keep\ndel 1\nDEL 2\nend\n";
        assert_eq!(merge_text(base, deleted, changed, "\n"), None);
        assert_eq!(merge_text(base, changed, deleted, "\n"), None);
    }

    #[test]
    fn moved_lines_merge_when_disjoint_and_conflict_when_overlapping() {
        let base = "head\nA\nB\nC\ntail\n";
        let moved = "head\nB\nC\nA\ntail\n";
        let disjoint = "HEAD\nA\nB\nC\ntail\n";
        assert_eq!(
            merge_text(base, moved, disjoint, "\n").as_deref(),
            Some("HEAD\nB\nC\nA\ntail\n")
        );
        let overlapping = "head\nA_edit\nB\nC\ntail\n";
        assert_eq!(merge_text(base, moved, overlapping, "\n"), None);
    }

    #[test]
    fn repeated_lines_added_or_deleted_are_not_lost_or_doubled() {
        let base = "- [ ] x\n\n- [ ] x\n\nfooter\n";
        let added = "- [ ] x\n\n- [ ] x\n- [ ] x\n\nfooter\n";
        let footer_edit = "- [ ] x\n\n- [ ] x\n\nFOOTER\n";
        let merged_add = merge_text(base, added, footer_edit, "\n").unwrap();
        assert_eq!(merged_add.matches("- [ ] x").count(), 3);
        assert!(merged_add.contains("FOOTER"));

        let deleted = "- [ ] x\n\nfooter\n";
        let merged_del = merge_text(base, deleted, footer_edit, "\n").unwrap();
        assert_eq!(merged_del.matches("- [ ] x").count(), 1);
        assert!(merged_del.contains("FOOTER"));
    }

    #[test]
    fn diff_distance_cap_falls_back_to_single_stretch_without_losing_disjoint_edit() {
        let mut lines: Vec<String> = (0..2600).map(|i| format!("line {i}")).collect();
        let base = format!("{}\n", lines.join("\n"));

        let mut theirs_lines = lines.clone();
        for item in theirs_lines.iter_mut().take(2500) {
            *item = format!("{item}_t");
        }
        let theirs = format!("{}\n", theirs_lines.join("\n"));

        lines[2599] = "line 2599_m".to_string();
        let mine = format!("{}\n", lines.join("\n"));

        let merged = merge_text(&base, &theirs, &mine, "\n").unwrap();
        assert!(merged.contains("line 0_t"));
        assert!(merged.contains("line 2499_t"));
        assert!(merged.contains("line 2599_m"));
    }

    #[test]
    fn blank_lines_and_repeated_lines_keep_exact_count() {
        let base = "\n\n\n\ntext\ntext\n- [ ] x\ntext\n- [ ] x\n\n\n\ntext\ntext\ntext\ntext\n";
        let theirs = "\ni1_1\np1_2\n\n\ntext\ntext\n- [ ] x\ntext\n- [ ] x\n\n\n\ntext\ni1_12\np1_13\ntext\ntext\ntext\n";
        let mine = "\n\n\n\np2_4\ntext\ntext\ni2_5\n- [ ] x\nw2_7\n- [ ] x\ni2_8\n\n\n\ntext\ntext\ntext\np2_15\ntext\n";
        let exp = "\ni1_1\np1_2\n\n\np2_4\ntext\ntext\ni2_5\n- [ ] x\nw2_7\n- [ ] x\ni2_8\n\n\n\ntext\ni1_12\np1_13\ntext\ntext\np2_15\ntext\n";
        assert_eq!(merge_text(base, theirs, mine, "\n").as_deref(), Some(exp));
    }

    #[test]
    fn property_separate_marked_lines_and_unchanged_side() {
        let mut rng_state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u64 = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };

        let pool = ["- [ ] x", "", "text", "- note"];
        for case in 0..300 {
            let n = 6 + (next_u64() as usize % 14);
            let repeated = case % 2 == 1;
            let base_lines: Vec<String> = (0..n)
                .map(|i| {
                    if repeated {
                        pool[next_u64() as usize % pool.len()].to_string()
                    } else {
                        format!("base_{case}_{i}")
                    }
                })
                .collect();

            let mut theirs_lines = Vec::new();
            let mut mine_lines = Vec::new();
            let mut expected_marks = Vec::new();
            let mut i = 0;
            while i < n {
                let l = &base_lines[i];
                match next_u64() % 7 {
                    0 => {
                        let m = format!("T_REP_{i}");
                        theirs_lines.push(m.clone());
                        mine_lines.push(l.clone());
                        expected_marks.push(m);
                        i += 1;
                        if i < n {
                            theirs_lines.push(base_lines[i].clone());
                            mine_lines.push(base_lines[i].clone());
                            i += 1;
                        }
                    }
                    1 => {
                        let m = format!("M_INS_{i}");
                        theirs_lines.push(l.clone());
                        mine_lines.push(l.clone());
                        mine_lines.push(m.clone());
                        expected_marks.push(m);
                        i += 1;
                        if i < n {
                            theirs_lines.push(base_lines[i].clone());
                            mine_lines.push(base_lines[i].clone());
                            i += 1;
                        }
                    }
                    2 => {
                        mine_lines.push(l.clone());
                        i += 1;
                        if i < n {
                            theirs_lines.push(base_lines[i].clone());
                            mine_lines.push(base_lines[i].clone());
                            i += 1;
                        }
                    }
                    3 => {
                        theirs_lines.push(l.clone());
                        i += 1;
                        if i < n {
                            theirs_lines.push(base_lines[i].clone());
                            mine_lines.push(base_lines[i].clone());
                            i += 1;
                        }
                    }
                    _ => {
                        theirs_lines.push(l.clone());
                        mine_lines.push(l.clone());
                        i += 1;
                    }
                }
            }
            let eol = if case % 3 == 0 { "\r\n" } else { "\n" };
            let theirs = format!("{}{eol}", theirs_lines.join(eol));
            let mine = format!("{}{eol}", mine_lines.join(eol));
            let base_eol = format!("{}{eol}", base_lines.join(eol));

            assert_eq!(
                merge_text(&base_eol, &theirs, &base_eol, eol).as_deref(),
                Some(theirs.as_str())
            );
            assert_eq!(
                merge_text(&base_eol, &base_eol, &mine, eol).as_deref(),
                Some(mine.as_str())
            );

            if !repeated {
                let merged = merge_text(&base_eol, &theirs, &mine, eol).unwrap();
                let mut last_pos = 0;
                for mark in &expected_marks {
                    assert_eq!(
                        merged
                            .lines()
                            .filter(|l| l.trim_end_matches('\r') == mark)
                            .count(),
                        1,
                        "mark {mark} in {merged}"
                    );
                    let pos = merged.find(mark).unwrap();
                    assert!(pos >= last_pos, "out of order for {mark}");
                    last_pos = pos + mark.len();
                }
            }
        }
    }

    #[test]
    fn one_megabyte_text_merges_quickly() {
        let mut lines: Vec<String> = (0..35_000)
            .map(|i| format!("line {i:05} padding text for size"))
            .collect();
        let base = format!("{}\n", lines.join("\n"));
        assert!(base.len() >= 1_000_000);

        let mut theirs_lines = lines.clone();
        theirs_lines[100] = "theirs_100".into();
        theirs_lines[25_000] = "theirs_25000".into();
        let theirs = format!("{}\n", theirs_lines.join("\n"));

        lines[15_000] = "mine_15000".into();
        let mine = format!("{}\n", lines.join("\n"));

        let start = std::time::Instant::now();
        let merged = merge_text(&base, &theirs, &mine, "\n").unwrap();
        let elapsed = start.elapsed();
        assert!(merged.contains("theirs_100"));
        assert!(merged.contains("mine_15000"));
        assert!(merged.contains("theirs_25000"));
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "took {elapsed:?}"
        );
    }

    #[test]
    fn simultaneous_deletion_of_repeated_text_line_keeps_two_of_three() {
        let base = "a\nsep1\nx\nx\nx\nsep2\nb\n";
        let theirs = "A\nsep1\nx\nx\nsep2\nb\n";
        let mine = "a\nsep1\nx\nx\nsep2\nB\n";
        let expected = "A\nsep1\nx\nx\nsep2\nB\n";
        assert_eq!(
            merge_text(base, theirs, mine, "\n").as_deref(),
            Some(expected)
        );
        assert_eq!(
            merge_text(base, mine, theirs, "\n").as_deref(),
            Some(expected)
        );

        let base_edges = "a\nx\nx\nx\nb\n";
        let theirs_edges = "TOP\na\nx\nx\nb\n";
        let mine_edges = "a\nx\nx\nb\nBOT\n";
        let expected_edges = "TOP\na\nx\nx\nb\nBOT\n";
        assert_eq!(
            merge_text(base_edges, theirs_edges, mine_edges, "\n").as_deref(),
            Some(expected_edges)
        );
        assert_eq!(
            merge_text(base_edges, mine_edges, theirs_edges, "\n").as_deref(),
            Some(expected_edges)
        );

        let base_adj = "a\nsep\nx\nx\nx\nb\n";
        let theirs_adj = "A\nsep\nx\nx\nb\n";
        let mine_adj = "a\nsep\nx\nx\nB\n";
        assert_eq!(merge_text(base_adj, theirs_adj, mine_adj, "\n"), None);
        assert_eq!(merge_text(base_adj, mine_adj, theirs_adj, "\n"), None);
    }

    #[test]
    fn simultaneous_deletion_of_repeated_blank_line_keeps_two_of_three() {
        let base = "a\nsep1\n\n\n\nsep2\nb\n";
        let theirs = "A\nsep1\n\n\nsep2\nb\n";
        let mine = "a\nsep1\n\n\nsep2\nB\n";
        let expected = "A\nsep1\n\n\nsep2\nB\n";
        assert_eq!(
            merge_text(base, theirs, mine, "\n").as_deref(),
            Some(expected)
        );
        assert_eq!(
            merge_text(base, mine, theirs, "\n").as_deref(),
            Some(expected)
        );

        let base_edges = "a\n\n\n\nb\n";
        let theirs_edges = "TOP\na\n\n\nb\n";
        let mine_edges = "a\n\n\nb\nBOT\n";
        let expected_edges = "TOP\na\n\n\nb\nBOT\n";
        assert_eq!(
            merge_text(base_edges, theirs_edges, mine_edges, "\n").as_deref(),
            Some(expected_edges)
        );
        assert_eq!(
            merge_text(base_edges, mine_edges, theirs_edges, "\n").as_deref(),
            Some(expected_edges)
        );
    }

    #[test]
    fn simultaneous_insertion_of_repeated_line_keeps_one_added_line() {
        let base = "a\nsep1\nx\nx\nsep2\nb\n";
        let theirs = "A\nsep1\nx\nx\nx\nsep2\nb\n";
        let mine = "a\nsep1\nx\nx\nx\nsep2\nB\n";
        let expected = "A\nsep1\nx\nx\nx\nsep2\nB\n";
        assert_eq!(
            merge_text(base, theirs, mine, "\n").as_deref(),
            Some(expected)
        );
        assert_eq!(
            merge_text(base, mine, theirs, "\n").as_deref(),
            Some(expected)
        );

        let base_blank = "a\nsep1\n\n\nsep2\nb\n";
        let theirs_blank = "A\nsep1\n\n\n\nsep2\nb\n";
        let mine_blank = "a\nsep1\n\n\n\nsep2\nB\n";
        let expected_blank = "A\nsep1\n\n\n\nsep2\nB\n";
        assert_eq!(
            merge_text(base_blank, theirs_blank, mine_blank, "\n").as_deref(),
            Some(expected_blank)
        );
        assert_eq!(
            merge_text(base_blank, mine_blank, theirs_blank, "\n").as_deref(),
            Some(expected_blank)
        );
    }
}
