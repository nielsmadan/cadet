use std::hash::{Hash, Hasher};

use cadet_core::{Priorities, Priority, ProjectConfig, canonical_due_date};
use cadet_registry::BackendKind;
use cadet_sources::StorageKind;
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div, px, rgb,
};
use gpui_component::{Icon, h_flex};

pub fn svg_icon(path: &'static str, size_px: f32, color: Hsla) -> Icon {
    Icon::default()
        .path(path)
        .size(px(size_px))
        .text_color(color)
}

pub fn clickable(
    el: Stateful<Div>,
    enabled: bool,
    hover: Hsla,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    if enabled {
        el.cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(move |_, window, cx| on_click(window, cx))
    } else {
        el.opacity(0.45)
    }
}

use crate::service::TaskRow;
use crate::theme::CadetPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusCategory {
    Initial,
    Active,
    Blocked,
    Terminal,
}

pub fn task_status_category(row: &TaskRow, cfg: Option<&ProjectConfig>) -> StatusCategory {
    if row.is_terminal {
        StatusCategory::Terminal
    } else if !row.waits.is_empty() {
        StatusCategory::Blocked
    } else if cfg.is_some_and(|c| c.workflow.initial == row.summary.state) {
        StatusCategory::Initial
    } else {
        StatusCategory::Active
    }
}

pub fn state_status_category(
    state: &str,
    is_terminal: bool,
    cfg: Option<&ProjectConfig>,
) -> StatusCategory {
    if is_terminal || cfg.is_some_and(|c| c.workflow.terminal.iter().any(|t| t == state)) {
        StatusCategory::Terminal
    } else if cfg.is_some_and(|c| c.workflow.initial == state) {
        StatusCategory::Initial
    } else {
        StatusCategory::Active
    }
}

pub fn status_color(category: StatusCategory, palette: &CadetPalette) -> Hsla {
    match category {
        StatusCategory::Initial => palette.status_initial,
        StatusCategory::Active => palette.status_active,
        StatusCategory::Blocked => palette.status_blocked,
        StatusCategory::Terminal => palette.status_terminal,
    }
}

pub fn status_glyph(category: StatusCategory, palette: &CadetPalette, size_px: f32) -> AnyElement {
    let path = match category {
        StatusCategory::Initial => "icons/circle.svg",
        StatusCategory::Active => "icons/circle-dot.svg",
        StatusCategory::Blocked => "icons/circle-pause.svg",
        StatusCategory::Terminal => "icons/circle-check.svg",
    };
    svg_icon(path, size_px, status_color(category, palette)).into_any_element()
}

pub fn priority_label(priority: &Priority) -> SharedString {
    match priority.as_str() {
        "high" => SharedString::new_static("High"),
        "normal" => SharedString::new_static("Normal"),
        "low" => SharedString::new_static("Low"),
        other => SharedString::from(other.to_string()),
    }
}

fn priority_color_for_rank(rank: i64, palette: &CadetPalette) -> Hsla {
    match rank {
        ..=-2 => palette.priority_urgent,
        -1 => palette.priority_high,
        0 => palette.priority_normal,
        1 => palette.priority_low,
        2.. => palette.text_muted,
    }
}

pub fn priority_color(
    priority: &Priority,
    priorities: &Priorities,
    palette: &CadetPalette,
) -> Hsla {
    priority_color_for_rank(priorities.rank(priority), palette)
}

fn priority_icon_path(rank: i64) -> &'static str {
    match rank {
        ..=-2 => "icons/triangle-alert.svg",
        -1 => "icons/signal-high.svg",
        0 => "icons/signal-medium.svg",
        1 => "icons/signal-low.svg",
        2.. => "icons/chevron-down.svg",
    }
}

pub fn priority_icon(
    priority: &Priority,
    priorities: &Priorities,
    palette: &CadetPalette,
    size_px: f32,
) -> AnyElement {
    let rank = priorities.rank(priority);
    svg_icon(
        priority_icon_path(rank),
        size_px,
        priority_color_for_rank(rank, palette),
    )
    .into_any_element()
}

pub fn priority_list_mark(
    priority: &Priority,
    priorities: &Priorities,
    palette: &CadetPalette,
) -> AnyElement {
    let rank = priorities.rank(priority);
    let color = priority_color_for_rank(rank, palette);
    if (-1..=1).contains(&rank) {
        return svg_icon(priority_icon_path(rank), 13., color).into_any_element();
    }
    h_flex()
        .flex_shrink_0()
        .gap(px(3.))
        .items_center()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(color.alpha(if palette.is_dark { 0.16 } else { 0.12 }))
        .border_1()
        .border_color(color.alpha(0.35))
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(svg_icon(priority_icon_path(rank), 11., color))
        .child(priority_label(priority))
        .into_any_element()
}

pub fn format_due_label(raw: &str, today: jiff::civil::Date) -> String {
    let canonical = canonical_due_date(raw).unwrap_or_else(|_| raw.to_string());
    let Ok(date) = canonical.parse::<jiff::civil::Date>() else {
        return raw.to_string();
    };
    if date == today {
        return "Today".into();
    }
    if today.tomorrow().ok() == Some(date) {
        return "Tomorrow".into();
    }
    if today.yesterday().ok() == Some(date) {
        return "Yesterday".into();
    }
    if date.year() == today.year() {
        let month = match date.month() {
            1 => "Jan",
            2 => "Feb",
            3 => "Mar",
            4 => "Apr",
            5 => "May",
            6 => "Jun",
            7 => "Jul",
            8 => "Aug",
            9 => "Sep",
            10 => "Oct",
            11 => "Nov",
            12 => "Dec",
            _ => return canonical,
        };
        format!("{month} {}", date.day())
    } else {
        canonical
    }
}

