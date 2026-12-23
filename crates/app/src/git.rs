use crate::folder::{Content, Folder, Found, Kind};
use cadet_core::TaskUid;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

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
    #[error("cannot confirm that {} is still the folder this history belongs to", .0.display())]
    FolderChanged(PathBuf),
    #[error(
        "{} is on a filesystem that reports no creation time, so its changes are not recorded and \
         cannot be undone",
        .0.display()
    )]
    Unidentified(PathBuf),
    #[error("cannot open {}: {reason}", .folder.display())]
    Unopened { folder: PathBuf, reason: String },
    #[error("undo would overwrite {0}, which cadet does not track — move it aside first")]
    WouldOverwrite(String),
    #[error("undo cannot restore {path}: {reason} — nothing was changed")]
    Blocked { path: String, reason: String },
    #[error(
        "the last command also created the first entry of this folder's history, so it cannot be \
         undone — nothing was changed"
    )]
    StartsHistory,
    #[error(
        "undo failed: {cause} — and the files could not be put back: {recovery}. Their contents \
         from before the undo are in commit {commit} of {}",
        .repo.display()
    )]
    NotRecovered {
        cause: Box<GitError>,
        recovery: Box<GitError>,
        commit: String,
        repo: PathBuf,
    },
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
    binding: Option<Binding>,
    unrelated_history: Option<PathBuf>,
}

// The project path as configured, and the folder it led to when the history was chosen.
struct Binding {
    configured: PathBuf,
    source: Option<String>,
}

const SOURCE_FILE: &str = "cadet-source";
// Commit headers, which no task text can reach.
const SNAPSHOT_HEADER: &str = "cadet-snapshot";
const COMMAND_HEADER: &str = "cadet-command";
// Outranks a `.gitattributes` in the folder, so a recorded file keeps its exact bytes.
const KEEP_BYTES: &str = "* -text -filter -ident -working-tree-encoding\n";

enum Entry<'a> {
    Snapshot,
    Operation(Option<&'a TaskUid>),
}

struct Commit {
    parent: Option<String>,
    snapshot: bool,
    command: Option<String>,
}

struct Blob {
    mode: String,
    id: String,
}

// What each file held at one point in the history; `None` is a file that did not exist.
type Files = BTreeMap<String, Option<Blob>>;

struct Operation {
    before: Option<String>,
    command: Option<String>,
    files: Files,
}

// Staging here instead of in the repository's own index keeps a failed commit out of the next.
struct PrivateIndex(PathBuf);

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

// Files read back in full, ready to be put in the project folder; `None` is a file to remove.
type Contents = BTreeMap<String, Option<Content>>;

// Everything an undo needs, read and checked before the first file changes.
struct Undo {
    folder: Folder,
    restore: Contents,
    recovery: Contents,
    from: String,
    to: String,
}

// A folder that takes over another's path is still a different folder.
fn identity(number: u64, created: SystemTime) -> Option<String> {
    let created = created.duration_since(UNIX_EPOCH).ok()?;
    // macOS reports a missing creation time as the epoch.
    (created.as_secs() > 0).then(|| format!("{number}-{}", created.as_nanos()))
}

fn source_of(resolved: &Path) -> Option<String> {
    source_from(resolved, &resolved.metadata().ok()?)
}

