#!/usr/bin/env bash
# Build and atomically stage every native Rust program in this plugin.
set -euo pipefail

root="$(cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/.." && pwd -P)"
cd "$root"

flags=()
if [[ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
    flags+=("$CARGO_ENCODED_RUSTFLAGS")
elif [[ -n "${RUSTFLAGS:-}" ]]; then
    # shellcheck disable=SC2206
    flags+=($RUSTFLAGS)
fi

home_real=""
if [[ -n "${HOME:-}" && "$HOME" != "/" ]]; then
    flags+=("--remap-path-prefix=${HOME}=/home-redacted")
    home_real="$(cd -- "$HOME" 2>/dev/null && pwd -P || true)"
    if [[ -n "$home_real" && "$home_real" != "/" && "$home_real" != "$HOME" ]]; then
        flags+=("--remap-path-prefix=${home_real}=/home-redacted")
    fi
fi
flags+=("--remap-path-prefix=${root}=/src")

IFS=$'\x1f'
export CARGO_ENCODED_RUSTFLAGS="${flags[*]}"
unset IFS

# shellcheck source=bin/launch.sh
source bin/launch.sh
# Taken before the build: a source file that changes meanwhile makes the result count as outdated.
built_from="$(source_checksum "$root")"

names=(tmos-ai-usage tmos-ai-usage-setup tmos-ai-task pilotdeck-import pi-turn-writer)
# The programs are staged from here, wherever the caller or a Cargo setting keeps build output.
export CARGO_TARGET_DIR="$root/target"
cargo build --release --locked "${names[@]/#/--bin=}"
programs=("${names[@]/#/target/release/}")

check_no_home() {
    local needle="$1"
    local bin hits rc
    for bin in "${programs[@]}"; do
        hits="$(grep -aFc -- "$needle" "$bin")" && rc=0 || rc=$?
        if [[ "$rc" -gt 1 ]]; then
            echo "error: failed to inspect $bin" >&2
            exit 1
        fi
        if [[ "$hits" != "0" ]]; then
            echo "error: $bin contains builder home path ($hits match(es))" >&2
            exit 1
        fi
    done
}

if [[ -n "${HOME:-}" && "$HOME" != "/" ]]; then
    check_no_home "$HOME"
fi
if [[ -n "$home_real" && "$home_real" != "/" && "$home_real" != "${HOME:-}" ]]; then
    check_no_home "$home_real"
fi

tmp_files=()
cleanup() {
    if (( ${#tmp_files[@]} > 0 )); then
        rm -f -- "${tmp_files[@]}"
    fi
}
trap cleanup EXIT

stage() {
    local src="$1"
    local dst="$2"
    local dir tmp
    dir="$(dirname -- "$dst")"
    tmp="$(mktemp "$dir/.$(basename -- "$dst").XXXXXX")"
    tmp_files+=("$tmp")
    install -m 755 -- "$src" "$tmp"
    mv -f -- "$tmp" "$dst"
}

stage target/release/tmos-ai-usage bin/tmos-ai-usage
stage target/release/tmos-ai-usage-setup bin/tmos-ai-usage-setup
stage target/release/pilotdeck-import bin/pilotdeck-import
stage target/release/pi-turn-writer integration/pi/pi-turn-writer

# Last, so that the launchers refuse a half-staged set.
printf '%s\n' "$built_from" > bin/built-from