pub fn due_color(row: &TaskRow, palette: &CadetPalette) -> Hsla {
    if row.is_terminal {
        palette.text_muted
    } else if row.is_overdue {
        palette.due_overdue
    } else if row.is_due_today {
        palette.due_today
    } else {
        palette.due_upcoming
    }
}

pub fn project_monogram_color(id: &str, is_dark: bool) -> Hsla {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % 6;
    if is_dark {
        match idx {
            0 => rgb(0x6470d8).into(),
            1 => rgb(0x3f9d8f).into(),
            2 => rgb(0xc48b3b).into(),
            3 => rgb(0x8e6ec9).into(),
            4 => rgb(0x4b87c9).into(),
            _ => rgb(0xc4697c).into(),
        }
    } else {
        match idx {
            0 => rgb(0x4f5bd5).into(),
            1 => rgb(0x1f7a6c).into(),
            2 => rgb(0xa36c1c).into(),
            3 => rgb(0x6b4ca8).into(),
            4 => rgb(0x2c64a3).into(),
            _ => rgb(0xa34358).into(),
        }
    }
}

pub fn project_monogram(id: &str, label: &str, is_dark: bool, size_px: f32) -> AnyElement {
    let tint = project_monogram_color(id, is_dark);
    let ch = label
        .chars()
        .find(|c| c.is_ascii_alphanumeric())
        .or_else(|| id.chars().find(|c| c.is_ascii_alphanumeric()))
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('P');
    div()
        .size(px(size_px))
        .flex_shrink_0()
        .rounded(px(4.))
        .bg(tint.alpha(if is_dark { 0.22 } else { 0.14 }))
        .border_1()
        .border_color(tint.alpha(if is_dark { 0.35 } else { 0.28 }))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px((size_px * 0.6).max(9.)))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tint)
        .child(ch.to_string())
        .into_any_element()
}

pub fn project_prefix_pill(id: &str, prefix: &str, palette: &CadetPalette) -> AnyElement {
    let tint = project_monogram_color(id, palette.is_dark);
    let label = prefix.trim();
    let label = if label.is_empty() { id } else { label };
    div()
        .flex_shrink_0()
        .max_w(px(52.))
        .truncate()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(tint.alpha(if palette.is_dark { 0.22 } else { 0.14 }))
        .border_1()
        .border_color(tint.alpha(if palette.is_dark { 0.35 } else { 0.28 }))
        .font_family(palette.mono_font)
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tint)
        .child(label.to_string())
        .into_any_element()
}

pub fn kbd_hint(text: &str, palette: &CadetPalette) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(4.))
        .py(px(1.))
        .rounded(px(3.))
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(palette.border_subtle)
        .font_family(palette.mono_font)
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(palette.text_muted)
        .child(text.to_string())
        .into_any_element()
}

pub fn remote_storage_label(storage: Option<StorageKind>) -> &'static str {
    match storage {
        Some(StorageKind::Markdown) => "Markdown",
        Some(StorageKind::Sqlite) => "SQLite",
        Some(StorageKind::Unknown) | None => "unknown",
    }
}

pub fn backend_pill(backend: BackendKind, palette: &CadetPalette, long: bool) -> AnyElement {
    project_backend_pill(backend, None, palette, long)
}

pub fn project_backend_pill(
    backend: BackendKind,
    remote_storage: Option<StorageKind>,
    palette: &CadetPalette,
    long: bool,
) -> AnyElement {
    let (icon_path, label): (&'static str, SharedString) = match (backend, long) {
        (BackendKind::Markdown, false) => ("icons/file-text.svg", "MD".into()),
        (BackendKind::Markdown, true) => ("icons/file-text.svg", "Markdown".into()),
        (BackendKind::LocalDb, false) => ("icons/database.svg", "DB".into()),
        (BackendKind::LocalDb, true) => ("icons/database.svg", "Local DB".into()),
        (BackendKind::Remote, false) => ("icons/globe.svg", "REM".into()),
        (BackendKind::Remote, true) => (
            "icons/globe.svg",
            format!("Remote · {}", remote_storage_label(remote_storage)).into(),
        ),
    };
    h_flex()
        .flex_shrink_0()
        .gap(px(3.))
        .items_center()
        .px(px(if long { 6. } else { 4. }))
        .py(px(1.))
        .rounded(px(4.))
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(palette.border_subtle)
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(palette.text_muted)
        .child(svg_icon(icon_path, 10., palette.text_muted))
        .child(label)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource as _;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn all_referenced_svg_icons_exist_in_cadet_assets() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);

        let mut icon_paths = BTreeSet::new();
        for file in files {
            let content = std::fs::read_to_string(&file).unwrap();
            let mut rest = content.as_str();
            while let Some(start) = rest.find("\"icons/") {
                let after_quote = &rest[start + 1..];
                if let Some(end) = after_quote.find('"') {
                    let candidate = &after_quote[..end];
                    if candidate.ends_with(".svg") {
                        icon_paths.insert(candidate.to_string());
                    }
                    rest = &after_quote[end + 1..];
                } else {
                    break;
                }
            }
        }

        assert!(
            icon_paths.len() >= 36,
            "expected at least 36 referenced icons, found {}",
            icon_paths.len()
        );

        icon_paths.insert(crate::assets::LOGO_PATH.to_string());

        let mut missing = Vec::new();
        for path in &icon_paths {
            match crate::assets::CadetAssets.load(path) {
                Ok(Some(bytes)) if !bytes.is_empty() => {}
                Ok(_) => missing.push(format!("{path}: empty")),
                Err(err) => missing.push(format!("{path}: {err}")),
            }
        }
        assert!(
            missing.is_empty(),
            "icons missing from CadetAssets: {missing:?}"
        );
    }
}
