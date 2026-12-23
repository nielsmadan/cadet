import hashlib
import os
import subprocess
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("build-release.sh")
TARGET = "x86_64-unknown-linux-gnu"
ALL_TARGETS = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
]


class BuildReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.repo = Path(self.temp.name)
        (self.repo / "scripts").mkdir()
        (self.repo / "scripts" / "build-release.sh").write_bytes(SCRIPT.read_bytes())
        (self.repo / "dist").mkdir()
        (self.repo / "dist" / "existing").write_text("keep")
        self.bin = self.repo / "bin"
        self.bin.mkdir()

    def tearDown(self):
        self.temp.cleanup()

    def command(self, name, body):
        path = self.bin / name
        path.write_text(f"#!/bin/bash\nset -euo pipefail\n{body}\n")
        path.chmod(0o755)

    def run_script(self, target=TARGET, extra_env=None):
        env = os.environ.copy()
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(self.repo / "scripts" / "build-release.sh"), target],
            cwd=self.repo,
            env=env,
            text=True,
            capture_output=True,
        )

    def test_unsupported_target_preserves_existing_dist(self):
        result = self.run_script("unsupported-target")

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_build_failure_preserves_existing_dist(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command("cargo", "exit 1")

        result = self.run_script()

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_success_replaces_dist_after_artifacts_are_ready(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command(
            "cargo",
            """
target=""
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--target" ]; then
        target="$2"
        break
    fi
    shift
done
mkdir -p "$PWD/target/$target/release"
printf new >"$PWD/target/$target/release/cadet"
printf new-server >"$PWD/target/$target/release/cadet-server"
""",
        )

        result = self.run_script()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            (self.repo / "dist" / "cadet-linux-x86_64").read_text(),
            "new",
        )
        self.assertEqual(
            (self.repo / "dist" / "cadet-server-linux-x86_64").read_text(),
            "new-server",
        )
        self.assertTrue((self.repo / "dist" / "SHA256SUMS").exists())

    def test_linux_only_with_expected_version_succeeds(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command(
            "cargo",
            """
target=""
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--target" ]; then
        target="$2"
        break
    fi
    shift
done
mkdir -p "$PWD/target/$target/release"
printf cli >"$PWD/target/$target/release/cadet"
printf srv >"$PWD/target/$target/release/cadet-server"
""",
        )

        result = self.run_script(
            extra_env={"CADET_RELEASE_EXPECTED_VERSION": "0.1.0"}
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            sorted(p.name for p in (self.repo / "dist").iterdir()),
            [
                "SHA256SUMS",
                "cadet-linux-x86_64",
                "cadet-server-linux-x86_64",
            ],
        )

    def test_build_uses_packaged_target_directory(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command(
            "cargo",
            """
target_dir=""
target=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --target-dir) target_dir="$2"; shift 2 ;;
        --target) target="$2"; shift 2 ;;
        *) shift ;;
    esac
done
mkdir -p "$target_dir/$target/release"
printf fresh >"$target_dir/$target/release/cadet"
printf fresh-server >"$target_dir/$target/release/cadet-server"
""",
        )
        stale = self.repo / "target" / TARGET / "release" / "cadet"
        stale.parent.mkdir(parents=True)
        stale.write_text("stale")
        (stale.parent / "cadet-server").write_text("stale-server")
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", CARGO_TARGET_DIR=str(self.repo / "elsewhere"))
        result = subprocess.run(["bash", str(self.repo / "scripts/build-release.sh"), TARGET], cwd=self.repo, env=env, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.repo / "dist/cadet-linux-x86_64").read_text(), "fresh")
        self.assertEqual((self.repo / "dist/cadet-server-linux-x86_64").read_text(), "fresh-server")

    def test_unpaired_macos_target_fails_before_building(self):
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}")
        result = subprocess.run(["bash", str(self.repo / "scripts/build-release.sh"), "aarch64-apple-darwin", TARGET], cwd=self.repo, env=env, text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("needs both apple-darwin targets", result.stderr)
        self.assertEqual((self.repo / "dist/existing").read_text(), "keep")

    def run_assemble(self, binaries):
        env = os.environ.copy()
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        return subprocess.run(
            ["bash", str(self.repo / "scripts" / "build-release.sh"), "--binaries", str(binaries)],
            cwd=self.repo,
            env=env,
            text=True,
            capture_output=True,
        )

    def stub_binaries(self, targets=ALL_TARGETS, include_server=True):
        binaries = self.repo / "binaries"
        for target in targets:
            directory = binaries / f"binary-{target}"
            directory.mkdir(parents=True)
            (directory / "cadet").write_text(f"binary {target}")
            if include_server:
                (directory / "cadet-server").write_text(f"server {target}")
        return binaries

    def stub_lipo(self):
        self.command(
            "lipo",
            """
if [ "$1" = "-info" ]; then
    echo "stub universal"
    exit 0
fi
out=""
inputs=()
shift
while [ "$#" -gt 0 ]; do
    if [ "$1" = "-output" ]; then
        out="$2"
        shift 2
    else
        inputs+=("$1")
        shift
    fi
done
cat "${inputs[@]}" >"$out"
""",
        )

    def test_assemble_names_and_checksums_the_published_files(self):
        self.stub_lipo()
        binaries = self.stub_binaries()

        result = self.run_assemble(binaries)

        self.assertEqual(result.returncode, 0, result.stderr)
        dist = self.repo / "dist"
        expected_files = [
            "cadet-linux-aarch64",
            "cadet-linux-x86_64",
            "cadet-macos-universal",
            "cadet-server-linux-aarch64",
            "cadet-server-linux-x86_64",
            "cadet-server-macos-universal",
        ]
        self.assertEqual(
            sorted(path.name for path in dist.iterdir()),
            ["SHA256SUMS", *expected_files],
        )
        self.assertEqual(
            (dist / "cadet-linux-aarch64").read_text(),
            "binary aarch64-unknown-linux-gnu",
        )
        self.assertEqual(
            (dist / "cadet-server-linux-aarch64").read_text(),
            "server aarch64-unknown-linux-gnu",
        )
        self.assertEqual(
            (dist / "cadet-macos-universal").read_text(),
            "binary aarch64-apple-darwinbinary x86_64-apple-darwin",
        )
        self.assertEqual(
            (dist / "cadet-server-macos-universal").read_text(),
            "server aarch64-apple-darwinserver x86_64-apple-darwin",
        )
        for name in expected_files:
            self.assertTrue(os.access(dist / name, os.X_OK), name)
        expected = "".join(
            f"{hashlib.sha256((dist / name).read_bytes()).hexdigest()}  {name}\n"
            for name in expected_files
        )
        self.assertEqual((dist / "SHA256SUMS").read_text(), expected)

    def test_assemble_builds_nothing(self):
        self.stub_lipo()
        self.command("cargo", "exit 1")
        self.command("rustup", "exit 1")

        result = self.run_assemble(self.stub_binaries())

        self.assertEqual(result.returncode, 0, result.stderr)

    def test_assemble_with_a_missing_binary_preserves_existing_dist(self):
        self.stub_lipo()
        binaries = self.stub_binaries(ALL_TARGETS[:3])

        result = self.run_assemble(binaries)

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_assemble_with_missing_server_binary_preserves_existing_dist(self):
        self.stub_lipo()
        binaries = self.stub_binaries(include_server=False)

        result = self.run_assemble(binaries)

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_assemble_with_a_missing_directory_reports_it(self):
        result = self.run_assemble(self.repo / "nowhere")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("binaries directory not found", result.stderr)


if __name__ == "__main__":
    unittest.main()
