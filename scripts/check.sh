#!/usr/bin/env bash
# scripts/check.sh — everything that must be true before a release, in one command.
#
#   1. the Rust workspace formats cleanly, passes clippy with -D warnings, passes all unit and
#      integration tests, and builds the release binaries
#   2. the collector parses its fixtures offline, including the negative controls that must NOT be
#      invented (empty transcript trees, a reply with no usage, a malformed payload) and the
#      provider-definition fixtures, both the ones that load and the ones that must be rejected
#   3. a full run with every endpoint pointed at a dead local port still exits 0, reports every
#      provider, and never claims "ok" for a refused endpoint: one provider's bad day is not an
#      outage, and a network failure is never reported as a reading
#   4. the QML parses against the installed shell, and the plugin folder validates against the
#      shell's own manifest rules
#
# SKIPs are printed, never silent: `omarchy plugin validate` only exists on Omarchy, and qmlformat
# needs Qt's declarative tools, so a plain CI runner legitimately lacks both.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

rc=0

echo "== rust: format, clippy, unit and integration tests"
cargo fmt --all -- --check || rc=1
cargo clippy --workspace --all-targets -- -D warnings || rc=1
cargo test --workspace || rc=1

echo "== rust: build and stage release binaries"
if bash scripts/build.sh; then
    test "$(stat -c%s integration/pi/pi-turn-writer)" -le 2097152 || rc=1
else
    rc=1
fi

echo "== subscription ranking: shared model checks"
node scripts/test-value.cjs || rc=1
echo "== Pi observer: private pending activity export"
node --test integration/pi/observer.test.js || rc=1

echo "== collector: fixture selftest (offline)"
bin/run-collector --selftest
self_rc=$?
echo "== collector: selftest exit=$self_rc"
[ $self_rc -eq 0 ] || rc=1

echo "== collector: degraded end-to-end (every endpoint refused, empty HOME, fixture definitions)"
TMPRUN=$(mktemp -d)
DEAD=http://127.0.0.1:9
# The definition fixtures replace both providers.d directories, so a gate run is deterministic, is
# offline, and cannot reach a real endpoint: every fixture URL is a dead local port. The reject
# directory is included on purpose — an unusable definition has to show up in the document too.
FIXDEFS="$PWD/collector/fixtures/providers.d:$PWD/collector/fixtures/providers.reject.d"
mkdir -p "$TMPRUN/.local/bin"
# A locally installed legacy binary must not take over the X-Ray refresh.
printf '%s\n' '#!/bin/sh' 'exit 19' > "$TMPRUN/.local/bin/tmos-ai-usage"
chmod +x "$TMPRUN/.local/bin/tmos-ai-usage"
env TMOS_USAGE_STATE_DIR="$TMPRUN" HOME="$TMPRUN" PATH="$TMPRUN/.local/bin:$PATH" \
    TMOS_AGY_BIN="$TMPRUN/missing-agy" \
    OPENCODE_GO_BASE="$DEAD" CLINE_API_BASE="$DEAD" COMMAND_CODE_API_BASE="$DEAD" \
    CLAUDE_API_BASE="$DEAD" CODEX_BACKEND_BASE="$DEAD" \
    TMOS_USAGE_PROVIDERS_DIR="$FIXDEFS" \
    bin/run-collector --once --no-offer-refresh --no-console-report >/dev/null 2>&1
degraded_rc=$?
USAGE_JSON="$TMPRUN/usage.json" node <<'JSEOF'
const fs = require("node:fs");
const doc = JSON.parse(fs.readFileSync(process.env.USAGE_JSON, "utf8"));
const assert = (cond, msg) => { if (!cond) throw new Error(msg); };
assert("outcome_models" in doc && "outcome_import" in doc && "report_import" in doc,
  "missing outcome_models, outcome_import, or report_import");
