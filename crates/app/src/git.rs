use crate::folder::{Content, Folder, Found, Kind};
use crate::pending::{Mark, Pending, PendingFile};
use cadet_core::{TaskPathFilter, TaskUid};
use cadet_remote_protocol::validate_actor_id;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        "the last change ({what}, {}) was not recorded, so it cannot be undone — nothing was changed",
        shown_time(.at)
    )]
    Unrecorded { what: String, at: jiff::Timestamp },
    #[error(
        "{} changed, moved or removed since that change, so undoing it would lose the newer \
         version — nothing was changed",
        were(.0)
    )]
    ChangedSince(Vec<String>),
    #[error("`{given}` is not the last change; that is {last} — nothing was changed")]
    NotLast { given: String, last: String },
    #[error("{0} is a link or inside a linked folder, which cadet's history cannot follow")]
    Linked(String),
    #[error("cannot find the file that was written: {0}")]
    NoFile(String),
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
    #[error("{detail}")]
    TransferCannotUndo { detail: String },
    #[error(
        "{} {} excluded by `[tasks]` filters in `project.toml`, so undoing this change would \
         modify or remove an excluded file — nothing was changed",
        .0.join(", "),
        if .0.len() == 1 { "is" } else { "are" }
    )]
    ExcludedByFilter(Vec<String>),
    #[error("the last change was a remote undo and cannot be undone locally — nothing was changed")]
    RemoteUndoCannotUndo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteActorKind {
    Individual,
    Automated,
}

