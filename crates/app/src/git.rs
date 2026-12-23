use cadet_core::TaskUid;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git is not installed or not on PATH")]
    Unavailable,
    #[error("git {args:?} failed: {stderr}")]
    Failed { args: Vec<String>, stderr: String },
    #[error("nothing to undo")]
    NothingToUndo,
    #[error(
        "nothing to undo in this folder yet — earlier history is kept in {}, but it is not \
         recorded as belonging to this folder",
        .0.display()
    )]
    HistoryElsewhere(PathBuf),
    #[error("undo would overwrite {0}, which cadet does not track — move it aside first")]
    WouldOverwrite(String),
}

/// Seeded into the repository's own `info/exclude` (never the vault) so
/// `commit`'s `add --all` does not sweep in Obsidian plugin state or
/// OS/editor cruft.
const VAULT_EXCLUDE: &str = "\
.obsidian/
.trash/
.DS_Store
*.swp
*~
";

/// A per-project git repository whose directory lives OUTSIDE the backend root,
/// so the vault has no `.git` and no sync tool replicates git internals (§6).
pub struct GitNet {
    repo_dir: PathBuf,
    work_tree: PathBuf,
    source: Option<String>,
    unrelated_history: Option<PathBuf>,
}

const SOURCE_FILE: &str = "cadet-source";
const BEFORE_WRITE: &str = "snapshot before write";
const BEFORE_UNDO: &str = "snapshot before undo";
const COMMAND: &str = "Cadet-Command: ";
// Outranks a `.gitattributes` in the folder, so a restored file keeps its exact bytes.
const KEEP_BYTES: &str = "* -text -filter -ident -working-tree-encoding\n";

// Commits in a row that name the same command are undone as one.
pub(crate) fn for_command(message: &str, command: Option<&TaskUid>) -> String {
    command.map_or_else(
        || message.to_owned(),
        |id| format!("{message}\n\n{COMMAND}{}", id.as_str()),
    )
}

struct Operation {
    before: String,
    command: Option<String>,
    created: Vec<String>,
    replaced: Vec<String>,
}

// Anything unreadable counts as history, so it is never claimed for a folder.
fn has_history(repo_dir: &Path) -> bool {
    let no_branches = std::fs::read_dir(repo_dir.join("refs").join("heads"))
        .is_ok_and(|mut branches| branches.next().is_none());
    !no_branches || repo_dir.join("packed-refs").exists()
}

impl GitNet {
    pub fn new(repo_dir: PathBuf, work_tree: PathBuf) -> Self {
        Self {
            repo_dir,
            work_tree,
            source: None,
            unrelated_history: None,
        }
    }