fn source_from(resolved: &Path, about: &std::fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(about);
    #[cfg(not(unix))]
    let number = 0;
    let identity = identity(number, about.created().ok()?)?;
    Some(format!("markdown:{}\n{identity}", resolved.display()))
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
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
            repo_dir: absolute(repo_dir),
            work_tree: absolute(work_tree),
            binding: None,
            unrelated_history: None,
        }
    }

    // The history belongs to `folder`, which is where the `configured` path led, links resolved.
    pub fn for_folder(
        repos: &Path,
        project: &str,
        configured: &Path,
        folder: &Path,
    ) -> std::io::Result<Self> {
        let work_tree = folder.canonicalize()?;
        if work_tree != folder {
            return Err(std::io::Error::other(
                "a link has taken the place of the project folder",
            ));
        }
        let source = source_of(&work_tree);
        let primary = repos.join(format!("{project}.git"));
        let ours = match std::fs::read_to_string(primary.join(SOURCE_FILE)) {
            Ok(recorded) => Some(recorded) == source,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                !primary.join("HEAD").exists() || !has_history(&primary)
            }
            Err(_) => false,
        };
        let (repo_dir, unrelated_history) = if ours {
            (primary, None)
        } else {
            let source = source.as_deref().unwrap_or_default();
            let name = blake3::hash(format!("{project}\n{source}").as_bytes()).to_hex();
            let own = repos.join("by-source").join(format!("{name}.git"));
            (own, Some(primary))
        };
        Ok(Self {
            repo_dir: absolute(repo_dir),
            work_tree,
            binding: Some(Binding {
                configured: configured.to_path_buf(),
                source,
            }),
            unrelated_history,
        })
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
        self.run_with(None, "", args)
    }

    fn run_with(
        &self,
        index: Option<&PrivateIndex>,
        input: &str,
        args: &[&str],
    ) -> Result<String, GitError> {
        let out = self.run_for_bytes(index, input, args)?;
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    fn run_for_bytes(
        &self,
        index: Option<&PrivateIndex>,
        input: &str,
        args: &[&str],
    ) -> Result<Vec<u8>, GitError> {
        let mut git = Command::new("git");
        git.arg("-C")
            .arg(&self.work_tree)
            .arg("--git-dir")
            .arg(&self.repo_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .arg("--literal-pathspecs")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(index) = index {
            git.env("GIT_INDEX_FILE", &index.0);
        }
        let failed = |stderr: String| GitError::Failed {
            args: args.iter().map(|s| s.to_string()).collect(),
            stderr,
        };
        let mut child = git.spawn().map_err(|_| GitError::Unavailable)?;
        let stdin = child.stdin.take();
        // Git may answer before it has read everything, so writing and reading go side by side.
        let (sent, out) = std::thread::scope(|scope| {
            let sending =
                scope.spawn(|| stdin.map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes())));
            let out = child.wait_with_output();
            let sent = sending
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("could not write to git")));
            (sent, out)
        });
        let out = out.map_err(|e| failed(e.to_string()))?;
        if !out.status.success() {
            return Err(failed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        sent.map_err(|e| failed(e.to_string()))?;
        Ok(out.stdout)
    }

    fn private_index(&self) -> PrivateIndex {
        let name = format!("cadet-index-{}", TaskUid::generate().as_str());
        PrivateIndex(self.repo_dir.join(name))
    }

    fn head(&self) -> Result<Option<String>, GitError> {
        if !self.head_exists()? {
            return Ok(None);
        }
        Ok(Some(self.run(&["rev-parse", "HEAD"])?.trim().to_owned()))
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

    // The project path must still lead to the work tree, and the work tree must still be the
    // folder the history was chosen for.
    fn check_folder(&self) -> Result<(), GitError> {
        let Some(Binding { configured, source }) = &self.binding else {
            return Ok(());
        };
        if source.is_none() {
            return Err(GitError::Unidentified(configured.clone()));
        }
        let leads_here = configured
            .canonicalize()
            .is_ok_and(|resolved| resolved == self.work_tree);
        if !leads_here || self.is_replaced() {
            return Err(GitError::FolderChanged(configured.clone()));
        }
        Ok(())
    }

    fn open_folder(&self) -> Result<Folder, GitError> {
        let unopened = |e: std::io::Error| GitError::Unopened {
            folder: self.work_tree.clone(),
            reason: e.to_string(),
        };
        let folder = Folder::open(&self.work_tree).map_err(unopened)?;
        if let Some(Binding { configured, source }) = &self.binding {
            let about = folder.metadata().map_err(unopened)?;
            if source.is_none() || source_from(&self.work_tree, &about) != *source {
                return Err(GitError::FolderChanged(configured.clone()));
            }
        }
        Ok(folder)
    }

    // Whether another folder has taken the work tree's place since the history was chosen.
    pub(crate) fn is_replaced(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| source_of(&self.work_tree) != binding.source)
    }

    pub fn ensure_init(&self) -> Result<(), GitError> {
        self.check_folder()?;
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
        if let Some(source) = self.binding.as_ref().and_then(|b| b.source.as_ref()) {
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
        self.record(Entry::Operation(None), message, paths)
    }

    // Commits in a row that name the same command are undone as one.
    pub fn commit_for_command(
        &self,
        message: &str,
        paths: &[String],
        command: Option<&TaskUid>,
    ) -> Result<(), GitError> {
        self.record(Entry::Operation(command), message, paths)
    }

    // Without this a file cadet has never recorded would look newly created by the write, and
    // undoing the write would delete it.
    pub fn record_before_write(&self, paths: &[String]) -> Result<(), GitError> {
        self.record(Entry::Snapshot, "snapshot before write", paths)
    }

    fn record(&self, entry: Entry, message: &str, paths: &[String]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        self.ensure_init()?;
        let head = self.head()?;
        let index = self.private_index();
        if let Some(head) = &head {
            self.run_with(Some(&index), "", &["read-tree", head])?;
        }
        // `git add -- <path>` is a hard error when the pathspec matches
        // nothing and git does not already track it, so a path that was never
        // committed — because an earlier commit failed and was only warned
        // about — would turn every later write into a warning too. Keep the
        // paths git can actually act on: present on disk (an add or an edit),
        // or absent but tracked (a deletion to stage).
        let paths: Vec<String> = paths
            .iter()
            .map(|path| absolute(PathBuf::from(path)).display().to_string())
            .filter(|path| {
                Path::new(path).symlink_metadata().is_ok()
                    || self
                        .run_with(
                            Some(&index),
                            "",
                            &["ls-files", "--error-unmatch", "--", path],
                        )
                        .is_ok()
            })
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        let mut add = vec!["add", "--"];
        add.extend(paths.iter().map(String::as_str));
        self.run_with(Some(&index), "", &add)?;
        let tree = self.run_with(Some(&index), "", &["write-tree"])?;
        if let Some(head) = &head
            && self.run(&["rev-parse", &format!("{head}^{{tree}}")])? == tree
        {
            return Ok(());
        }

        let who = format!(
            "cadet <cadet@localhost> {} +0000",
            jiff::Timestamp::now().as_second()
        );
        let parent = head.as_ref().map(|head| format!("parent {head}\n"));
        let header = match entry {
            Entry::Snapshot => format!("{SNAPSHOT_HEADER} 1\n"),
            Entry::Operation(Some(id)) => format!("{COMMAND_HEADER} {}\n", id.as_str()),
            Entry::Operation(None) => String::new(),
        };
        let commit = format!(
            "tree {}\n{}author {who}\ncommitter {who}\n{header}\n{}\n",
            tree.trim(),
            parent.unwrap_or_default(),
            message.replace('\0', " "),
        );
        let commit = self.run_with(
            None,
            &commit,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
        )?;
        self.check_folder()?;
        self.move_head(commit.trim(), head.as_deref().unwrap_or_default(), "commit")?;
        let _ = self.refresh_index(head.as_deref(), commit.trim());
        Ok(())
    }

    fn move_head(&self, to: &str, from: &str, why: &str) -> Result<(), GitError> {
        self.run(&["update-ref", "-m", why, "HEAD", to, from])?;
        Ok(())
    }

    // Only for people who look at the repository with git: cadet itself never reads this index.
    // What they staged themselves stays staged.
    fn refresh_index(&self, from: Option<&str>, to: &str) -> Result<(), GitError> {
        let from = match from {
            Some(commit) => commit.to_owned(),
            None => self
                .run(&["hash-object", "-t", "tree", "--stdin"])?
                .trim()
                .to_owned(),
        };
        let listed = |args: &[&str]| -> Result<BTreeSet<String>, GitError> {
            let names = self.run(args)?;
            Ok(names.split_terminator('\0').map(str::to_owned).collect())
        };
        let changed = listed(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            &from,
            to,
        ])?;
        let staged = listed(&[
            "diff-index",
            "--cached",
            "-z",
            "--no-renames",
            "--name-only",
            &from,
        ])?;
        let paths: Vec<&str> = changed.difference(&staged).map(String::as_str).collect();
        if !paths.is_empty() {
            self.run(&[&["reset", "--quiet", "--"], paths.as_slice()].concat())?;
        }
        Ok(())
    }

    fn read_commit(&self, id: &str) -> Result<Commit, GitError> {
        let raw = self.run(&["cat-file", "commit", id])?;
        let header = |name: &str| {
            raw.lines()
                .take_while(|line| !line.is_empty())
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
                .map(str::to_owned)
        };
        Ok(Commit {
            parent: header("parent"),
            snapshot: header(SNAPSHOT_HEADER).is_some(),
            command: header(COMMAND_HEADER),
        })
    }

    fn last_operation(&self, from: &str) -> Result<Option<Operation>, GitError> {
        let mut id = from.to_owned();
        loop {
            let commit = self.read_commit(&id)?;
            if !commit.snapshot {
                let files = match &commit.parent {
                    Some(before) => self.files_before(before, &id)?,
                    None => Files::new(),
                };
                return Ok(Some(Operation {
                    before: commit.parent,
                    command: commit.command,
                    files,
                }));
            }
            let Some(before) = commit.parent else {
                return Ok(None);
            };
            id = before;
        }
    }

    fn files_before(&self, before: &str, after: &str) -> Result<Files, GitError> {
        let changes = self.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            before,
            after,
        ])?;
        let changes: Vec<&str> = changes.split_terminator('\0').collect();
        Ok(changes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[change, path]| {
                let mut words = change.trim_start_matches(':').split(' ');
                let mode = words.next().unwrap_or_default().to_owned();
                let id = words.nth(1).unwrap_or_default().to_owned();
                let existed = mode.bytes().any(|digit| digit != b'0');
                (path.to_string(), existed.then_some(Blob { mode, id }))
            })
            .collect())
    }

    fn files_at(&self, commit: &str, wanted: &Files) -> Result<Files, GitError> {
        let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit, "--"];
        args.extend(wanted.keys().map(String::as_str));
        let listed = self.run(&args)?;
        let mut listed: BTreeMap<&str, Blob> = listed
            .split_terminator('\0')
            .filter_map(|line| {
                let (about, path) = line.split_once('\t')?;
                let mut words = about.split(' ');
                let mode = words.next()?.to_owned();
                let id = words.nth(1)?.to_owned();
                Some((path, Blob { mode, id }))
            })
            .collect();
        Ok(wanted
            .keys()
            .map(|path| (path.clone(), listed.remove(path.as_str())))
            .collect())
    }

    pub(crate) fn work_tree(&self) -> &Path {
        &self.work_tree
    }

    pub fn can_undo(&self) -> bool {
        if !self.repo_dir.join("HEAD").exists() {
            return false;
        }
        let Ok(Some(head)) = self.head() else {
            return false;
        };
        matches!(
            self.last_operation(&head),
            Ok(Some(Operation {
                before: Some(_),
                ..
            }))
        )
    }

    /// Reverts the files the last operation wrote, and no others. Snapshots
    /// are not operations, so they are stepped over. Uncommitted edits to
    /// those files are committed first and stay reachable in the reflog.
    pub fn undo(&self) -> Result<(), GitError> {
        self.apply(&self.plan_undo()?)
    }

    fn plan_undo(&self) -> Result<Undo, GitError> {
        self.ensure_init()?;
        let folder = self.open_folder()?;
        let Some(head) = self.head()? else {
            return Err(self.nothing_to_undo());
        };
        let Some(Operation {
            before: Some(mut before),
            command,
            mut files,
        }) = self.last_operation(&head)?
        else {
            return Err(self.nothing_to_undo());
        };
        while command.is_some()
            && let Some(older) = self.last_operation(&before)?
            && older.command == command
        {
            files.extend(older.files);
            before = older.before.ok_or(GitError::StartsHistory)?;
        }
        check_undo(&folder, &files, &self.files_at(&head, &files)?)?;

        let paths: Vec<String> = files
            .keys()
            .map(|path| self.work_tree.join(path).display().to_string())
            .collect();
        self.record(Entry::Snapshot, "snapshot before undo", &paths)?;
        let head = self.head()?.unwrap_or(head);
        let recovery = self.read_back(&self.files_at(&head, &files)?)?;
        let restore = self.read_back(&files)?;
        self.check_folder()?;
        Ok(Undo {
            folder,
            restore,
            recovery,
            from: head,
            to: before,
        })
    }

    // Files change only through the open folder, never through its path, which may lead
    // elsewhere by now.
    fn apply(&self, undo: &Undo) -> Result<(), GitError> {
        let undone = put(&undo.folder, &undo.restore)
            .and_then(|()| self.move_head(&undo.to, &undo.from, "undo"));
        if let Err(cause) = undone {
            return Err(match put_all_possible(&undo.folder, &undo.recovery) {
                Ok(()) => cause,
                Err(recovery) => GitError::NotRecovered {
                    cause: Box::new(cause),
                    recovery: Box::new(recovery),
                    commit: undo.from.clone(),
                    repo: self.repo_dir.clone(),
                },
            });
        }
        let _ = self.refresh_index(Some(&undo.from), &undo.to);
        Ok(())
    }

    fn read_back(&self, files: &Files) -> Result<Contents, GitError> {
        let args = ["cat-file", "--batch"];
        let wanted: String = files
            .values()
            .flatten()
            .map(|blob| format!("{}\n", blob.id))
            .collect();
        let found = self.run_for_bytes(None, &wanted, &args)?;
        let mut rest = found.as_slice();
        files
            .iter()
            .map(|(path, blob)| {
                let Some(blob) = blob else {
                    return Ok((path.clone(), None));
                };
                let bytes = next_blob(&mut rest, &blob.id).ok_or_else(|| GitError::Failed {
                    args: args.map(str::to_owned).to_vec(),
                    stderr: format!("the recorded contents of {path} cannot be read"),
                })?;
                let kind = match blob.mode.as_str() {
                    "120000" => Kind::Link,
                    mode => Kind::File {
                        executable: mode == "100755",
                    },
                };
                let bytes = bytes.to_vec();
                Ok((path.clone(), Some(Content { kind, bytes })))
            })
            .collect()
    }
}

