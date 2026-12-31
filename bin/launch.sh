# shellcheck shell=bash
# Sourced by the launchers in this folder and by scripts/build.sh.

# One checksum over everything the programs are built from.
source_checksum() (
    cd -- "$1" || exit
    find Cargo.toml Cargo.lock rust/Cargo.toml rust/build.rs rust/src -type f -print0 |
        LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum
)

# launch PLUGIN_DIR PROGRAM [ARGUMENT...]
# Updating the plugin does not build it. Programs from an older version would keep running
# unnoticed, so they are refused until scripts/build.sh has run. The panel shows this message.
launch() {
    local dir="$1" program="$1/$2" shown="$1" problem=""
    shift 2
    if [[ ! -f "$program" || ! -x "$program" ]]; then
        problem="The programs are not built yet."
    elif [[ "$(source_checksum "$dir" 2>/dev/null)" != "$(cat -- "$dir/bin/built-from" 2>/dev/null)" ]]; then
        problem="The programs are older than this plugin version."
    else
        exec "$program" "$@"
    fi
    [[ -n "${HOME:-}" && "$dir" == "$HOME"/* ]] && shown="~${dir#"$HOME"}"
    echo "$problem Run scripts/build.sh in $shown" >&2
    exit 127
}
