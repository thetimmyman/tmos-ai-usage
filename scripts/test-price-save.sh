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
cat > "$testdir/collector.py" <<'PY'
#!/usr/bin/env python3
import json, os, pathlib, time
p = pathlib.Path(os.environ['TMOS_USAGE_STATE_DIR'])
settings = json.loads((p/'subscriptions.json').read_text()) if (p/'subscriptions.json').exists() else {}
time.sleep(.6)
rows = []
for provider, default in [('claude-code-2',200),('antigravity-2',20),('opencode-go',10)]:
    saved = settings.get(provider, {})
    fee = saved.get('amount_usd', default)
    cycle = saved.get('cycle', 'month')
    turns = None if provider == 'antigravity-2' else 10
    rows.append({'provider':provider,'activity':{'observed_turns':turns,'window_days':30,'price':{'amount_usd':fee,'monthly_usd':fee if cycle == 'month' else fee / 12,'cycle':cycle}}})
tmp=p/'next.json'
tmp.write_text(json.dumps({'comparison_mode':'activity','providers':rows}))
os.replace(tmp,p/'usage.json')
PY
chmod +x "$testdir/collector.py"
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
env -u WAYLAND_DISPLAY QT_QPA_PLATFORM=offscreen TMOS_USAGE_STATE_DIR="$testdir/state" TMOS_USAGE_ACCOUNTS_FILE="$testdir/accounts.json" TMOS_USAGE_COLLECTOR="$testdir/collector.py" timeout 15 quickshell -p "$testdir" --no-color > "$testdir/log" 2>&1 || { cat "$testdir/log"; exit 1; }
if grep -E 'ERROR|ReferenceError|TypeError|Unable to assign|Binding loop|is not defined|Cannot assign|Failed to load' "$testdir/log"; then exit 1; fi
grep PRICE_SAVE_RUNTIME_OK "$testdir/log"
python3 - "$testdir/state/subscriptions.json" <<'PY'
import json,sys
s=json.load(open(sys.argv[1]))
assert s['claude-code-2']['amount_usd']==212 and s['claude-code-2']['cycle']=='month'
assert s['antigravity-2']['amount_usd']==1234.56 and s['antigravity-2']['cycle']=='year'
assert set(s) == {'claude-code-2', 'antigravity-2'}, 'Saving secondary accounts must not write another provider'
PY