impl WriteActorKind {
    pub fn as_header_value(self) -> &'static str {
        match self {
            Self::Individual => "individual",
            Self::Automated => "automated",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "individual" => Some(Self::Individual),
            "automated" => Some(Self::Automated),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteActor {
    id: String,
    kind: WriteActorKind,
}

impl WriteActor {
    pub fn new(id: impl Into<String>, kind: WriteActorKind) -> Result<Self, String> {
        let id = id.into();
        validate_actor_id(&id)?;
        Ok(Self { id, kind })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn kind(&self) -> WriteActorKind {
        self.kind
    }
}

fn were(paths: &[String]) -> String {
    let was = if paths.len() == 1 { "was" } else { "were" };
    format!("{} {was}", paths.join(", "))
}

pub(crate) fn shown_time(at: &jiff::Timestamp) -> String {
    at.to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub(crate) fn timestamp(seconds: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_second(seconds).unwrap_or_default()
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
    pending: PendingFile,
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
const WRITE_HEADER: &str = "cadet-write";
const TRANSFER_HEADER: &str = "cadet-transfer";
const ACTOR_HEADER: &str = "cadet-actor";
const ACTOR_KIND_HEADER: &str = "cadet-actor-kind";
pub(crate) const UNDOES_HEADER: &str = "cadet-undoes";
const UNDO_ACTOR_HEADER: &str = "cadet-undo-actor";
const UNDO_OP_HEADER: &str = "cadet-undo-op";
const UNDO_PREVIEW_HEADER: &str = "cadet-undo-preview";
const PENDING_FILE: &str = "cadet-pending";
// What `git rev-parse --local-env-vars` lists, and the pathspec switches: a Git hook that runs
// cadet sets some of them for its own repository.
const FOREIGN_VARIABLES: [&str; 21] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REFERENCE_BACKEND",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];
// Outranks a `.gitattributes` in the folder, so a recorded file keeps its exact bytes.
const KEEP_BYTES: &str = "* -text -filter -ident -working-tree-encoding\n";

enum Entry<'a> {
    Snapshot,
    Operation {
        command: Option<&'a TaskUid>,
        write: Option<&'a str>,
        transfer: Option<&'a str>,
        actor: Option<&'a WriteActor>,
    },
}

pub(crate) struct Commit {
    pub(crate) parent: Option<String>,
    pub(crate) snapshot: bool,
    pub(crate) command: Option<String>,
    pub(crate) write: Option<String>,
    pub(crate) transfer: Option<String>,
    pub(crate) actor: Option<String>,
    pub(crate) actor_kind: Option<String>,
    pub(crate) undoes: Option<String>,
    pub(crate) undo_actor: Option<String>,
    pub(crate) undo_op: Option<String>,
    pub(crate) undo_preview: Option<String>,
    pub(crate) malformed_headers: bool,
    pub(crate) at: i64,
    pub(crate) message: String,
}

impl Commit {
    // For a mark whose place in the history is unknown.
    fn is_newer_than(&self, mark: &Mark) -> bool {
        match &self.write {
            Some(write) => *write > mark.id,
            None => self.at > mark.at,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Blob {
    pub(crate) mode: String,
    pub(crate) id: String,
}

// What each file held at one point in the history; `None` is a file that did not exist.
pub(crate) type Files = BTreeMap<String, Option<Blob>>;

struct Operation {
    id: String,
    at: i64,
    what: String,
    parent: Option<String>,
    command: Option<String>,
    transfer: Option<String>,
    actor: Option<String>,
    actor_kind: Option<String>,
    undoes: Option<String>,
    before: Files,
    after: Files,
}

pub(crate) struct RemoteUndoApply<'a> {
    pub(crate) head: &'a str,
    pub(crate) folder: &'a Folder,
    pub(crate) restore: &'a Contents,
    pub(crate) restore_files: &'a Files,
    pub(crate) current: &'a Contents,
    pub(crate) command_id: &'a TaskUid,
    pub(crate) actor_id: &'a str,
    pub(crate) op_id: &'a str,
    pub(crate) preview_token: &'a str,
    pub(crate) message: &'a str,
}

// The first operation at or below some commit, and the unrecorded changes made after it.
struct Latest {
    operation: Option<Operation>,
    unrecorded: Vec<Mark>,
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
pub(crate) type Contents = BTreeMap<String, Option<Content>>;

/// One recorded change, checked and ready to be undone.
pub struct Undo {
    pub id: String,
    pub at: jiff::Timestamp,
    /// What was recorded for each write of the change, newest first.
    pub changes: Vec<String>,
    /// Files whose newer version it would replace, relative to the project folder.
    pub overwrites: Vec<String>,
    folder: Folder,
    restore: Contents,
    current: Contents,
    to: String,
    // What is left to remember once it is undone.
    pending: Pending,
}

impl Undo {
    pub fn is(&self, id: &str) -> bool {
        id.len() >= SHORTEST_ID && self.id.starts_with(id)
    }

    // Differs once a file in `overwrites` has been edited again.
    pub(crate) fn newer_version(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for path in &self.overwrites {
            (path, bytes_of(self.current.get(path))).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Every file it restores or removes: its text after the undo and its text now.
    pub(crate) fn files(&self) -> impl Iterator<Item = (Option<&[u8]>, Option<&[u8]>)> {
        self.restore.iter().map(|(path, next)| {
            let now = self.current.get(path);
            (bytes_of(Some(next)), bytes_of(now))
        })
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        self.restore.keys().map(String::as_str)
    }

    pub(crate) fn restored_file(&self, path: &str) -> Option<&[u8]> {
        bytes_of(self.restore.get(path))
    }
}

pub(crate) fn bytes_of(content: Option<&Option<Content>>) -> Option<&[u8]> {
    Some(content?.as_ref()?.bytes.as_slice())
}

const SHORTEST_ID: usize = 7;

/// A change to task files between its first file and its commit.
pub struct StartedWrite {
    mark: Option<Mark>,
    pending: Pending,
    // Why the change cannot be recorded, known before it is made.
    failed: Option<GitError>,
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
        let repo_dir = absolute(repo_dir);
        let mut elsewhere = repo_dir.clone().into_os_string();
        elsewhere.push(".unrecorded");
        Self {
            pending: PendingFile::new(repo_dir.join(PENDING_FILE), elsewhere.into()),
            repo_dir,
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
        let repo_dir = absolute(repo_dir);
        // A folder that cannot be told apart may still turn out to be the one with the history.
        let marked = match (&source, &unrelated_history) {
            (None, Some(primary)) => absolute(primary.clone()),
            _ => repo_dir.clone(),
        };
        let elsewhere = absolute(repos.with_file_name("unrecorded"))
            .join(marked.file_name().unwrap_or_default());
        Ok(Self {
            pending: PendingFile::new(marked.join(PENDING_FILE), elsewhere),
            repo_dir,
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
        let out = self.call(index, input, args)?;
        if !out.status.success() {
            return Err(failed_with(args, &out.stderr));
        }
        Ok(out.stdout)
    }

    // Every Git command starts here. The current directory may be gone, and it and the
    // environment may belong to another repository.
    fn command(&self, at: &Path) -> Command {
        let mut git = Command::new("git");
        for name in FOREIGN_VARIABLES {
            git.env_remove(name);
        }
        git.arg("-C").arg(at);
        git
    }

    fn call(
        &self,
        index: Option<&PrivateIndex>,
        input: &str,
        args: &[&str],
    ) -> Result<Output, GitError> {
        let mut git = self.command(&self.work_tree);
        git.arg("--git-dir")
            .arg(&self.repo_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .arg("--literal-pathspecs")
            // A file keeps the spelling it has on disk.
            .args(["-c", "core.precomposeUnicode=false"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(index) = index {
            git.env("GIT_INDEX_FILE", &index.0);
        }
        let failed = |e: std::io::Error| failed_with(args, e.to_string().as_bytes());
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
        let out = out.map_err(failed)?;
        if out.status.success() {
            sent.map_err(failed)?;
        }
        Ok(out)
    }

    fn private_index(&self) -> PrivateIndex {
        let name = format!("cadet-index-{}", TaskUid::generate().as_str());
        PrivateIndex(self.repo_dir.join(name))
    }

    // `None` is a history without commits. Git answers the same for one it cannot read, so that
    // is told apart here.
    pub(crate) fn head(&self) -> Result<Option<String>, GitError> {
        let args = ["rev-parse", "--verify", "-q", "HEAD"];
        let out = self.call(None, "", &args)?;
        if out.status.success() {
            let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            return Ok(Some(id));
        }
        if out.status.code() != Some(1) {
            return Err(failed_with(&args, &out.stderr));
        }
        if has_history(&self.repo_dir) {
            let reason = format!("the history in {} is damaged", self.repo_dir.display());
            return Err(failed_with(&args, reason.as_bytes()));
        }
        Ok(None)
    }

    // The project path must still lead to the work tree, and the work tree must still be the
    // folder the history was chosen for.
    pub(crate) fn check_folder(&self) -> Result<(), GitError> {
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

    pub(crate) fn open_folder(&self) -> Result<Folder, GitError> {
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
            let out = self
                .command(&self.repo_dir)
                .args(["init", "--bare", "--initial-branch=main"])
                .arg(&self.repo_dir)
                .output()
                .map_err(|_| GitError::Unavailable)?;
            if !out.status.success() {
                return Err(failed_with(&["init"], &out.stderr));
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

    /// Notes what is about to change before the first file does, and records the files as they
    /// are. Without the second step a file cadet has never recorded would look newly created by
    /// the write, and undoing the write would delete it.
    pub fn begin(
        &self,
        what: &str,
        paths: Result<Vec<String>, GitError>,
        creates: bool,
    ) -> StartedWrite {
        self.begin_with_origin(what, paths, creates, None, None)
    }

    pub fn begin_with_origin(
        &self,
        what: &str,
        paths: Result<Vec<String>, GitError>,
        creates: bool,
        actor: Option<&str>,
        command: Option<&TaskUid>,
    ) -> StartedWrite {
        let started = self.ensure_init().and_then(|()| self.head());
        let (paths, no_paths) = match paths {
            Ok(paths) => (paths, None),
            Err(e) => (vec![], Some(e)),
        };
        // Without a history of this folder there is nothing an undo could wrongly take back.
        let keeps_history = match &started {
            Err(GitError::Unidentified(_) | GitError::FolderChanged(_)) => {
                self.pending.has_repository()
            }
            _ => true,
        };
        if !keeps_history {
            return StartedWrite {
                mark: None,
                pending: Pending::default(),
                failed: started.err(),
            };
        }
        let mut pending = self.left_behind();
        let place = started
            .as_ref()
            .ok()
            .map(|head| head.clone().unwrap_or_default());
        if let Some(place) = &place {
            pending.place(place);
        }
        let mark = Mark::new_attributed(
            what,
            place,
            &paths,
            creates || no_paths.is_some(),
            actor.map(str::to_owned),
            command.map(|id| id.as_str().to_owned()),
        );
        let marked = Pending {
            writing: Some(mark.clone()),
            ..pending.clone()
        };
        // If this fails, a change that is recorded needs no mark, and `finish` tries again for one
        // that is not.
        let _ = self.pending.save(&marked);
        let recorded = started.and_then(|head| {
            no_paths.map_or(Ok(()), Err)?;
            self.record_on(head, Entry::Snapshot, "snapshot before write", &paths)
        });
        StartedWrite {
            mark: Some(mark),
            pending,
            failed: recorded.err(),
        }
    }

    // Commits in a row that name the same command are undone as one. Returns the commit, or `None`
    // if the write left every file as it was.
    pub fn finish(
        &self,
        write: StartedWrite,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
    ) -> Result<Option<String>, GitError> {
        self.finish_with(write, message, paths, command, None, None)
    }

    pub fn finish_with_actor(
        &self,
        write: StartedWrite,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
        actor: Option<&WriteActor>,
    ) -> Result<Option<String>, GitError> {
        self.finish_with(write, message, paths, command, None, actor)
    }

    pub fn finish_transfer(
        &self,
        write: StartedWrite,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
        transfer_notice: &str,
    ) -> Result<Option<String>, GitError> {
        self.finish_with(write, message, paths, command, Some(transfer_notice), None)
    }

    pub fn finish_transfer_with_actor(
        &self,
        write: StartedWrite,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
        transfer_notice: &str,
        actor: Option<&WriteActor>,
    ) -> Result<Option<String>, GitError> {
        self.finish_with(write, message, paths, command, Some(transfer_notice), actor)
    }

    fn finish_with(
        &self,
        mut write: StartedWrite,
        message: &str,
        paths: Result<Vec<String>, GitError>,
        command: Option<&TaskUid>,
        transfer: Option<&str>,
        actor: Option<&WriteActor>,
    ) -> Result<Option<String>, GitError> {
        // A copy with the same uid can appear while a command runs and be written in place of the
        // file whose earlier state was recorded.
        let paths = paths.and_then(|paths| {
            let mark = write.mark.as_ref();
            match paths
                .iter()
                .find(|path| mark.is_some_and(|mark| !mark.covers(path)))
            {
                Some(path) => Err(GitError::NoFile(format!("{path} appeared meanwhile"))),
                None => Ok(paths),
            }
        });
        if let (Err(_), Some(mark)) = (&paths, &mut write.mark) {
            mark.open_ended = true;
        }
        // Committing a write whose earlier state was not recorded would make undo delete the file.
        let recorded = write
            .failed
            .map_or(Ok(None), Err)
            .and_then(|_: Option<String>| {
                let entry = Entry::Operation {
                    command,
                    write: write.mark.as_ref().map(|mark| mark.id.as_str()),
                    transfer,
                    actor,
                };
                self.record(entry, message, &paths?)
            });
        match (recorded, write.mark) {
            (Err(e), Some(mut mark)) if mark.may_have_happened() => {
                mark.what = message.to_owned();
                Err(match self.keep(write.pending, mark) {
                    Ok(()) => e,
                    Err(unmarked) => {
                        failed_with(&["record"], format!("{e}; {unmarked}").as_bytes())
                    }
                })
            }
            (Err(e), None) => Err(e),
            (recorded, Some(_)) => {
                let _ = self.pending.save(&write.pending);
                Ok(recorded.unwrap_or_default())
            }
            (Ok(commit), None) => Ok(commit),
        }
    }

    // For a write that failed. True if it may have changed something all the same.
    pub(crate) fn abandon(&self, write: StartedWrite, made_a_file: bool) -> Result<bool, GitError> {
        match write.mark {
            Some(mark) if made_a_file || mark.files_changed() => {
                self.keep(write.pending, mark)?;
                Ok(true)
            }
            Some(_) => {
                let _ = self.pending.save(&write.pending);
                Ok(false)
            }
            None => Ok(made_a_file),
        }
    }

    fn keep(&self, mut pending: Pending, mark: Mark) -> Result<(), GitError> {
        pending.add_unrecorded(mark);
        self.pending.save(&pending).map_err(|e| {
            let reason = format!(
                "neither the change nor a note about it could be written: {e} — `undo` would take \
                 back an older change"
            );
            failed_with(&["note"], reason.as_bytes())
        })
    }

    // What earlier commands left, with a change that was cut off counted as unrecorded.
    pub(crate) fn left_behind(&self) -> Pending {
        let mut pending = self.pending.load();
        if let Some(mark) = pending.writing.take()
            && mark.may_have_happened()
            && !self.is_recorded(&mark)
        {
            pending.add_unrecorded(mark);
        }
        pending
    }

    // A command can be killed after its commit and before it removes its mark.
    fn is_recorded(&self, mark: &Mark) -> bool {
        let mut next = self.head().ok().flatten();
        while let Some(id) = next {
            if mark.head.as_ref() == Some(&id) {
                return false;
            }
            let Ok(commit) = self.read_commit(&id) else {
                return false;
            };
            if commit.write.as_ref() == Some(&mark.id) {
                return true;
            }
            if mark.head.is_none() && commit.at < mark.at {
                return false;
            }
            next = commit.parent;
        }
        false
    }

    // Keeps files that something other than an operation rewrote, so that their text can be found
    // in the history and stays out of the next operation.
    pub(crate) fn record_before_reconcile(&self, names: &[String]) -> Vec<(Vec<String>, GitError)> {
        self.record_reconcile_snapshot("snapshot before reconcile", names)
    }

    pub(crate) fn record_rewritten(&self, names: &[String]) -> Vec<(Vec<String>, GitError)> {
        self.record_reconcile_snapshot("snapshot after reconcile", names)
    }

    fn record_reconcile_snapshot(
        &self,
        message: &str,
        names: &[String],
    ) -> Vec<(Vec<String>, GitError)> {
        let mut regular_names = Vec::new();
        let mut regular_paths = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            let full = self.spelled_as_work_tree(absolute(self.work_tree.join(name)));
            match stored(&self.work_tree, &full, name) {
                Ok(Stored::Link(_)) | Err(GitError::Linked(_)) => {
                    errors.push((Vec::new(), GitError::Linked(name.clone())));
                }
                Ok(_) => {
                    regular_names.push(name.clone());
                    regular_paths.push(full.display().to_string());
                }
                Err(err) => errors.push((Vec::new(), err)),
            }
        }
        if !regular_paths.is_empty()
            && let Err(err) = self.record(Entry::Snapshot, message, &regular_paths)
        {
            errors.push((regular_names, err));
        }
        errors
    }

    fn record(
        &self,
        entry: Entry,
        message: &str,
        paths: &[String],
    ) -> Result<Option<String>, GitError> {
        self.ensure_init()?;
        self.record_on(self.head()?, entry, message, paths)
    }

    /// Stages only `paths` — never the whole work tree, which is the user's vault and holds their
    /// own notes as well as cadet's task files. `git add` is not used: it leaves out a file in a
    /// nested repository without a word, and refuses one that is ignored.
    fn record_on(
        &self,
        head: Option<String>,
        entry: Entry,
        message: &str,
        paths: &[String],
    ) -> Result<Option<String>, GitError> {
        let operation = matches!(entry, Entry::Operation { .. });
        if paths.is_empty() && operation {
            return Err(GitError::NoFile("its path is unknown".into()));
        }
        let entries = self.index_entries(head.as_deref(), operation, paths)?;
        if entries.is_empty() {
            return Ok(None);
        }
        let index = self.private_index();
        if let Some(head) = &head {
            self.run_with(Some(&index), "", &["read-tree", head])?;
        }
        let update = ["update-index", "--add", "--replace", "-z", "--index-info"];
        self.run_with(Some(&index), &entries, &update)?;
        let tree = self.run_with(Some(&index), "", &["write-tree"])?;
        if let Some(head) = &head
            && self.run(&["rev-parse", &format!("{head}^{{tree}}")])? == tree
        {
            return Ok(None);
        }

        let who = format!(
            "cadet <cadet@localhost> {} +0000",
            jiff::Timestamp::now().as_second()
        );
        let parent = head.as_ref().map(|head| format!("parent {head}\n"));
        let header = match entry {
            Entry::Snapshot => format!("{SNAPSHOT_HEADER} 1\n"),
            Entry::Operation {
                command,
                write,
                transfer,
                actor,
            } => {
                commit_header_line(COMMAND_HEADER, command.map(TaskUid::as_str))
                    + &commit_header_line(WRITE_HEADER, write)
                    + &commit_header_line(TRANSFER_HEADER, transfer)
                    + &commit_header_line(ACTOR_HEADER, actor.map(WriteActor::id))
                    + &commit_header_line(
                        ACTOR_KIND_HEADER,
                        actor.map(|a| a.kind().as_header_value()),
                    )
            }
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
        Ok(Some(commit.trim().to_owned()))
    }

    // One line for `git update-index --index-info` per file: how it is stored now.
    fn index_entries(
        &self,
        head: Option<&str>,
        operation: bool,
        paths: &[String],
    ) -> Result<String, GitError> {
        let mut files = Vec::new();
        let mut entries = String::new();
        let mut absent = Files::new();
        for path in paths {
            let full = self.spelled_as_work_tree(absolute(PathBuf::from(path)));
            let name = self.name_in_tree(&full)?;
            match stored(&self.work_tree, &full, path)? {
                Stored::Nothing => {
                    absent.insert(name, None);
                }
                Stored::Link(_) if operation => return Err(GitError::Linked(path.clone())),
                Stored::Link(target) => {
                    let id = self.run_with(None, &target, &["hash-object", "-w", "--stdin"])?;
                    entries += &format!("120000 {}\t{name}\0", id.trim());
                }
                Stored::File { executable } => files.push((full, name, executable)),
            }
        }
        if !files.is_empty() {
            let wanted: String = files.iter().map(|(full, ..)| quoted(full)).collect();
            let hash = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
            let ids = self.run_with(None, &wanted, &hash)?;
            let ids: Vec<&str> = ids.lines().collect();
            if ids.len() != files.len() {
                return Err(failed_with(&hash, b"not every file was read"));
            }
            for ((_, name, executable), id) in files.iter().zip(ids) {
                let mode = if *executable { "100755" } else { "100644" };
                entries += &format!("{mode} {id}\t{name}\0");
            }
        }
        if !absent.is_empty() {
            let recorded = head
                .map(|head| self.files_at(head, &absent))
                .transpose()?
                .unwrap_or(absent);
            for (name, blob) in recorded {
                match blob {
                    Some(blob) => entries += &format!("0 {}\t{name}\0", blob.id),
                    None if operation => return Err(GitError::NoFile(name)),
                    None => {}
                }
            }
        }
        Ok(entries)
    }

    // The project path may lead through a link that the work tree's own path has resolved.
    fn spelled_as_work_tree(&self, path: PathBuf) -> PathBuf {
        if path.starts_with(&self.work_tree) {
            return path;
        }
        let resolved = path
            .parent()
            .and_then(|folder| folder.canonicalize().ok())
            .zip(path.file_name())
            .map(|(folder, name)| folder.join(name));
        resolved.unwrap_or(path)
    }

    fn name_in_tree(&self, path: &Path) -> Result<String, GitError> {
        let outside = || GitError::NoFile(format!("{} is outside the project", path.display()));
        let name = path.strip_prefix(&self.work_tree).map_err(|_| outside())?;
        let parts: Option<Vec<&str>> = name.iter().map(|part| part.to_str()).collect();
        parts.map(|parts| parts.join("/")).ok_or_else(outside)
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

    pub(crate) fn read_commit(&self, id: &str) -> Result<Commit, GitError> {
        let raw = self.run(&["cat-file", "commit", id])?;
        Ok(parse_commit(&raw))
    }

    pub(crate) fn read_commit_chain(&self, head: &str) -> Result<Vec<(String, Commit)>, GitError> {
        let listed = self.run(&["rev-list", "--first-parent", "--reverse", head])?;
        let ids: Vec<String> = listed
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let args = ["cat-file", "--batch"];
        let wanted: String = ids.iter().map(|id| format!("{id}\n")).collect();
        let found = self.run_for_bytes(None, &wanted, &args)?;
        let mut rest = found.as_slice();
        ids.into_iter()
            .map(|id| {
                let bytes =
                    next_object(&mut rest, &id, "commit").ok_or_else(|| GitError::Failed {
                        args: args.map(str::to_owned).to_vec(),
                        stderr: format!("commit {id} cannot be read"),
                    })?;
                let raw = String::from_utf8_lossy(bytes);
                Ok((id, parse_commit(&raw)))
            })
            .collect()
    }

    pub(crate) fn diffs_range(
        &self,
        parent_of_first: &str,
        head: &str,
    ) -> Result<BTreeMap<String, (Files, Files)>, GitError> {
        let range = format!("{parent_of_first}..{head}");
        let raw = self.run(&[
            "log",
            "--first-parent",
            "-m",
            "--reverse",
            "--raw",
            "-z",
            "--no-abbrev",
            "--no-renames",
            "--format=%x1e%H",
            &range,
        ])?;
        let tokens: Vec<&str> = raw.split_terminator('\0').collect();
        let mut diffs: BTreeMap<String, (Files, Files)> = BTreeMap::new();
        let mut current: Option<String> = None;
        let mut i = 0;
        while i < tokens.len() {
            let trimmed = tokens[i].trim_start_matches('\n');
            if let Some(id) = trimmed.strip_prefix('\x1e') {
                current = Some(id.to_owned());
                diffs.entry(id.to_owned()).or_default();
                i += 1;
                continue;
            }
            let Some(commit_id) = current.as_deref() else {
                i += 1;
                continue;
            };
            let Some(rest) = trimmed.strip_prefix(':') else {
                i += 1;
                continue;
            };
            let Some(path) = tokens.get(i + 1) else {
                break;
            };
            let words: Vec<&str> = rest.split(' ').collect();
            if let [old_mode, new_mode, old, new, ..] = words[..] {
                let entry = diffs.entry(commit_id.to_owned()).or_default();
                entry
                    .0
                    .insert((*path).to_owned(), parse_blob(old_mode, old));
                entry
                    .1
                    .insert((*path).to_owned(), parse_blob(new_mode, new));
            }
            i += 2;
        }
        Ok(diffs)
    }

    pub(crate) fn read_blobs(
        &self,
        ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let args = ["cat-file", "--batch"];
        let wanted: String = ids.iter().map(|id| format!("{id}\n")).collect();
        let found = self.run_for_bytes(None, &wanted, &args)?;
        let mut rest = found.as_slice();
        ids.iter()
            .map(|id| {
                let bytes = next_blob(&mut rest, id).ok_or_else(|| GitError::Failed {
                    args: args.map(str::to_owned).to_vec(),
                    stderr: format!("blob {id} cannot be read"),
                })?;
                Ok((id.clone(), bytes.to_vec()))
            })
            .collect()
    }

    fn latest(&self, from: &str, marks: &[Mark]) -> Result<Latest, GitError> {
        let mut unrecorded: Vec<Mark> = Vec::new();
        let mut next = Some(from.to_owned());
        while let Some(id) = next {
            let commit = self.read_commit(&id)?;
            let made_here = marks.iter().filter(|mark| match &mark.head {
                Some(head) => *head == id,
                None => !commit.is_newer_than(mark),
            });
            for mark in made_here {
                if !unrecorded.contains(mark) {
                    unrecorded.push(mark.clone());
                }
            }
            if !commit.snapshot {
                let (before, after) = match &commit.parent {
                    Some(parent) => self.files_changed(parent, &id)?,
                    None => Default::default(),
                };
                let operation = Operation {
                    id,
                    at: commit.at,
                    what: commit.message,
                    parent: commit.parent,
                    command: commit.command,
                    transfer: commit.transfer,
                    actor: commit.actor,
                    actor_kind: commit.actor_kind,
                    undoes: commit.undoes,
                    before,
                    after,
                };
                return Ok(Latest {
                    operation: Some(operation),
                    unrecorded,
                });
            }
            next = commit.parent;
        }
        Ok(Latest {
            operation: None,
            unrecorded: marks.to_vec(),
        })
    }

    // Leaves a mark without a place if its commit is no longer part of the history.
    pub(crate) fn placed(&self, marks: &[Mark], head: &str) -> Result<Vec<Mark>, GitError> {
        marks
            .iter()
            .map(|mark| {
                let mut mark = mark.clone();
                if let Some(place) = mark.head.take_if(|place| !place.is_empty()) {
                    let args = ["merge-base", "--is-ancestor", &place, head];
                    if self.call(None, "", &args)?.status.success() {
                        mark.head = Some(place);
                    }
                }
                Ok(mark)
            })
            .collect()
    }

    pub(crate) fn files_changed(
        &self,
        before: &str,
        after: &str,
    ) -> Result<(Files, Files), GitError> {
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
            .filter_map(|[change, path]| {
                let words: Vec<&str> = change.trim_start_matches(':').split(' ').collect();
                let [old_mode, new_mode, old, new, ..] = words[..] else {
                    return None;
                };
                let path = path.to_string();
                Some((
                    (path.clone(), parse_blob(old_mode, old)),
                    (path, parse_blob(new_mode, new)),
                ))
            })
            .unzip())
    }

    pub(crate) fn files_at(&self, commit: &str, wanted: &Files) -> Result<Files, GitError> {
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

    pub(crate) fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    pub(crate) fn work_tree(&self) -> &Path {
        &self.work_tree
    }

    pub(crate) fn tracked_in_head(&self, paths: &[String]) -> Result<Vec<String>, GitError> {
        if paths.is_empty() || !self.repo_dir.join("HEAD").exists() {
            return Ok(Vec::new());
        }
        self.ensure_init()?;
        let Some(head) = self.head()? else {
            return Ok(Vec::new());
        };
        let mut by_name: Vec<(String, String)> = Vec::new();
        let mut wanted = Files::new();
        for path in paths {
            let full = self.spelled_as_work_tree(absolute(PathBuf::from(path)));
            if let Ok(name) = self.name_in_tree(&full) {
                wanted.insert(name.clone(), None);
                by_name.push((name, path.clone()));
            }
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let recorded = self.files_at(&head, &wanted)?;
        Ok(by_name
            .into_iter()
            .filter(|(name, _)| recorded.get(name).is_some_and(Option::is_some))
            .map(|(_, path)| path)
            .collect())
    }

    pub fn can_undo(&self) -> bool {
        if !self.repo_dir.join("HEAD").exists() {
            return false;
        }
        let Ok(Some(head)) = self.head() else {
            return false;
        };
        self.latest(&head, &[]).is_ok_and(|latest| {
            latest.operation.is_some_and(|last| {
                last.parent.is_some() && last.transfer.is_none() && last.undoes.is_none()
            })
        })
    }

    /// Finds the last operation and checks that undoing it would lose nothing, without changing
    /// a task file. `force` accepts a change that was not recorded and files that were edited
    /// since; those edits are committed first and stay reachable in the reflog.
    pub fn plan_undo(&self, force: bool) -> Result<Undo, GitError> {
        self.plan_undo_filtered(force, None)
    }

    pub(crate) fn plan_undo_filtered(
        &self,
        force: bool,
        filter: Option<&TaskPathFilter>,
    ) -> Result<Undo, GitError> {
        self.ensure_init()?;
        let folder = self.open_folder()?;
        let mut pending = self.left_behind();
        let head = self.head()?;
        let marks = match &head {
            Some(head) => self.placed(&pending.unrecorded, head)?,
            None => pending.unrecorded.clone(),
        };
        let latest = match &head {
            Some(head) => self.latest(head, &marks)?,
            None => Latest {
                operation: None,
                unrecorded: marks.clone(),
            },
        };
        if let Some(mark) = latest.unrecorded.iter().max_by_key(|mark| &mark.id)
            && !force
        {
            return Err(GitError::Unrecorded {
                what: mark.what.clone(),
                at: timestamp(mark.at),
            });
        }
        let (Some(head), Some(last)) = (head, latest.operation) else {
            return Err(self.nothing_to_undo());
        };
        if let Some(detail) = last.transfer {
            return Err(GitError::TransferCannotUndo { detail });
        }
        if last.undoes.is_some() {
            return Err(GitError::RemoteUndoCannotUndo);
        }
        let Some(mut to) = last.parent else {
            return Err(self.nothing_to_undo());
        };
        let crossed = |mark: &Mark| latest.unrecorded.iter().any(|other| other.id == mark.id);
        let below: Vec<Mark> = marks.into_iter().filter(|mark| !crossed(mark)).collect();
        let (mut before, mut after) = (last.before, last.after);
        let mut changes = vec![last.what];
        while last.command.is_some()
            && let older = self.latest(&to, &below)?
            && older.unrecorded.is_empty()
            && let Some(older) = older.operation
            && older.command == last.command
            && older.actor == last.actor
            && older.actor_kind == last.actor_kind
            && older.transfer.is_none()
            && older.undoes.is_none()
            // Otherwise something else changed a file between the two writes.
            && older.after.iter().all(|(path, left)| before.get(path).is_none_or(|b| b == left))
        {
            before.extend(older.before);
            for (path, blob) in older.after {
                after.entry(path).or_insert(blob);
            }
            changes.push(older.what);
            to = older.parent.ok_or(GitError::StartsHistory)?;
        }
        if let Some(filter) = filter {
            let excluded: Vec<String> = before
                .keys()
                .filter(|path| path.as_str() != "project.toml" && !filter.matches(path))
                .cloned()
                .collect();
            if !excluded.is_empty() {
                return Err(GitError::ExcludedByFilter(excluded));
            }
        }
        check_undo(&folder, &before, &self.files_at(&head, &before)?)?;

        let current = read_current(&folder, before.keys())?;
        let changed: Vec<String> = self
            .read_back(&after)?
            .into_iter()
            .filter(|(path, written)| current.get(path) != Some(written))
            .map(|(path, _)| path)
            .collect();
        if !changed.is_empty() && !force {
            return Err(GitError::ChangedSince(changed));
        }
        let restore = self.read_back(&before)?;
        pending.unrecorded.retain(|mark| !crossed(mark));
        Ok(Undo {
            id: last.id,
            at: timestamp(last.at),
            changes,
            overwrites: changed,
            folder,
            restore,
            current,
            to,
            pending,
        })
    }

    pub fn carry_out(&self, undo: &Undo) -> Result<(), GitError> {
        let paths: Vec<String> = undo
            .current
            .keys()
            .map(|path| self.work_tree.join(path).display().to_string())
            .collect();
        self.record(Entry::Snapshot, "snapshot before undo", &paths)?;
        let Some(head) = self.head()? else {
            return Err(self.nothing_to_undo());
        };
        let wanted = undo.current.keys().map(|path| (path.clone(), None));
        let recorded = self.read_back(&self.files_at(&head, &wanted.collect())?)?;
        if recorded != undo.current {
            let changed = recorded
                .into_iter()
                .filter(|(path, content)| undo.current.get(path) != Some(content));
            return Err(GitError::ChangedSince(
                changed.map(|(path, _)| path).collect(),
            ));
        }
        self.check_folder()?;
        self.apply(undo, &head)
    }

    // Files change only through the open folder, never through its path, which may lead
    // elsewhere by now.
    fn apply(&self, undo: &Undo, head: &str) -> Result<(), GitError> {
        let mut done = Contents::new();
        let undone = put(&undo.folder, &undo.restore, &undo.current, &mut done)
            .and_then(|()| self.move_head(&undo.to, head, "undo"));
        if let Err(cause) = undone {
            let recovery = done
                .keys()
                .filter_map(|path| Some((path.clone(), undo.current.get(path)?.clone())))
                .collect();
            return Err(match put_all_possible(&undo.folder, &recovery, &done) {
                Ok(()) => cause,
                Err(recovery) => GitError::NotRecovered {
                    cause: Box::new(cause),
                    recovery: Box::new(recovery),
                    commit: head.to_owned(),
                    repo: self.repo_dir.clone(),
                },
            });
        }
        // A mark left here only makes the next undo ask for `--force` once more.
        let _ = self.pending.save(&undo.pending);
        let _ = self.refresh_index(Some(head), &undo.to);
        Ok(())
    }

    pub(crate) fn apply_remote_undo(&self, req: RemoteUndoApply<'_>) -> Result<String, GitError> {
        self.check_folder()?;
        let Some(live_head) = self.head()? else {
            return Err(self.nothing_to_undo());
        };
        if live_head != req.head {
            return Err(GitError::NotLast {
                given: req.head.to_owned(),
                last: live_head,
            });
        }
        let wanted: Files = req
            .restore
            .keys()
            .map(|path| (path.clone(), None))
            .collect();
        let recorded_at_head = self.files_at(&live_head, &wanted)?;
        let recorded = self.read_back(&recorded_at_head)?;
        if recorded != *req.current {
            let changed = recorded
                .into_iter()
                .filter(|(path, content)| req.current.get(path) != Some(content))
                .map(|(path, _)| path)
                .collect();
            return Err(GitError::ChangedSince(changed));
        }

        let mut entries = String::new();
        for (path, before) in req.restore_files {
            match before {
                Some(blob) => {
                    if blob.mode == "120000" {
                        return Err(GitError::Linked(path.clone()));
                    }
                    entries += &format!("{} {}\t{path}\0", blob.mode, blob.id);
                }
                None => match recorded_at_head.get(path).and_then(Option::as_ref) {
                    Some(old) => entries += &format!("0 {}\t{path}\0", old.id),
                    None => return Err(GitError::NoFile(path.clone())),
                },
            }
        }

        let paths: Vec<String> = req
            .restore
            .keys()
            .map(|path| self.work_tree.join(path).display().to_string())
            .collect();
        let mut pending = self.left_behind();
        pending.place(&live_head);
        let mark = Mark::new_attributed(
            req.message,
            Some(live_head.clone()),
            &paths,
            false,
            Some(req.actor_id.to_owned()),
            Some(req.command_id.as_str().to_owned()),
        );
        let marked = Pending {
            writing: Some(mark.clone()),
            ..pending.clone()
        };
        self.pending
            .save(&marked)
            .map_err(|e| failed_with(&["pending"], e.to_string().as_bytes()))?;

        let mut done = Contents::new();
        let applied = put(req.folder, req.restore, req.current, &mut done).and_then(|()| {
            let index = self.private_index();
            self.run_with(Some(&index), "", &["read-tree", &live_head])?;
            self.run_with(
                Some(&index),
                &entries,
                &["update-index", "--add", "--replace", "-z", "--index-info"],
            )?;
            let tree = self.run_with(Some(&index), "", &["write-tree"])?;
            if self.run(&["rev-parse", &format!("{live_head}^{{tree}}")])? == tree {
                return Err(failed_with(
                    &["remote-undo"],
                    b"compensating commit produced no tree change",
                ));
            }
            let who = format!(
                "cadet <cadet@localhost> {} +0000",
                jiff::Timestamp::now().as_second()
            );
            let header = commit_header_line(UNDOES_HEADER, Some(req.command_id.as_str()))
                + &commit_header_line(UNDO_ACTOR_HEADER, Some(req.actor_id))
                + &commit_header_line(UNDO_OP_HEADER, Some(req.op_id))
                + &commit_header_line(UNDO_PREVIEW_HEADER, Some(req.preview_token))
                + &commit_header_line(WRITE_HEADER, Some(mark.id.as_str()));
            let commit_body = format!(
                "tree {}\nparent {live_head}\nauthor {who}\ncommitter {who}\n{header}\n{}\n",
                tree.trim(),
                req.message.replace('\0', " "),
            );
            let commit = self.run_with(
                None,
                &commit_body,
                &["hash-object", "-t", "commit", "-w", "--stdin"],
            )?;
            let commit_id = commit.trim().to_owned();
            self.check_folder()?;
            self.move_head(&commit_id, &live_head, "commit")?;
            let _ = self.refresh_index(Some(&live_head), &commit_id);
            Ok(commit_id)
        });
        match applied {
            Ok(commit_id) => {
                let _ = self.pending.save(&pending);
                Ok(commit_id)
            }
            Err(cause) => {
                if done.is_empty() {
                    let _ = self.pending.save(&pending);
                    return Err(cause);
                }
                let recovery: Contents = done
                    .keys()
                    .filter_map(|path| Some((path.clone(), req.current.get(path)?.clone())))
                    .collect();
                match put_all_possible(req.folder, &recovery, &done) {
                    Ok(()) => {
                        let _ = self.pending.save(&pending);
                        Err(cause)
                    }
                    Err(recovery_err) => {
                        let _ = self.keep(pending, mark);
                        Err(GitError::NotRecovered {
                            cause: Box::new(cause),
                            recovery: Box::new(recovery_err),
                            commit: live_head,
                            repo: self.repo_dir.clone(),
                        })
                    }
                }
            }
        }
    }

    pub(crate) fn read_back(&self, files: &Files) -> Result<Contents, GitError> {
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

fn commit_header_line(header: &str, value: Option<&str>) -> String {
    value
        .map(|val| {
            let clean = val.replace(['\r', '\n', '\0'], " ");
            format!("{header} {clean}\n")
        })
        .unwrap_or_default()
}

fn parse_commit(raw: &str) -> Commit {
    let (headers, message) = raw.split_once("\n\n").unwrap_or((raw, ""));
    let header = |name: &str| {
        headers
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .map(str::to_owned)
    };
    let mut malformed_headers = false;
    let mut unique_header = |name: &str| {
        let mut matches = headers
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
        let first = matches.next().map(str::to_owned);
        if matches.next().is_some() {
            malformed_headers = true;
        }
        first
    };
    let snapshot = unique_header(SNAPSHOT_HEADER).is_some();
    let command = unique_header(COMMAND_HEADER);
    let write = unique_header(WRITE_HEADER);
    let transfer = unique_header(TRANSFER_HEADER);
    let actor = unique_header(ACTOR_HEADER);
    let actor_kind = unique_header(ACTOR_KIND_HEADER);
    let undoes = unique_header(UNDOES_HEADER);
    let undo_actor = unique_header(UNDO_ACTOR_HEADER);
    let undo_op = unique_header(UNDO_OP_HEADER);
    let undo_preview = unique_header(UNDO_PREVIEW_HEADER);
    let has_undo =
        undoes.is_some() || undo_actor.is_some() || undo_op.is_some() || undo_preview.is_some();
    if snapshot && (actor.is_some() || actor_kind.is_some() || has_undo) {
        malformed_headers = true;
    }
    if has_undo
        && (undoes.is_none()
            || actor.is_some()
            || actor_kind.is_some()
            || command.is_some()
            || transfer.is_some())
    {
        malformed_headers = true;
    }
    let at = header("committer").and_then(|who| who.rsplit(' ').nth(1)?.parse().ok());
    Commit {
        parent: header("parent"),
        snapshot,
        command,
        write,
        transfer,
        actor,
        actor_kind,
        undoes,
        undo_actor,
        undo_op,
        undo_preview,
        malformed_headers,
        at: at.unwrap_or_default(),
        message: message.trim_end().to_owned(),
    }
}

fn parse_blob(mode: &str, id: &str) -> Option<Blob> {
    let exists = mode.bytes().any(|digit| digit != b'0');
    exists.then(|| Blob {
        mode: mode.to_owned(),
        id: id.to_owned(),
    })
}

// One answer of `git cat-file --batch`: a line with the ID, type and size, then the contents.
fn next_object<'a>(rest: &mut &'a [u8], id: &str, kind: &str) -> Option<&'a [u8]> {
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let about = std::str::from_utf8(&rest[..end]).ok()?;
    let size: usize = about
        .strip_prefix(id)?
        .strip_prefix(' ')?
        .strip_prefix(kind)?
        .strip_prefix(' ')?
        .parse()
        .ok()?;
    let start = end + 1;
    let bytes = rest.get(start..start.checked_add(size)?)?;
    *rest = rest.get(start + size + 1..)?;
    Some(bytes)
}

fn next_blob<'a>(rest: &mut &'a [u8], id: &str) -> Option<&'a [u8]> {
    next_object(rest, id, "blob")
}

fn put_one(folder: &Folder, path: &str, content: Option<&Content>) -> Result<(), GitError> {
    let (what, done) = match content {
        Some(content) => ("restore", folder.write(Path::new(path), content)),
        None => ("remove", folder.remove(Path::new(path))),
    };
    done.map_err(|e| failed_with(&[what, path], e.to_string().as_bytes()))
}

pub(crate) fn read_current<'a>(
    folder: &Folder,
    paths: impl Iterator<Item = &'a String>,
) -> Result<Contents, GitError> {
    paths
        .map(|path| match folder.read(Path::new(path)) {
            Ok(content) => Ok((path.clone(), content)),
            Err(e) => Err(GitError::Blocked {
                path: path.clone(),
                reason: e.to_string(),
            }),
        })
        .collect()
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

// Looks at each file once more right before it changes it: another program may have saved it.
fn put_if_unchanged(
    folder: &Folder,
    path: &str,
    content: Option<&Content>,
    expected: &Contents,
) -> Result<(), GitError> {
    let now = folder
        .read(Path::new(path))
        .map_err(|e| failed_with(&["read", path], e.to_string().as_bytes()))?;
    if Some(&now) != expected.get(path) {
        return Err(GitError::ChangedSince(vec![path.to_owned()]));
    }
    put_one(folder, path, content)
}

// Putting a file back where nothing is any more loses nothing.
fn put_back(
    folder: &Folder,
    path: &str,
    content: Option<&Content>,
    expected: &Contents,
) -> Result<(), GitError> {
    match folder.read(Path::new(path)) {
        Ok(None) => put_one(folder, path, content),
        _ => put_if_unchanged(folder, path, content, expected),
    }
}

fn put(
    folder: &Folder,
    contents: &Contents,
    expected: &Contents,
    done: &mut Contents,
) -> Result<(), GitError> {
    ordered(contents).try_for_each(|(path, content)| {
        put_if_unchanged(folder, path, content, expected)?;
        done.insert(path.to_owned(), content.cloned());
        Ok(())
    })
}

fn put_all_possible(
    folder: &Folder,
    contents: &Contents,
    expected: &Contents,
) -> Result<(), GitError> {
    ordered(contents)
        .map(|(path, content)| put_back(folder, path, content, expected))
        .fold(Ok(()), Result::and)
}

fn failed_with(args: &[&str], stderr: &[u8]) -> GitError {
    GitError::Failed {
        args: args.iter().map(|arg| arg.to_string()).collect(),
        stderr: String::from_utf8_lossy(stderr).trim().to_string(),
    }
}

enum Stored {
    Nothing,
    File { executable: bool },
    Link(String),
}

fn stored(root: &Path, path: &Path, shown: &str) -> Result<Stored, GitError> {
    let failed = |e: std::io::Error| failed_with(&["read", shown], e.to_string().as_bytes());
    let about = |path: &Path| match path.symlink_metadata() {
        Ok(about) => Ok(Some(about)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        Err(e) => Err(failed(e)),
    };
    for folder in path
        .ancestors()
        .skip(1)
        .take_while(|folder| *folder != root)
    {
        if about(folder)?.is_some_and(|about| about.is_symlink()) {
            return Err(GitError::Linked(shown.to_owned()));
        }
    }
    let Some(about) = about(path)? else {
        return Ok(Stored::Nothing);
    };
    if about.is_symlink() {
        let target = std::fs::read_link(path).map_err(failed)?;
        let target = target
            .to_str()
            .ok_or_else(|| GitError::Linked(shown.to_owned()))?;
        return Ok(Stored::Link(target.to_owned()));
    }
    if about.is_dir() {
        return Err(GitError::NoFile(format!("{shown} is a folder")));
    }
    #[cfg(unix)]
    let executable = std::os::unix::fs::MetadataExt::mode(&about) & 0o100 != 0;
    #[cfg(not(unix))]
    let executable = false;
    Ok(Stored::File { executable })
}

// Git reads one path per line and unquotes one that starts with a quotation mark.
fn quoted(path: &Path) -> String {
    let mut line = String::from("\"");
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'"' | b'\\' => line.extend(['\\', char::from(*byte)]),
            b' '..=b'~' => line.push(char::from(*byte)),
            _ => line += &format!("\\{byte:03o}"),
        }
    }
    line + "\"\n"
}

pub(crate) fn check_undo_paths(
    folder: &Folder,
    files: &Files,
    recorded: &Files,
) -> Result<(), GitError> {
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
    Ok(())
}

// Everything that can be known to fail is found here, before the first file changes.
fn check_undo(folder: &Folder, files: &Files, recorded: &Files) -> Result<(), GitError> {
    check_undo_paths(folder, files, recorded)?;
    let blocked = |path: &str, reason: String| GitError::Blocked {
        path: path.to_owned(),
        reason,
    };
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

    impl GitNet {
        fn record_before_write(&self, paths: &[String]) -> Result<(), GitError> {
            self.record(Entry::Snapshot, "snapshot before write", paths)?;
            Ok(())
        }

        fn commit(&self, message: &str, paths: &[String]) -> Result<(), GitError> {
            self.commit_for_command(message, paths, None)
        }

        fn commit_for_command(
            &self,
            message: &str,
            paths: &[String],
            command: Option<&TaskUid>,
        ) -> Result<(), GitError> {
            let write = None;
            let transfer = None;
            self.record(
                Entry::Operation {
                    command,
                    write,
                    transfer,
                    actor: None,
                },
                message,
                paths,
            )?;
            Ok(())
        }

        fn undo(&self) -> Result<(), GitError> {
            self.carry_out(&self.plan_undo(false)?)
        }
    }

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

    // Versions from before the marks commit without one and never look at the file.
    #[test]
    fn a_mark_holds_its_place_while_an_older_version_records_and_undoes() {
        for undone in [0, 2] {
            let (_repo, tree, g) = setup();
            let [ours, theirs] = ["ours.md", "theirs.md"].map(|name| tree.path().join(name));
            let named = |path: &Path| vec![path.display().to_string()];
            for text in ["one\n", "two\n", "three\n"] {
                std::fs::write(&theirs, text).unwrap();
                g.commit(text, &named(&theirs)).unwrap();
            }
            std::fs::write(&ours, "before\n").unwrap();
            drop(g.begin("cut off", Ok(named(&ours)), false));
            std::fs::write(&ours, "after\n").unwrap();

            let head = g.head().unwrap().unwrap();
            for _ in 0..undone {
                let to = g.run(&["rev-parse", "HEAD~1"]).unwrap();
                let from = g.head().unwrap().unwrap();
                g.move_head(to.trim(), &from, "undo").unwrap();
            }
            assert_eq!(g.head().unwrap().unwrap() == head, undone == 0);
            if undone > 0 {
                // Only the time in whole seconds still tells where the mark belongs.
                std::thread::sleep(std::time::Duration::from_millis(1100));
            }
            let before = std::fs::read_to_string(&theirs).unwrap();
            g.record_before_write(&named(&theirs)).unwrap();
            std::fs::write(&theirs, "by the older version\n").unwrap();
            g.commit("older version", &named(&theirs)).unwrap();

            g.undo().unwrap();
            assert_eq!(std::fs::read_to_string(&theirs).unwrap(), before);
            let refused = g.undo();
            assert!(
                matches!(&refused, Err(GitError::Unrecorded { what, .. }) if what == "cut off"),
                "{refused:?}"
            );
            assert_eq!(std::fs::read_to_string(&ours).unwrap(), "after\n");
        }
    }

    #[test]
    fn a_write_whose_file_cannot_be_named_counts_as_unrecorded() {
        let (_repo, tree, g) = setup();
        let f = tree.path().join("a.md");
        let named = vec![f.display().to_string()];
        for text in ["one\n", "two\n"] {
            std::fs::write(&f, text).unwrap();
            g.commit(text, &named).unwrap();
        }
        let unknown = || Err(GitError::NoFile("the folder cannot be read".into()));
        let write = g.begin("lost", unknown(), false);
        assert!(g.finish(write, "lost", unknown(), None).is_err());
        assert!(matches!(g.undo(), Err(GitError::Unrecorded { .. })));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "two\n");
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

            let undo = g.plan_undo(false).unwrap();
            std::fs::rename(&tree, &aside).unwrap();
            std::fs::rename(&other, &tree).unwrap();
            if fails {
                std::fs::write(dir.path().join("repo/refs/heads/main.lock"), "").unwrap();
            }
            let head = g.head().unwrap().unwrap();
            assert_eq!(g.apply(&undo, &head).is_err(), fails);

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
    fn a_hand_edit_between_two_writes_of_one_command_is_kept() {
        let (_repo, tree, g) = setup();
        let path = tree.path().join("a.md");
        let command = TaskUid::generate();
        std::fs::write(&path, "before\n").unwrap();
        write_for(&g, "one", &path, "first\n", Some(&command));
        std::fs::write(&path, "first\nby hand\n").unwrap();
        write_for(&g, "two", &path, "second\nby hand\n", Some(&command));

        g.undo().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nby hand\n");
        assert!(matches!(g.undo(), Err(GitError::ChangedSince(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nby hand\n");
    }

    #[test]
    fn a_write_to_another_file_than_the_noted_one_counts_as_unrecorded() {
        let (_repo, tree, g) = setup();
        let [noted, copy] = ["b.md", "a.md"].map(|name| tree.path().join(name));
        let named = |path: &Path| Ok(vec![path.display().to_string()]);
        for path in [&noted, &copy] {
            std::fs::write(path, "before\n").unwrap();
        }
        write(&g, "older", &noted, "older\n");

        let started = g.begin("set", named(&noted), false);
        std::fs::write(&copy, "changed\n").unwrap();
        assert!(g.finish(started, "set", named(&copy), None).is_err());
        assert!(matches!(g.undo(), Err(GitError::Unrecorded { .. })));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "changed\n");
        assert_eq!(std::fs::read_to_string(&noted).unwrap(), "older\n");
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
    fn a_forced_undo_keeps_a_newer_edit_in_the_history() {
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

        assert!(matches!(g.undo(), Err(GitError::ChangedSince(files)) if files == ["a.md"]));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "uncommitted\n");
        g.carry_out(&g.plan_undo(true).unwrap()).unwrap();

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

    #[cfg(unix)]
    #[test]
    fn reconcile_snapshot_preserves_stored_errors_and_records_regular_files_in_mixed_batch() {
        let (_repo, tree, g) = setup();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target.md");
        std::fs::write(&target, "---\nstate: todo\n---\n").unwrap();

        let regular = b"---\nstate: todo\n---\nregular bytes\n";
        std::fs::write(tree.path().join("regular.md"), regular).unwrap();
        std::os::unix::fs::symlink(&target, tree.path().join("link1.md")).unwrap();
        std::os::unix::fs::symlink(&target, tree.path().join("link2.md")).unwrap();
        std::fs::create_dir(tree.path().join("folder.md")).unwrap();

        let errors = g.record_before_reconcile(&[
            "regular.md".into(),
            "link1.md".into(),
            "link2.md".into(),
            "folder.md".into(),
        ]);

        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(matches!(&errors[0].1, GitError::Linked(p) if p == "link1.md"));
        assert!(matches!(&errors[1].1, GitError::Linked(p) if p == "link2.md"));
        assert!(matches!(&errors[2].1, GitError::NoFile(msg) if msg.contains("folder.md")));
        assert!(errors.iter().all(|(names, _)| names.is_empty()));

        let saved = g.run(&["show", "HEAD:regular.md"]).unwrap();
        assert_eq!(saved.as_bytes(), regular);
    }
}
