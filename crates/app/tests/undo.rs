use cadet_app::{GitError, GitNet};
use cadet_core::TaskUid;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Net {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    tree: PathBuf,
    git: GitNet,
}

fn net() -> Net {
    let dir = tempfile::tempdir().unwrap();
    let (repo, tree) = (dir.path().join("repo"), dir.path().join("tree"));
    std::fs::create_dir(&tree).unwrap();
    let git = GitNet::new(repo.clone(), tree.clone());
    Net {
        _dir: dir,
        repo,
        tree,
        git,
    }
}

impl Net {
    fn write(&self, name: &str, text: &str) {
        let path = self.tree.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn change(&self, names: &[&str], change: impl Fn(&Path)) {
        let paths: Vec<PathBuf> = names.iter().map(|name| self.tree.join(name)).collect();
        let named: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        let write = self.git.begin("change", Ok(named.clone()), false);
        paths.iter().for_each(|path| change(path));
        self.git.finish(write, "change", Ok(named), None).unwrap();
    }

    fn undo(&self) -> Result<(), GitError> {
        self.git.carry_out(&self.git.plan_undo(false)?)
    }

    fn raw(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .arg("--git-dir")
            .arg(&self.repo)
            .arg("--work-tree")
            .arg(&self.tree)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn everything(&self) -> Vec<(PathBuf, Option<String>)> {
        fn walk(folder: &Path, found: &mut Vec<(PathBuf, Option<String>)>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                found.push((path.clone(), std::fs::read_to_string(&path).ok()));
                if path.symlink_metadata().unwrap().is_dir() {
                    walk(&path, found);
                }
            }
        }
        let mut found = vec![];
        walk(&self.tree, &mut found);
        found.sort();
        found
    }

    fn refuses_and_changes_nothing(&self) {
        let (before, head) = (self.everything(), self.raw(&["rev-parse", "HEAD"]));
        let error = self.undo().unwrap_err();
        assert_eq!(self.everything(), before, "{error}");
        assert_eq!(self.raw(&["rev-parse", "HEAD"]), head, "{error}");
    }
}

fn remove(path: &Path) {
    std::fs::remove_file(path).unwrap();
}

fn rewrite(path: &Path) {
    std::fs::write(path, "changed\n").unwrap();
}

#[test]
fn undo_refuses_when_a_file_stands_where_a_folder_was() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("sub/deep/b.md", "b\n");
    n.change(&["a.md", "sub/deep/b.md"], remove);
    std::fs::remove_dir_all(n.tree.join("sub")).unwrap();
    n.write("sub", "written since\n");
    n.refuses_and_changes_nothing();

    remove(&n.tree.join("sub"));
    n.undo().unwrap();
    let read = |name: &str| std::fs::read_to_string(n.tree.join(name)).unwrap();
    assert_eq!([read("a.md"), read("sub/deep/b.md")], ["a\n", "b\n"]);
}

#[test]
fn undo_refuses_when_a_folder_stands_where_a_file_was() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("b.md", "b\n");
    n.change(&["a.md", "b.md"], remove);
    n.write("b.md/inside.md", "written since\n");
    n.refuses_and_changes_nothing();
}

#[test]
fn undo_refuses_to_delete_a_file_written_after_the_one_it_created_was_removed() {
    let n = net();
    n.write("a.md", "a\n");
    n.change(&["a.md"], rewrite);
    n.change(&["sub.md"], rewrite);
    remove(&n.tree.join("sub.md"));
    n.write("sub.md/inside.md", "written since\n");
    n.refuses_and_changes_nothing();
}

#[cfg(unix)]
#[test]
fn undo_never_writes_through_a_linked_folder() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("sub/b.md", "b\n");
    n.write("elsewhere/other.md", "other\n");
    n.change(&["a.md", "sub/b.md"], remove);
    std::fs::remove_dir(n.tree.join("sub")).unwrap();
    std::os::unix::fs::symlink(n.tree.join("elsewhere"), n.tree.join("sub")).unwrap();
    n.refuses_and_changes_nothing();
}

