#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dist="$repo_root/dist"
stage=""

cleanup() {
    if [ -n "$stage" ] && [ -d "$stage" ]; then
        rm -rf "$stage"
    fi
}
trap cleanup EXIT

ALL_TARGETS=(
    aarch64-apple-darwin
    x86_64-apple-darwin
    aarch64-unknown-linux-gnu
    x86_64-unknown-linux-gnu
)

targets=("${ALL_TARGETS[@]}")
binaries=""
if [ "${1:-}" = "--binaries" ]; then
    if [ "$#" -ne 2 ]; then
        echo "usage: build-release.sh --binaries DIR" >&2
        exit 1
    fi
    if [ ! -d "$2" ]; then
        echo "binaries directory not found: $2" >&2
        exit 1
    fi
    binaries="$(cd "$2" && pwd)"
elif [ "$#" -gt 0 ]; then
    targets=("$@")
fi

for target in "${targets[@]}"; do
    supported=false
    for candidate in "${ALL_TARGETS[@]}"; do
        if [ "$target" = "$candidate" ]; then
            supported=true
            break
        fi
    done
    if [ "$supported" = false ]; then
        echo "unsupported release target: $target" >&2
        exit 1
    fi
done

if { [[ " ${targets[*]} " == *" aarch64-apple-darwin "* ]] && [[ " ${targets[*]} " != *" x86_64-apple-darwin "* ]]; } ||
   { [[ " ${targets[*]} " == *" x86_64-apple-darwin "* ]] && [[ " ${targets[*]} " != *" aarch64-apple-darwin "* ]]; }; then
    echo "a macOS artifact needs both apple-darwin targets" >&2
    exit 1
fi

if command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$@"; }
else
    sha256() { sha256sum "$@"; }
fi

built_path() {
    if [ -n "$binaries" ]; then
        echo "$binaries/binary-$2/$1"
    else
        echo "$repo_root/target/$2/release/$1"
    fi
}

if [ -z "$binaries" ]; then
    installed="$(rustup target list --installed)"
    for target in "${targets[@]}"; do
        if ! grep -qx "$target" <<<"$installed"; then
            echo "target $target is not installed — run: rustup target add $target" >&2
            exit 1
        fi
    done
fi

stage="$(mktemp -d "$repo_root/.dist-stage.XXXXXX")"

if [ -z "$binaries" ]; then
    cd "$repo_root"
    for target in "${targets[@]}"; do
        echo "Building $target..."
        cargo build --locked --release -p cadet-cli -p cadet-server --target-dir "$repo_root/target" --target "$target"
    done
fi

has() {
    [[ " ${targets[*]} " == *" $1 "* ]]
}

if has aarch64-apple-darwin && has x86_64-apple-darwin; then
    echo "Combining the macOS targets into universal binaries..."
    lipo -create -output "$stage/cadet-macos-universal" \
        "$(built_path cadet aarch64-apple-darwin)" \
        "$(built_path cadet x86_64-apple-darwin)"
    lipo -info "$stage/cadet-macos-universal"
    lipo -create -output "$stage/cadet-server-macos-universal" \
        "$(built_path cadet-server aarch64-apple-darwin)" \
        "$(built_path cadet-server x86_64-apple-darwin)"
    lipo -info "$stage/cadet-server-macos-universal"
fi

if has aarch64-unknown-linux-gnu; then
    cp "$(built_path cadet aarch64-unknown-linux-gnu)" "$stage/cadet-linux-aarch64"
    cp "$(built_path cadet-server aarch64-unknown-linux-gnu)" "$stage/cadet-server-linux-aarch64"
fi

if has x86_64-unknown-linux-gnu; then
    cp "$(built_path cadet x86_64-unknown-linux-gnu)" "$stage/cadet-linux-x86_64"
    cp "$(built_path cadet-server x86_64-unknown-linux-gnu)" "$stage/cadet-server-linux-x86_64"
fi

shopt -s nullglob
produced=("$stage"/cadet-*)
if [ "${#produced[@]}" -eq 0 ]; then
    echo "no artifacts produced from: ${targets[*]}" >&2
    echo "a macOS artifact needs both apple-darwin targets (they are lipo'd together)" >&2
    exit 1
fi

chmod +x "${produced[@]}"

if [ -n "${CADET_RELEASE_EXPECTED_VERSION:-}" ]; then
    if [ -e "$stage/cadet-macos-universal" ]; then
        actual="$("$stage/cadet-macos-universal" --version)"
        if [ "$actual" != "cadet $CADET_RELEASE_EXPECTED_VERSION" ]; then
            echo "assembled binary version $actual does not match workspace version $CADET_RELEASE_EXPECTED_VERSION" >&2
            exit 1
        fi
    fi
    if [ -e "$stage/cadet-server-macos-universal" ]; then
        actual="$("$stage/cadet-server-macos-universal" --version)"
        if [ "$actual" != "cadet-server $CADET_RELEASE_EXPECTED_VERSION" ]; then
            echo "assembled server binary version $actual does not match workspace version $CADET_RELEASE_EXPECTED_VERSION" >&2
            exit 1
        fi
    fi
fi

cd "$stage"
sha256 cadet-* >SHA256SUMS

old_dist="$repo_root/.dist-old.$$"
if [ -e "$dist" ]; then
    mv "$dist" "$old_dist"
fi
if mv "$stage" "$dist"; then
    stage=""
    rm -rf "$old_dist"
elif [ -e "$old_dist" ]; then
    mv "$old_dist" "$dist"
    exit 1
else
    exit 1
fi

echo ""
echo "=== $dist ==="
cat "$dist/SHA256SUMS"
