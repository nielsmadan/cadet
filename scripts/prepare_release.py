import re
import subprocess
import sys
from pathlib import Path

if len(sys.argv) != 2 or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", sys.argv[1]):
    raise SystemExit("Expected a three-part release version.")

path = Path("Cargo.toml")
content = path.read_text()
package = re.search(r"(?ms)^\[workspace\.package\]\s*\n(.*?)(?=^\[|\Z)", content)
if package is None:
    raise SystemExit("Cargo.toml has no [workspace.package] section.")
updated, count = re.subn(
    r'^version = "[^"]+"$',
    f'version = "{sys.argv[1]}"',
    package[1],
    flags=re.MULTILINE,
)
if count != 1:
    raise SystemExit("Expected one version in Cargo.toml's [workspace.package] section.")
lock = Path("Cargo.lock")
original_lock = lock.read_bytes()
try:
    path.write_text(content[: package.start(1)] + updated + content[package.end(1) :])
    subprocess.run(
        ["cargo", "update", "--offline", "--workspace"],
        stdout=subprocess.DEVNULL,
        check=True,
    )
except BaseException:
    path.write_text(content)
    lock.write_bytes(original_lock)
    raise
