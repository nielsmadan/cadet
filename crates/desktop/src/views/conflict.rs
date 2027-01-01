use std::collections::BTreeSet;
use std::ops::Range;

use crate::views::field_display_name;
use cadet_core::{ProjectConfig, Task, merge::TaskField};
use gpui::{
    AnyElement, ClipboardItem, FontWeight, HighlightStyle, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledText, WeakEntity, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, v_flex};

use crate::theme::CadetPalette;
use crate::views::a11y::{
    FocusRevealCtx, accessible_button, accessible_button_with_focus, accessible_heading,
    accessible_label_node, live_alert, live_status,
};
use crate::views::glyphs::svg_icon;
use crate::window::CadetWindow;

const STACK_BREAKPOINT_PX: f32 = 600.0;
const MAX_LCS_CELLS: usize = 250_000;
const MAX_INLINE_HUNK_PAIRS: usize = 64;
const MAX_INLINE_TOTAL_CELLS: usize = 250_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldContent {
    Text(String),
    Empty,
    Deleted,
}

impl FieldContent {
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.is_empty() {
            Self::Empty
        } else {
            Self::Text(text)
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            Self::Empty | Self::Deleted => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparisonField {
    pub label: String,
    pub mine: FieldContent,
    pub other: Option<FieldContent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtherVersion {
    Available,
    Loading(String),
    Missing(String),
    Error(String),
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonSide {
    Mine,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub text: String,
    pub changed: bool,
    pub highlights: Vec<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherSource {
    Disk,
    Server,
}

impl OtherSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Disk => "On disk",
            Self::Server => "Server",
        }
    }

    const fn copy_label(self) -> &'static str {
        match self {
            Self::Disk => "Copy on disk",
            Self::Server => "Copy server",
        }
    }

    const fn copy_aria(self) -> &'static str {
        match self {
            Self::Disk => "Copy version on disk",
            Self::Server => "Copy server version",
        }
    }

    const fn copy_notice(self) -> &'static str {
        match self {
            Self::Disk => "Copied version on disk",
            Self::Server => "Copied server version",
        }
    }
}

pub struct ConflictComparisonProps<'a> {
    pub scope: String,
    pub heading_level: usize,
    pub mine_label: &'static str,
    pub other_source: OtherSource,
    pub fields: Vec<ComparisonField>,
    pub other_version: OtherVersion,
    pub available_width: f32,
    pub max_body_height: f32,
    pub focus_reveal: Option<&'a FocusRevealCtx>,
    pub palette: &'a CadetPalette,
    pub weak: WeakEntity<CadetWindow>,
}

pub fn task_field_label(field: &TaskField, config: Option<&ProjectConfig>) -> String {
    match field {
        TaskField::Title => "Title".into(),
        TaskField::Description => "Description".into(),
        TaskField::State => "State".into(),
        TaskField::Priority => "Priority".into(),
        TaskField::Due => "Due date".into(),
        TaskField::Tags => "Tags".into(),
        TaskField::Prerequisites => "Prerequisites".into(),
        TaskField::Parent => "Parent".into(),
        TaskField::Custom(name) => field_display_name(config, name).to_string(),
    }
}

pub fn task_field_content(task: &Task, field: &TaskField) -> FieldContent {
    match field {
        TaskField::Title => FieldContent::from_text(task.title.clone()),
        TaskField::Description => FieldContent::from_text(task.body.clone()),
        TaskField::State => FieldContent::from_text(task.state.clone()),
        TaskField::Priority => FieldContent::from_text(task.priority.to_string()),
        TaskField::Due => task
            .due
            .clone()
            .map_or(FieldContent::Empty, FieldContent::from_text),
        TaskField::Tags => FieldContent::from_text(task.tags.join(", ")),
        TaskField::Prerequisites => FieldContent::from_text(task.depends_on.join(", ")),
        TaskField::Parent => task.parent.as_ref().map_or(FieldContent::Empty, |uid| {
            FieldContent::from_text(uid.as_str())
        }),
        TaskField::Custom(name) => task.fields.get(name).map_or(FieldContent::Empty, |value| {
            FieldContent::from_text(cadet_app::render_field_value(value))
        }),
    }
}

pub fn ordered_task_fields(fields: &BTreeSet<TaskField>) -> Vec<TaskField> {
    let mut ordered = Vec::with_capacity(fields.len());
    for fixed in [
        TaskField::Title,
        TaskField::Description,
        TaskField::State,
        TaskField::Priority,
        TaskField::Due,
        TaskField::Tags,
        TaskField::Prerequisites,
        TaskField::Parent,
    ] {
        if fields.contains(&fixed) {
            ordered.push(fixed);
        }
    }
    for field in fields {
        if matches!(field, TaskField::Custom(_)) {
            ordered.push(field.clone());
        }
    }
    ordered
}