const rows = doc.providers;
const builtins = ["claude-code", "codex", "clinepass", "command-code", "opencode-go", "antigravity"];
const ids = rows.map(r => r.provider);
const missing = builtins.filter(b => !ids.includes(b)).sort();
assert(missing.length === 0, "built-in providers missing from the document: " + missing.join(", "));
const extra = ids.filter(p => !builtins.includes(p));
assert(extra.length > 0, "the definition fixtures produced no provider rows at all");
const bad = rows.filter(r => r.status === "ok").map(r => r.provider);
assert(bad.length === 0, "a refused endpoint must never report ok: " + bad.join(", "));
assert(rows.every(r => Boolean(r.note)), "every degraded provider owes a one-line reason");
assert(rows.every(r => "stats" in r), "every provider carries a stats block, available or not");
const broken = ids.filter(p => p.startsWith("definition:"));
assert(broken.length > 0, "an unusable definition must still appear in the document, with its reason");
const statuses = [...new Set(rows.map(r => r.status))].sort().join(",");
console.log(`providers=${rows.length} statuses=${statuses}`);
console.log("cache is valid JSON; every provider degraded with a reason and a stats block");
JSEOF
check_rc=$?
rm -rf "$TMPRUN"
echo "== collector: degraded run exit=$degraded_rc, cache check exit=$check_rc"
[ $degraded_rc -eq 0 ] && [ $check_rc -eq 0 ] || rc=1

# The two commands a user writes and tests a definition with, exercised against the fixtures:
# --list-providers must never need the network, a probe of a refused endpoint must still exit 0
# (the reason is the answer), and an id that nobody defines must exit 2.
echo "== collector: provider definitions (list + probe, no network)"
env TMOS_USAGE_PROVIDERS_DIR="$FIXDEFS" bin/run-collector --list-providers >/dev/null 2>&1
list_rc=$?
env TMOS_USAGE_PROVIDERS_DIR="$FIXDEFS" bin/run-collector --probe refused >/dev/null 2>&1
probe_rc=$?
env TMOS_USAGE_PROVIDERS_DIR="$FIXDEFS" bin/run-collector --probe nobody >/dev/null 2>&1
absent_rc=$?
echo "== collector: --list-providers exit=$list_rc, --probe refused exit=$probe_rc, --probe unknown exit=$absent_rc"
[ $list_rc -eq 0 ] && [ $probe_rc -eq 0 ] && [ $absent_rc -eq 2 ] || rc=1

echo "== qml: syntax (runtime imports checked by native smoke test)"
QMLFORMAT=${QMLFORMAT:-/usr/lib/qt6/bin/qmlformat}
if command -v "$QMLFORMAT" >/dev/null 2>&1; then
    for file in *.qml; do
        "$QMLFORMAT" "$file" >/dev/null || rc=1
    done
else
    echo "SKIP qmlformat not installed"
fi

# Qt ships its own `Color` value type, and it wins the bare name over the qs.Commons singleton on
# the current shell: `Color.foreground` is then undefined and the widget paints Qt's defaults.
# The native tests catch that at runtime, but only on an Omarchy host; this catches it on any
# runner, before the display can lie about it.
echo "== qml: theme colours read through the Commons alias (no bare Color.*)"
if command -v grep >/dev/null 2>&1 && grep -Pn '(?<![\w.])Color\.' -- *.qml; then
    echo "FAIL a bare Color.* read resolves to Qt's value type, not the theme singleton: use Commons.Color.*"
    rc=1
else
    echo "no bare Color.* reads"
fi
if command -v quickshell >/dev/null 2>&1 && [ -d /usr/share/omarchy/shell/Commons ]; then
    bash scripts/test-xray.sh || rc=1
    bash scripts/test-price-save.sh || rc=1
    bash scripts/test-task-review.sh || rc=1
    bash scripts/test-setup.sh || rc=1
else
    echo "SKIP native runtime: requires Quickshell and Omarchy"
fi

echo "== manifest: validate against the shell's own rules"
if command -v omarchy >/dev/null 2>&1; then
    omarchy plugin validate . || rc=1
else
    echo "SKIP  omarchy not installed (not an Omarchy host)"
fi

echo "== summary: $([ $rc -eq 0 ] && echo PASS || echo FAIL)"
exit $rc
