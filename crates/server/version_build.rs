use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "version_format.rs"]
mod version_format;

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn run() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let base = std::env::var("CARGO_PKG_VERSION").unwrap();
    let top = git(&root, &["rev-parse", "--show-toplevel"]);
    let is_repo = top.as_ref().and_then(|p| std::fs::canonicalize(p).ok())
        == std::fs::canonicalize(&root).ok()
        && top.is_some();
    let mut commit = None;
    let mut release = false;
    let mut dirty = false;
    if is_repo {
        commit = git(&root, &["rev-parse", "HEAD"]).filter(|s| s.len() >= 7);
        release = git(&root, &["tag", "--points-at", "HEAD"])
            .is_some_and(|tags| tags.lines().any(|tag| tag == format!("v{base}")));
        dirty = git(
            &root,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=no",
            ],
        )
        .is_some_and(|s| !s.is_empty());
        let mut names = vec![
            "HEAD".to_owned(),
            "packed-refs".to_owned(),
            "refs/tags".to_owned(),
        ];
        if let Some(reference) = git(&root, &["symbolic-ref", "-q", "HEAD"]) {
            names.push(reference);
        }
        for name in &names {
            if let Some(path) = git(&root, &["rev-parse", "--git-path", name]) {
                let path = PathBuf::from(path);
                let path = if path.is_absolute() {
                    path
                } else {
                    root.join(path)
                };
                if path.exists() {
                    println!("cargo:rerun-if-changed={}", path.display());
                } else if name.starts_with("refs/heads/") {
                    let mut parent = path.parent();
                    while let Some(dir) = parent {
                        if dir.exists() {
                            println!("cargo:rerun-if-changed={}", dir.display());
                            break;
                        }
                        parent = dir.parent();
                    }
                }
            }
        }
        for file in ["Cargo.toml", "Cargo.lock"] {
            println!("cargo:rerun-if-changed={}", root.join(file).display());
        }
        if let Ok(crates) = std::fs::read_dir(root.join("crates")) {
            for entry in crates.flatten() {
                let path = entry.path().join("src");
                if entry.file_name() != "desktop" && path.is_dir() {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
            }
        }
    } else {
        let path = root.join("crates/server/archive-version.txt");
        if let Ok(metadata) = std::fs::read_to_string(&path) {
            println!("cargo:rerun-if-changed={}", path.display());
            if let Some((revision, tagged)) = version_format::parse_archive(&metadata, &base) {
                commit = Some(revision.to_owned());
                release = tagged;
            }
        }
    }
    println!(
        "cargo:rustc-env=CADET_VERSION={}",
        version_format::format_version(&base, commit.as_deref(), release, dirty)
    );
}