fn content_for(field: &ComparisonField, side: ComparisonSide) -> Option<&FieldContent> {
    match side {
        ComparisonSide::Mine => Some(&field.mine),
        ComparisonSide::Other => field.other.as_ref(),
    }
}

pub fn version_copy_text(fields: &[ComparisonField], side: ComparisonSide) -> Option<String> {
    if fields.len() == 1 {
        return content_for(&fields[0], side)
            .and_then(FieldContent::as_text)
            .map(str::to_owned);
    }
    let blocks: Vec<String> = fields
        .iter()
        .filter_map(|field| {
            let text = content_for(field, side)?.as_text()?;
            if text.contains('\n') {
                Some(format!("{}:\n{text}", field.label))
            } else {
                Some(format!("{}: {text}", field.label))
            }
        })
        .collect();
    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join("\n\n"))
    }
}

pub fn diff_field_texts(mine: &str, other: &str) -> (Vec<DiffLine>, Vec<DiffLine>) {
    if mine == other {
        let lines = split_display_lines(mine)
            .into_iter()
            .map(|line| DiffLine {
                text: line.to_owned(),
                changed: false,
                highlights: Vec::new(),
            })
            .collect::<Vec<_>>();
        return (lines.clone(), lines);
    }
    if !mine.contains('\n') && !other.contains('\n') {
        let a = mine.strip_suffix('\r').unwrap_or(mine);
        let b = other.strip_suffix('\r').unwrap_or(other);
        let mut remaining_inline_cells = MAX_INLINE_TOTAL_CELLS;
        let (ha, hb) = diff_inline_tokens(a, b, &mut remaining_inline_cells);
        return (
            vec![DiffLine {
                text: a.to_owned(),
                changed: true,
                highlights: ha,
            }],
            vec![DiffLine {
                text: b.to_owned(),
                changed: true,
                highlights: hb,
            }],
        );
    }

    let mine_lines = split_display_lines(mine);
    let other_lines = split_display_lines(other);
    let (ops, line_fallback, _) = diff_slices(&mine_lines, &other_lines, MAX_LCS_CELLS);

    let mut mine_out = Vec::with_capacity(mine_lines.len());
    let mut other_out = Vec::with_capacity(other_lines.len());
    let mut mine_hunk: Vec<usize> = Vec::new();
    let mut other_hunk: Vec<usize> = Vec::new();
    let mut remaining_inline_cells = MAX_INLINE_TOTAL_CELLS;

    let flush_hunk = |mine_hunk: &mut Vec<usize>,
                      other_hunk: &mut Vec<usize>,
                      mine_out: &mut Vec<DiffLine>,
                      other_out: &mut Vec<DiffLine>,
                      remaining_inline_cells: &mut usize| {
        let paired = mine_hunk.len().min(other_hunk.len());
        let run_inline =
            !line_fallback && paired <= MAX_INLINE_HUNK_PAIRS && *remaining_inline_cells > 0;
        if run_inline {
            for idx in 0..paired {
                let a = mine_lines[mine_hunk[idx]];
                let b = other_lines[other_hunk[idx]];
                let (ha, hb) = if *remaining_inline_cells > 0 {
                    diff_inline_tokens(a, b, remaining_inline_cells)
                } else {
                    (Vec::new(), Vec::new())
                };
                mine_out.push(DiffLine {
                    text: a.to_owned(),
                    changed: true,
                    highlights: ha,
                });
                other_out.push(DiffLine {
                    text: b.to_owned(),
                    changed: true,
                    highlights: hb,
                });
            }
            for &ai in &mine_hunk[paired..] {
                mine_out.push(DiffLine {
                    text: mine_lines[ai].to_owned(),
                    changed: true,
                    highlights: Vec::new(),
                });
            }
            for &bi in &other_hunk[paired..] {
                other_out.push(DiffLine {
                    text: other_lines[bi].to_owned(),
                    changed: true,
                    highlights: Vec::new(),
                });
            }
        } else {
            for &ai in mine_hunk.iter() {
                mine_out.push(DiffLine {
                    text: mine_lines[ai].to_owned(),
                    changed: true,
                    highlights: Vec::new(),
                });
            }
            for &bi in other_hunk.iter() {
                other_out.push(DiffLine {
                    text: other_lines[bi].to_owned(),
                    changed: true,
                    highlights: Vec::new(),
                });
            }
        }
        mine_hunk.clear();
        other_hunk.clear();
    };

    for op in ops {
        match op {
            DiffOp::Equal(ai, bi) => {
                flush_hunk(
                    &mut mine_hunk,
                    &mut other_hunk,
                    &mut mine_out,
                    &mut other_out,
                    &mut remaining_inline_cells,
                );
                mine_out.push(DiffLine {
                    text: mine_lines[ai].to_owned(),
                    changed: false,
                    highlights: Vec::new(),
                });
                other_out.push(DiffLine {
                    text: other_lines[bi].to_owned(),
                    changed: false,
                    highlights: Vec::new(),
                });
            }
            DiffOp::LeftOnly(ai) => mine_hunk.push(ai),
            DiffOp::RightOnly(bi) => other_hunk.push(bi),
        }
    }
    flush_hunk(
        &mut mine_hunk,
        &mut other_hunk,
        &mut mine_out,
        &mut other_out,
        &mut remaining_inline_cells,
    );

    (mine_out, other_out)
}

