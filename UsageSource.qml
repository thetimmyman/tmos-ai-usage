// Reads the private usage cache and invokes bundled helpers with explicit argv.
// Credentials remain in the collector; setup and review are local user actions.
import QtQuick
import Quickshell
import Quickshell.Io as QSIo
import "Model.js" as Model

Item {
    id: root

    // The plugin's own state, and the collector that ships beside this file: both resolve from this
    // file's location or from HOME, so the widget is correct whether the plugin was installed by
    // `omarchy plugin add` or is running from a checkout.
    readonly property string stateDir: {
        var override = Quickshell.env("TMOS_USAGE_STATE_DIR");
        return (override && override.length > 0) ? override : (Quickshell.env("HOME") + "/.local/state/tmos-ai-usage");
    }
    readonly property string cachePath: stateDir + "/usage.json"
    readonly property string collectorPath: {
        var override = Quickshell.env("TMOS_USAGE_COLLECTOR");
        if (override && override.length > 0) return override;
        return Qt.resolvedUrl("bin/run-collector").toString().replace(/^file:\/\//, "");
    }

    property var setupState: ({})
    property bool setupBusy: false
    property bool setupLoaded: false
    property string setupError: ""
    property string setupStatus: ""
    property string setupRequest: ""
    property bool setupInitializeQueued: false
    signal setupFinished()
    Component.onCompleted: setupAction("status")

    function setupBinPath() {
        return Qt.resolvedUrl("bin/run-setup").toString().replace(/^file:\/\//, "");
    }
    function usageCommandPath() {
        return Qt.resolvedUrl("bin/run-collector").toString().replace(/^file:\/\//, "");
    }
    function setupAction(action) {
        if (["status", "initialize", "install-task-command", "install-pi-observer", "remove-task-command", "remove-pi-observer", "finish"].indexOf(action) < 0) return false;
        if (root.setupBusy) {
            if (action === "initialize") root.setupInitializeQueued = true;
            return false;
        }
        setupError = "";
        setupStatus = "";
        setupRequest = action;
        root.setupBusy = true;
        setupProcess.command = [root.setupBinPath(), action, "--state-dir", root.stateDir];
        setupProcess.running = true;
        return true;
    }
    QSIo.Process {
        id: setupProcess
        stdout: QSIo.StdioCollector { id: setupOutput; waitForEnd: true }
        stderr: QSIo.StdioCollector { id: setupErr; waitForEnd: true }
        onExited: function(code) {
            var completedAction = root.setupRequest;
            root.setupBusy = false;
            var response = null;
            try { response = JSON.parse(String(setupOutput.text || "")); } catch (e) {}
            if (code !== 0 || !response || response.error) {
                var detail = String(setupErr.text || "").replace(/\s+/g, " ").trim();
                root.setupError = response && response.error
                    ? String(response.error).slice(0, 240)
                    : (code === 127 || code < 0 || !String(setupOutput.text || "").trim()
                        ? (detail.length > 0 ? detail.slice(0, 160) : ("tmos-ai-usage-setup not found — build or install it (" + root.setupBinPath() + ")."))
                        : "Setup could not finish. Check that tmos-ai-usage-setup is installed and retry.");
                root.setupLoaded = true;
                return;
            }
            root.setupState = response;
            root.setupStatus = String(response.message || "");
            root.setupLoaded = true;
            if (completedAction === "initialize") root.refresh();
            if (completedAction === "finish") root.setupFinished();
            if (root.setupInitializeQueued) {
                root.setupInitializeQueued = false;
                Qt.callLater(function() { root.setupAction("initialize"); });
            }
        }
    }

    property string rankingMode: ""
    property string cachedText: ""
    property bool savingPrice: priceWriter.running
    property string priceFeedbackProvider: ""
    property string priceError: ""
    property string priceStatus: ""
    property var priceRequest: null
    property bool refreshQueued: false
    property var taskReviews: []
    property bool taskReviewTruncated: false
    property int taskReviewUnavailable: 0
    property bool taskReviewLoading: false
    property string taskReviewError: ""
    property bool taskReviewDeciding: false
    property string taskReviewStatus: ""
    onRankingModeChanged: if (cachedText) apply(cachedText)
    property var providers: []
    // Document-level rollup (today's tokens across every subscription, how many reported).
    // Parsed here so the view still derives nothing of its own; the initial value is the module's
    // empty shape rather than `({})`, so the view never binds a string to an undefined field.
    property var totals: Model.emptyTotals()
    property double observedAt: 0
    property string loadError: ""
    property bool refreshing: false
    property string refreshError: ""

    signal reloaded()

    function apply(text) {
        root.cachedText = text;
        var parsed = Model.parseDocument(text, root.rankingMode);
        root.providers = parsed.providers;
        root.totals = parsed.totals;
        root.observedAt = parsed.observedAt;
        root.loadError = parsed.ok ? "" : parsed.error;
        root.reloaded();
    }

    // Manual refresh. The collector writes the cache; the FileView below notices and re-parses, so
    // nothing here parses stdout — one parse path, one truth.
    function refresh() {
        if (root.refreshing || collector.running) { root.refreshQueued = true; return; }
        root.refreshing = true;
        root.refreshError = "";
        collector.command = [root.collectorPath, "--once", "--state-dir", root.stateDir];
        collector.running = true;
    }

    function savePrice(provider, amount, cycle) {
        if (priceWriter.running) return;
        root.priceFeedbackProvider = provider;
        var text = String(amount).trim().replace(/^\$\s*/, "");
        var n = Number(text.replace(/,/g, ""));
        if (!/^(?:(?:\d+|\d{1,3}(?:,\d{3})+)(?:\.\d*)?|\.\d+)$/.test(text) || !isFinite(n)) {
            root.priceStatus = "";
            root.priceError = "Enter a USD amount such as 20 or 19.99."; return;
        }
        root.priceError = "";
        root.priceStatus = "";
        root.priceRequest = {provider: provider, amount: n, cycle: cycle};
        priceWriter.command = [root.usageCommandPath(), "price",
            "--state-dir", root.stateDir, "--provider", provider, "--amount", String(n), "--cycle", cycle];
        priceWriter.running = true;
    }
    function taskReviewPath() {
        return Qt.resolvedUrl("bin/tmos-ai-task").toString().replace(/^file:\/\//, "");
    }
    function refreshTaskReviews() {
        if (taskReviewLoading || taskReviewDeciding) return;
        taskReviewError = "";
        taskReviewStatus = "";
        taskReviewLoading = true;
        taskReviewList.command = [root.taskReviewPath(), "review", "list", "--state-dir", root.stateDir];
        taskReviewList.running = true;
    }
    function decideTask(taskRef, reviewer, decision, expectedRun, expectedVerification, semanticAccepted) {
        if (taskReviewDeciding || taskReviewLoading) return;
        if (!taskRef || !reviewer || !expectedRun) {
            taskReviewError = "A current task run and reviewer are required for this decision.";
            return;
        }
        var command = [root.taskReviewPath(), "review", "decide", "--state-dir", root.stateDir,
            "--task-ref", taskRef, "--reviewer", reviewer, "--decision", decision,
            "--expected-run", expectedRun];
        if (decision === "accept") {
            if (!expectedVerification || !semanticAccepted) {
                taskReviewError = "Acceptance needs a successful current check and explicit semantic confirmation.";
                return;
            }
            command.push("--expected-verification", expectedVerification, "--semantic-accepted");
        }
        taskReviewError = "";
        taskReviewStatus = "";
        taskReviewDeciding = true;
        taskReviewDecision.command = command;
        taskReviewDecision.running = true;
    }
    QSIo.Process {
        id: priceWriter
        stderr: QSIo.StdioCollector { id: priceWriterErr; waitForEnd: true }
        onExited: function(code) {
            if (code !== 0) {
                var detail = String(priceWriterErr.text || "").replace(/\s+/g, " ").trim();
                root.priceError = (code === 127 || code < 0)
                    ? (detail.length > 0 ? detail.slice(0, 160) : ("tmos-ai-usage not found — build or install the collector (" + root.usageCommandPath() + ")."))
                    : "Could not save subscription price.";
            } else {
                var request = root.priceRequest;
                var row = root.providers.filter(p => p.id === request.provider)[0];
                root.priceStatus = "Saved " + (row ? row.name : request.provider) + ": $"
                    + request.amount.toFixed(2) + " / " + request.cycle + ".";
                root.refresh();
            }
        }
    }
    QSIo.Process {
        id: taskReviewList
        command: []
        stdout: QSIo.StdioCollector { id: taskReviewListOut; waitForEnd: true }
        stderr: QSIo.StdioCollector { id: taskReviewListErr; waitForEnd: true }
        onExited: function(code) {
            root.taskReviewLoading = false;
            if (code !== 0) {
                var detail = String(taskReviewListErr.text || "").replace(/\s+/g, " ").trim();
                root.taskReviewError = (code === 127 || code < 0)
                    ? (detail.length > 0 ? detail.slice(0, 160) : ("tmos-ai-task not found — build or install it (" + root.taskReviewPath() + ")."))
                    : "Could not read the private task review list.";
                root.taskReviews = [];
                root.taskReviewTruncated = false;
                root.taskReviewUnavailable = 0;
                return;
            }
            try {
                var response = JSON.parse(String(taskReviewListOut.text || ""));
                if (response.schema_version !== 1 || !Array.isArray(response.tasks)) throw new Error("shape");
                root.taskReviews = response.tasks.slice(0, 100);
                root.taskReviewTruncated = response.truncated === true;
                root.taskReviewUnavailable = typeof response.unavailable === "number" ? Math.max(0, Math.floor(response.unavailable)) : 0;
            } catch (e) {
                root.taskReviewError = "Task review returned an unreadable response.";
                root.taskReviews = [];
                root.taskReviewTruncated = false;
                root.taskReviewUnavailable = 0;
            }
        }
    }
    QSIo.Process {
        id: taskReviewDecision
        command: []
        stdout: QSIo.StdioCollector { id: taskReviewDecisionOut; waitForEnd: true }
        stderr: QSIo.StdioCollector { id: taskReviewDecisionErr; waitForEnd: true }
        onExited: function(code) {
            root.taskReviewDeciding = false;
            var response = null;
            try { response = JSON.parse(String(taskReviewDecisionOut.text || "")); } catch (e) {}
            if (code !== 0 || !response || response.ok !== true) {
                var detail = String(taskReviewDecisionErr.text || "").replace(/\s+/g, " ").trim();
                root.taskReviewError = response && (response.error || response.reason)
                    ? String(response.error || response.reason).slice(0, 180)
                    : ((code === 127 || code < 0)
                        ? (detail.length > 0 ? detail.slice(0, 180) : ("tmos-ai-task not found — build or install it (" + root.taskReviewPath() + ")."))
                        : "Task decision could not be recorded; refresh the review list.");
                return;
            }
            root.refreshTaskReviews();
            root.taskReviewStatus = "Recorded explicit decision: " + String(response.status || "updated") + ".";
            root.refresh();
        }
    }

    QSIo.FileView {
        id: cache
        path: root.cachePath
        watchChanges: true
        printErrors: false
        // `text()` is stale inside onFileChanged, so both paths route through reload -> onLoaded.
        onFileChanged: reload()
        onLoaded: root.apply(text())
        onLoadFailed: root.apply("")
    }

    QSIo.Process {
        id: collector
        command: []
        stderr: QSIo.StdioCollector { id: collectorErr; waitForEnd: true }
        onExited: function(exitCode) {
            root.refreshing = false;
            if (exitCode !== 0) {
                var detail = String(collectorErr.text || "").replace(/\s+/g, " ").trim();
                root.refreshError = detail.length > 0
                    ? detail.slice(0, 160)
                    : ((exitCode === 127 || exitCode < 0)
                        ? ("tmos-ai-usage not found — build or install the collector (" + root.collectorPath + ")")
                        : ("collector exited " + exitCode + " (" + root.collectorPath + ")"));
            } else {
                cache.reload();
            }
            if (root.refreshQueued) {
                root.refreshQueued = false;
                Qt.callLater(root.refresh);
            }
        }
    }
}
