#!/usr/bin/env bash
# Exercise the real QML writer and file watcher while a slow refresh is in flight.
set -euo pipefail
cd "$(dirname "$0")/.."
testdir=$(mktemp -d)
trap 'rm -rf "$testdir"' EXIT
ln -s "$PWD" "$testdir/Usage"
for part in /usr/share/omarchy/shell/*/; do ln -s "$part" "$testdir/$(basename "$part")"; done
mkdir "$testdir/state"
cat > "$testdir/accounts.json" <<'JSON'
{"accounts":[{"id":"claude-code-2","name":"Secondary Claude","type":"claude-code","config_dir":"/synthetic"},
             {"id":"antigravity-2","name":"Secondary Google","type":"antigravity","binary":"/synthetic/agy"}]}
JSON
cat > "$testdir/state/usage.json" <<'JSON'
{"comparison_mode":"activity","providers":[{"provider":"claude-code-2"},{"provider":"antigravity-2"}]}
JSON
cat > "$testdir/collector" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
cd "$TMOS_USAGE_STATE_DIR"
settings='{}'
[[ ! -e subscriptions.json ]] || settings=$(<subscriptions.json)
sleep .6
jq -n --argjson saved "$settings" '{comparison_mode: "activity", providers: [
    (["claude-code-2", 200, 10], ["antigravity-2", 20, null], ["opencode-go", 10, 10]) as [$id, $fee, $turns]
    | ($saved[$id].amount_usd // $fee) as $amount | ($saved[$id].cycle // "month") as $cycle
    | {provider: $id, activity: {observed_turns: $turns, window_days: 30, price: {
        amount_usd: $amount, monthly_usd: (if $cycle == "month" then $amount else $amount / 12 end), cycle: $cycle}}}]}' > next.json
mv next.json usage.json
SH
chmod +x "$testdir/collector"
cat > "$testdir/shell.qml" <<'QML'
import QtQuick
import QtTest
import Quickshell
import qs.Ui as Ui
import "Usage"
ShellRoot {
    UsageSource { id: source }
    FloatingWindow {
        id: window
        visible: true
        implicitWidth: 780
        implicitHeight: 640
        Ui.PanelKeyCatcher {
            anchors.fill: parent
            blocked: view.visible && view.priceEditorFocused
            XrayView {
                id: view
                anchors.fill: parent
                providers: source.providers
                priceStatus: source.priceStatus
                priceError: source.priceError
                savingPrice: source.savingPrice
                onPriceSaved: (provider, amount, cycle) => source.savePrice(provider, amount, cycle)
            }
        }
        TestCase {
            id: keys
            when: false
        }
        Timer { interval: 100; running: true; onTriggered: source.refresh() }
        Timer { interval: 260; running: true; onTriggered: {
            view.selectedId = "claude-code-2";
            var field = keys.findChild(view, "subscriptionPriceInput");
            field.forceActiveFocus();
            field.selectAll();
            keys.keyClick(Qt.Key_2);
            keys.keyClick(Qt.Key_1);
            keys.keyClick(Qt.Key_2);
            keys.keyClick(Qt.Key_Return);
        } }
        Timer { interval: 2100; running: true; onTriggered: {
            var secondary = source.providers.find(p => p.id === "claude-code-2");
            if (source.priceError || !source.priceStatus.includes("$212.00") || secondary?.activity.price?.amount_usd !== 212) {
                console.error("ERROR Enter did not save Claude: " + source.priceError + " " + source.priceStatus);
                Qt.quit();
                return;
            }
            view.selectedId = "antigravity-2";
            var field = keys.findChild(view, "subscriptionPriceInput");
            field.text = "$1,234.56";
            field.textEdited();
            keys.mouseClick(keys.findChild(view, "subscriptionCycleInput"));
            keys.mouseClick(keys.findChild(view, "subscriptionPriceSave"));
        } }
        Timer { interval: 4000; running: true; onTriggered: {
            var google = source.providers.find(p => p.id === "antigravity-2");
            var go = source.providers.find(p => p.id === "opencode-go");
            if (source.priceError || !source.priceStatus.includes("$1234.56") || google?.activity.price?.monthly_usd !== 102.88
                    || google.valueLabel !== "No local turns" || go?.activity.price?.amount_usd !== 10)
                console.error("ERROR clicking Save price did not save Google: " + source.priceError + " " + source.priceStatus);
            else console.log("PRICE_SAVE_RUNTIME_OK");
            Qt.quit();
        } }
    }
}
QML
env -u WAYLAND_DISPLAY QT_QPA_PLATFORM=offscreen TMOS_USAGE_STATE_DIR="$testdir/state" TMOS_USAGE_ACCOUNTS_FILE="$testdir/accounts.json" TMOS_USAGE_COLLECTOR="$testdir/collector" timeout 15 quickshell -p "$testdir" --no-color > "$testdir/log" 2>&1 || { cat "$testdir/log"; exit 1; }
if grep -E 'ERROR|ReferenceError|TypeError|Unable to assign|Binding loop|is not defined|Cannot assign|Failed to load' "$testdir/log"; then exit 1; fi
grep PRICE_SAVE_RUNTIME_OK "$testdir/log"
# Saving secondary accounts must not write another provider.
jq -e 'keys == ["antigravity-2", "claude-code-2"]
    and ."claude-code-2".amount_usd == 212 and ."claude-code-2".cycle == "month"
    and ."antigravity-2".amount_usd == 1234.56 and ."antigravity-2".cycle == "year"' \
    "$testdir/state/subscriptions.json" >/dev/null || { echo 'FAIL saved prices'; exit 1; }