fn all_changed_lines(text: &str) -> Vec<DiffLine> {
    let lines = split_display_lines(text);
    let single = lines.len() == 1;
    lines
        .into_iter()
        .map(|line| DiffLine {
            text: line.to_owned(),
            changed: true,
            highlights: if single && !line.is_empty() {
                std::iter::once(0..line.len()).collect()
            } else {
                Vec::new()
            },
        })
        .collect()
}

fn plain_lines(text: &str) -> Vec<DiffLine> {
    split_display_lines(text)
        .into_iter()
        .map(|line| DiffLine {
            text: line.to_owned(),
            changed: false,
            highlights: Vec::new(),
        })
        .collect()
}

fn split_display_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    LeftOnly(usize),
    RightOnly(usize),
}

fn diff_slices<T: Eq>(left: &[T], right: &[T], max_cells: usize) -> (Vec<DiffOp>, bool, usize) {
    let common_prefix = left
        .iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let left_rem = left.len() - common_prefix;
    let right_rem = right.len() - common_prefix;
    let common_suffix = left[common_prefix..]
        .iter()
        .rev()
        .zip(right[common_prefix..].iter().rev())
        .take(left_rem.min(right_rem))
        .take_while(|(a, b)| a == b)
        .count();

    let left_mid_end = left.len() - common_suffix;
    let right_mid_end = right.len() - common_suffix;
    let left_mid = &left[common_prefix..left_mid_end];
    let right_mid = &right[common_prefix..right_mid_end];

    let mut ops = Vec::with_capacity(left.len().max(right.len()));
    let mut fallback = false;
    let mut cells_used = 0;
    for idx in 0..common_prefix {
        ops.push(DiffOp::Equal(idx, idx));
    }

    if left_mid.is_empty() {
        for idx in common_prefix..right_mid_end {
            ops.push(DiffOp::RightOnly(idx));
        }
    } else if right_mid.is_empty() {
        for idx in common_prefix..left_mid_end {
            ops.push(DiffOp::LeftOnly(idx));
        }
    } else if left_mid.len().saturating_mul(right_mid.len()) > max_cells {
        fallback = true;
        for idx in common_prefix..left_mid_end {
            ops.push(DiffOp::LeftOnly(idx));
        }
        for idx in common_prefix..right_mid_end {
            ops.push(DiffOp::RightOnly(idx));
        }
    } else {
        let rows = left_mid.len();
        let cols = right_mid.len();
        cells_used = rows.saturating_mul(cols);
        let stride = cols + 1;
        let mut dp = vec![0u32; (rows + 1) * stride];
        for i in (0..rows).rev() {
            for j in (0..cols).rev() {
                dp[i * stride + j] = if left_mid[i] == right_mid[j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < rows && j < cols {
            if left_mid[i] == right_mid[j] {
                ops.push(DiffOp::Equal(common_prefix + i, common_prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                ops.push(DiffOp::LeftOnly(common_prefix + i));
                i += 1;
            } else {
                ops.push(DiffOp::RightOnly(common_prefix + j));
                j += 1;
            }
        }
        while i < rows {
            ops.push(DiffOp::LeftOnly(common_prefix + i));
            i += 1;
        }
        while j < cols {
            ops.push(DiffOp::RightOnly(common_prefix + j));
            j += 1;
        }
    }

    for offset in 0..common_suffix {
        ops.push(DiffOp::Equal(left_mid_end + offset, right_mid_end + offset));
    }

    (ops, fallback, cells_used)
}

fn diff_inline_tokens(
    left: &str,
    right: &str,
    remaining_cells: &mut usize,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if left == right {
        return (Vec::new(), Vec::new());
    }
    let left_tokens = tokenize_with_ranges(left);
    let right_tokens = tokenize_with_ranges(right);
    let left_slices: Vec<&str> = left_tokens.iter().map(|(text, _)| *text).collect();
    let right_slices: Vec<&str> = right_tokens.iter().map(|(text, _)| *text).collect();

    let (ops, fallback, cells_used) = diff_slices(&left_slices, &right_slices, *remaining_cells);
    if fallback {
        *remaining_cells = 0;
        return (Vec::new(), Vec::new());
    }
    *remaining_cells = remaining_cells.saturating_sub(cells_used);
    let mut left_ranges = Vec::new();
    let mut right_ranges = Vec::new();
    for op in ops {
        match op {
            DiffOp::Equal(_, _) => {}
            DiffOp::LeftOnly(idx) => left_ranges.push(left_tokens[idx].1.clone()),
            DiffOp::RightOnly(idx) => right_ranges.push(right_tokens[idx].1.clone()),
        }
    }
    (coalesce_ranges(left_ranges), coalesce_ranges(right_ranges))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    Space,
    Punct,
}

fn char_token_kind(ch: char) -> TokenKind {
    if ch.is_alphanumeric() || ch == '_' {
        TokenKind::Word
    } else if ch.is_whitespace() {
        TokenKind::Space
    } else {
        TokenKind::Punct
    }
}

fn tokenize_with_ranges(text: &str) -> Vec<(&str, Range<usize>)> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        let kind = char_token_kind(ch);
        let mut end = start + ch.len_utf8();
        if kind != TokenKind::Punct {
            while let Some(&(next_idx, next_ch)) = chars.peek() {
                if char_token_kind(next_ch) == kind {
                    end = next_idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
        }
        tokens.push((&text[start..end], start..end));
    }
    tokens
}

fn coalesce_ranges(ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.start >= range.end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && last.end >= range.start
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

pub fn render_comparison(props: ConflictComparisonProps<'_>) -> AnyElement {
    let ConflictComparisonProps {
        scope,
        heading_level,
        mine_label,
        other_source,
        fields,
        other_version,
        available_width,
        max_body_height,
        focus_reveal,
        palette,
        weak,
    } = props;

    let other_label = other_source.label();
    let two_sided = !matches!(other_version, OtherVersion::NotApplicable);
    let stacked = two_sided && available_width < STACK_BREAKPOINT_PX;
    let mine_copy = version_copy_text(&fields, ComparisonSide::Mine);
    let other_copy = matches!(other_version, OtherVersion::Available)
        .then(|| version_copy_text(&fields, ComparisonSide::Other))
        .flatten();

    let copy_mine_btn = copy_button(
        format!("{scope}-copy-mine"),
        "Copy yours",
        "Copy your version",
        "Copied your version",
        mine_copy,
        focus_reveal,
        palette,
        weak.clone(),
    );
    let copy_other_btn = copy_button(
        format!("{scope}-copy-other"),
        other_source.copy_label(),
        other_source.copy_aria(),
        other_source.copy_notice(),
        other_copy,
        focus_reveal,
        palette,
        weak,
    );

    let header = if !two_sided {
        h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .bg(palette.surface_elevated)
            .border_b_1()
            .border_color(palette.border_subtle)
            .child(side_heading(
                format!("{scope}-heading-mine"),
                heading_level,
                mine_label,
                palette.accent,
                palette,
            ))
            .child(copy_mine_btn)
            .into_any_element()
    } else if stacked {
        h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .bg(palette.surface_elevated)
            .border_b_1()
            .border_color(palette.border_subtle)
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .child(side_heading(
                        format!("{scope}-heading-mine"),
                        heading_level,
                        mine_label,
                        palette.accent,
                        palette,
                    ))
                    .child(side_heading(
                        format!("{scope}-heading-other"),
                        heading_level,
                        other_label,
                        palette.warning,
                        palette,
                    )),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(copy_mine_btn)
                    .child(copy_other_btn),
            )
            .into_any_element()
    } else {
        h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .bg(palette.surface_elevated)
            .border_b_1()
            .border_color(palette.border_subtle)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(6.))
                    .child(side_heading(
                        format!("{scope}-heading-mine"),
                        heading_level,
                        mine_label,
                        palette.accent,
                        palette,
                    ))
                    .child(copy_mine_btn),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(6.))
                    .border_l_1()
                    .border_color(palette.border_subtle)
                    .child(side_heading(
                        format!("{scope}-heading-other"),
                        heading_level,
                        other_label,
                        palette.warning,
                        palette,
                    ))
                    .child(copy_other_btn),
            )
            .into_any_element()
    };

    let state_selector = match &other_version {
        OtherVersion::Available => format!("{scope}-other-available"),
        OtherVersion::Loading(_) => format!("{scope}-other-loading"),
        OtherVersion::Missing(_) => format!("{scope}-other-missing"),
        OtherVersion::Error(_) => format!("{scope}-other-error"),
        OtherVersion::NotApplicable => format!("{scope}-single"),
    };

    let body = match other_version {
        OtherVersion::Available => {
            render_available_body(&scope, &fields, mine_label, other_label, stacked, palette)
        }
        OtherVersion::Loading(message) | OtherVersion::Missing(message) => {
            render_unavailable_other_body(
                &scope,
                &fields,
                mine_label,
                other_label,
                &message,
                false,
                stacked,
                palette,
            )
        }
        OtherVersion::Error(message) => render_unavailable_other_body(
            &scope,
            &fields,
            mine_label,
            other_label,
            &message,
            true,
            stacked,
            palette,
        ),
        OtherVersion::NotApplicable => render_single_body(&scope, &fields, mine_label, palette),
    };

    let comparison_id = format!("{scope}-comparison");
    let scroll_id = format!("{scope}-diff-scroll");
    v_flex()
        .id(comparison_id.clone())
        .debug_selector(move || comparison_id)
        .role(Role::Region)
        .aria_label("Version comparison")
        .w_full()
        .min_w_0()
        .rounded(px(6.))
        .border_1()
        .border_color(palette.border)
        .bg(palette.surface)
        .overflow_hidden()
        .child(header)
        .child(
            v_flex()
                .id(scroll_id.clone())
                .debug_selector(move || scroll_id)
                .w_full()
                .min_w_0()
                .max_h(px(max_body_height))
                .overflow_y_scroll()
                .child(
                    div()
                        .debug_selector(move || state_selector)
                        .w_full()
                        .min_w_0()
                        .child(body),
                ),
        )
        .into_any_element()
}

fn side_heading(
    id: String,
    heading_level: usize,
    label: &'static str,
    dot_color: Hsla,
    palette: &CadetPalette,
) -> AnyElement {
    h_flex()
        .items_center()
        .gap(px(5.))
        .child(div().size(px(7.)).rounded(px(4.)).bg(dot_color))
        .child(
            accessible_heading(id, heading_level, label)
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_primary),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn copy_button(
    id: String,
    label: &'static str,
    aria_label: &'static str,
    notice: &'static str,
    text: Option<String>,
    focus_reveal: Option<&FocusRevealCtx>,
    palette: &CadetPalette,
    weak: WeakEntity<CadetWindow>,
) -> AnyElement {
    let enabled = text.is_some();
    let pool_key = id.clone();
    let palette = *palette;
    let build = move |focus: Option<&gpui::FocusHandle>| {
        let selector = id.clone();
        let hover = palette.surface_hover;
        let base = h_flex().id(id);
        let btn = if let Some(focus) = focus {
            accessible_button_with_focus(
                base,
                focus,
                aria_label,
                enabled,
                &palette,
                move |_, cx| {
                    if let Some(payload) = text.as_ref() {
                        cx.write_to_clipboard(ClipboardItem::new_string(payload.clone()));
                        let _ = weak.update(cx, |view, cx| view.show_notice(notice, false, cx));
                    }
                },
            )
        } else {
            accessible_button(base, aria_label, enabled, &palette, move |_, cx| {
                if let Some(payload) = text.as_ref() {
                    cx.write_to_clipboard(ClipboardItem::new_string(payload.clone()));
                    let _ = weak.update(cx, |view, cx| view.show_notice(notice, false, cx));
                }
            })
        };
        btn.debug_selector(move || selector)
            .flex_shrink_0()
            .h(px(22.))
            .px(px(7.))
            .gap(px(4.))
            .items_center()
            .rounded(px(5.))
            .border_1()
            .border_color(palette.border)
            .bg(palette.surface)
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_primary)
            .when(enabled, |el| el.hover(move |s| s.bg(hover)))
            .when(!enabled, |el| el.opacity(0.45))
            .child(svg_icon("icons/copy.svg", 11., palette.text_muted))
            .child(label)
            .into_any_element()
    };
    if let Some(reveal) = focus_reveal {
        reveal.control(pool_key, move |focus| build(Some(focus)))
    } else {
        build(None)
    }
}

fn cell_aria_label(side: &str, field: &str, content: &FieldContent) -> String {
    let summary = match content {
        FieldContent::Empty => "Empty",
        FieldContent::Deleted => "Delete task",
        FieldContent::Text(text) => text.as_str(),
    };
    format!("{side}, {field}: {summary}")
}

fn render_available_body(
    scope: &str,
    fields: &[ComparisonField],
    mine_label: &'static str,
    other_label: &'static str,
    stacked: bool,
    palette: &CadetPalette,
) -> AnyElement {
    if fields.is_empty() {
        return accessible_label_node(
            format!("{scope}-same-text"),
            "Both versions have the same text.",
        )
        .px(px(10.))
        .py(px(8.))
        .text_size(px(12.))
        .text_color(palette.text_muted)
        .into_any_element();
    }

    v_flex()
        .w_full()
        .min_w_0()
        .children(fields.iter().enumerate().map(|(index, field)| {
            let other = field.other.as_ref().unwrap_or(&FieldContent::Empty);
            let (mine_cell, other_cell) = match (&field.mine, other) {
                (FieldContent::Text(mine_text), FieldContent::Text(other_text)) => {
                    let (mine_lines, other_lines) = diff_field_texts(mine_text, other_text);
                    (
                        render_diff_lines(&mine_lines, palette.accent, palette),
                        render_diff_lines(&other_lines, palette.warning, palette),
                    )
                }
                (FieldContent::Text(mine_text), FieldContent::Empty | FieldContent::Deleted) => (
                    render_diff_lines(&all_changed_lines(mine_text), palette.accent, palette),
                    render_special_content(other, palette),
                ),
                (FieldContent::Empty | FieldContent::Deleted, FieldContent::Text(other_text)) => (
                    render_special_content(&field.mine, palette),
                    render_diff_lines(&all_changed_lines(other_text), palette.warning, palette),
                ),
                _ => (
                    render_special_content(&field.mine, palette),
                    render_special_content(other, palette),
                ),
            };
            let mine_aria = cell_aria_label(mine_label, &field.label, &field.mine);
            let other_aria = cell_aria_label(other_label, &field.label, other);
            let mine_cell_id = format!("{scope}-field-{index}-mine");
            let other_cell_id = format!("{scope}-field-{index}-other");

            let pair = if stacked {
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(
                        v_flex()
                            .id(mine_cell_id)
                            .role(Role::Label)
                            .aria_value(mine_aria)
                            .w_full()
                            .min_w_0()
                            .gap(px(3.))
                            .px(px(10.))
                            .py(px(6.))
                            .child(mini_side_tag(mine_label, palette.accent, palette))
                            .child(mine_cell),
                    )
                    .child(
                        v_flex()
                            .id(other_cell_id)
                            .role(Role::Label)
                            .aria_value(other_aria)
                            .w_full()
                            .min_w_0()
                            .gap(px(3.))
                            .px(px(10.))
                            .py(px(6.))
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .child(mini_side_tag(other_label, palette.warning, palette))
                            .child(other_cell),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .child(
                        div()
                            .id(mine_cell_id)
                            .role(Role::Label)
                            .aria_value(mine_aria)
                            .flex_1()
                            .min_w_0()
                            .px(px(10.))
                            .py(px(6.))
                            .child(mine_cell),
                    )
                    .child(
                        div()
                            .id(other_cell_id)
                            .role(Role::Label)
                            .aria_value(other_aria)
                            .flex_1()
                            .min_w_0()
                            .px(px(10.))
                            .py(px(6.))
                            .border_l_1()
                            .border_color(palette.border_subtle)
                            .child(other_cell),
                    )
                    .into_any_element()
            };

            v_flex()
                .w_full()
                .min_w_0()
                .when(index > 0, |row| {
                    row.border_t_1().border_color(palette.border_subtle)
                })
                .child(field_label_bar(
                    format!("{scope}-field-{index}-label"),
                    &field.label,
                    palette,
                ))
                .child(pair)
        }))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_unavailable_other_body(
    scope: &str,
    fields: &[ComparisonField],
    mine_label: &'static str,
    other_label: &'static str,
    message: &str,
    is_error: bool,
    stacked: bool,
    palette: &CadetPalette,
) -> AnyElement {
    let mine_section = v_flex()
        .w_full()
        .min_w_0()
        .children(fields.iter().enumerate().map(|(index, field)| {
            let mine_aria = cell_aria_label(mine_label, &field.label, &field.mine);
            v_flex()
                .w_full()
                .min_w_0()
                .when(index > 0, |row| {
                    row.border_t_1().border_color(palette.border_subtle)
                })
                .child(field_label_bar(
                    format!("{scope}-field-{index}-label"),
                    &field.label,
                    palette,
                ))
                .child(
                    div()
                        .id(format!("{scope}-field-{index}-mine"))
                        .role(Role::Label)
                        .aria_value(mine_aria)
                        .px(px(10.))
                        .py(px(6.))
                        .child(render_plain_content(&field.mine, palette)),
                )
        }))
        .when(fields.is_empty(), |col| {
            col.child(
                accessible_label_node(format!("{scope}-no-local-edits"), "No local edits to show.")
                    .px(px(10.))
                    .py(px(8.))
                    .text_size(px(12.))
                    .text_color(palette.text_muted),
            )
        });

    let status_color = if is_error {
        palette.warning
    } else {
        palette.text_muted
    };
    let other_status_id = format!("{scope}-other-status");
    let other_section = if is_error {
        live_alert(other_status_id, message.to_owned())
    } else {
        live_status(other_status_id, message.to_owned())
    }
    .px(px(10.))
    .py(px(8.))
    .text_size(px(12.))
    .whitespace_normal()
    .text_color(status_color);

    if stacked {
        v_flex()
            .w_full()
            .min_w_0()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(div().px(px(10.)).pt(px(6.)).child(mini_side_tag(
                        mine_label,
                        palette.accent,
                        palette,
                    )))
                    .child(mine_section),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .child(div().px(px(10.)).pt(px(6.)).child(mini_side_tag(
                        other_label,
                        palette.warning,
                        palette,
                    )))
                    .child(other_section),
            )
            .into_any_element()
    } else {
        h_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .child(div().flex_1().min_w_0().child(mine_section))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .border_l_1()
                    .border_color(palette.border_subtle)
                    .child(other_section),
            )
            .into_any_element()
    }
}

fn render_single_body(
    scope: &str,
    fields: &[ComparisonField],
    mine_label: &'static str,
    palette: &CadetPalette,
) -> AnyElement {
    if fields.is_empty() {
        return accessible_label_node(format!("{scope}-no-saved-text"), "No saved text.")
            .px(px(10.))
            .py(px(8.))
            .text_size(px(12.))
            .text_color(palette.text_muted)
            .into_any_element();
    }
    v_flex()
        .w_full()
        .min_w_0()
        .children(fields.iter().enumerate().map(|(index, field)| {
            let mine_aria = cell_aria_label(mine_label, &field.label, &field.mine);
            v_flex()
                .w_full()
                .min_w_0()
                .when(index > 0, |row| {
                    row.border_t_1().border_color(palette.border_subtle)
                })
                .child(field_label_bar(
                    format!("{scope}-field-{index}-label"),
                    &field.label,
                    palette,
                ))
                .child(
                    div()
                        .id(format!("{scope}-field-{index}-mine"))
                        .role(Role::Label)
                        .aria_value(mine_aria)
                        .px(px(10.))
                        .py(px(6.))
                        .child(render_plain_content(&field.mine, palette)),
                )
        }))
        .into_any_element()
}

fn field_label_bar(id: String, label: &str, palette: &CadetPalette) -> AnyElement {
    accessible_label_node(id, label.to_owned())
        .w_full()
        .px(px(10.))
        .py(px(3.))
        .bg(palette.surface_elevated.alpha(0.6))
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text_muted)
        .into_any_element()
}

fn mini_side_tag(label: &'static str, dot_color: Hsla, palette: &CadetPalette) -> AnyElement {
    h_flex()
        .items_center()
        .gap(px(4.))
        .child(div().size(px(6.)).rounded(px(3.)).bg(dot_color))
        .child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_muted)
                .child(label),
        )
        .into_any_element()
}

