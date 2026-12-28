import os
import re
import subprocess
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parent.parent
git_env = {key: value for key, value in os.environ.items() if key not in {
    "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
}}
with (root / "Cargo.toml").open("rb") as manifest:
    version = tomllib.load(manifest)["workspace"]["package"]["version"]


def git(*args):
    try:
        return subprocess.check_output(
            ["git", *args], cwd=root, env=git_env, stderr=subprocess.DEVNULL, text=True
        ).strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def archive_version():
    try:
        metadata = (root / "crates/server/archive-version.txt").read_text(encoding="utf-8")
    except (OSError, UnicodeError):
        return None, False
    commit, separator, refs = metadata.partition("\n")
    if not separator or not re.fullmatch(r"[0-9a-fA-F]{40}|[0-9a-fA-F]{64}", commit):
        return None, False
    return commit, f"tag: v{version}" in refs.rstrip().split(", ")


top = git("rev-parse", "--show-toplevel")
dirty = False
if top and Path(top).resolve() == root:
    commit = git("rev-parse", "HEAD")
    release = False
    if commit:
        tags = git("tag", "--points-at", "HEAD") or ""
        release = f"v{version}" in tags.splitlines()
        dirty = bool(git("--no-optional-locks", "status", "--porcelain", "--untracked-files=no"))
else:
    commit, release = archive_version()
if commit and (not release or dirty):
    version += "+" + commit[:7]
    if dirty:
        version += ".dirty"
print(version)