    pub fn for_source(repos: &Path, project: &str, work_tree: PathBuf, source: String) -> Self {
        let primary = repos.join(format!("{project}.git"));
        let ours = match std::fs::read_to_string(primary.join(SOURCE_FILE)) {
            Ok(recorded) => recorded == source,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                !primary.join("HEAD").exists() || !has_history(&primary)
            }
            Err(_) => false,
        };
        let (repo_dir, unrelated_history) = if ours {
            (primary, None)
        } else {
            let name = blake3::hash(format!("{project}\n{source}").as_bytes()).to_hex();
            let own = repos.join("by-source").join(format!("{name}.git"));
            (own, Some(primary))
        };
        Self {
            repo_dir,
            work_tree,
            source: Some(source),
            unrelated_history,
        }
    }

    fn nothing_to_undo(&self) -> GitError {
        match &self.unrelated_history {
            Some(kept) => GitError::HistoryElsewhere(kept.clone()),
            None => GitError::NothingToUndo,
        }
    }

    pub fn is_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn run(&self, args: &[&str]) -> Result<String, GitError> {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .arg("--literal-pathspecs")
            .args(args)
            .output()
            .map_err(|_| GitError::Unavailable)?;
        if !out.status.success() {
            return Err(GitError::Failed {
                args: args.iter().map(|s| s.to_string()).collect(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    /// True once HEAD resolves to a commit. False (not an error) on a repo
    /// with zero commits, where HEAD is unborn.
    ///
    /// `git rev-parse --verify -q HEAD` exits non-zero with EMPTY stderr
    /// both for a genuinely unborn HEAD and for a `refs/heads` directory
    /// git can't read (verified empirically: `chmod 000` on `refs/heads`
    /// produces byte-for-byte the same silent exit-1 as a fresh repo on
    /// git 2.50.1 — git's files ref-backend appears to treat a failed
    /// opendir the same as "no refs found" rather than erroring). So an
    /// stderr-emptiness check cannot tell the two apart; check readability
    /// of `refs/heads` ourselves first, before trusting git's silence.
    fn head_exists(&self) -> Result<bool, GitError> {
        match std::fs::read_dir(self.repo_dir.join("refs").join("heads")) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(GitError::Failed {
                    args: vec!["refs/heads".into()],
                    stderr: e.to_string(),
                });
            }
        }

        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .args(["rev-parse", "--verify", "-q", "HEAD"])
            .output()
            .map_err(|_| GitError::Unavailable)?;
        Ok(out.status.success())
    }

    pub fn ensure_init(&self) -> Result<(), GitError> {
        let just_created = !self.repo_dir.join("HEAD").exists();
        if just_created {
            std::fs::create_dir_all(&self.repo_dir).map_err(|_| GitError::Unavailable)?;
            let out = Command::new("git")
                .args(["init", "--bare", "--initial-branch=main"])
                .arg(&self.repo_dir)
                .output()
                .map_err(|_| GitError::Unavailable)?;
            if !out.status.success() {
                return Err(GitError::Failed {
                    args: vec!["init".into()],
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                });
            }
            // `git init --bare` seeds info/exclude with its own commented-out
            // sample. Replace it with cadet's own so a first commit never
            // sweeps in Obsidian plugin state or OS/editor cruft. Only done
            // on the init that actually created the repo, so a user who
            // edits this file afterwards keeps their changes.
            std::fs::write(self.repo_dir.join("info").join("exclude"), VAULT_EXCLUDE)
                .map_err(|_| GitError::Unavailable)?;
            std::fs::write(self.repo_dir.join("info").join("attributes"), KEEP_BYTES)
                .map_err(|_| GitError::Unavailable)?;
        }
        if let Some(source) = &self.source {
            let recorded = self.repo_dir.join(SOURCE_FILE);
            if !recorded.exists() {
                std::fs::write(recorded, source).map_err(|_| GitError::Unavailable)?;
            }
        }
        // A bare repo has core.bare=true, which forbids --work-tree operations.
        // Verify rather than blindly re-apply: a crash between `init --bare`
        // and this point would otherwise leave a repo that looks initialized
        // (HEAD exists) but still rejects every --work-tree operation, with
        // no future ensure_init call ever repairing it.
        if self.run(&["config", "--get", "core.bare"])?.trim() != "false" {
            self.run(&["config", "core.bare", "false"])?;
        }
        Ok(())
    }

    /// Stages only `paths` — never `add --all`. The work tree is the user's
    /// vault, which holds their own notes as well as cadet's task files; a
    /// blanket add sweeps in whatever they edited between two cadet commands,
    /// and `undo` then reverts their work along with cadet's. Cadet knows
    /// exactly which file it wrote, so it says so.
    pub fn commit(&self, message: &str, paths: &[String]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        self.ensure_init()?;
        // `git add -- <path>` is a hard error when the pathspec matches
        // nothing and git does not already track it, so a path that was never
        // committed — because an earlier commit failed and was only warned
        // about — would turn every later write into a warning too. Keep the
        // paths git can actually act on: present on disk (an add or an edit),
        // or absent but tracked (a deletion to stage).
        let stageable: Vec<&str> = paths
            .iter()
            .filter(|p| std::path::Path::new(p).exists() || self.is_tracked(p))
            .map(String::as_str)
            .collect();
        if stageable.is_empty() {
            return Ok(());
        }
        let mut args = vec!["add", "--"];
        args.extend(stageable.iter().copied());
        self.run(&args)?;
        // Scoped to the same paths: an unrelated dirty file elsewhere in the
        // work tree must not make this look like there is something to commit.
        let mut status = vec!["status", "--porcelain", "--"];
        status.extend(stageable.iter().copied());
        if self.run(&status)?.trim().is_empty() {
            return Ok(());
        }
        self.run(&[
            "-c",
            "user.name=cadet",
            "-c",
            "user.email=cadet@localhost",
            "commit",
            "--no-gpg-sign",
            "-m",
            message,
        ])?;
        Ok(())
    }

    fn is_tracked(&self, path: &str) -> bool {
        self.run(&["ls-files", "--error-unmatch", "--", path])
            .is_ok()
    }

    /// Commits pending edits to files the repository already tracks, and only
    /// those: `--update` never picks up an untracked file, so a note the user
    /// has written but cadet has never touched stays out of the safety net.
    /// Used by `undo` to preserve uncommitted work before it resets.
    fn commit_tracked(&self, message: &str) -> Result<(), GitError> {
        self.run(&["add", "--update"])?;
        if self
            .run(&["status", "--porcelain", "--untracked-files=no"])?
            .trim()
            .is_empty()
        {
            return Ok(());
        }
        self.run(&[
            "-c",
            "user.name=cadet",
            "-c",
            "user.email=cadet@localhost",
            "commit",
            "--no-gpg-sign",
            "-m",
            message,
        ])?;
        Ok(())
    }

    // Without this a file cadet has never recorded would look newly created by the write, and
    // undoing the write would delete it.
    pub fn record_before_write(&self, paths: &[String]) -> Result<(), GitError> {
        self.commit(BEFORE_WRITE, paths)
    }

    fn last_operation(&self, from: &str) -> Result<Option<Operation>, GitError> {
        let found = self.run(&[
            "rev-list",
            "-1",
            "--first-parent",
            "--parents",
            "--extended-regexp",
            "--invert-grep",
            &format!("--grep=^({BEFORE_WRITE}|{BEFORE_UNDO})$"),
            from,
        ])?;
        let mut commits = found.split_whitespace();
        let (Some(operation), Some(before)) = (commits.next(), commits.next()) else {
            return Ok(None);
        };
        let command = self
            .run(&["show", "--no-patch", "--format=%b", operation])?
            .trim()
            .strip_prefix(COMMAND)
            .map(str::to_owned);
        let changes = self.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            before,
            operation,
        ])?;
        let changes: Vec<&str> = changes.split_terminator('\0').collect();
        let paths = |created: bool| {
            changes
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|[status, _]| (*status == "A") == created)
                .map(|[_, path]| self.work_tree.join(path).display().to_string())
                .collect()
        };
        Ok(Some(Operation {
            before: before.to_owned(),
            command,
            created: paths(true),
            replaced: paths(false),
        }))
    }

    /// Reverts the files the last operation wrote, and no others. Snapshots
    /// are not operations, so they are stepped over. Uncommitted edits to
    /// tracked files are committed first and stay reachable in the reflog.
    pub fn undo(&self) -> Result<(), GitError> {
        self.ensure_init()?;
        if !self.head_exists()? {
            return Err(self.nothing_to_undo());
        }
        let Some(last) = self.last_operation("HEAD")? else {
            return Err(self.nothing_to_undo());
        };
        let mut operations = vec![last];
        while let Some(newer) = operations.last().filter(|o| o.command.is_some()) {
            match self.last_operation(&newer.before)? {
                Some(older) if older.command == newer.command => operations.push(older),
                _ => break,
            }
        }
        if let Some(path) = operations
            .iter()
            .flat_map(|o| &o.replaced)
            .find(|path| Path::new(path).symlink_metadata().is_ok() && !self.is_tracked(path))
        {
            return Err(GitError::WouldOverwrite(path.clone()));
        }

        if !self.run(&["status", "--porcelain"])?.trim().is_empty() {
            self.commit_tracked(BEFORE_UNDO)?;
        }
        for operation in &operations {
            self.revert(operation)?;
        }
        if let Some(oldest) = operations.last() {
            self.run(&["reset", "--quiet", "--mixed", &oldest.before])?;
        }
        Ok(())
    }

    fn revert(&self, operation: &Operation) -> Result<(), GitError> {
        if !operation.replaced.is_empty() {
            let mut args = vec!["checkout", &operation.before, "--"];
            args.extend(operation.replaced.iter().map(String::as_str));
            self.run(&args)?;
        }
        for path in &operation.created {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(GitError::Failed {
                        args: vec!["remove".into(), path.clone()],
                        stderr: e.to_string(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, tempfile::TempDir, GitNet) {
        let repo = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let g = GitNet::new(repo.path().to_path_buf(), tree.path().to_path_buf());
        g.ensure_init().unwrap();
        (repo, tree, g)
    }

    /// Inspects the tempdir-scoped repository directly, independent of
    /// `GitNet::run`, so tests can assert on history/reflog state that
    /// `GitNet`'s public API deliberately doesn't expose. Always scoped to
    /// the tempdir paths passed in — never the real repository.
    fn raw_git(repo_dir: &std::path::Path, work_tree: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(repo_dir)
            .arg("--work-tree")
            .arg(work_tree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "raw git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    #[test]
    fn init_puts_no_git_directory_in_the_work_tree() {
        let (_repo, tree, _g) = setup();
        assert!(
            !tree.path().join(".git").exists(),
            "the vault must stay clean"
        );
    }

    #[test]
    fn commit_then_undo_restores_the_previous_content() {
        let (_repo, tree, g) = setup();
        let f = tree.path().join("a.md");

        std::fs::write(&f, "one\n").unwrap();
        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();

        std::fs::write(&f, "two\n").unwrap();
        g.commit("second", &[tree.path().join("a.md").display().to_string()])
            .unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "two\n");

        g.undo().unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\n");
    }

    fn write(g: &GitNet, message: &str, path: &Path, text: &str) {
        let paths = [path.display().to_string()];
        g.record_before_write(&paths).unwrap();
        std::fs::write(path, text).unwrap();
        g.commit(message, &paths).unwrap();
    }

    #[test]
    fn each_undo_reverts_one_write_to_files_that_were_never_recorded() {
        let (_repo, tree, g) = setup();
        let [a, b, other] = ["a.md", "b.md", "other.md"].map(|name| tree.path().join(name));
        for path in [&a, &b, &other] {
            std::fs::write(path, "before\n").unwrap();
        }
        write(&g, "first", &a, "after\n");
        write(&g, "second", &b, "after\n");
        std::fs::write(&other, "by hand\n").unwrap();
        let read = || [&a, &b, &other].map(|path| std::fs::read_to_string(path).unwrap());

        g.undo().unwrap();
        assert_eq!(read(), ["after\n", "before\n", "by hand\n"]);
        g.undo().unwrap();
        assert_eq!(read(), ["before\n", "before\n", "by hand\n"]);
        assert!(matches!(g.undo(), Err(GitError::NothingToUndo)));
        assert_eq!(read(), ["before\n", "before\n", "by hand\n"]);
    }

    #[test]
    fn undo_reverts_a_run_of_commits_from_one_command_together() {
        let (_repo, tree, g) = setup();
        let [a, b, c] = ["a.md", "b.md", "c.md"].map(|name| tree.path().join(name));
        for path in [&a, &b, &c] {
            std::fs::write(path, "before\n").unwrap();
        }
        let [first, second] = [TaskUid::generate(), TaskUid::generate()];
        let read = || [&a, &b, &c].map(|path| std::fs::read_to_string(path).ok());
        let is = |texts: [&str; 3]| texts.map(|text| Some(text.to_owned()));

        write(&g, &for_command("one", Some(&first)), &a, "first\n");
        write(&g, &for_command("one", Some(&second)), &a, "second\n");
        write(&g, &for_command("two", Some(&second)), &b, "second\n");
        write(&g, &for_command("three", Some(&second)), &a, "again\n");
        let paths = [c.display().to_string()];
        g.record_before_write(&paths).unwrap();
        std::fs::remove_file(&c).unwrap();
        g.commit(&for_command("four", Some(&second)), &paths)
            .unwrap();

        g.undo().unwrap();
        assert_eq!(read(), is(["first\n", "before\n", "before\n"]));
        g.undo().unwrap();
        assert_eq!(read(), is(["before\n", "before\n", "before\n"]));
    }

    #[test]
    fn a_refused_undo_changes_none_of_the_commands_files() {
        let (_repo, tree, g) = setup();
        let [a, b] = ["a.md", "b.md"].map(|name| tree.path().join(name));
        let command = TaskUid::generate();
        for path in [&a, &b] {
            std::fs::write(path, "before\n").unwrap();
        }
        for path in [&a, &b] {
            let paths = [path.display().to_string()];
            g.record_before_write(&paths).unwrap();
            std::fs::remove_file(path).unwrap();
            g.commit(&for_command("remove", Some(&command)), &paths)
                .unwrap();
        }
        std::fs::write(&a, "written since\n").unwrap();
        assert!(matches!(g.undo(), Err(GitError::WouldOverwrite(_))));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "written since\n");
        assert!(!b.exists());
    }

    #[test]
    fn undo_leaves_hand_edits_to_other_recorded_files_in_place() {
        let (_repo, tree, g) = setup();
        let [a, b] = ["a.md", "b.md"].map(|name| tree.path().join(name));
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        write(&g, "first", &a, "a2\n");
        write(&g, "second", &b, "b2\n");
        std::fs::write(&a, "by hand\n").unwrap();
        g.undo().unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "by hand\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b\n");
    }

    #[test]
    fn undo_restores_exact_bytes_whatever_the_folders_attributes_say() {
        let (_repo, tree, g) = setup();
        std::fs::write(tree.path().join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
        let f = tree.path().join("a.md");
        std::fs::write(&f, "one\r\ntwo\n").unwrap();
        write(&g, "edit", &f, "changed\n");
        g.undo().unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"one\r\ntwo\n");
    }

    #[test]
    fn a_file_name_is_never_read_as_a_pattern() {
        let (repo, tree, g) = setup();
        std::fs::write(tree.path().join("abc.md"), "unrelated\n").unwrap();
        let f = tree.path().join("a*.md");
        std::fs::write(&f, "one\n").unwrap();
        write(&g, "edit", &f, "two\n");
        let tracked = raw_git(repo.path(), tree.path(), &["ls-files"]);
        assert_eq!(tracked.trim(), "a*.md");
        g.undo().unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\n");
    }

    #[test]
    fn undo_does_not_overwrite_an_untracked_file() {
        let (_repo, tree, g) = setup();
        let f = tree.path().join("a.md");
        let path = [f.display().to_string()];
        std::fs::write(&f, "one\n").unwrap();
        g.commit("add", &path).unwrap();
        std::fs::remove_file(&f).unwrap();
        g.commit("delete", &path).unwrap();
        std::fs::write(&f, "written by hand\n").unwrap();
        assert!(
            matches!(g.undo(), Err(GitError::WouldOverwrite(path)) if path == f.display().to_string())
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "written by hand\n");
    }

    #[test]
    fn undo_restores_a_deleted_file() {
        let (_repo, tree, g) = setup();
        let f = tree.path().join("a.md");
        std::fs::write(&f, "one\n").unwrap();
        g.commit("add", &[f.display().to_string()]).unwrap();
        std::fs::remove_file(&f).unwrap();
        g.commit("delete", &[f.display().to_string()]).unwrap();
        g.undo().unwrap();
        assert!(f.exists(), "undo must bring back a deleted task");
    }

    #[test]
    fn committing_with_no_changes_is_not_an_error() {
        let (_repo, tree, g) = setup();
        let f = tree.path().join("a.md");
        std::fs::write(&f, "one\n").unwrap();
        let p = f.display().to_string();
        g.commit("first", std::slice::from_ref(&p)).unwrap();
        g.commit("nothing", std::slice::from_ref(&p)).unwrap();
        g.commit("still nothing", std::slice::from_ref(&p)).unwrap();
    }

    #[test]
    fn undo_preserves_an_uncommitted_edit() {
        let (repo, tree, g) = setup();
        let f = tree.path().join("a.md");

        std::fs::write(&f, "one\n").unwrap();
        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();

        std::fs::write(&f, "two\n").unwrap();
        g.commit("second", &[tree.path().join("a.md").display().to_string()])
            .unwrap();

        // A hand-edit made in the vault after the last commit, never
        // explicitly committed.
        std::fs::write(&f, "uncommitted\n").unwrap();

        g.undo().unwrap();

        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "one\n",
            "undo must still roll the work tree back to before the previous commit"
        );

        // The hand-edit must not have been silently destroyed: it must be
        // reachable from history via the snapshot commit undo took first.
        let history = raw_git(repo.path(), tree.path(), &["log", "--walk-reflogs", "-p"]);
        assert!(
            history.contains("uncommitted"),
            "the uncommitted edit must remain recoverable from history: {history}"
        );
    }

    #[test]
    fn undo_on_a_repository_with_one_commit_is_nothing_to_undo() {
        let (_repo, tree, g) = setup();
        std::fs::write(tree.path().join("a.md"), "one\n").unwrap();
        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();
        assert!(matches!(g.undo(), Err(GitError::NothingToUndo)));
    }

    #[test]
    fn undo_on_an_empty_repository_is_nothing_to_undo() {
        let (_repo, _tree, g) = setup();
        assert!(matches!(g.undo(), Err(GitError::NothingToUndo)));
    }

    #[test]
    fn init_puts_the_repository_in_the_repo_dir() {
        let (repo, _tree, _g) = setup();
        assert!(
            repo.path().join("HEAD").exists(),
            "the repository must actually be created in repo_dir"
        );
    }

    #[test]
    fn ensure_init_is_idempotent() {
        let (_repo, tree, g) = setup();
        g.ensure_init().unwrap();
        g.ensure_init().unwrap();
        std::fs::write(tree.path().join("a.md"), "one\n").unwrap();
        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();
    }

    #[test]
    fn the_obsidian_directory_is_not_committed() {
        let (repo, tree, g) = setup();
        std::fs::create_dir_all(tree.path().join(".obsidian")).unwrap();
        std::fs::write(tree.path().join(".obsidian").join("workspace.json"), "{}\n").unwrap();
        std::fs::write(tree.path().join("a.md"), "task\n").unwrap();

        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();

        let tracked = raw_git(
            repo.path(),
            tree.path(),
            &["ls-tree", "-r", "--name-only", "HEAD"],
        );
        assert!(
            !tracked.contains(".obsidian"),
            "the vault's .obsidian directory must never be tracked: {tracked}"
        );
        assert!(tracked.contains("a.md"));
    }

    #[cfg(unix)]
    #[test]
    fn undo_propagates_a_real_error_instead_of_reporting_nothing_to_undo() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, tree, g) = setup();
        std::fs::write(tree.path().join("a.md"), "one\n").unwrap();
        g.commit("first", &[tree.path().join("a.md").display().to_string()])
            .unwrap();
        std::fs::write(tree.path().join("a.md"), "two\n").unwrap();
        g.commit("second", &[tree.path().join("a.md").display().to_string()])
            .unwrap();

        let refs_heads = repo.path().join("refs").join("heads");
        let original_mode = std::fs::metadata(&refs_heads).unwrap().permissions();
        std::fs::set_permissions(&refs_heads, std::fs::Permissions::from_mode(0o000)).unwrap();

        let result = g.undo();

        // Always restore permissions before asserting, so the tempdir can
        // still be cleaned up even if the assertion below panics.
        std::fs::set_permissions(&refs_heads, original_mode).unwrap();

        assert!(
            !matches!(result, Err(GitError::NothingToUndo)),
            "an unreadable refs directory on a repo with real history must not be reported as nothing to undo, got {result:?}"
        );
        assert!(
            matches!(result, Err(GitError::Failed { .. })),
            "expected GitError::Failed, got {result:?}"
        );
    }
}
