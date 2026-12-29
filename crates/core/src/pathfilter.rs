use crate::error::CoreError;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Debug, Default)]
struct CompiledTaskPathFilter {
    include_raw: Vec<String>,
    exclude_raw: Vec<String>,
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    include_dirs: Option<GlobSet>,
    exclude_dirs: Option<GlobSet>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskPathFilter {
    inner: Option<Arc<CompiledTaskPathFilter>>,
}

impl PartialEq for TaskPathFilter {
    fn eq(&self, other: &Self) -> bool {
        fn keys(f: &TaskPathFilter) -> (&[String], &[String]) {
            f.inner
                .as_deref()
                .map(|c| (c.include_raw.as_slice(), c.exclude_raw.as_slice()))
                .unwrap_or((&[], &[]))
        }
        keys(self) == keys(other)
    }
}

impl Eq for TaskPathFilter {}

impl TaskPathFilter {
    pub fn compile(include: &[String], exclude: &[String]) -> Result<Self, CoreError> {
        if include.is_empty() && exclude.is_empty() {
            return Ok(Self::default());
        }
        let include_set = compile_set("tasks.include", include)?;
        let exclude_set = compile_set("tasks.exclude", exclude)?;
        let include_dirs = build_include_dir_set(include)?;
        let exclude_dirs = build_exclude_dir_set(exclude)?;
        Ok(Self {
            inner: Some(Arc::new(CompiledTaskPathFilter {
                include_raw: include.to_vec(),
                exclude_raw: exclude.to_vec(),
                include: include_set,
                exclude: exclude_set,
                include_dirs,
                exclude_dirs,
            })),
        })
    }

    pub fn is_unfiltered(&self) -> bool {
        self.inner.is_none()
    }

    pub fn matches(&self, rel_path: &str) -> bool {
        let Some(inner) = self.inner.as_deref() else {
            return true;
        };
        let rel = normalize_rel_path(rel_path);
        if inner
            .exclude
            .as_ref()
            .is_some_and(|ex| ex.is_match(rel.as_ref()))
        {
            return false;
        }
        inner
            .include
            .as_ref()
            .is_none_or(|inc| inc.is_match(rel.as_ref()))
    }

    pub fn may_descend_dir(&self, rel_dir: &str) -> bool {
        let Some(inner) = self.inner.as_deref() else {
            return true;
        };
        let rel = normalize_rel_path(rel_dir);
        if inner
            .exclude_dirs
            .as_ref()
            .is_some_and(|ex| ex.is_match(rel.as_ref()))
        {
            return false;
        }
        inner
            .include_dirs
            .as_ref()
            .is_none_or(|inc| inc.is_match(rel.as_ref()))
    }
}

fn normalize_rel_path(rel: &str) -> Cow<'_, str> {
    let trimmed = rel.strip_prefix("./").unwrap_or(rel);
    if cfg!(windows) && trimmed.contains('\\') {
        Cow::Owned(trimmed.replace('\\', "/"))
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn build_glob(field: &str, raw: &str) -> Result<Glob, CoreError> {
    if raw.is_empty() {
        return Err(CoreError::ConfigParse(format!(
            "{field} pattern must not be empty"
        )));
    }
    if raw.contains('\\') {
        return Err(CoreError::ConfigParse(format!(
            "{field} pattern `{raw}` must use `/` as the path separator"
        )));
    }
    let has_drive_prefix =
        raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':';
    if raw.starts_with('/') || has_drive_prefix {
        return Err(CoreError::ConfigParse(format!(
            "{field} pattern `{raw}` must be relative to the project folder"
        )));
    }
    if raw.ends_with('/') {
        return Err(CoreError::ConfigParse(format!(
            "{field} pattern `{raw}` must not end with `/` (use `{raw}**` to match files inside a folder)"
        )));
    }
    for segment in raw.split('/') {
        if segment.is_empty() {
            return Err(CoreError::ConfigParse(format!(
                "{field} pattern `{raw}` must not contain empty path segments (`//`)"
            )));
        }
        if segment == "." || segment == ".." {
            return Err(CoreError::ConfigParse(format!(
                "{field} pattern `{raw}` must not contain `.` or `..` path segments"
            )));
        }
    }
    GlobBuilder::new(raw)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map_err(|err| CoreError::ConfigParse(format!("invalid {field} pattern `{raw}`: {err}")))
}

fn compile_set(field: &str, patterns: &[String]) -> Result<Option<GlobSet>, CoreError> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        builder.add(build_glob(field, raw)?);
    }
    builder
        .build()
        .map(Some)
        .map_err(|err| CoreError::ConfigParse(format!("invalid {field} patterns: {err}")))
}