#[cfg(unix)]
#[test]
fn undo_refuses_before_changing_anything_when_one_folder_is_read_only() {
    use std::os::unix::fs::PermissionsExt;
    let n = net();
    n.write("a.md", "a\n");
    n.write("sub/b.md", "b\n");
    n.change(&["a.md", "sub/b.md"], rewrite);
    let mode = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(n.tree.join("sub"), permissions).unwrap();
    };
    mode(0o555);
    if std::fs::write(n.tree.join("sub/probe"), "").is_err() {
        n.refuses_and_changes_nothing();
    }
    mode(0o755);
}

#[cfg(target_os = "macos")]
#[test]
fn an_undo_that_fails_halfway_puts_every_file_back() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("b.md", "b\n");
    n.change(&["a.md", "b.md", "c.md"], rewrite);
    let flag = |flag: &str| {
        let path = n.tree.join("b.md");
        let status = Command::new("chflags").arg(flag).arg(path).status();
        assert!(status.unwrap().success());
    };
    flag("uchg");
    n.refuses_and_changes_nothing();
    flag("nouchg");
    n.undo().unwrap();
    let left = n.everything().into_iter().map(|(_, text)| text.unwrap());
    assert_eq!(left.collect::<Vec<_>>(), ["a\n", "b\n"]);
}

#[test]
fn a_failed_snapshot_is_not_swept_into_the_next_commit() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("b.md", "b\n");
    n.change(&["a.md"], rewrite);
    let lock = n.repo.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    let b = [n.tree.join("b.md").display().to_string()];
    let write = n.git.begin("change", Ok(b.to_vec()), false);
    assert!(n.git.finish(write, "change", Ok(b.to_vec()), None).is_ok());
    remove(&lock);

    n.change(&["a.md"], |path| std::fs::write(path, "again\n").unwrap());
    assert_eq!(n.raw(&["ls-tree", "-r", "--name-only", "HEAD"]), "a.md\n");
    n.undo().unwrap();
    let texts = n.everything().into_iter().map(|(_, text)| text.unwrap());
    assert_eq!(texts.collect::<Vec<_>>(), ["changed\n", "b\n"]);
}

#[test]
fn work_staged_by_hand_stays_staged_and_out_of_cadets_commits() {
    let n = net();
    n.write("a.md", "a\n");
    n.change(&["a.md"], rewrite);
    n.write("mine.md", "mine\n");
    n.raw(&["add", "mine.md"]);
    let staged = || n.raw(&["diff", "--cached", "--name-status", "HEAD"]);
    assert_eq!(staged(), "A\tmine.md\n");

    n.change(&["a.md"], |path| std::fs::write(path, "again\n").unwrap());
    assert_eq!(staged(), "A\tmine.md\n");
    n.undo().unwrap();
    assert_eq!(staged(), "A\tmine.md\n");
    assert_eq!(
        std::fs::read_to_string(n.tree.join("mine.md")).unwrap(),
        "mine\n"
    );
}

#[test]
fn the_history_passes_gits_own_checks() {
    let n = net();
    n.write("a.md", "a\n");
    n.change(&["a.md"], rewrite);
    n.change(&["a.md"], remove);
    n.undo().unwrap();
    n.raw(&["fsck", "--strict", "--no-dangling"]);
    n.raw(&["gc", "--quiet"]);
    n.undo().unwrap();
    assert_eq!(std::fs::read_to_string(n.tree.join("a.md")).unwrap(), "a\n");
}

