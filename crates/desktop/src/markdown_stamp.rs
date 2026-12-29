use crate::watcher::probe_task_file;
use cadet_core::TaskPathFilter;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryFacts {
    Present {
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
        len: u64,
        mtime: Option<SystemTime>,
        #[cfg(unix)]
        ctime: i64,
        #[cfg(unix)]
        ctime_nsec: i64,
        dataless: bool,
    },
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownStamp {
    has_symlinks: bool,
    config: Option<EntryFacts>,
    filter: TaskPathFilter,
    unreadable_dirs: BTreeSet<PathBuf>,
    files: HashMap<PathBuf, EntryFacts>,
}

impl MarkdownStamp {
    pub fn read(root: &Path) -> Self {
        Self::read_with_filter(root, TaskPathFilter::default())
    }

    pub(crate) fn read_config_facts(root: &Path) -> Option<EntryFacts> {
        read_optional_entry_facts(&root.join("project.toml"), false)
    }

    pub fn read_with_filter(root: &Path, filter: TaskPathFilter) -> Self {
        let config = Self::read_config_facts(root);
        let mut unreadable_dirs = BTreeSet::new();
        let mut files = HashMap::new();
        let mut has_symlinks = false;

        let Ok(real_root) = std::fs::canonicalize(root) else {
            unreadable_dirs.insert(PathBuf::new());
            return Self {
                has_symlinks,
                config,
                filter,
                unreadable_dirs,
                files,
            };
        };

        let unfiltered = filter.is_unfiltered();
        let in_root_file_allowed = |real: &Path| {
            unfiltered
                || relative_slash(&real_root, real).is_none_or(|real_rel| filter.matches(&real_rel))
        };
        let in_root_dir_allowed = |real: &Path| {
            unfiltered
                || relative_slash(&real_root, real)
                    .is_none_or(|real_rel| real_rel.is_empty() || filter.may_descend_dir(&real_rel))
        };

        let mut seen_real = HashSet::new();
        let mut links: BTreeSet<(PathBuf, PathBuf)> = BTreeSet::new();
        let mut stack: Vec<(PathBuf, PathBuf, PathBuf, bool)> =
            vec![(root.to_path_buf(), PathBuf::new(), real_root.clone(), false)];

        loop {
            while let Some((dir, rel_dir, real_dir, via_symlink)) = stack.pop() {
                if !seen_real.insert(real_dir.clone()) {
                    continue;
                }
                let entries = match std::fs::read_dir(&dir) {
                    Ok(it) => it,
                    Err(_) => {
                        unreadable_dirs.insert(rel_dir);
                        continue;
                    }
                };
                let mut raw_entries = Vec::new();
                let mut icloud_targets: HashSet<OsString> = HashSet::new();
                for entry in entries {
                    let Ok(entry) = entry else {
                        unreadable_dirs.insert(rel_dir.clone());
                        continue;
                    };
                    let name = entry.file_name();
                    if let Some(target) = icloud_sidecar_target(&name) {
                        icloud_targets.insert(target);
                        continue;
                    }
                    if is_ignored_name(&name) {
                        continue;
                    }
                    raw_entries.push((name, entry));
                }
                for (name, entry) in raw_entries {
                    let path = entry.path();
                    let rel_path = join_rel(&rel_dir, &name);
                    let Ok(ft) = entry.file_type() else {
                        if is_markdown_name(&name) {
                            if filter_matches(&filter, &rel_path) {
                                files.insert(rel_path, EntryFacts::Unreadable);
                            }
                        } else if filter_may_descend(&filter, &rel_path) {
                            unreadable_dirs.insert(rel_path);
                        }
                        continue;
                    };
                    if ft.is_symlink() {
                        if filter_matches(&filter, &rel_path)
                            || filter_may_descend(&filter, &rel_path)
                        {
                            has_symlinks = true;
                            links.insert((rel_path, path));
                        }
                    } else if ft.is_dir() {
                        let real_sub = real_dir.join(&name);
                        if filter_may_descend(&filter, &rel_path)
                            && (!via_symlink || in_root_dir_allowed(&real_sub))
                        {
                            stack.push((path, rel_path, real_sub, via_symlink));
                        }
                    } else if ft.is_file()
                        && is_markdown_name(&name)
                        && filter_matches(&filter, &rel_path)
                    {
                        let real_file = real_dir.join(&name);
                        if (!via_symlink || in_root_file_allowed(&real_file))
                            && seen_real.insert(real_file)
                        {
                            let sidecar = icloud_targets.contains(&name);
                            files.insert(rel_path, read_entry_facts(&path, sidecar));
                        }
                    }
                }
            }

            let Some((rel_path, link)) = links.pop_first() else {
                break;
            };
            let target = std::fs::canonicalize(&link)
                .and_then(|real| std::fs::metadata(&real).map(|meta| (real, meta)));
            match target {
                Ok((real, meta)) if meta.is_dir() => {
                    if filter_may_descend(&filter, &rel_path) && in_root_dir_allowed(&real) {
                        stack.push((link, rel_path, real, true));
                    }
                }
                Ok((real, meta)) => {
                    if meta.is_file()
                        && is_markdown_path(&link)
                        && filter_matches(&filter, &rel_path)
                        && in_root_file_allowed(&real)
                        && seen_real.insert(real)
                    {
                        let sidecar = has_icloud_sidecar(&link);
                        files.insert(rel_path, facts_from_metadata(&meta, sidecar));
                    }
                }
                Err(_) if is_markdown_path(&link) && filter_matches(&filter, &rel_path) => {
                    files.insert(rel_path, EntryFacts::Unreadable);
                }
                Err(_) if link.is_dir() && filter_may_descend(&filter, &rel_path) => {
                    unreadable_dirs.insert(rel_path);
                }
                Err(_) => {}
            }
        }

        Self {
            has_symlinks,
            config,
            filter,
            unreadable_dirs,
            files,
        }
    }

    pub(crate) fn with_config_facts(mut self, config: Option<EntryFacts>) -> Self {
        self.config = config;
        self
    }

    pub(crate) fn with_config_from(mut self, earlier: &Self) -> Self {
        self.config = earlier.config;
        self
    }

    pub fn scan_if_changed(root: &Path, prev: Option<&Self>) -> Option<Self> {
        let Some(prev) = prev else {
            return Some(Self::read(root));
        };
        if !prev.has_symlinks && prev.unreadable_dirs.is_empty() && fast_path_unchanged(root, prev)
        {
            return None;
        }
        let current = Self::read_with_filter(root, prev.filter.clone());
        (&current != prev).then_some(current)
    }

    pub fn has_relevant_change(
        &self,
        root: &Path,
        prev: Option<&Self>,
        known_rel_paths: &HashSet<PathBuf>,
        dirty_on_any_change: bool,
    ) -> bool {
        let Some(prev) = prev else {
            return true;
        };
        if self == prev {
            return false;
        }
        if self.config != prev.config
            || self.filter != prev.filter
            || self.unreadable_dirs != prev.unreadable_dirs
        {
            return true;
        }
        if dirty_on_any_change {
            return self.files != prev.files;
        }
        for path in prev.files.keys() {
            if !self.files.contains_key(path) && known_rel_paths.contains(path) {
                return true;
            }
        }
        for (path, facts) in &self.files {
            if prev.files.get(path) == Some(facts) {
                continue;
            }
            if known_rel_paths.contains(path) {
                return true;
            }
            match facts {
                EntryFacts::Unreadable => return true,
                EntryFacts::Present { dataless: true, .. } => continue,
                EntryFacts::Present {
                    dataless: false, ..
                } => {
                    if probe_task_file(&root.join(path)) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

// Skips building a new stamp map for unchanged regular trees; falls back on diffs, symlinks, or I/O errors.
fn fast_path_unchanged(root: &Path, prev: &MarkdownStamp) -> bool {
    if read_optional_entry_facts(&root.join("project.toml"), false) != prev.config {
        return false;
    }
    let mut matched = 0usize;
    let mut full_buf = root.to_path_buf();
    let mut rel_buf = PathBuf::new();
    let ok = fast_walk_dir(&mut full_buf, &mut rel_buf, prev, &mut matched);
    ok && matched == prev.files.len()
}

fn fast_walk_dir(
    full_buf: &mut PathBuf,
    rel_buf: &mut PathBuf,
    prev: &MarkdownStamp,
    matched: &mut usize,
) -> bool {
    let Ok(entries) = std::fs::read_dir(&*full_buf) else {
        return false;
    };
    let unfiltered = prev.filter.is_unfiltered();
    let mut subdirs: Vec<OsString> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        if icloud_sidecar_target(&name).is_some() {
            return false;
        }
        if is_ignored_name(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            return false;
        };
        if ft.is_symlink() {
            if unfiltered {
                return false;
            }
            rel_buf.push(&name);
            let relevant =
                filter_matches(&prev.filter, rel_buf) || filter_may_descend(&prev.filter, rel_buf);
            rel_buf.pop();
            if relevant {
                return false;
            }
            continue;
        }
        if ft.is_dir() {
            if unfiltered {
                subdirs.push(name);
            } else {
                rel_buf.push(&name);
                let descend = filter_may_descend(&prev.filter, rel_buf);
                rel_buf.pop();
                if descend {
                    subdirs.push(name);
                }
            }
            continue;
        }
        if !ft.is_file() || !is_markdown_name(&name) {
            continue;
        }
        rel_buf.push(&name);
        if !unfiltered && !filter_matches(&prev.filter, rel_buf) {
            rel_buf.pop();
            continue;
        }
        full_buf.push(&name);
        let facts = read_entry_facts(full_buf, false);
        let is_match = prev.files.get(rel_buf.as_path()) == Some(&facts);
        rel_buf.pop();
        full_buf.pop();
        if !is_match {
            return false;
        }
        *matched += 1;
    }
    for sub in subdirs {
        full_buf.push(&sub);
        rel_buf.push(&sub);
        let ok = fast_walk_dir(full_buf, rel_buf, prev, matched);
        rel_buf.pop();
        full_buf.pop();
        if !ok {
            return false;
        }
    }
    true
}

fn path_to_slash(path: &Path) -> Cow<'_, str> {
    let s = path.to_string_lossy();
    if cfg!(windows) && s.contains('\\') {
        Cow::Owned(s.replace('\\', "/"))
    } else {
        s
    }
}

fn relative_slash(base: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    Some(path_to_slash(rel).into_owned())
}

fn filter_matches(filter: &TaskPathFilter, rel: &Path) -> bool {
    filter.is_unfiltered() || filter.matches(&path_to_slash(rel))
}

fn filter_may_descend(filter: &TaskPathFilter, rel: &Path) -> bool {
    filter.is_unfiltered() || filter.may_descend_dir(&path_to_slash(rel))
}

fn join_rel(rel_dir: &Path, name: &OsStr) -> PathBuf {
    if rel_dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        rel_dir.join(name)
    }
}

fn is_ignored_name(name: &OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

fn is_markdown_name(name: &OsStr) -> bool {
    Path::new(name).extension().is_some_and(|ext| ext == "md")
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "md")
}

#[cfg(target_os = "macos")]
fn icloud_sidecar_target(name: &OsStr) -> Option<OsString> {
    let s = name.to_str()?;
    let inner = s.strip_prefix('.')?.strip_suffix(".icloud")?;
    (!inner.is_empty()).then(|| OsString::from(inner))
}

#[cfg(not(target_os = "macos"))]
fn icloud_sidecar_target(_name: &OsStr) -> Option<OsString> {
    None
}

#[cfg(target_os = "macos")]
fn has_icloud_sidecar(path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    dir.join(format!(".{}.icloud", name.to_string_lossy()))
        .exists()
}

#[cfg(not(target_os = "macos"))]
fn has_icloud_sidecar(_path: &Path) -> bool {
    false
}

fn read_optional_entry_facts(path: &Path, sidecar: bool) -> Option<EntryFacts> {
    match std::fs::metadata(path) {
        Ok(meta) => Some(facts_from_metadata(&meta, sidecar)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(EntryFacts::Unreadable),
    }
}

fn read_entry_facts(path: &Path, sidecar: bool) -> EntryFacts {
    match std::fs::metadata(path) {
        Ok(meta) => facts_from_metadata(&meta, sidecar),
        Err(_) => EntryFacts::Unreadable,
    }
}

fn facts_from_metadata(meta: &Metadata, sidecar: bool) -> EntryFacts {
    #[cfg(unix)]
    let (dev, ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(target_os = "macos")]
    let dataless = {
        use std::os::macos::fs::MetadataExt;
        const SF_DATALESS: u32 = 0x4000_0000;
        sidecar || (meta.st_flags() & SF_DATALESS != 0)
    };
    #[cfg(not(target_os = "macos"))]
    let dataless = sidecar;

    EntryFacts::Present {
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        len: meta.len(),
        mtime: meta.modified().ok(),
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        ctime_nsec,
        dataless,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_task(path: &Path, title: &str) {
        std::fs::write(
            path,
            format!("---\nstate: todo\ntitle: \"{title}\"\n---\nBody\n"),
        )
        .unwrap();
    }

    #[test]
    fn idle_fast_path_returns_none_and_detects_edit_create_delete_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("project.toml"), "[project]\nid = \"p\"\n").unwrap();
        let task_a = root.join("task-a.md");
        write_task(&task_a, "Alpha");
        let known = HashSet::from([PathBuf::from("task-a.md")]);

        let s0 = MarkdownStamp::read(root);
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s0)), None);

        write_task(&task_a, "Alpha updated");
        let s1 = MarkdownStamp::scan_if_changed(root, Some(&s0)).expect("edit must change stamp");
        assert!(s1.has_relevant_change(root, Some(&s0), &known, false));
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s1)), None);

        std::fs::create_dir_all(root.join("sub")).unwrap();
        let task_b = root.join("sub/task-b.md");
        write_task(&task_b, "Beta");
        let s2 = MarkdownStamp::scan_if_changed(root, Some(&s1)).expect("create must change stamp");
        assert!(s2.has_relevant_change(root, Some(&s1), &known, false));

        let known_ab = HashSet::from([PathBuf::from("task-a.md"), PathBuf::from("sub/task-b.md")]);

        let renamed = root.join("renamed.md");
        std::fs::rename(&task_b, &renamed).unwrap();
        let s3 = MarkdownStamp::scan_if_changed(root, Some(&s2)).expect("rename must change stamp");
        assert!(s3.has_relevant_change(root, Some(&s2), &known_ab, false));

        let moved_non_md = root.join("task-a.txt");
        std::fs::rename(&task_a, &moved_non_md).unwrap();
        let s4 = MarkdownStamp::scan_if_changed(root, Some(&s3))
            .expect("rename to non-md must change stamp");
        assert!(s4.has_relevant_change(root, Some(&s3), &known_ab, false));

        let known_renamed = HashSet::from([PathBuf::from("renamed.md")]);
        std::fs::remove_file(&renamed).unwrap();
        let s5 = MarkdownStamp::scan_if_changed(root, Some(&s4)).expect("delete must change stamp");
        assert!(s5.has_relevant_change(root, Some(&s4), &known_renamed, false));
    }

    #[cfg(unix)]
    #[test]
    fn detects_same_length_in_place_and_atomic_edits_even_when_mtime_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let task = root.join("task.md");
        let v1 = "---\nstate: todo\ntitle: \"AAAA\"\n---\nBody\n";
        let v2 = "---\nstate: done\ntitle: \"BBBB\"\n---\nBody\n";
        let v3 = "---\nstate: todo\ntitle: \"CCCC\"\n---\nBody\n";
        assert_eq!(v1.len(), v2.len());
        assert_eq!(v2.len(), v3.len());

        std::fs::write(&task, v1).unwrap();
        let fixed_mtime = std::fs::metadata(&task).unwrap().modified().unwrap();
        let known = HashSet::from([PathBuf::from("task.md")]);
        let s0 = MarkdownStamp::read(root);

        std::thread::sleep(std::time::Duration::from_millis(2));
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&task)
                .unwrap();
            std::io::Write::write_all(&mut &file, v2.as_bytes()).unwrap();
            file.set_modified(fixed_mtime).unwrap();
        }
        let s1 = MarkdownStamp::scan_if_changed(root, Some(&s0))
            .expect("same-length in-place edit with preserved mtime must change stamp via ctime");
        assert!(s1.has_relevant_change(root, Some(&s0), &known, false));

        let tmp = root.join(".replace.tmp");
        {
            let file = std::fs::File::create(&tmp).unwrap();
            std::io::Write::write_all(&mut &file, v3.as_bytes()).unwrap();
            file.set_modified(fixed_mtime).unwrap();
        }
        std::fs::rename(&tmp, &task).unwrap();
        let s2 = MarkdownStamp::scan_if_changed(root, Some(&s1))
            .expect("same-length atomic replace with preserved mtime must change stamp");
        assert!(s2.has_relevant_change(root, Some(&s1), &known, false));
    }

    #[test]
    fn ignores_non_task_notes_dotfiles_tmp_and_triggers_when_note_becomes_task_or_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("project.toml"), "[project]\nid = \"p\"\n").unwrap();
        let known = HashSet::new();
        let s0 = MarkdownStamp::read(root);

        std::fs::create_dir_all(root.join(".obsidian")).unwrap();
        std::fs::write(
            root.join(".obsidian/secret.md"),
            "---\nstate: todo\n---\nHidden\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".task.123.md.tmp"),
            "---\nstate: todo\n---\nTmp\n",
        )
        .unwrap();
        std::fs::write(root.join("draft.md.tmp"), "---\nstate: todo\n---\nTmp\n").unwrap();
        std::fs::write(root.join("draft.md.tmp.1"), "---\nstate: todo\n---\nTmp\n").unwrap();
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s0)), None);

        let tmp_named = root.join("notes.tmp.md");
        write_task(&tmp_named, "Tmp named task");
        let s_tmp_file =
            MarkdownStamp::scan_if_changed(root, Some(&s0)).expect("notes.tmp.md must be tracked");
        assert!(s_tmp_file.has_relevant_change(root, Some(&s0), &known, false));

        std::fs::create_dir_all(root.join("folder.tmp")).unwrap();
        write_task(&root.join("folder.tmp/task.md"), "Folder tmp task");
        let s_tmp_dir = MarkdownStamp::scan_if_changed(root, Some(&s_tmp_file))
            .expect("folder.tmp/task.md must be tracked");
        assert!(s_tmp_dir.has_relevant_change(root, Some(&s_tmp_file), &known, false));

        let note = root.join("note.md");
        std::fs::write(&note, "# Just a note\n\nNo frontmatter here.\n").unwrap();
        let s1 = MarkdownStamp::scan_if_changed(root, Some(&s_tmp_dir))
            .expect("note file changes stamp");
        assert!(!s1.has_relevant_change(root, Some(&s_tmp_dir), &known, false));
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s1)), None);

        write_task(&note, "Promoted to task");
        let s2 = MarkdownStamp::scan_if_changed(root, Some(&s1)).expect("note edit changes stamp");
        assert!(s2.has_relevant_change(root, Some(&s1), &known, false));

        std::fs::write(
            root.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"Renamed\"\n",
        )
        .unwrap();
        let s3 =
            MarkdownStamp::scan_if_changed(root, Some(&s2)).expect("project.toml changes stamp");
        assert!(s3.has_relevant_change(root, Some(&s2), &known, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn icloud_sidecar_is_tracked_without_probing_and_materialization_triggers_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let evicted = root.join("evicted.md");
        write_task(&evicted, "Evicted");
        let sidecar = root.join(".evicted.md.icloud");
        std::fs::write(&sidecar, "placeholder").unwrap();

        let s0 = MarkdownStamp::read(root);
        let known = HashSet::new();
        assert_eq!(
            s0.files.get(Path::new("evicted.md")),
            Some(&EntryFacts::Present {
                dev: {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(&evicted).unwrap().dev()
                },
                ino: {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(&evicted).unwrap().ino()
                },
                len: std::fs::metadata(&evicted).unwrap().len(),
                mtime: std::fs::metadata(&evicted).unwrap().modified().ok(),
                ctime: {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(&evicted).unwrap().ctime()
                },
                ctime_nsec: {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(&evicted).unwrap().ctime_nsec()
                },
                dataless: true,
            })
        );
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s0)), None);

        std::fs::remove_file(&sidecar).unwrap();
        let s1 = MarkdownStamp::scan_if_changed(root, Some(&s0))
            .expect("materialization must change stamp");
        assert!(s1.has_relevant_change(root, Some(&s0), &known, false));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycles_and_broken_markdown_symlinks_terminate_and_detect_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&root, root.join("loop")).unwrap();
        let broken = root.join("broken.md");
        std::os::unix::fs::symlink(root.join("missing.md"), &broken).unwrap();

        let s0 = MarkdownStamp::read(&root);
        assert!(s0.has_symlinks);
        assert_eq!(
            s0.files.get(Path::new("broken.md")),
            Some(&EntryFacts::Unreadable)
        );
        assert_eq!(MarkdownStamp::scan_if_changed(&root, Some(&s0)), None);

        write_task(&root.join("missing.md"), "Now present");
        let s1 = MarkdownStamp::scan_if_changed(&root, Some(&s0))
            .expect("resolving broken symlink must change stamp");
        assert!(s1.has_relevant_change(&root, Some(&s0), &HashSet::new(), false));

        let broken2 = root.join("broken2.md");
        std::os::unix::fs::symlink(root.join("still-missing.md"), &broken2).unwrap();
        let s2 = MarkdownStamp::scan_if_changed(&root, Some(&s1))
            .expect("adding broken symlink must change stamp");
        assert!(s2.has_relevant_change(&root, Some(&s1), &HashSet::new(), false));

        std::fs::remove_file(&broken2).unwrap();
        let s3 = MarkdownStamp::scan_if_changed(&root, Some(&s2))
            .expect("removing broken symlink must change stamp");
        assert!(s3.has_relevant_change(&root, Some(&s2), &HashSet::new(), true));
    }

    #[test]
    fn missing_root_does_not_loop_and_recovers_when_created() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        let s0 = MarkdownStamp::read(&missing);
        assert_eq!(MarkdownStamp::scan_if_changed(&missing, Some(&s0)), None);

        std::fs::create_dir_all(&missing).unwrap();
        let s1 = MarkdownStamp::scan_if_changed(&missing, Some(&s0))
            .expect("creating root must change stamp");
        assert!(s1.has_relevant_change(&missing, Some(&s0), &HashSet::new(), false));
    }

    #[cfg(unix)]
    #[test]
    fn filtered_stamp_handles_excluded_and_included_symlinks_to_same_external_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let external = outside.join("shared.md");
        write_task(&external, "External shared task");

        let exclude_a = TaskPathFilter::compile(&[], &["a.md".into()]).unwrap();
        std::os::unix::fs::symlink(&external, root.join("a.md")).unwrap();
        let s0 = MarkdownStamp::read_with_filter(&root, exclude_a.clone());
        assert!(s0.files.is_empty());
        assert_eq!(MarkdownStamp::scan_if_changed(&root, Some(&s0)), None);

        std::os::unix::fs::symlink(&external, root.join("b.md")).unwrap();
        let s1 = MarkdownStamp::scan_if_changed(&root, Some(&s0)).expect(
            "adding included symlink b.md to same target as excluded a.md must change stamp",
        );
        assert!(s1.files.contains_key(Path::new("b.md")));
        assert!(!s1.files.contains_key(Path::new("a.md")));
        assert!(s1.has_relevant_change(&root, Some(&s0), &HashSet::new(), false));
        assert_eq!(MarkdownStamp::scan_if_changed(&root, Some(&s1)), None);

        let known_b = HashSet::from([PathBuf::from("b.md")]);
        std::fs::remove_file(root.join("b.md")).unwrap();
        let s2 = MarkdownStamp::scan_if_changed(&root, Some(&s1))
            .expect("removing included symlink b.md while excluded a.md stays must change stamp");
        assert!(s2.files.is_empty());
        assert!(s2.has_relevant_change(&root, Some(&s1), &known_b, false));

        std::fs::remove_file(root.join("a.md")).unwrap();
        let exclude_b = TaskPathFilter::compile(&[], &["b.md".into()]).unwrap();
        std::os::unix::fs::symlink(&external, root.join("a.md")).unwrap();
        let r0 = MarkdownStamp::read_with_filter(&root, exclude_b);
        assert!(r0.files.contains_key(Path::new("a.md")));

        std::os::unix::fs::symlink(&external, root.join("b.md")).unwrap();
        assert_eq!(
            MarkdownStamp::scan_if_changed(&root, Some(&r0)),
            None,
            "adding excluded symlink b.md while included a.md exists must not change stamp"
        );

        let known_a = HashSet::from([PathBuf::from("a.md")]);
        std::fs::remove_file(root.join("a.md")).unwrap();
        let r1 = MarkdownStamp::scan_if_changed(&root, Some(&r0))
            .expect("removing included symlink a.md while excluded b.md stays must change stamp");
        assert!(r1.files.is_empty());
        assert!(r1.has_relevant_change(&root, Some(&r0), &known_a, false));

        std::fs::remove_file(root.join("b.md")).unwrap();
        std::fs::create_dir_all(root.join("archive")).unwrap();
        let archived = root.join("archive/secret.md");
        write_task(&archived, "Archived internal");
        std::os::unix::fs::symlink(&archived, root.join("link.md")).unwrap();
        let exclude_archive = TaskPathFilter::compile(&[], &["archive/**".into()]).unwrap();
        let i0 = MarkdownStamp::read_with_filter(&root, exclude_archive);
        assert!(
            i0.files.is_empty(),
            "symlink to an excluded in-root file must be filtered out"
        );
    }

    #[test]
    fn filtered_stamp_prunes_excluded_dirs_and_detects_filter_crossing_moves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("archive")).unwrap();
        std::fs::create_dir_all(root.join("tasks")).unwrap();
        let filter =
            TaskPathFilter::compile(&["tasks/**/*.md".into()], &["archive/**".into()]).unwrap();

        let s0 = MarkdownStamp::read_with_filter(root, filter);
        assert!(!s0.has_symlinks);
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s0)), None);

        let archived = root.join("archive/item.md");
        write_task(&archived, "Excluded task");
        assert_eq!(MarkdownStamp::scan_if_changed(root, Some(&s0)), None);

        let included = root.join("tasks/item.md");
        std::fs::rename(&archived, &included).unwrap();
        let s1 = MarkdownStamp::scan_if_changed(root, Some(&s0))
            .expect("moving task into included folder must change stamp");
        assert!(s1.has_relevant_change(root, Some(&s0), &HashSet::new(), false));

        let known = HashSet::from([PathBuf::from("tasks/item.md")]);
        std::fs::rename(&included, &archived).unwrap();
        let s2 = MarkdownStamp::scan_if_changed(root, Some(&s1))
            .expect("moving task out into excluded folder must change stamp");
        assert!(s2.has_relevant_change(root, Some(&s1), &known, false));
    }
}
