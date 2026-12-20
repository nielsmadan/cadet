import json
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("prepare_release.py")


class PreparationTests(unittest.TestCase):
    def test_workspace_versions_and_lock_are_updated(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "rust-toolchain.toml").write_bytes((SCRIPT.parent.parent / "rust-toolchain.toml").read_bytes())
            manifest = ('[workspace]\nresolver = "3"\nmembers = ["cli", "core"]\n'
                        '[workspace.package]\nversion = "0.1.0"\nedition = "2024"\n'
                        '[workspace.metadata]\nversion = "keep"\n')
            (root / "Cargo.toml").write_text(manifest)
            for name in ("cli", "core"):
                (root / name / "src").mkdir(parents=True)
                (root / name / "src/lib.rs").write_text("")
                (root / name / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion.workspace = true\nedition.workspace = true\n'
                )
            subprocess.run(["cargo", "metadata", "--offline", "--format-version", "1"], cwd=root, capture_output=True, check=True)
            subprocess.run([sys.executable, str(SCRIPT), "9.8.7"], cwd=root, capture_output=True, check=True)
            self.assertEqual((root / "Cargo.toml").read_text(), manifest.replace('version = "0.1.0"', 'version = "9.8.7"'))
            lock = tomllib.loads((root / "Cargo.lock").read_text())
            self.assertEqual({p["name"]: p["version"] for p in lock["package"]}, {"cli": "9.8.7", "core": "9.8.7"})
            metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--offline", "--locked", "--format-version", "1"], cwd=root, text=True))
            self.assertEqual({p["name"]: p["version"] for p in metadata["packages"]}, {"cli": "9.8.7", "core": "9.8.7"})

    def test_missing_version_and_invalid_input_preserve_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Cargo.toml"
            original = '[workspace.package]\nedition = "2024"\n'
            path.write_text(original)
            for version in ("9.8.7", "invalid"):
                with self.subTest(version=version):
                    result = subprocess.run([sys.executable, str(SCRIPT), version], cwd=directory, capture_output=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(path.read_text(), original)


if __name__ == "__main__":
    unittest.main()