#[cfg(unix)]
#[test]
fn undo_restores_links_and_executable_files_as_they_were() {
    use std::os::unix::fs::PermissionsExt;
    let n = net();
    let [link, script] = ["link.md", "script.md"].map(|name| n.tree.join(name));
    let executable = || script.metadata().unwrap().permissions().mode() & 0o100 != 0;
    n.write("target.md", "target\n");
    n.write("script.md", "run\n");
    std::os::unix::fs::symlink("target.md", &link).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    n.change(&["link.md", "script.md"], |path| {
        remove(path);
        std::fs::write(path, "changed\n").unwrap();
    });
    assert!(!executable());

    n.undo().unwrap();
    assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("target.md"));
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "run\n");
    assert!(executable());
}

#[test]
fn undo_restores_more_files_than_fit_in_one_pipe() {
    let n = net();
    let names: Vec<String> = (0..2000).map(|i| format!("{i}.md")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for name in &names {
        n.write(name, &format!("{name}\n").repeat(20));
    }
    let before = n.everything();
    n.change(&names, rewrite);
    n.undo().unwrap();
    assert_eq!(n.everything(), before);
}

#[test]
fn undo_deletes_nothing_when_the_earlier_text_cannot_be_read_back() {
    let n = net();
    n.write("a.md", "a\n");
    n.change(&["a.md", "created.md"], rewrite);
    let id = n.raw(&["rev-parse", "HEAD~1:a.md"]);
    let (folder, file) = id.trim().split_at(2);
    let object = n.repo.join("objects").join(folder).join(file);
    let kept = n.repo.join("kept");
    std::fs::rename(&object, &kept).unwrap();
    n.refuses_and_changes_nothing();

    std::fs::rename(&kept, &object).unwrap();
    n.undo().unwrap();
    let texts = n.everything().into_iter().map(|(_, text)| text.unwrap());
    assert_eq!(texts.collect::<Vec<_>>(), ["a\n"]);
}

#[test]
fn content_staged_by_hand_survives_cadets_changes_to_the_same_file() {
    let n = net();
    n.write("a.md", "a\n");
    n.write("b.md", "b\n");
    n.change(&["a.md"], rewrite);
    for name in ["a.md", "b.md", "new.md"] {
        n.write(name, "staged by hand\n");
        n.raw(&["add", name]);
        n.write(name, "in the folder\n");
    }
    let staged = || ["a.md", "b.md", "new.md"].map(|name| n.raw(&["show", &format!(":{name}")]));
    let by_hand = ["staged by hand\n"; 3];

    n.change(&["a.md", "b.md", "new.md"], rewrite);
    assert_eq!(staged(), by_hand);
    n.change(&["a.md", "b.md", "new.md"], remove);
    assert_eq!(staged(), by_hand);
    n.undo().unwrap();
    assert_eq!(staged(), by_hand);
    n.undo().unwrap();
    assert_eq!(staged(), by_hand);
    let texts = n.everything().into_iter().map(|(_, text)| text.unwrap());
    assert_eq!(texts.collect::<Vec<_>>(), ["in the folder\n"; 3]);
}

#[test]
fn cadets_own_changes_leave_nothing_staged() {
    let n = net();
    n.write("a.md", "a\n");
    n.change(&["a.md"], rewrite);
    n.change(&["b.md"], rewrite);
    n.change(&["a.md"], remove);
    n.undo().unwrap();
    assert_eq!(n.raw(&["status", "--porcelain"]), "");
}

#[test]
fn a_batch_that_started_the_history_is_undone_whole_or_not_at_all() {
    let n = net();
    n.write("mine.md", "mine\n");
    let command = TaskUid::generate();
    let create = |name: &str| {
        let paths = [n.tree.join(name).display().to_string()];
        let write = n.git.begin("add", Ok(paths.to_vec()), true);
        n.write(name, "created\n");
        n.git
            .finish(write, "add", Ok(paths.to_vec()), Some(&command))
            .unwrap();
    };
    create("one.md");
    create("two.md");
    n.refuses_and_changes_nothing();
    n.change(&["mine.md"], rewrite);
    n.undo().unwrap();
    n.refuses_and_changes_nothing();
}
