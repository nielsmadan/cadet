[private]
default:
    @just --list

# Prepare this checkout for work: dependencies, hooks, then verify.
setup:
    @cargo fetch
    @lefthook install
    @just doctor

# Verify the tools and checkout state this repo needs.
doctor:
    #!/usr/bin/env bash
    set -uo pipefail
    fail=0
    need() {
        if command -v "$1" >/dev/null 2>&1; then
            printf '  ok       %s\n' "$1"
        else
            printf '  MISSING  %-12s install: %s\n' "$1" "$2"; fail=1
        fi
    }
    need cargo "https://rustup.rs"
    need lefthook "brew install lefthook"
    need curtains "https://github.com/nielsmadan/curtaincall"
    if [ -x "$(git rev-parse --git-path hooks/pre-commit)" ] && [ -x "$(git rev-parse --git-path hooks/pre-push)" ]; then
        printf '  ok       git hooks\n'
    else
        printf '  MISSING  %-12s run: just setup\n' 'git hooks'; fail=1
    fi
    [ "$fail" -eq 0 ] && printf 'Everything in place.\n'
    exit $fail

# Build and put `cadet` on PATH at ~/.cargo/bin. Re-run to update from dev.
install:
    @# --force: cargo silently skips reinstalling when the version is unchanged.
    @cargo install --path crates/cli --locked --force
    @echo "Installed: $(which cadet)  ($(cadet --version))"

uninstall:
    @cargo uninstall cadet-cli

# Run the dev build without installing: `just run ls --all`
run *ARGS:
    @cargo run -q -p cadet-cli -- {{ARGS}}

# Run the remote server from the workspace: `CADET_SERVER_TOKEN=dev just serve`
serve *ARGS:
    @cargo run -q -p cadet-server -- {{ARGS}}

# Run the desktop app without installing, from an optimised build.
run-app *ARGS:
    @cargo run -q --release -p cadet-desktop -- {{ARGS}}

# Run the desktop app from the unoptimised debug build, for debugging.
run-app-debug *ARGS:
    @cargo run -q -p cadet-desktop -- {{ARGS}}

# Open the registry in $EDITOR.
conf:
    @# Second copy of the resolution order in `Registry::home`; keep them in step.
    @mkdir -p "${CADET_HOME:-${XDG_CONFIG_HOME:-$HOME/.config}/cadet}"
    @${EDITOR:-vi} "${CADET_HOME:-${XDG_CONFIG_HOME:-$HOME/.config}/cadet}/config.toml"

build:
    @cargo build --workspace

test:
    @cargo test --workspace

# Read a real Todoist account once, given its token in CADET_TODOIST_TEST_TOKEN. Never part of `check`.
test-todoist-live:
    @cargo run -q -p cadet-sources --example todoist_live --features fixture-adapter

lint:
    @cargo clippy --workspace --all-targets -- -D warnings

format:
    @cargo fmt

# Everything CI runs on Linux (excludes cadet-desktop).
check-cli:
    @python3 -B -m unittest discover -s scripts -p 'test_*.py'
    @cargo test --workspace --exclude cadet-desktop
    @cargo clippy --workspace --exclude cadet-desktop --all-targets -- -D warnings
    @cargo fmt --check

# Everything CI runs.
check:
    @python3 -B -m unittest discover -s scripts -p 'test_*.py'
    @cargo test --workspace
    @cargo clippy --workspace --all-targets -- -D warnings
    @cargo fmt --check

clean:
    @cargo clean

[positional-arguments]
build-release *targets:
    @bash scripts/build-release.sh "$@"

[positional-arguments]
check-dist binaries="binaries":
    #!/usr/bin/env bash
    set -euo pipefail
    expected="$(python3 scripts/build_version.py)"
    CADET_RELEASE_EXPECTED_VERSION="$expected" bash scripts/build-release.sh --binaries "$1"
    echo "dist verified at version $expected"

[positional-arguments]
release *args:
    @LEFTHOOK=0 curtains "$@"
