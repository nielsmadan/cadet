import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu")


class CheckDistTests(unittest.TestCase):
    def test_expected_version_tracks_git_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in (".gitattributes", "scripts/build_version.py"):
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / name, root / name)
            metadata = root / "crates/server/archive-version.txt"
            metadata.parent.mkdir(parents=True)
            metadata.write_text("$Format:%H$\n$Format:%D$\n")
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n')
            env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
            env.update(HOME=directory, GIT_CONFIG_GLOBAL=str(root / "gitconfig"), GIT_CONFIG_NOSYSTEM="1")
            def run(*args, cwd=root):
                return subprocess.check_output(args, cwd=cwd, env=env, text=True).strip()
            def version(cwd=root):
                return run("python3", "scripts/build_version.py", cwd=cwd)
            def archive_version(revision):
                archive = root / revision
                archive.mkdir()
                data = subprocess.check_output(["git", "archive", revision], cwd=root, env=env)
                subprocess.run(["tar", "-xf", "-"], cwd=archive, input=data, check=True)
                return version(archive)
            self.assertEqual(version(), "0.1.0")
            run("git", "init", "-q")
            run("git", "add", ".gitattributes", "Cargo.toml", "crates", "scripts")
            def commit(message):
                run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                    "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-qm", message)
            commit("initial")
            sha = run("git", "rev-parse", "HEAD")[:7]
            self.assertEqual(version(), "0.1.0+" + sha)
            (root / "untracked").write_text("ignored")
            self.assertEqual(version(), "0.1.0+" + sha)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n# changed\n')
            self.assertEqual(version(), "0.1.0+" + sha + ".dirty")
            run("git", "checkout", "--", "Cargo.toml")
            run("git", "tag", "v0.1.0")
            self.assertEqual(version(), "0.1.0")
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n# changed\n')
            self.assertEqual(version(), "0.1.0+" + sha + ".dirty")
            commit("development")
            run("git", "tag", "v0.1.0-rc1")
            next_sha = run("git", "rev-parse", "HEAD")[:7]
            commit("enclosing checkout")
            self.assertEqual(archive_version("v0.1.0-rc1"), "0.1.0+" + next_sha)
            self.assertEqual(archive_version("v0.1.0"), "0.1.0")

    def test_version_matches_workspace_and_rejects_mismatch(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            (root / "scripts/build-release.sh").write_bytes((ROOT / "scripts/build-release.sh").read_bytes())
            (root / "scripts/build_version.py").write_bytes((ROOT / "scripts/build_version.py").read_bytes())
            (root / "Justfile").write_bytes((ROOT / "Justfile").read_bytes())
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n')
            binaries = root / 'binaries "$(touch injected)'
            for target in TARGETS:
                directory = binaries / f"binary-{target}"
                directory.mkdir(parents=True)
                cli = directory / "cadet"
                cli.write_text('#!/bin/sh\necho "cadet 0.1.0"\n')
                cli.chmod(0o755)
                srv = directory / "cadet-server"
                srv.write_text('#!/bin/sh\necho "cadet-server 0.1.0"\n')
                srv.chmod(0o755)
            tools = root / "bin"
            tools.mkdir()
            lipo = tools / "lipo"
            lipo.write_text('#!/bin/bash\nif [ "$1" = "-info" ]; then exit 0; fi\ncp "$4" "$3"\n')
            lipo.chmod(0o755)
            env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
            env.update(PATH=f"{tools}:{os.environ['PATH']}", HOME=str(root), GIT_CONFIG_GLOBAL=str(root / "gitconfig"), GIT_CONFIG_NOSYSTEM="1")
            def run():
                return subprocess.run(["just", "check-dist", str(binaries)], cwd=root, env=env, capture_output=True, text=True)
            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("dist verified at version 0.1.0", result.stdout)
            original = (root / "dist/SHA256SUMS").read_bytes()
            (binaries / "binary-aarch64-apple-darwin/cadet").write_text('#!/bin/sh\necho "cadet 0.1.1"\n')
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.2.0"\n')
            result = run()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not match workspace version 0.2.0", result.stderr)
            self.assertEqual((root / "dist/SHA256SUMS").read_bytes(), original)
            (binaries / "binary-aarch64-apple-darwin/cadet").write_text('#!/bin/sh\necho "cadet 0.2.0"\n')
            (binaries / "binary-aarch64-apple-darwin/cadet-server").write_text('#!/bin/sh\necho "cadet-server 0.1.9"\n')
            result = run()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not match workspace version 0.2.0", result.stderr)
            self.assertEqual((root / "dist/SHA256SUMS").read_bytes(), original)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n')
            git_env = dict(env, HOME=str(root), GIT_CONFIG_GLOBAL=str(root / "gitconfig"), GIT_CONFIG_NOSYSTEM="1")
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, env=git_env, text=True).strip()
            git("init", "-q")
            git("add", "Cargo.toml", "Justfile", "scripts")
            git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "commit", "-qm", "initial")
            sha = git("rev-parse", "HEAD")[:7]
            for name in ("cadet", "cadet-server"):
                path = binaries / "binary-aarch64-apple-darwin" / name
                path.write_text(f'#!/bin/sh\necho "{name} 0.1.0+{sha}"\n')
            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("dist verified at version 0.1.0+" + sha, result.stdout)


if __name__ == "__main__":
    unittest.main()