fn add_raw_glob(builder: &mut GlobSetBuilder, pat: &str) -> Result<(), CoreError> {
    let glob = GlobBuilder::new(pat)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map_err(|err| CoreError::ConfigParse(format!("invalid glob `{pat}`: {err}")))?;
    builder.add(glob);
    Ok(())
}

fn build_exclude_dir_set(patterns: &[String]) -> Result<Option<GlobSet>, CoreError> {
    let mut builder = GlobSetBuilder::new();
    let mut any = false;
    for raw in patterns {
        if matches!(raw.as_str(), "**" | "**/*" | "**/*.md") {
            add_raw_glob(&mut builder, "**")?;
            any = true;
            continue;
        }
        let prefix = raw
            .strip_suffix("/**")
            .or_else(|| raw.strip_suffix("/**/*"))
            .or_else(|| raw.strip_suffix("/**/*.md"));
        if let Some(prefix) = prefix
            && !prefix.is_empty()
        {
            add_raw_glob(&mut builder, prefix)?;
            add_raw_glob(&mut builder, &format!("{prefix}/**"))?;
            any = true;
        }
    }
    if !any {
        return Ok(None);
    }
    builder
        .build()
        .map(Some)
        .map_err(|err| CoreError::ConfigParse(format!("invalid tasks.exclude patterns: {err}")))
}