// One answer of `git cat-file --batch`: a line with the ID, type and size, then the contents.
fn next_blob<'a>(rest: &mut &'a [u8], id: &str) -> Option<&'a [u8]> {
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let about = std::str::from_utf8(&rest[..end]).ok()?;
    let size: usize = about
        .strip_prefix(id)?
        .strip_prefix(" blob ")?
        .parse()
        .ok()?;
    let start = end + 1;
    let bytes = rest.get(start..start.checked_add(size)?)?;
    *rest = rest.get(start + size + 1..)?;
    Some(bytes)
}

fn put_one(folder: &Folder, path: &str, content: Option<&Content>) -> Result<(), GitError> {
    let (what, done) = match content {
        Some(content) => ("restore", folder.write(Path::new(path), content)),
        None => ("remove", folder.remove(Path::new(path))),
    };
    done.map_err(|e| GitError::Failed {
        args: vec![what.into(), path.into()],
        stderr: e.to_string(),
    })
}

// Restores before it removes, so that a failure leaves too much instead of too little.
fn ordered(contents: &Contents) -> impl Iterator<Item = (&str, Option<&Content>)> {
    let of = |present: bool| {
        contents
            .iter()
            .map(|(path, content)| (path.as_str(), content.as_ref()))
            .filter(move |(_, content)| content.is_some() == present)
    };
    of(true).chain(of(false))
}

