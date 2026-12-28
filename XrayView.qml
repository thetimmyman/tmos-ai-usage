import QtQuick
import QtQuick.Controls
import qs.Commons
import qs.Commons as Commons
import "Model.js" as Model

// One data source and one ranking, shared with the compact budget popup.
Rectangle {
    id: root
    color: Commons.Color.background
    readonly property color secondary: Qt.alpha(Commons.Color.foreground, 0.68)
    property var providers: []
    property string selectedId: ""
    property double nowMs: Date.now()
    // Headroom thresholds: the Budget panel passes its own, so both views colour a window alike. A reading that
    // is not live is never drawn in the "ok" colour here (its status word says why), but keeps a low tone.
    property int warnHeadroomPct: 35
    property int lowHeadroomPct: 15
    readonly property var capacityRows: Model.capacityRows(root.providers, root.warnHeadroomPct, root.lowHeadroomPct)
    // The Budget panel's tone tokens: "warn" borrows accent, "muted" is this view's secondary text.
    function toneColor(tone) {
        if (tone === "urgent") return Commons.Color.urgent
        if (tone === "warn") return Commons.Color.accent
        if (tone === "muted") return root.secondary
        return Commons.Color.foreground
    }
    // Every capacity number gets the width of "100%", so the meters in a column share one length.
    TextMetrics { id: percentMetrics; font.family: Style.font.family; font.pixelSize: Style.font.bodySmall; text: "100%" }
    Timer { interval: 30000; repeat: true; running: root.visible; onTriggered: root.nowMs = Date.now() }
    signal backRequested()
    signal setupRequested()
    signal modeSelected(string mode)
    signal priceSaved(string provider, string amount, string cycle)
    signal taskReviewsRequested()
    signal taskDecisionRequested(string taskRef, string reviewer, string decision,
                                 string expectedRun, string expectedVerification, bool semanticAccepted)
    property string priceError: ""
    property string priceStatus: ""
    property bool savingPrice: false
    property var taskReviews: []
    property bool taskReviewTruncated: false
    property int taskReviewUnavailable: 0
    property bool taskReviewLoading: false
    property bool taskReviewDeciding: false
    property string taskReviewError: ""
    property string taskReviewStatus: ""
    property bool showImportHelp: false
    readonly property bool activityMode: providers.length ? providers[0].rankingMetric === 'activity' : true
    readonly property var selected: providers.filter(p => p.id === selectedId)[0] || null
    property string editorProviderId: ""
    property bool priceDirty: false
    readonly property bool priceEditorFocused: priceInput.activeFocus
    function loadPriceEditor() {
        // Resolve from the source array: selected's binding may still refer to the
        // previous tab while selectedIdChanged is being delivered.
        var row = providers.filter(p => p.id === selectedId)[0];
        var p = row && row.activity ? row.activity.price : null;
        editorProviderId = row ? row.id : "";
        priceInput.text = p && typeof p.amount_usd === 'number' ? String(p.amount_usd) : '';
        cycleInput.currentIndex = p && p.cycle === 'year' ? 1 : 0;
        priceDirty = false;
    }
    onSelectedIdChanged: loadPriceEditor()
    onProvidersChanged: {
        if (selectedId && !providers.some(p => p.id === selectedId)) selectedId = "";
        else if (!priceDirty) loadPriceEditor();
    }
    function savePriceEditor() {
        if (!savingPrice && editorProviderId && editorProviderId === selectedId
                && providers.some(p => p.id === editorProviderId)) {
            priceSaved(editorProviderId, priceInput.text, cycleInput.currentIndex ? 'year' : 'month');
        }
    }
    function metric(v) { return typeof v === "number" && isFinite(v) ? v.toLocaleString(Qt.locale(), 'f', v % 1 ? 2 : 0) : "—" }
    function timestamp(v) {
        if (typeof v !== 'number' || !isFinite(v)) return 'No timestamp';
        var d = new Date(v);
        return isNaN(d.getTime()) ? 'No timestamp' : d.toISOString();
    }
    function offerStatus(o) {
        var observed = Date.parse(o.observed_at);
        if (!isFinite(observed) || observed > root.nowMs || root.nowMs - observed > o.fresh_for_seconds * 1000)
            return 'STALE — recheck';
        if (o.expires_date && new Date(root.nowMs).toISOString().slice(0,10) >= o.expires_date)
            return 'EXPIRY DATE REACHED — recheck timezone and terms';
        return 'Observed ' + o.observed_at;
    }
    function value(p) { return p.valueScore === null || p.valueScore === undefined ? "—" : metric(p.valueScore) }
    function cashText(n) { return n === null || n === undefined ? 'unknown' : '$' + Number(n).toFixed(2) }
    function importStatus(value, label) {
        var parts = []
        if (!value || !value.available) return label + ' import status unavailable' + (value && value.failed ? ' · refresh issue' : '')
        if (value.newCount !== null) parts.push(root.metric(value.newCount) + ' new')
        if (value.unchangedCount !== null && value.unchangedCount > 0) parts.push(root.metric(value.unchangedCount) + ' unchanged')
        if (value.rejectedCount !== null && value.rejectedCount > 0) parts.push(root.metric(value.rejectedCount) + ' rejected')
        if (value.pendingCount !== null && value.pendingCount > 0) parts.push(root.metric(value.pendingCount) + ' waiting')
        return label + ' import: ' + (parts.length ? parts.join(' · ') : 'no files queued')
    }
    function outcomeRows() {
        var rows = []
        var pooled = !root.selected && root.providers.length ? root.providers[0].outcomeModels : null
        var sources = root.selected ? [root.selected] : pooled ? [] : root.providers
        if (pooled && pooled.status === "observed") {
            pooled.models.forEach(function(r) {
                rows.push({label: r.model, value: r, end: pooled.end, start: pooled.start})
            })
        }
        sources.forEach(function(p) {
            var v = p.outcomeValue
            if (!v || v.status !== "observed") return
            var values = root.selected ? [v.total].concat(v.models) : v.models
            values.forEach(function(r) {
                rows.push({label: r.model ? r.model + " · " + p.name : p.name + " total", value: r, end: v.end, start: v.start})
            })
        })
        return rows.sort(function(a, b) {
            if (!!a.value.model !== !!b.value.model) return a.value.model ? 1 : -1
            var x = a.value.usd_per_validated, y = b.value.usd_per_validated
            if (x !== y) return x === null ? 1 : y === null ? -1 : x - y
            x = a.value.turns_per_validated; y = b.value.turns_per_validated
            return x === y ? a.label.localeCompare(b.label) : x === null ? 1 : y === null ? -1 : x - y
        })
    }
    readonly property var modelRows: outcomeRows()
    function localCoverageText(p) {
        var a = p && p.activity ? p.activity : {}
        if (!(p && p.stats && p.stats.available) && !(typeof a.observed_turns === 'number' && a.observed_turns > 0))
            return 'Unavailable'
        var text = typeof a.observed_turns === 'number' && a.window_days !== 30
            ? 'Partial history' : 'Observed'
        if (typeof a.observed_turns === 'number') text += ' · ' + root.metric(a.observed_turns) + ' turns'
        if (p.stats && p.stats.available && p.stats.coverageDays > 0) text += ' · ' + root.metric(p.stats.coverageDays) + 'd window'
        return text
    }
    function reportCoverageText(p) {
        var r = p && p.report ? p.report : {}, c = r.coverage
        if (!r.source) return 'Unavailable'
        if (c && c.contains_truncated_export === true) return 'Partial · truncated export'
        if (c && c.kind === 'accumulated_provider_history') {
            var records = typeof c.stored_records === 'number' ? root.metric(c.stored_records) + ' records' : 'History captured'
            return records + (c.backfill_pending === true ? ' · backfilling' : ' · partial period')
        }
        if (c && c.complete_period === true) return 'Complete export'
        if (c) return 'Partial report · period not certified'
        return 'Snapshot · coverage unknown'
    }
    function taskCoverageText(p) {
        if (!(p && p.outcomes && p.outcomes.available)) return 'Unavailable'
        var n = p.outcomes.counts.validated
        return (n === null || n === undefined ? 'Observed · count unknown' : root.metric(n) + ' validated · observed')
    }
    function billingCoverageText(p) {
        if (!(p && p.billing && p.billing.available)) return 'Unavailable'
        var n = p.billing.invoices.length
        return (p.billing.complete ? 'Complete' : 'Partial') + ' · ' + root.metric(n) + (n === 1 ? ' receipt' : ' receipts')
    }
    function hasComparableActivityAndCash(rows) {
        var hasTurns = false, hasCash = false
        rows.forEach(function(p) {
            if (p.activity && typeof p.activity.observed_turns === 'number' && p.activity.observed_turns > 0) hasTurns = true
            if (p.billing && typeof p.billing.cashPaidUsd === 'number' && p.billing.cashPaidUsd > 0) hasCash = true
        })
        return hasTurns && hasCash
    }

    component Label: Text {
        textFormat: Text.PlainText
        color: Commons.Color.foreground
        font.family: Style.font.family
        font.pixelSize: Style.font.bodySmall
        wrapMode: Text.Wrap
    }
    component Action: Rectangle {
        property string title: ""
        property bool chosen: false
        signal activated()
        implicitWidth: actionText.implicitWidth + Style.spacing.controlPaddingX * 2
        implicitHeight: Style.spacing.controlHeight + Style.spacing.controlPaddingY
        radius: Style.cornerRadius
        color: chosen ? Qt.alpha(Commons.Color.accent, 0.16) : "transparent"
        border.color: chosen ? Commons.Color.accent : Commons.Color.muted
        Label { id: actionText; anchors.centerIn: parent; text: parent.title; font.pixelSize: Style.font.caption }
        MouseArea { anchors.fill: parent; onClicked: parent.activated(); cursorShape: Qt.PointingHandCursor }
    }
    ScrollView {
        id: scroll
        anchors.fill: parent
        anchors.margins: Style.spacing.panelPadding
        clip: true
        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff
        Column {
            width: scroll.availableWidth
            spacing: Style.space(16)
            Row {
                spacing: Style.space(16)
                Action { title: "‹ Budget"; onActivated: root.backRequested() }
                Action { title: "Setup"; onActivated: root.setupRequested() }
                Label { text: "INFERENCE X-RAY"; font.pixelSize: Style.font.title; font.bold: true; color: Commons.Color.accent }
            }
            Flow {
                width: parent.width
                spacing: Style.space(6)
                Action { title: "Overview"; chosen: root.selectedId === ""; onActivated: root.selectedId = "" }
                Repeater {
                    model: root.providers
                    Action {
                        required property var modelData
                        title: modelData.valueLabel + " · " + modelData.name
                        chosen: root.selectedId === modelData.id
                        onActivated: root.selectedId = modelData.id
                    }
                }
            }
            Row {
                spacing: Style.space(8)
                Action { title: "Observed turns / $ · provisional"; chosen: root.activityMode; onActivated: root.modeSelected('activity') }
                Action { title: "Validated tasks / $"; chosen: !root.activityMode; onActivated: root.modeSelected('validated') }
            }
            Label {
                width: parent.width
                text: root.selected
                    ? root.selected.name + (root.selected.plan ? "  /  " + root.selected.plan : "")
                    : "All subscriptions · value comparison"
                font.pixelSize: Style.font.subtitle
            }
            Label {
                width: parent.width
                color: root.secondary
                wrapMode: Text.WordWrap
                text: root.activityMode
                    ? "Ranks use 30 days of local turns ÷ monthly fee. Counts with partial history are shown without a rank."
                    : "Validated ranks require outcomes and recognized spend for the same period and workload cohort."
            }
            Rectangle { width: parent.width; height: 1; color: root.secondary; opacity: 0.4 }
            Row {
                width: parent.width
                Label { width: parent.width * 0.35; text: "SUBSCRIPTION"; color: Commons.Color.accent }
                Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.22; text: root.activityMode ? "TURNS / $ *" : "TASKS / $"; color: Commons.Color.accent }
                Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.22; text: root.activityMode ? "TURNS · 30D" : "VALIDATED"; color: Commons.Color.accent }
                Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.21; text: root.activityMode ? "USD / MONTH" : "SPEND (USD)"; color: Commons.Color.accent }
            }
            Repeater {
                model: root.selected ? [root.selected] : root.providers
                Column {
                    required property var modelData
                    width: parent.width
                    spacing: Style.space(8)
                    Row {
                        width: parent.width
                        Label { width: parent.width * 0.35; text: modelData.valueLabel + " · " + modelData.name }
                        Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.22; text: root.value(modelData) }
                        Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.22; text: root.metric(root.activityMode ? modelData.activity.observed_turns : (modelData.economics && modelData.valueStatus !== "unranked" ? modelData.economics.validated_tasks : null)) }
                        Label { horizontalAlignment: Text.AlignRight; width: parent.width * 0.21; text: root.cashText(root.activityMode ? (modelData.activity.price ? modelData.activity.price.monthly_usd : null) : (modelData.economics && modelData.valueStatus !== "unranked" ? modelData.economics.spend_usd : null)) }
                    }
                    Label {
                        visible: root.selected !== null
                        width: parent.width
                        color: root.secondary
                        wrapMode: Text.WordWrap
                        text: !root.activityMode ? modelData.economicsReason
                            : modelData.valueLabel === 'Partial history' ? (modelData.stats.note || 'The 30-day activity count is incomplete.')
                            : modelData.valueLabel === 'No local turns' && modelData.stats.note ? modelData.stats.note
                            : modelData.activity.price ? modelData.activity.price.basis + ' · ' + root.metric(modelData.activity.pi_turns) + ' Pi turns included'
                            : modelData.activity.reason || 'No local activity data'
                    }
                    Rectangle { width: parent.width; height: 1; color: Qt.alpha(Commons.Color.muted, 0.25) }
                }
            }
            Label { visible: !root.selected; width: parent.width; color: root.secondary; text: root.activityMode ? "Fees use saved prices or invoice amounts; annual plans are shown per month. Open a subscription for its source." : "Only comparable tasks and spend receive a validated rank." }
            Column {
                visible: root.selected !== null
                width: parent.width
                spacing: Style.space(8)
                Label { text: "SUBSCRIPTION PRICE"; color: Commons.Color.accent; font.bold: true }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: root.selected && root.selected.activity.price && root.selected.activity.price.basis
                        ? root.selected.activity.price.basis + ' · ' + root.selected.activity.price.source
                        : 'Enter the subscription fee in USD.'
                }
                Row {
                    spacing: Style.space(8)
                    TextField {
                        id: priceInput
                        objectName: "subscriptionPriceInput"
                        width: Style.space(140)
                        placeholderText: "USD amount"
                        Accessible.name: "Subscription price in USD"
                        onTextEdited: root.priceDirty = true
                        onAccepted: root.savePriceEditor()
                        color: Commons.Color.foreground
                        placeholderTextColor: root.secondary
                        selectionColor: Commons.Color.accent
                        selectedTextColor: Commons.Color.background
                        font.family: Style.font.family
                        background: Rectangle {
                            color: Commons.Color.background
                            border.color: priceInput.activeFocus ? Commons.Color.accent : Commons.Color.muted
                        }
                    }
                    Action {
                        id: cycleInput
                        objectName: "subscriptionCycleInput"
                        property int currentIndex: 0
                        title: currentIndex ? "Annual ↔" : "Monthly ↔"
                        onActivated: { currentIndex = currentIndex ? 0 : 1; root.priceDirty = true }
                    }
                    Action {
                        objectName: "subscriptionPriceSave"
                        title: root.savingPrice ? 'Saving…' : 'Save price'
                        onActivated: root.savePriceEditor()
                    }
                }
                Label { width: parent.width; visible: root.priceStatus !== "" && root.priceError === ""; text: root.priceStatus; color: Commons.Color.accent }
                Label { width: parent.width; visible: root.priceError !== ''; text: root.priceError; color: Commons.Color.urgent }
            }
            Column {
                width: parent.width
                spacing: Style.space(6)
                Label { text: "VALIDATED OUTCOMES"; color: Commons.Color.accent; font.bold: true }
                Label {
                    width: parent.width; color: root.secondary
                    text: root.modelRows.length
                        ? root.modelRows[0].start + " to " + root.modelRows[0].end
                          + " · Observed sample. The estimated plan fee for this interval is split by observed turns. Fewer than five validations are provisional."
                        : ((root.selected ? [root.selected] : root.providers).some(p => p.outcomeValue && p.outcomeValue.status === "invalid")
                           ? "Outcome export could not be read." : "No model outcome sample available.")
                }
                Repeater {
                    model: root.modelRows
                    Row {
                        required property var modelData
                        width: parent.width; spacing: Style.space(8)
                        readonly property real cell: (width - 3 * spacing) / 6
                        Label { width: 2 * parent.cell; text: modelData.label; font.bold: true }
                        Label { width: 1.5 * parent.cell; text: modelData.value.validated + " / " + modelData.value.sample + " validated" + (modelData.value.provisional ? " · provisional" : "") }
                        Label { width: 1.25 * parent.cell; text: root.metric(modelData.value.turns_per_validated) + " turns / validated" }
                        Label { objectName: "outcomeCost-" + modelData.label; width: 1.25 * parent.cell; text: modelData.value.usd_per_validated === null ? "Cost unknown" : root.cashText(modelData.value.usd_per_validated) + " / validated" }
                    }
                }
            }
            Column {
                visible: !root.selected
                width: parent.width
                spacing: Style.space(8)
                Label { text: "DATA COVERAGE"; color: Commons.Color.accent; font.bold: true }
                Label { width: parent.width; color: root.secondary; text: "What is available for this comparison. Captured records may cover only part of the period." }
                Row {
                    width: parent.width
                    spacing: Style.space(8)
                    readonly property real cellWidth: (width - 4 * spacing) / 5
                    Label { width: parent.cellWidth; text: "PROVIDER"; color: root.secondary; font.pixelSize: Style.font.caption }
                    Label { width: parent.cellWidth; text: "LOCAL ACTIVITY"; color: root.secondary; font.pixelSize: Style.font.caption }
                    Label { width: parent.cellWidth; text: "REQUEST REPORT"; color: root.secondary; font.pixelSize: Style.font.caption }
                    Label { width: parent.cellWidth; text: "TASK VALIDATION"; color: root.secondary; font.pixelSize: Style.font.caption }
                    Label { width: parent.cellWidth; text: "BILLING"; color: root.secondary; font.pixelSize: Style.font.caption }
                }
                Repeater {
                    model: root.providers
                    Column {
                        required property var modelData
                        width: parent.width
                        spacing: Style.space(8)
                        Row {
                            width: parent.width
                            spacing: Style.space(8)
                            readonly property real cellWidth: (width - 4 * spacing) / 5
                            Label { width: parent.cellWidth; text: modelData.name; font.bold: true }
                            Label { width: parent.cellWidth; text: root.localCoverageText(modelData); color: modelData.stats.available ? Commons.Color.foreground : root.secondary }
                            Label { width: parent.cellWidth; text: root.reportCoverageText(modelData); color: modelData.report.source ? Commons.Color.foreground : root.secondary }
                            Label { width: parent.cellWidth; text: root.taskCoverageText(modelData); color: modelData.outcomes.available ? Commons.Color.foreground : root.secondary }
                            Label { width: parent.cellWidth; text: root.billingCoverageText(modelData); color: modelData.billing.available ? Commons.Color.foreground : root.secondary }
                        }
                        Rectangle { width: parent.width; height: 1; color: Qt.alpha(Commons.Color.muted, 0.25) }
                    }
                }
                Row {
                    width: parent.width
                    spacing: Style.space(8)
                    Label {
                        width: parent.width - importHelpAction.implicitWidth - Style.space(8)
                        color: root.secondary
                        text: root.providers.length
                            ? root.importStatus(root.providers[0].reportImport, 'Report') + '  ·  '
                                + root.importStatus(root.providers[0].outcomeImport, 'Outcome')
                            : 'Import status unavailable'
                    }
                    Action {
                        id: importHelpAction
                        title: root.showImportHelp ? 'Hide import help' : 'Import help'
                        onActivated: root.showImportHelp = !root.showImportHelp
                    }
                }
                Label {
                    width: parent.width
                    visible: root.showImportHelp
                    color: root.secondary
                    text: "OpenCode JSON/Console CSV exports: copy into ~/.local/state/tmos-ai-usage/imports/ and refresh (with --state-dir, use that directory's imports/). For billing, run collector/billing_ledger.py --invoice <record.json> --evidence <private-receipt>; keep source material local. For outcome capture, use collector/task_runner.py run/verify/accept or put event JSONL in outcome-events/. Rejected and waiting counts above identify import problems without showing filenames or paths."
                }
            }
            // Capacity: one row per subscription, in ranking order, named in full on its own row. The
            // three windows are independent limits, so each is its own meter and number, never a line.
            Column {
                id: capacitySection
                visible: !root.selected
                width: parent.width
                spacing: Style.space(6)
                readonly property real gap: Style.space(8)
                // The name column lines up with SUBSCRIPTION in the ranking table above.
                readonly property real nameWidth: width * 0.35
                readonly property real cellWidth: (width - nameWidth - 3 * gap) / 3
                Label { text: "CAPACITY · % REMAINING"; color: Commons.Color.accent; font.bold: true }
                Row {
                    width: parent.width
                    spacing: capacitySection.gap
                    Label { width: capacitySection.nameWidth; text: "SUBSCRIPTION"; color: root.secondary; font.pixelSize: Style.font.caption }
                    Repeater {
                        model: Model.WINDOW_ORDER
                        Label {
                            required property string modelData
                            objectName: "capacityHeader-" + modelData
                            width: capacitySection.cellWidth
                            text: Model.WINDOW_LABEL[modelData]
                            color: root.secondary
                            font.pixelSize: Style.font.caption
                        }
                    }
                }
                Repeater {
                    model: root.capacityRows
                    Column {
                        id: capacityRow
                        required property var modelData
                        objectName: "capacityRow-" + modelData.id
                        width: parent.width
                        spacing: Style.space(6)
                        Row {
                            width: parent.width
                            spacing: capacitySection.gap
                            // The status word follows the name, or starts the next line when the
                            // name fills the column.
                            Flow {
                                width: capacitySection.nameWidth
                                spacing: Style.space(6)
                                Label {
                                    objectName: "capacityName-" + capacityRow.modelData.id
                                    width: Math.min(implicitWidth, parent.width)
                                    text: capacityRow.modelData.title
                                }
                                Label {
                                    objectName: "capacityStatus-" + capacityRow.modelData.id
                                    visible: text !== ""
                                    width: Math.min(implicitWidth, parent.width)
                                    text: capacityRow.modelData.statusWord
                                    color: root.toneColor(capacityRow.modelData.statusTone)
                                }
                            }
                            Repeater {
                                model: capacityRow.modelData.cells
                                Item {
                                    id: capacityCell
                                    required property var modelData
                                    readonly property string cellId: capacityRow.modelData.id + "-" + modelData.key
                                    readonly property string tone: modelData.tone
                                    objectName: "capacityCell-" + cellId
                                    width: capacitySection.cellWidth
                                    height: capacityText.implicitHeight
                                    Rectangle {
                                        objectName: "capacityTrack-" + capacityCell.cellId
                                        anchors.left: parent.left
                                        anchors.right: capacityText.left
                                        anchors.rightMargin: Style.space(8)
                                        anchors.verticalCenter: parent.verticalCenter
                                        height: Style.space(6)
                                        radius: height / 2
                                        color: Qt.alpha(Commons.Color.muted, 0.2)
                                        visible: capacityCell.modelData.known
                                        Rectangle {
                                            objectName: "capacityFill-" + capacityCell.cellId
                                            width: parent.width * capacityCell.modelData.fill
                                            height: parent.height
                                            radius: parent.radius
                                            color: root.toneColor(capacityCell.tone)
                                        }
                                    }
                                    Label {
                                        id: capacityText
                                        objectName: "capacityText-" + capacityCell.cellId
                                        anchors.right: parent.right
                                        width: capacityCell.modelData.known ? Math.ceil(percentMetrics.advanceWidth) : parent.width
                                        horizontalAlignment: Text.AlignRight
                                        wrapMode: capacityCell.modelData.known ? Text.NoWrap : Text.Wrap
                                        text: capacityCell.modelData.text
                                        color: root.toneColor(capacityCell.tone)
                                        Accessible.name: capacityCell.modelData.speech
                                    }
                                }
                            }
                        }
                        Rectangle { width: parent.width; height: 1; color: Qt.alpha(Commons.Color.muted, 0.25) }
                    }
                }
                Label {
                    objectName: "capacityFootnote"
                    width: parent.width
                    color: root.secondary
                    text: "Each window is a separate limit with its own reset; a row is not a trend. “not reported”: this reading has no such window. “no reading”: the provider gave no current reading. Capacity is separate from task value."
                }
            }
            Column {
                visible: !root.selected && root.hasComparableActivityAndCash(root.providers)
                width: parent.width
                spacing: Style.space(6)
                Label { text: "OBSERVED TURNS AND CASH PAID · INDEPENDENT SCALES"; color: Commons.Color.accent; font.bold: true }
                Label { width: parent.width; color: root.secondary; text: "Bars show captured totals only. Turns use the left scale; cash paid uses the right scale. Each value carries its own observation window; these totals do not establish cost per turn and billing does not affect rankings." }
                Canvas {
                    id: activityCashChart
                    width: parent.width
                    height: Math.max(Style.space(100), root.providers.length * Style.space(28) + Style.space(24))
                    property var rows: root.providers
                    property color ink: Commons.Color.foreground
                    property color accent: Commons.Color.accent
                    property color muted: root.secondary
                    onRowsChanged: requestPaint()
                    onWidthChanged: requestPaint()
                    onPaint: {
                        var ctx = getContext('2d'); ctx.reset();
                        var turns = rows.map(p => p.activity && typeof p.activity.observed_turns === 'number' ? p.activity.observed_turns : null);
                        var cash = rows.map(p => p.billing && typeof p.billing.cashPaidUsd === 'number' ? p.billing.cashPaidUsd : null);
                        var maxTurns = 0, maxCash = 0;
                        turns.forEach(function(n) { if (n !== null && n > maxTurns) maxTurns = n; });
                        cash.forEach(function(n) { if (n !== null && n > maxCash) maxCash = n; });
                        var left = 135, right = width - 115, rowH = Style.space(28), top = 12;
                        ctx.font = String(Style.font.caption) + 'px ' + Style.font.family;
                        ctx.fillStyle = muted; ctx.fillText('turns · max ' + (maxTurns || '—'), left, 10);
                        ctx.fillText('cash · max $' + (maxCash ? maxCash.toFixed(2) : '—'), right + 8, 10);
                        rows.forEach(function(p, i) {
                            var y = top + i * rowH + 8;
                            ctx.fillStyle = ink; ctx.fillText(p.name, 0, y + 10);
                            if (turns[i] !== null && maxTurns > 0) {
                                ctx.fillStyle = accent; ctx.fillRect(left, y, Math.max(2, (right-left) * turns[i] / maxTurns), 7);
                                ctx.fillStyle = ink; ctx.fillText(String(turns[i]) + ' / ' + (p.activity.window_days || '?') + 'd', right + 8, y + 7);
                            } else { ctx.fillStyle = muted; ctx.fillText('—', right + 8, y + 7); }
                            if (cash[i] !== null && maxCash > 0) {
                                ctx.fillStyle = ink; ctx.globalAlpha = 0.72;
                                ctx.fillRect(left, y + 10, Math.max(2, (right-left) * cash[i] / maxCash), 5);
                                ctx.globalAlpha = 1; ctx.fillStyle = ink; ctx.fillText('$' + cash[i].toFixed(2), right + 8, y + 17);
                            }
                        });
                    }
                }
                Label { width: parent.width; color: root.secondary; text: "Upper bar: observed turns (count / observed days). Lower bar: cash paid (USD) in the billing window. Separate scales and potentially different windows; do not read these as a cost comparison." }
            }
            Column {
                visible: root.selected !== null
                width: parent.width
                spacing: Style.space(12)
                Label {
                    visible: root.selected !== null && root.selected.quotaGroups.length > 0
                    text: "MODEL QUOTAS"; color: Commons.Color.accent; font.bold: true
                }
                Repeater {
                    model: root.selected ? root.selected.quotaGroups : []
                    delegate: Label {
                        required property var modelData
                        objectName: "quotaGroup-" + modelData.name
                        width: parent.width
                        color: root.secondary
                        text: modelData.name + "\n" + Model.quotaGroupDetail(modelData, root.nowMs)
                    }
                }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: root.selected ? (root.selected.activity.source || 'No local transcript source')
                        + ' · observed range ' + (root.selected.activity.first_date || 'unknown') + ' to ' + (root.selected.activity.last_date || 'unknown')
                        + ' · ' + root.metric(root.selected.activity.observed_sessions) + ' local sessions · Pi turns: ' + root.metric(root.selected.activity.pi_turns) + '. Other harnesses may be missing.' : ''
                }
                Label { text: "REQUEST HEALTH & COVERAGE"; color: Commons.Color.accent; font.bold: true }
                Label { width: parent.width; text: root.selected ? (root.selected.report.source || "No detailed provider report") + (root.selected.report.observed_at ? ' · '+root.selected.report.observed_at : '') : '' }
                Label { width: parent.width; color: root.secondary; text: root.selected ? (root.selected.report.note || "Detailed request health is unavailable for this source.") : '' }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: root.selected
                        ? root.importStatus(root.selected.reportImport, 'Report') + '  ·  '
                            + root.importStatus(root.selected.outcomeImport, 'Outcome')
                        : ''
                }
                Label {
                    width: parent.width
                    visible: root.selected !== null && !!root.selected.report.coverage
                    color: Commons.Color.accent
                    text: {
                        if (!root.selected || !root.selected.report.coverage) return '';
                        var c = root.selected.report.coverage;
                        return root.reportCoverageText(root.selected)
                            + (typeof c.first_started_at_ms === 'number' && typeof c.last_started_at_ms === 'number'
                               ? ' · ' + root.timestamp(c.first_started_at_ms) + ' → ' + root.timestamp(c.last_started_at_ms) : '');
                    }
                }
                Repeater {
                    model: root.selected ? Object.keys(root.selected.report.metrics || {}) : []
                    Row {
                        required property string modelData
                        width: parent.width
                        Label { width: parent.width * 0.65; text: modelData }
                        Label { text: root.metric(root.selected.report.metrics[modelData]) }
                    }
                }
                Repeater {
                    model: root.selected ? root.selected.report.models || [] : []
                    Label {
                        required property var modelData
                        width: parent.width
                        text: modelData.name + ' · ' + root.metric(modelData.requests) + ' requests · input ' + root.metric(modelData.input)
                            + ' · output ' + root.metric(modelData.output) + ' · cache read ' + root.metric(modelData.cache_read)
                    }
                }
                Label { text: "BILLING HISTORY · OBSERVED ONLY"; color: Commons.Color.accent; font.bold: true }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: root.selected && root.selected.billing.available
                        ? 'Cash paid: ' + root.cashText(root.selected.billing.cashPaidUsd)
                            + ' · known service allocation: ' + root.cashText(root.selected.billing.allocatedKnownUsd)
                            + ' · ' + root.metric(root.selected.billing.unknownPeriods) + ' payment(s) with unknown service period'
                            + (root.selected.billing.periodStart ? ' · ' + root.selected.billing.periodStart + ' → ' + root.selected.billing.periodEnd : '')
                            + ' · coverage incomplete'
                        : 'Billing history unavailable; no amount is assumed.'
                }
                Label { width: parent.width; color: root.secondary; text: root.selected && root.selected.billing.available ? root.selected.billing.note : '' }
                Repeater {
                    model: root.selected && root.selected.billing.available ? root.selected.billing.invoices : []
                    Column {
                        required property var modelData
                        width: parent.width
                        spacing: Style.space(2)
                        Label { width: parent.width; text: modelData.paidAt + ' · paid ' + root.cashText(modelData.paidUsd) + ' · base ' + root.cashText(modelData.baseUsd) + ' · discount ' + root.cashText(modelData.discountUsd) + ' · tax ' + root.cashText(modelData.taxUsd) + ' · fees ' + root.cashText(modelData.feesUsd) }
                        Label { width: parent.width; color: root.secondary; text: modelData.serviceStart && modelData.serviceEnd ? 'Service period: ' + modelData.serviceStart + ' → ' + modelData.serviceEnd : 'Service period unknown' }
                    }
                }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: "Private receipt import: keep the original source receipt locally, prepare its invoice record, then run python3 <tmos.usage>/collector/billing_ledger.py --state-dir ~/.local/state/tmos-ai-usage --invoice <invoice-record.json> --evidence <private-source-receipt>. Enter processing fees in fees_usd separately from tax. The private ledger retains evidence; this view shows only approved billing fields."
                }
                Column {
                    width: parent.width
                    spacing: Style.space(6)
                    visible: root.selected !== null && !!root.selected.consoleReport.note
                    Label { text: "CONSOLE WORKSPACE REPORT"; color: Commons.Color.accent; font.bold: true }
                    Label { width: parent.width; color: root.secondary; text: root.selected ? root.selected.consoleReport.note || '' : '' }
                    Label { width: parent.width; text: root.selected ? 'Observed: ' + (root.selected.consoleReport.observed_at || 'unavailable') : '' }
                    Repeater {
                        model: root.selected ? Object.keys(root.selected.consoleReport.metrics || {}) : []
                        Row {
                            required property string modelData
                            width: parent.width
                            Label { width: parent.width * 0.65; text: modelData }
                            Label { text: root.metric(root.selected.consoleReport.metrics[modelData]) }
                        }
                    }
                }
                Label { text: "PUBLISHED DEALS"; color: Commons.Color.accent; font.bold: true }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: "Dated provider observations, separate from measured spend. Recheck availability before routing; this view does not change routing or enable paid fallback."
                }
                Repeater {
                    model: root.selected ? root.selected.offers : []
                    Column {
                        required property var modelData
                        width: parent.width
                        spacing: Style.space(4)
                        Label {
                            width: parent.width
                            text: modelData.model + ' · ' + root.offerStatus(modelData)
                            color: Commons.Color.accent
                        }
                        Label { width: parent.width; text: modelData.description + ' ' + modelData.terms }
                        Label { width: parent.width; text: modelData.source; color: root.secondary }
                    }
                }
                Label { text: "LOCAL TRANSCRIPT TOKENS BY MODEL"; color: Commons.Color.accent; font.bold: true }
                Label { width: parent.width; color: root.secondary; text: root.selected ? root.selected.stats.sourceText || root.selected.stats.note : '' }
                Repeater {
                    model: root.selected ? root.selected.stats.models : []
                    Column {
                        required property var modelData
                        width: parent.width
                        spacing: Style.space(4)
                        Label { width: parent.width; text: modelData.id + ' · ' + modelData.tokenText }
                        Rectangle { width: parent.width; height: Style.space(4); color: Qt.alpha(Commons.Color.muted, 0.2); Rectangle { width: parent.width * modelData.share; height: parent.height; color: Commons.Color.accent } }
                        Label { width: parent.width; text: modelData.detailText; color: root.secondary; font.pixelSize: Style.font.caption }
                    }
                }
                Label {
                    width: parent.width
                    visible: root.selected !== null && root.selected.valueStatus !== 'unranked'
                    text: root.selected && root.selected.economics ? 'Period: ' + root.selected.economics.period + ' · Cohort: ' + root.selected.economics.cohort
                        + ' · Turns: ' + root.metric(root.selected.economics.turns) + ' · Reworked tasks: ' + root.metric(root.selected.economics.reworked_tasks)
                        + ' · Failed tasks: ' + root.metric(root.selected.economics.failed_tasks) : ''
                }
                Label { text: "TASK OUTCOMES · OBSERVED LEDGER COUNTS"; color: Commons.Color.accent; font.bold: true }
                Label {
                    width: parent.width
                    color: root.secondary
                    text: root.selected && root.selected.outcomes.available
                        ? root.selected.outcomes.coverageText
                            + (root.selected.outcomes.interval ? ' · ' + root.selected.outcomes.interval.start + ' → ' + root.selected.outcomes.interval.end : '')
                        : "No outcome ledger summary is available. Provider request success does not establish task validation."
                }
                Label {
                    width: parent.width
                    visible: root.selected !== null && root.selected.outcomes.available
                    text: root.selected && root.selected.outcomes.available
                        ? 'Tasks ' + root.metric(root.selected.outcomes.counts.tasks) + ' · pending ' + root.metric(root.selected.outcomes.counts.pending)
                            + ' · validated ' + root.metric(root.selected.outcomes.counts.validated) + ' · failed ' + root.metric(root.selected.outcomes.counts.failed)
                            + ' · abandoned ' + root.metric(root.selected.outcomes.counts.abandoned) + ' · reworked ' + root.metric(root.selected.outcomes.counts.reworked)
                            + ' · turns ' + root.metric(root.selected.outcomes.counts.turns) + ' · errors ' + root.metric(root.selected.outcomes.counts.errors)
                        : ''
                }
                Repeater {
                    model: root.selected && root.selected.outcomes.available ? root.selected.outcomes.cohorts : []
                    Label {
                        required property var modelData
                        width: parent.width
                        color: root.secondary
                        text: modelData.name + ' · tasks ' + root.metric(modelData.counts.tasks)
                            + ' · validated ' + root.metric(modelData.counts.validated) + ' · failed ' + root.metric(modelData.counts.failed)
                            + ' · turns ' + root.metric(modelData.counts.turns)
                    }
                }
                Label { width: parent.width; color: root.secondary; text: root.selected && root.selected.outcomes.available ? "Observed ledger events are incomplete population coverage. Unrecorded tasks may be missing; these counts do not assert complete coverage." : "No outcome ledger summary is available. Record task lifecycle and turn events with outcome_ledger.py, then refresh the usage report. No counts are inferred from request success." }
                TaskReview {
                    width: parent.width
                    visible: root.selected !== null
                    provider: root.selected ? root.selected.id : ""
                    tasks: root.taskReviews
                    truncated: root.taskReviewTruncated
                    unavailableCount: root.taskReviewUnavailable
                    loading: root.taskReviewLoading
                    deciding: root.taskReviewDeciding
                    errorText: root.taskReviewError
                    statusText: root.taskReviewStatus
                    onRefreshRequested: root.taskReviewsRequested()
                    onDecisionRequested: function(taskRef, reviewer, decision, expectedRun, expectedVerification, semanticAccepted) {
                        root.taskDecisionRequested(taskRef, reviewer, decision, expectedRun, expectedVerification, semanticAccepted)
                    }
                }
            }
        }
    }
}