fn build_include_dir_set(patterns: &[String]) -> Result<Option<GlobSet>, CoreError> {
    if patterns.is_empty() || patterns.iter().any(|p| p.contains(['{', '['])) {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        let segments: Vec<&str> = raw.split('/').collect();
        for (idx, seg) in segments.iter().enumerate() {
            if *seg == "**" {
                if idx == 0 {
                    return Ok(None);
                }
                let prefix = segments[..idx].join("/");
                add_raw_glob(&mut builder, &prefix)?;
                add_raw_glob(&mut builder, &format!("{prefix}/**"))?;
                break;
            }
            if idx + 1 < segments.len() {
                add_raw_glob(&mut builder, &segments[..=idx].join("/"))?;
            }
        }
    }
    builder
        .build()
        .map(Some)
        .map_err(|err| CoreError::ConfigParse(format!("invalid tasks.include patterns: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_filter_matches_top_level_and_nested_paths() {
        let filter = TaskPathFilter::compile(&[], &[]).unwrap();
        assert!(filter.is_unfiltered());
        assert!(filter.matches("a.md"));
        assert!(filter.matches("tasks/a.md"));
        assert!(filter.matches("tasks/deep/nested/b.md"));
        assert!(filter.may_descend_dir("tasks"));
        assert!(filter.may_descend_dir("tasks/deep"));
    }

    #[test]
    fn include_globs_distinguish_single_star_from_double_star() {
        let top_only = TaskPathFilter::compile(&["*.md".into()], &[]).unwrap();
        assert!(top_only.matches("a.md"));
        assert!(!top_only.matches("sub/a.md"));
        assert!(!top_only.may_descend_dir("sub"));

        let nested = TaskPathFilter::compile(&["tasks/**/*.md".into()], &[]).unwrap();
        assert!(!nested.matches("a.md"));
        assert!(nested.matches("tasks/a.md"));
        assert!(nested.matches("tasks/sub/b.md"));
        assert!(nested.matches("tasks/a/b/c.md"));
        assert!(!nested.matches("other/a.md"));
        assert!(nested.may_descend_dir("tasks"));
        assert!(nested.may_descend_dir("tasks/sub"));
        assert!(!nested.may_descend_dir("other"));

        let one_level = TaskPathFilter::compile(&["tasks/*.md".into()], &[]).unwrap();
        assert!(one_level.matches("tasks/a.md"));
        assert!(!one_level.matches("tasks/sub/b.md"));
        assert!(one_level.may_descend_dir("tasks"));
        assert!(!one_level.may_descend_dir("tasks/sub"));
        assert!(!one_level.may_descend_dir("other"));
    }

    #[test]
    fn exclusions_win_over_inclusions() {
        let filter = TaskPathFilter::compile(
            &["tasks/**/*.md".into(), "archive/keep.md".into()],
            &["tasks/archive/**".into(), "archive/**".into()],
        )
        .unwrap();
        assert!(filter.matches("tasks/open.md"));
        assert!(filter.matches("tasks/sub/open.md"));
        assert!(!filter.matches("tasks/archive/old.md"));
        assert!(!filter.matches("tasks/archive/2025/old.md"));
        assert!(!filter.matches("archive/keep.md"));
        assert!(!filter.may_descend_dir("archive"));
        assert!(!filter.may_descend_dir("tasks/archive"));
        assert!(filter.may_descend_dir("tasks/active"));
    }

    #[test]
    fn brace_and_character_class_patterns_work() {
        let filter = TaskPathFilter::compile(
            &["{work,home}/**/*.md".into()],
            &["**/draft-[0-9].md".into()],
        )
        .unwrap();
        assert!(filter.matches("work/a.md"));
        assert!(filter.matches("home/sub/b.md"));
        assert!(!filter.matches("other/a.md"));
        assert!(!filter.matches("work/draft-1.md"));
        assert!(filter.matches("work/draft-a.md"));
        assert!(filter.may_descend_dir("work"));
        assert!(filter.may_descend_dir("home"));
    }

    #[test]
    fn directory_pruning_covers_recursive_excludes_leading_wildcards_and_bracket_slashes() {
        let recursive_star = TaskPathFilter::compile(&[], &["archive/**/*".into()]).unwrap();
        assert!(!recursive_star.may_descend_dir("archive"));
        assert!(!recursive_star.may_descend_dir("archive/2025"));
        assert!(recursive_star.may_descend_dir("tasks"));

        let nested_archive = TaskPathFilter::compile(&[], &["**/archive/**".into()]).unwrap();
        assert!(!nested_archive.may_descend_dir("archive"));
        assert!(!nested_archive.may_descend_dir("a/b/archive"));
        assert!(nested_archive.may_descend_dir("a/b/tasks"));

        let leading_any = TaskPathFilter::compile(&["**/tasks/*.md".into()], &[]).unwrap();
        assert!(leading_any.may_descend_dir("a"));
        assert!(leading_any.may_descend_dir("a/tasks"));
        assert!(leading_any.matches("a/tasks/x.md"));
        assert!(!leading_any.matches("a/other/x.md"));

        let bracket_slash = TaskPathFilter::compile(&["tasks/[a/b].md".into()], &[]).unwrap();
        assert!(bracket_slash.matches("tasks/a.md"));
        assert!(bracket_slash.matches("tasks/b.md"));
        assert!(!bracket_slash.matches("tasks/c.md"));
        assert!(bracket_slash.may_descend_dir("tasks"));
    }

    #[test]
    fn rejects_malformed_patterns() {
        for bad in [
            "",
            "/tasks/*.md",
            "C:/tasks/*.md",
            "tasks/",
            "../outside.md",
            "tasks/../a.md",
            "./tasks/*.md",
            "tasks//a.md",
            "tasks\\a.md",
            "tasks/[unclosed.md",
            "tasks/{a,b.md",
            "tasks/[z-a].md",
        ] {
            let err = TaskPathFilter::compile(&[bad.into()], &[]).unwrap_err();
            assert!(
                matches!(err, CoreError::ConfigParse(_)),
                "expected ConfigParse for `{bad}`, got {err:?}"
            );
        }
    }
}
