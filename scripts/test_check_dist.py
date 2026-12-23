import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu")


class CheckDistTests(unittest.TestCase):
    def test_version_matches_workspace_and_rejects_mismatch(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            (root / "scripts/build-release.sh").write_bytes((ROOT / "scripts/build-release.sh").read_bytes())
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
            env = dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}")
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


if __name__ == "__main__":
    unittest.main()