fn put(folder: &Folder, contents: &Contents) -> Result<(), GitError> {
    ordered(contents).try_for_each(|(path, content)| put_one(folder, path, content))
}

fn put_all_possible(folder: &Folder, contents: &Contents) -> Result<(), GitError> {
    ordered(contents)
        .map(|(path, content)| put_one(folder, path, content))
        .fold(Ok(()), Result::and)
}

// Everything that can be known to fail is found here, before the first file changes.
fn check_undo(folder: &Folder, files: &Files, recorded: &Files) -> Result<(), GitError> {
    let blocked = |path: &str, reason: String| GitError::Blocked {
        path: path.to_owned(),
        reason,
    };
    for path in files.keys() {
        match folder.find(Path::new(path)) {
            Ok(Found::Folder) => return Err(blocked(path, "a folder is in its place".into())),
            Ok(Found::Other) if recorded.get(path).is_none_or(Option::is_none) => {
                return Err(GitError::WouldOverwrite(path.clone()));
            }
            Ok(_) => {}
            Err(e) => return Err(blocked(path, e.to_string())),
        }
    }
    let mut tried = BTreeSet::new();
    files
        .keys()
        .filter(|path| tried.insert(Path::new(path.as_str()).parent()))
        .try_for_each(|path| {
            folder
                .try_writing(Path::new(path))
                .map_err(|e| blocked(path, format!("its folder cannot be written to: {e}")))
        })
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
    fn a_missing_creation_time_identifies_no_folder() {
        use std::time::Duration;
        let at = |time| identity(7, time);
        assert_eq!(at(UNIX_EPOCH), None);
        assert_eq!(at(UNIX_EPOCH - Duration::from_secs(1)), None);
        assert_eq!(
            at(UNIX_EPOCH + Duration::from_secs(1)),
            Some("7-1000000000".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_history_is_refused_unless_work_tree_and_source_are_the_same_folder() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, link, repos] =
            ["first", "second", "link", "repos"].map(|name| dir.path().join(name));
        for folder in [&first, &second] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("a.md"), "text\n").unwrap();
        }
        let choose = |folder: &Path| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(folder, &link).unwrap();
            GitNet::for_folder(&repos, "work", &link, &link.canonicalize().unwrap()).unwrap()
        };
        let of_first = choose(&first);
        let of_second = choose(&second);
        let mixed = GitNet {
            work_tree: of_first.work_tree.clone(),
            ..choose(&second)
        };
        for (net, folder) in [(&mixed, &first), (&of_first, &first)] {
            let written = net.commit("write", &[folder.join("a.md").display().to_string()]);
            assert!(matches!(written, Err(GitError::FolderChanged(_))));
            assert!(matches!(net.undo(), Err(GitError::FolderChanged(_))));
        }
        assert!(!repos.exists());
        of_second
            .commit("write", &[second.join("a.md").display().to_string()])
            .unwrap();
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

    #[cfg(unix)]
    #[test]
    fn an_undo_stays_in_the_folder_it_checked_when_another_takes_its_path() {
        for fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let [tree, aside, other] = ["tree", "aside", "other"].map(|n| dir.path().join(n));
            let g = GitNet::new(dir.path().join("repo"), tree.clone());
            let names = ["changed.md", "created.md", "sub/removed.md"];
            for folder in [&tree, &other] {
                std::fs::create_dir_all(folder.join("sub")).unwrap();
            }
            for name in names {
                std::fs::write(other.join(name), "not ours\n").unwrap();
            }
            std::fs::write(tree.join("changed.md"), "before\n").unwrap();
            std::fs::write(tree.join("sub/removed.md"), "before\n").unwrap();
            let paths = names.map(|name| tree.join(name).display().to_string());
            g.record_before_write(&paths).unwrap();
            std::fs::write(tree.join("changed.md"), "after\n").unwrap();
            std::fs::write(tree.join("created.md"), "after\n").unwrap();
            std::fs::remove_file(tree.join("sub/removed.md")).unwrap();
            g.commit("change", &paths).unwrap();

            let undo = g.plan_undo().unwrap();
            std::fs::rename(&tree, &aside).unwrap();
            std::fs::rename(&other, &tree).unwrap();
            if fails {
                std::fs::write(dir.path().join("repo/refs/heads/main.lock"), "").unwrap();
            }
            assert_eq!(g.apply(&undo).is_err(), fails);

            let read = |folder: &Path| {
                names.map(|name| std::fs::read_to_string(folder.join(name)).unwrap_or_default())
            };
            assert_eq!(read(&tree), ["not ours\n"; 3]);
            let expected = match fails {
                true => ["after\n", "after\n", ""],
                false => ["before\n", "", "before\n"],
            };
            assert_eq!(read(&aside), expected);
        }
    }

    fn write(g: &GitNet, message: &str, path: &Path, text: &str) {
        write_for(g, message, path, text, None);
    }

    fn write_for(g: &GitNet, message: &str, path: &Path, text: &str, command: Option<&TaskUid>) {
        let paths = [path.display().to_string()];
        g.record_before_write(&paths).unwrap();
        std::fs::write(path, text).unwrap();
        g.commit_for_command(message, &paths, command).unwrap();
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

        write_for(&g, "one", &a, "first\n", Some(&first));
        write_for(&g, "one", &a, "second\n", Some(&second));
        write_for(&g, "two", &b, "second\n", Some(&second));
        write_for(&g, "three", &a, "again\n", Some(&second));
        let paths = [c.display().to_string()];
        g.record_before_write(&paths).unwrap();
        std::fs::remove_file(&c).unwrap();
        g.commit_for_command("four", &paths, Some(&second)).unwrap();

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
            g.commit_for_command("remove", &paths, Some(&command))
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
        assert!(matches!(g.undo(), Err(GitError::WouldOverwrite(path)) if path == "a.md"));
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

    #[test]
    fn can_undo_reflects_undoable_operation_history() {
        let uninit_repo = tempfile::tempdir().unwrap();
        let uninit_tree = tempfile::tempdir().unwrap();
        let uninit = GitNet::new(
            uninit_repo.path().to_path_buf(),
            uninit_tree.path().to_path_buf(),
        );
        assert!(!uninit.can_undo());
        assert!(!uninit_repo.path().join("HEAD").exists());

        let (_repo, tree, g) = setup();
        assert!(!g.can_undo());

        let f = tree.path().join("a.md");
        std::fs::write(&f, "one\n").unwrap();
        g.commit("first", &[f.display().to_string()]).unwrap();
        assert!(!g.can_undo());

        std::fs::write(&f, "two\n").unwrap();
        g.commit("second", &[f.display().to_string()]).unwrap();
        assert!(g.can_undo());

        g.undo().unwrap();
        assert!(!g.can_undo());
    }
}