fn render_plain_content(content: &FieldContent, palette: &CadetPalette) -> AnyElement {
    match content {
        FieldContent::Text(text) => render_diff_lines(&plain_lines(text), palette.accent, palette),
        FieldContent::Empty | FieldContent::Deleted => render_special_content(content, palette),
    }
}

fn render_special_content(content: &FieldContent, palette: &CadetPalette) -> AnyElement {
    let label = match content {
        FieldContent::Empty => "Empty",
        FieldContent::Deleted => "Delete task",
        FieldContent::Text(_) => "",
    };
    div()
        .text_size(px(12.))
        .italic()
        .text_color(palette.text_muted)
        .child(label)
        .into_any_element()
}

fn render_diff_lines(lines: &[DiffLine], tint: Hsla, palette: &CadetPalette) -> AnyElement {
    let line_bg = tint.alpha(if palette.is_dark { 0.14 } else { 0.09 });
    let token_bg = tint.alpha(if palette.is_dark { 0.36 } else { 0.24 });
    let border_tint = tint.alpha(0.75);
    let highlight_style = HighlightStyle {
        background_color: Some(token_bg),
        font_weight: Some(FontWeight::SEMIBOLD),
        color: Some(palette.text_primary),
        ..Default::default()
    };

    v_flex()
        .w_full()
        .min_w_0()
        .gap(px(1.))
        .children(lines.iter().map(|line| {
            let text_el: AnyElement = if line.text.is_empty() {
                div().min_h(px(16.)).child(" ").into_any_element()
            } else if line.highlights.is_empty() {
                div()
                    .whitespace_normal()
                    .child(line.text.clone())
                    .into_any_element()
            } else {
                let spans: Vec<(Range<usize>, HighlightStyle)> = line
                    .highlights
                    .iter()
                    .cloned()
                    .map(|range| (range, highlight_style))
                    .collect();
                div()
                    .whitespace_normal()
                    .child(
                        StyledText::new(SharedString::from(line.text.clone()))
                            .with_highlights(spans),
                    )
                    .into_any_element()
            };

            div()
                .w_full()
                .min_w_0()
                .min_h(px(17.))
                .px(px(5.))
                .py(px(1.))
                .rounded(px(3.))
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(palette.text_primary)
                .when(line.changed, |row| {
                    row.bg(line_bg).border_l(px(2.)).border_color(border_tint)
                })
                .child(text_el)
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_diff_highlights_changed_tokens_and_preserves_utf8_boundaries() {
        let (mine, other) = diff_field_texts(
            "Ship café v2 release notes",
            "Ship café v3 release checklist",
        );
        assert_eq!(mine.len(), 1);
        assert_eq!(other.len(), 1);
        assert!(mine[0].changed);
        assert!(other[0].changed);

        let mine_slices: Vec<&str> = mine[0]
            .highlights
            .iter()
            .map(|range| &mine[0].text[range.clone()])
            .collect();
        let other_slices: Vec<&str> = other[0]
            .highlights
            .iter()
            .map(|range| &other[0].text[range.clone()])
            .collect();
        assert_eq!(mine_slices, vec!["v2", "notes"]);
        assert_eq!(other_slices, vec!["v3", "checklist"]);
    }

    #[test]
    fn multiline_diff_keeps_unchanged_lines_and_highlights_modified_inline_tokens() {
        let (mine, other) = diff_field_texts(
            "Keep line 1\nEdit alpha here\nMine extra line\nKeep tail",
            "Keep line 1\nEdit beta here\nKeep tail",
        );
        assert_eq!(mine.len(), 4);
        assert_eq!(other.len(), 3);
        assert!(!mine[0].changed);
        assert!(!other[0].changed);
        assert!(mine[1].changed);
        assert!(other[1].changed);
        let mine_word = &mine[1].text[mine[1].highlights[0].clone()];
        let other_word = &other[1].text[other[1].highlights[0].clone()];
        assert_eq!(mine_word, "alpha");
        assert_eq!(other_word, "beta");
        assert!(mine[2].changed);
        assert_eq!(mine[2].text, "Mine extra line");
        assert!(!mine[3].changed);
        assert!(!other[2].changed);
    }

    #[test]
    fn copy_text_preserves_verbatim_single_field_and_skips_empty_placeholders() {
        let raw = "  Line one\n\n\tIndented line two  \n";
        let single = vec![ComparisonField {
            label: "Description".into(),
            mine: FieldContent::from_text(raw),
            other: Some(FieldContent::Empty),
        }];
        assert_eq!(
            version_copy_text(&single, ComparisonSide::Mine).as_deref(),
            Some(raw)
        );
        assert_eq!(version_copy_text(&single, ComparisonSide::Other), None);

        let multi = vec![
            ComparisonField {
                label: "Title".into(),
                mine: FieldContent::from_text("My title"),
                other: Some(FieldContent::from_text("Their title")),
            },
            ComparisonField {
                label: "Description".into(),
                mine: FieldContent::Empty,
                other: Some(FieldContent::from_text("First line\nSecond line")),
            },
        ];
        assert_eq!(
            version_copy_text(&multi, ComparisonSide::Mine).as_deref(),
            Some("Title: My title")
        );
        assert_eq!(
            version_copy_text(&multi, ComparisonSide::Other).as_deref(),
            Some("Title: Their title\n\nDescription:\nFirst line\nSecond line")
        );
    }

    #[test]
    fn deleted_side_has_no_copy_text() {
        let fields = vec![ComparisonField {
            label: "Title".into(),
            mine: FieldContent::Deleted,
            other: Some(FieldContent::from_text("Updated on server")),
        }];
        assert_eq!(version_copy_text(&fields, ComparisonSide::Mine), None);
        assert_eq!(
            version_copy_text(&fields, ComparisonSide::Other).as_deref(),
            Some("Updated on server")
        );
    }

    #[test]
    fn large_diff_falls_back_within_bounds_without_panicking() {
        let padding = "alpha beta gamma delta epsilon zeta ".repeat(20);
        let left = (0..600)
            .map(|i| format!("left line {i} {padding}"))
            .collect::<Vec<_>>()
            .join("\n");
        let right = (0..600)
            .map(|i| format!("right line {i} {padding}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (mine, other) = diff_field_texts(&left, &right);
        assert_eq!(mine.len(), 600);
        assert_eq!(other.len(), 600);
        assert!(
            mine.iter()
                .all(|line| line.changed && line.highlights.is_empty())
        );
        assert!(
            other
                .iter()
                .all(|line| line.changed && line.highlights.is_empty())
        );
    }

    #[test]
    fn cell_aria_label_preserves_full_differing_suffix_beyond_500_chars() {
        let prefix = "Shared context line for long conflict comparison.\n".repeat(12);
        assert!(prefix.len() > 500);
        let mine = format!("{prefix}Final differing line alpha");
        let other = format!("{prefix}Final differing line beta");
        let (mine_lines, other_lines) = diff_field_texts(&mine, &other);
        assert!(!mine_lines.last().unwrap().highlights.is_empty());
        assert!(!other_lines.last().unwrap().highlights.is_empty());

        let mine_aria = cell_aria_label("Yours", "Description", &FieldContent::from_text(&mine));
        let other_aria =
            cell_aria_label("On disk", "Description", &FieldContent::from_text(&other));
        assert_eq!(mine_aria, format!("Yours, Description: {mine}"));
        assert_eq!(other_aria, format!("On disk, Description: {other}"));
        assert!(mine_aria.ends_with("Final differing line alpha"));
        assert!(other_aria.ends_with("Final differing line beta"));
    }
}
