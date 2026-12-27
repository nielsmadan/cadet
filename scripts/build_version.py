import os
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


top = git("rev-parse", "--show-toplevel")
if top and Path(top).resolve() == root:
    commit = git("rev-parse", "HEAD")
    if commit:
        tags = git("tag", "--points-at", "HEAD") or ""
        dirty = bool(git("--no-optional-locks", "status", "--porcelain", "--untracked-files=no"))
        if f"v{version}" not in tags.splitlines() or dirty:
            version += "+" + commit[:7]
        if dirty:
            version += ".dirty"
print(version)
