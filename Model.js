// shell/plugins/tmos.usage/Model.js — every bit of arithmetic and formatting the surface does.
//
// Deliberately pure: it takes the document tools/usage_collector.py wrote and returns view rows.
// It never fetches, never guesses a number the collector did not provide, and never invents a
// window a provider does not publish. Colour is returned as a *token name* ("urgent" | "warn" |
// "ok" | "muted"), never a literal — the QML maps it onto qs.Commons Color tokens (gate N3).
//
// Shape of the surface, which this file serves: EVERY subscription is on the first page, always.
// The panel is a list, not a switcher — nothing is hidden behind a provider picker. An expansion
// under a row adds depth (limits with resets, the prepaid ledger, tokens by day, tokens by model)
// and only ever adds: collapsed, every provider still shows its name, plan, status and all three
// windows, so comparing subscriptions down the page never needs a click.
//
// Style: declarations sit at the top of their function and strings are built with template
// literals, which is what the JS linter the shell runs over plugin scripts expects. `var` is kept
// deliberately — it is the QML-JS idiom, and this file is loaded by the Qt V4 engine, not a browser.
//
// biome-ignore-all lint/correctness/noUnusedVariables: this is a QML library module. Its callers
// are QML (`import "Model.js" as Model` in BarWidget.qml), and a `.pragma library` file has no JS
// importers at all — the linter reports the module's whole public surface as unused because it
// cannot see across the QML boundary (it also reports `.pragma library` itself as a parse error).
.pragma library
.import "Value.js" as Value

var WINDOW_LABEL = { "5h": "5h", "week": "Week", "month": "Month" }
var WINDOW_ORDER = ["5h", "week", "month"]

var PROVIDER_LABEL = {
  "claude-code": "Claude Code",
  "codex": "Codex",
  "clinepass": "ClinePass",
  "command-code": "Command Code",
  "opencode-go": "OpenCode Go",
  "antigravity": "Google AI / Antigravity"
}

// Status badges. "estimate" is not a failure — it is a number TMOS derived rather than read, and
// it is labelled so nobody mistakes it for the provider's own meter. "stale" is the provider's own
// meter from an earlier read, served while the endpoint is rate-limited or the token needs a refresh.
var STATUS_LABEL = {
  ok: "", estimate: "estimate", stale: "stale", unauthenticated: "sign in", unknown: "unknown", error: "error"
}
var STATUS_TONE = {
  ok: "ok", estimate: "warn", stale: "warn", unauthenticated: "muted", unknown: "muted", error: "urgent"
}

// Local weekday names, for the day rows. Index matches Date.getDay().
var DAY_NAMES = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
var MONTH_NAMES = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]

function emptyDocument(error) {
  return { ok: false, error: error, providers: [], observedAt: 0, totals: normalizeTotals(null) }
}

function parseDocument(text, mode) {
  var doc, observedAt, rows, i, reportImport, outcomeImport
  if (!text || !String(text).trim()) return emptyDocument("no usage cache yet")
  try {
    doc = JSON.parse(String(text))
  } catch (e) {
    return emptyDocument("usage cache is not JSON")
  }
  if (!doc || typeof doc !== "object" || !Array.isArray(doc.providers))
    return emptyDocument("usage cache has no providers")
  observedAt = Date.parse(doc.observed_at || "") || 0
  rows = []
  reportImport = normalizeImport(doc.report_import, "report")
  outcomeImport = normalizeImport(doc.outcome_import, "outcome")
  for (i = 0; i < doc.providers.length; i++) {
    var provider = normalizeProvider(doc.providers[i], observedAt, reportImport, outcomeImport)
    provider.outcomeModels = doc.outcome_models || null
    rows.push(provider)
  }
  rows = (mode || doc.comparison_mode) === "activity" ? Value.rankActivity(rows) : Value.rankProviders(rows, doc.economics_context)
  return { ok: true, error: "", providers: rows, observedAt: observedAt, totals: normalizeTotals(doc.totals) }
}

function normalizeProvider(rawRow, observedAtMs, reportImport, outcomeImport) {
  var id, windows, list, i, w, status, row, observedAt, resetsInS, resetsAt, resetsAtMs
  row = rawRow || {}
  id = String(row.provider || "?")
  observedAt = Date.parse(row.observed_at || "") || observedAtMs || 0
  windows = {}
  list = Array.isArray(row.windows) ? row.windows : []
  for (i = 0; i < list.length; i++) {
    w = list[i]
    if (!w || WINDOW_LABEL[w.name] === undefined) continue
    resetsInS = (typeof w.resets_in_s === "number") ? w.resets_in_s : -1
    resetsAt = typeof w.resets_at === "string" ? w.resets_at : ""
    resetsAtMs = resetsAt ? (Date.parse(resetsAt) || 0) : 0
    if (!resetsAtMs && resetsInS > 0 && observedAt > 0) {
      resetsAtMs = observedAt + resetsInS * 1000
    }
    windows[w.name] = {
      name: w.name,
      label: WINDOW_LABEL[w.name],
      usedPct: number(w.used_pct),
      remainingPct: number(w.remaining_pct),
      resetsInS: resetsInS,
      resetsAt: resetsAt,
      resetsAtMs: resetsAtMs
    }
  }
  status = String(row.status || "unknown")
  return {
    id: id,
    economics: row.economics || null,
    economicsReason: String(row.economics_reason || "Validated task and spend evidence unavailable."),
    activity: row.activity || {},
    outcomeValue: row.outcome_value || {},
    report: row.report || {},
    outcomes: normalizeOutcomes(row.outcomes),
    billing: normalizeBilling(row.billing),
    reportImport: reportImport || normalizeImport(null, "report"),
    outcomeImport: outcomeImport || normalizeImport(null, "outcome"),
    consoleReport: row.console_report || {},
    offers: Array.isArray(row.offers) ? row.offers : [],
    // A definition-based provider carries its own display name; a built-in never does, so this
    // leaves every built-in row exactly as it was and lets a definition name itself properly.
    name: PROVIDER_LABEL[id] || (row.label ? String(row.label) : id),
    plan: row.plan ? String(row.plan) : "",
    source: String(row.source || ""),
    status: status,
    statusLabel: STATUS_LABEL[status] === undefined ? status : STATUS_LABEL[status],
    statusTone: STATUS_TONE[status] || "muted",
    note: row.note ? String(row.note) : "",
    quotaGroups: normalizeQuotaGroups(row.quota_groups, observedAt),
    observedAt: observedAt,
    windows: windows,
    hasWindows: WINDOW_ORDER.some((k) => windows[k] !== undefined),
    balance: normalizeBalance(row.balance),
    stats: normalizeStats(row.stats)
  }
}

// Import projections are count-only. Never forward collector notes, paths, names, or errors.
function normalizeImport(raw, kind) {
  var fields, result
  fields = kind === "report"
    ? [["newCount", "imported"], ["unchangedCount", "unchanged"], ["rejectedCount", "rejected"], ["pendingCount", "deferred"]]
    : [["newCount", "applied"], ["unchangedCount", "duplicates"], ["rejectedCount", "rejected_files"], ["pendingCount", "pending_files"]]
  result = { available: false, failed: !!raw && typeof raw === "object", newCount: null, unchangedCount: null, rejectedCount: null, pendingCount: null }
  if (!raw || typeof raw !== "object") return result
  fields.forEach(function(pair) { result[pair[0]] = nullableNumber(raw[pair[1]]) })
  result.available = result.newCount !== null || result.unchangedCount !== null || result.rejectedCount !== null || result.pendingCount !== null
  result.failed = !result.available
  return result
}

function nullableNumber(value) {
  var n
  if (value === null || value === undefined || value === "" || typeof value === "boolean") return null
  n = Number(value)
  return isFinite(n) ? n : null
}

// Groups keep their normalized windows, so a view formats the reset countdown against its own
// clock (quotaGroupDetail with nowMs) instead of the time the document was parsed. `detail` is the
// same text as of parsing, for callers without a clock.
function normalizeQuotaGroups(raw, observedAtMs) {
  var groups, i, j, group, windows, list, win, resetsInS, resetsAt, resetsAtMs, entry
  if (!Array.isArray(raw)) return []
  groups = []
  for (i = 0; i < raw.length; i++) {
    group = raw[i]
    list = []
    windows = group && Array.isArray(group.windows) ? group.windows : []
    for (j = 0; j < windows.length; j++) {
      win = windows[j]
      if (!win || WINDOW_LABEL[win.name] === undefined || nullableNumber(win.remaining_pct) === null) continue
      resetsInS = (typeof win.resets_in_s === "number") ? win.resets_in_s : -1
      resetsAt = typeof win.resets_at === "string" ? win.resets_at : ""
      resetsAtMs = resetsAt ? (Date.parse(resetsAt) || 0) : 0
      if (!resetsAtMs && resetsInS > 0 && observedAtMs > 0) {
        resetsAtMs = observedAtMs + resetsInS * 1000
      }
      list.push({
        name: win.name,
        label: WINDOW_LABEL[win.name],
        remainingPct: Number(win.remaining_pct),
        resetsInS: resetsInS,
        resetsAt: resetsAt,
        resetsAtMs: resetsAtMs
      })
    }
    if (list.length > 0) {
      entry = { name: String(group && group.name || "Model group"), windows: list }
      entry.detail = quotaGroupDetail(entry)
      groups.push(entry)
    }
  }
  return groups
}

function quotaGroupDetail(group, nowMs) {
  var lines, i, list, win, reset
  // A QML delegate's modelData holds the windows as a list type that Array.isArray rejects.
  list = group ? group.windows : null
  if (!list || typeof list.length !== "number") return group && group.detail ? String(group.detail) : ""
  lines = []
  for (i = 0; i < list.length; i++) {
    win = list[i]
    if (!win) continue
    reset = resetText(win, nowMs)
    lines.push(`${win.label}: ${Number(win.remainingPct).toFixed(1)}% left${reset ? " · " + reset : ""}`)
  }
  return lines.join("\n")
}

// Outcomes are observed ledger counts, never a claim that the whole task population was captured.
function normalizeOutcomes(raw) {
  var counts, coverage, cohorts, keys, i, cohortCounts, c
  if (!raw || typeof raw !== "object" || raw.available === false || !raw.counts || typeof raw.counts !== "object")
    return { available: false, counts: {}, cohorts: [], coverageText: "No outcome ledger summary is available." }
  counts = raw.counts
  coverage = raw.coverage || {}
  cohorts = []
  keys = raw.by_cohort && typeof raw.by_cohort === "object" ? Object.keys(raw.by_cohort).sort() : []
  for (i = 0; i < keys.length; i++) {
    cohortCounts = raw.by_cohort[keys[i]] || {}
    c = {};
    ["tasks", "pending", "validated", "failed", "abandoned", "reworked", "turns", "errors"].forEach(function(k) { c[k] = nullableNumber(cohortCounts[k]) })
    cohorts.push({ name: keys[i], counts: c })
  }
  return {
    available: true,
    counts: {
      tasks: nullableNumber(counts.tasks), pending: nullableNumber(counts.pending),
      validated: nullableNumber(counts.validated), failed: nullableNumber(counts.failed),
      abandoned: nullableNumber(counts.abandoned), reworked: nullableNumber(counts.reworked),
      turns: nullableNumber(counts.turns), errors: nullableNumber(counts.errors)
    },
    coverageText: `${String(coverage.kind || "observed ledger events")} · incomplete; observed counts only`,
    interval: raw.interval || null,
    cohort: String(raw.cohort || ""), cohorts: cohorts
  }
}

// Billing projection is allowlisted: source references, evidence paths, and filenames never cross
// into the view model. Null amounts remain unknown instead of becoming $0.00.
function normalizeBilling(raw) {
  var invoices, i, invoice, result
  if (!raw || typeof raw !== "object") return { available: false, cashPaidUsd: null, allocatedKnownUsd: null, unknownPeriods: null, complete: false, invoices: [], note: "No billing summary is available." }
  invoices = []
  for (i = 0; i < (Array.isArray(raw.invoices) ? raw.invoices.length : 0); i++) {
    invoice = raw.invoices[i] || {}
    invoices.push({ paidAt: String(invoice.paid_at || ""), baseUsd: nullableNumber(invoice.base_usd),
      discountUsd: nullableNumber(invoice.discount_usd), taxUsd: nullableNumber(invoice.tax_usd),
      feesUsd: nullableNumber(invoice.fees_usd) === null ? 0 : nullableNumber(invoice.fees_usd),
      paidUsd: nullableNumber(invoice.paid_usd), serviceStart: String(invoice.service_start || ""),
      serviceEnd: String(invoice.service_end || "") })
  }
  result = {
    cashPaidUsd: nullableNumber(raw.cash_paid_usd),
    available: invoices.length > 0 || nullableNumber(raw.cash_paid_usd) !== null || nullableNumber(raw.allocated_known_usd) !== null,
    allocatedKnownUsd: nullableNumber(raw.allocated_known_usd),
    unknownPeriods: nullableNumber(raw.unknown_service_periods),
    complete: raw.coverage_complete === true, periodStart: String(raw.period_start || ""),
    periodEnd: String(raw.period_end || ""), note: String(raw.note || "Observed invoices only."), invoices: invoices
  }
  return result
}

function number(value) {
  var n = Number(value)
  return isFinite(n) ? n : -1
}

function clamp01(value) {
  var n = Number(value)
  if (!isFinite(n)) return 0
  return Math.max(0, Math.min(1, n))
}

// Big token counts have to read at a glance in one line: "982M", "7.39B", "12.4k". Two decimals
// for billions, one for millions and thousands, and never a decimal on a raw count.
function formatTokens(value) {
  var n = Number(value)
  if (!isFinite(n) || n <= 0) return "0"
  if (n < 1000) return String(Math.round(n))
  if (n < 1e6) return `${(n / 1e3).toFixed(1)}k`
  if (n < 1e9) return `${(n / 1e6).toFixed(1)}M`
  return `${(n / 1e9).toFixed(2)}B`
}

function currencyPrefix(currency) {
  var code = String(currency || "USD").toUpperCase()
  if (code === "USD") return "$"
  if (code === "EUR") return "€"
  if (code === "GBP") return "£"
  return `${code} `
}

function moneyText(value, currency) {
  var n = Number(value)
  if (!isFinite(n)) n = 0
  return `${currencyPrefix(currency)}${n.toFixed(2)}`
}

// The prepaid ledger, or nothing. A provider that publishes no credit balance gets `available:
// false` and draws no section at all — never an empty $0.00 meter.
// The full shape, always. A QML `Text` that reads a string off this object must never be handed
// `undefined` — that is a type warning in the shell's log even when the section is not drawn, and
// a plugin on the marketplace is judged on a clean log as much as on a clean screenshot.
function emptyBalance() {
  return {
    available: false, currency: "USD", remaining: -1, funded: -1, spent: -1, estimated: false,
    remainingText: "", spentText: "", fundedText: "", ratio: -1, alarming: false, detailText: ""
  }
}

function emptyTotals() {
  return { available: false, todayText: "0", weekText: "0", subscriptions: 0, withStats: 0, text: "" }
}

function normalizeBalance(raw) {
  var funded, remaining, spent, currency, estimated, detail, fallbackDetail
  if (!raw || typeof raw !== "object") return emptyBalance()
  funded = number(raw.funded)
  remaining = number(raw.remaining)
  spent = number(raw.spent)
  currency = String(raw.currency || "USD")
  estimated = raw.estimated === true
  detail = estimated ? " · estimated" : ""
  fallbackDetail = estimated ? "estimated" : ""
  return {
    available: true,
    currency: currency,
    remaining: remaining,
    funded: funded,
    spent: spent,
    estimated: estimated,
    remainingText: moneyText(remaining, currency),
    spentText: moneyText(spent, currency),
    fundedText: moneyText(funded, currency),
    ratio: funded > 0 ? clamp01(remaining / funded) : -1,
    // A prepaid account runs low the way a subscription window fills up: the last 10% of the
    // funded credits is the same alarm.
    alarming: funded > 0 && (remaining / funded) <= 0.1,
    detailText: funded > 0
      ? `${moneyText(spent, currency)} spent of ${moneyText(funded, currency)} funded${detail}`
      : fallbackDetail
  }
}

function dayName(date) {
  var parsed = new Date(`${String(date || "")}T00:00:00`)
  if (isNaN(parsed.getTime())) return String(date || "")
  return DAY_NAMES[parsed.getDay()]
}

// Token history, or an explicit "none" that names the reason. `daily` is the whole window and
// `recent_days` its last seven; the view draws the seven and states the coverage.
function normalizeStats(raw) {
  var daily, today, todayKey, recent, peak, days, rawModels, best, models, totals, scan, files
  var todayTokens, todayPrompts, sourceParts, i, j, k, m, d, date, item, total
  var todayText, promptLabel
  if (!raw || typeof raw !== "object" || raw.available !== true) {
    return { available: false, note: (raw && raw.note) ? String(raw.note) : "", days: [], models: [],
             todayText: "", sourceText: "", source: "", coverageDays: 0, todayTokens: 0,
             todayPrompts: 0, weekTokens: 0, weekText: "" }
  }
  daily = Array.isArray(raw.daily) ? raw.daily : []
  today = raw.today && typeof raw.today === "object" ? raw.today : {}
  todayKey = String(today.date || "")
  recent = Array.isArray(raw.recent_days) ? raw.recent_days : daily.slice(-7)
  peak = 0
  for (i = 0; i < recent.length; i++) peak = Math.max(peak, number(recent[i] && recent[i].tokens))
  if (peak <= 0) peak = 1
  days = []
  for (j = 0; j < recent.length; j++) {
    d = recent[j] || {}
    date = String(d.date || "")
    days.push({
      date: date,
      label: date === todayKey ? "Today" : dayName(date),
      today: date === todayKey,
      tokens: number(d.tokens) > 0 ? number(d.tokens) : 0,
      tokenText: formatTokens(number(d.tokens)),
      prompts: number(d.prompts) > 0 ? number(d.prompts) : 0,
      sessions: number(d.sessions) > 0 ? number(d.sessions) : 0,
      ratio: clamp01(number(d.tokens) / peak)
    })
  }
  rawModels = Array.isArray(raw.models) ? raw.models : []
  best = 0
  for (k = 0; k < rawModels.length; k++) best = Math.max(best, number(rawModels[k] && rawModels[k].total_tokens))
  if (best <= 0) best = 1
  models = []
  for (m = 0; m < rawModels.length; m++) {
    item = rawModels[m] || {}
    total = number(item.total_tokens) > 0 ? number(item.total_tokens) : 0
    models.push({
      id: String(item.id || "?"),
      total: total,
      tokenText: formatTokens(total),
      share: clamp01(total / best),
      detailText: `in ${formatTokens(number(item.input_tokens))}`
        + ` · out ${formatTokens(number(item.output_tokens))}`
        + ` · cache read ${formatTokens(number(item.cache_read_tokens))}`
        + ` · cache write ${formatTokens(number(item.cache_write_tokens))}`
    })
  }
  totals = raw.totals && typeof raw.totals === "object" ? raw.totals : {}
  scan = raw.scan && typeof raw.scan === "object" ? raw.scan : {}
  files = number(scan.files_cached) + number(scan.files_scanned)
  todayTokens = number(today.tokens) > 0 ? number(today.tokens) : 0
  todayPrompts = number(today.prompts) > 0 ? number(today.prompts) : 0
  promptLabel = todayPrompts === 1 ? "prompt" : "prompts"
  if (todayTokens > 0) todayText = `${formatTokens(todayTokens)} today`
  else if (todayPrompts > 0) todayText = `${todayPrompts} ${promptLabel} today`
  else todayText = ""
  // Provenance in one line: which transcripts, how many files, and the window they cover.
  sourceParts = []
  if (String(raw.source || "")) sourceParts.push(String(raw.source))
  if (files > 0) sourceParts.push(`${files} ${files === 1 ? "file" : "files"}`)
  if (number(raw.coverage_days) > 0) sourceParts.push(`${number(raw.coverage_days)}d window`)
  return {
    available: true,
    source: String(raw.source || ""),
    note: String(raw.note || ""),
    coverageDays: number(raw.coverage_days),
    days: days,
    models: models,
    todayTokens: todayTokens,
    todayPrompts: todayPrompts,
    todayText: todayText,
    weekTokens: number(totals.tokens) > 0 ? number(totals.tokens) : 0,
    weekText: number(totals.tokens) > 0
      ? `${formatTokens(number(totals.tokens))} in ${number(raw.coverage_days)}d`
      : "",
    sourceText: sourceParts.join(" · ") + (raw.note ? " · " + String(raw.note) : "")
  }
}

function normalizeTotals(raw) {
  var today, week, subscriptions, withStats, parts
  if (!raw || typeof raw !== "object") return emptyTotals()
  today = number(raw.tokens_today) > 0 ? number(raw.tokens_today) : 0
  week = number(raw.tokens_7d) > 0 ? number(raw.tokens_7d) : 0
  subscriptions = number(raw.providers_reported) > 0 ? number(raw.providers_reported) : 0
  withStats = number(raw.providers_with_stats) > 0 ? number(raw.providers_with_stats) : 0
  parts = []
  if (today > 0) parts.push(`${formatTokens(today)} today`)
  if (week > 0) parts.push(`${formatTokens(week)} 7d`)
  if (subscriptions > 0) parts.push(`${subscriptions} subscriptions`)
  return {
    available: withStats > 0,
    todayText: formatTokens(today),
    weekText: formatTokens(week),
    subscriptions: subscriptions,
    withStats: withStats,
    text: parts.join(" · ")
  }
}

// The bar's one number: the least headroom anyone has left right now. A provider with no reading
// contributes nothing — the bar says "—" rather than implying a full tank.
function tightest(providers) {
  var best, i, k, p, w
  best = null
  for (i = 0; i < providers.length; i++) {
    p = providers[i]
    for (k = 0; k < WINDOW_ORDER.length; k++) {
      w = p.windows[WINDOW_ORDER[k]]
      if (!w || w.remainingPct < 0) continue
      if (best === null || w.remainingPct < best.remainingPct)
        best = { provider: p, window: w, remainingPct: w.remainingPct }
    }
  }
  return best
}

function barText(providers) {
  var best = tightest(providers)
  if (best === null) return "AI —"
  return `AI ${Math.round(best.remainingPct)}%`
}

function barTone(providers, warnPct, lowPct) {
  var best = tightest(providers)
  if (best === null) return "muted"
  return tone(best.remainingPct, warnPct, lowPct)
}

// The bar's text for ONE provider: its name, then every window it publishes in the fixed order
// D (5h), W (week), M (month) — each with its one-letter label, so the numbers stay readable
// while providers rotate: "Claude Code D12% W45% M—". The percents are remaining headroom,
// the same numbers the popup meters show. A window a provider does not publish (Anthropic has
// no month) is that letter with a dash ("M—"). A provider with no reading at all shows its status
// word ("sign in", "error") rather than a fake percent.
var BAR_WINDOW_LETTER = { "5h": "D", "week": "W", "month": "M" }

function barWindowText(provider, key) {
  var w = provider.windows[key]
  if (!w || w.remainingPct < 0) return `${BAR_WINDOW_LETTER[key]}—`
  return `${BAR_WINDOW_LETTER[key]}${Math.round(w.remainingPct)}%`
}

function barTextFor(provider) {
  var best, parts, i
  if (!provider) return "AI —"
  best = tightest([provider])
  if (best === null) return `${provider.name} ${provider.statusLabel || "—"}`
  parts = []
  for (i = 0; i < WINDOW_ORDER.length; i++) parts.push(barWindowText(provider, WINDOW_ORDER[i]))
  return `${provider.name} ${parts.join(" ")}${staleSuffix(provider)}`
}

// A served-from-cache meter still has percentages; the marker keeps it from passing for live.
function staleSuffix(provider) {
  return provider && provider.status === "stale" ? ` · ${STATUS_LABEL.stale}` : ""
}

function barToneFor(provider, warnPct, lowPct) {
  var best, t
  if (!provider) return "muted"
  best = tightest([provider])
  if (best === null) return "muted"
  t = tone(best.remainingPct, warnPct, lowPct)
  return provider.status === "stale" && t === "ok" ? STATUS_TONE.stale : t
}

function tone(remainingPct, warnPct, lowPct) {
  if (remainingPct < 0) return "muted"
  if (remainingPct <= lowPct) return "urgent"
  if (remainingPct <= warnPct) return "warn"
  return "ok"
}

// The X-RAY capacity comparison: one row per subscription, in the order given (the ranking), with
// the three limit windows as separate cells. The windows are independent limits, so nothing joins
// them. A window the reading does not carry has no fill, never an empty meter, and says why in words:
// "not reported" when the reading has other windows (or is live), "no reading" when the provider
// gave nothing current, so an absent reading is never stated as a fact about its limits. A live
// reading takes the headroom tone; any other reading (stale, estimated, failed) names its status in
// words and is never drawn in the "ok" colour, but a low one keeps its urgent or warn tone, as in
// the Budget panel and on the bar.
function hasWindowReading(provider) {
  var k, w
  for (k = 0; k < WINDOW_ORDER.length; k++) {
    w = provider && provider.windows ? provider.windows[WINDOW_ORDER[k]] : null
    if (w && typeof w.remainingPct === "number" && w.remainingPct >= 0) return true
  }
  return false
}

function capacityCell(provider, key, warnPct, lowPct) {
  var w, known, live, t
  w = provider && provider.windows ? provider.windows[key] : null
  known = !!w && typeof w.remainingPct === "number" && w.remainingPct >= 0
  live = !!provider && provider.status === "ok"
  t = known ? tone(w.remainingPct, warnPct, lowPct) : "muted"
  return {
    key: key,
    label: WINDOW_LABEL[key],
    known: known,
    fill: known ? clamp01(w.remainingPct / 100) : 0,
    text: known ? percentText(w) : (live || hasWindowReading(provider) ? "not reported" : "no reading"),
    tone: live || t !== "ok" ? t : "muted"
  }
}

function capacityRows(providers, warnPct, lowPct) {
  var rows, i, k, p, cells, title, statusWord, cell
  rows = []
  for (i = 0; i < (providers ? providers.length : 0); i++) {
    p = providers[i]
    cells = []
    title = p.valueLabel ? `${p.valueLabel} · ${p.name}` : String(p.name)
    statusWord = p.status === "ok" ? "" : String(p.statusLabel || p.status || STATUS_LABEL.unknown)
    for (k = 0; k < WINDOW_ORDER.length; k++) {
      cell = capacityCell(p, WINDOW_ORDER[k], warnPct, lowPct)
      // What a screen reader says for this number alone: whose, which window, how fresh.
      cell.speech = `${title}${statusWord ? ` (${statusWord})` : ""} ${cell.label}: ${cell.text}`
      cells.push(cell)
    }
    rows.push({
      id: p.id,
      title: title,
      statusWord: statusWord,
      statusTone: p.statusTone || "muted",
      cells: cells
    })
  }
  return rows
}

// "1d 20h", "3h 05m", "4m", "now". Same shape the providers' own UIs use.
function countdown(seconds) {
  var minutes, days, hours, mins
  if (typeof seconds !== "number" || seconds < 0) return ""
  if (seconds < 60) return "now"
  minutes = Math.floor(seconds / 60)
  days = Math.floor(minutes / 1440)
  hours = Math.floor((minutes % 1440) / 60)
  mins = minutes % 60
  if (days > 0) return hours > 0 ? `${days}d ${hours}h` : `${days}d`
  if (hours > 0) return `${hours}h ${pad(mins)}m`
  return `${mins}m`
}

function pad(n) {
  return n < 10 ? `0${n}` : `${n}`
}

function formatTime(date) {
  var h, m, ampm, h12
  h = date.getHours()
  m = date.getMinutes()
  ampm = h >= 12 ? "PM" : "AM"
  h12 = h % 12 || 12
  return `${h12}:${pad(m)} ${ampm}`
}

function formatResetOccurrence(resetsAtMs, nowMs) {
  var target, now, targetMidnight, nowMidnight, dayDiff, timeStr
  if (!resetsAtMs) return ""
  target = new Date(resetsAtMs)
  if (isNaN(target.getTime())) return ""
  now = (typeof nowMs === "number" && nowMs > 0) ? new Date(nowMs) : new Date()

  targetMidnight = new Date(target.getFullYear(), target.getMonth(), target.getDate()).getTime()
  nowMidnight = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
  dayDiff = Math.round((targetMidnight - nowMidnight) / 86400000)
  timeStr = formatTime(target)

  if (dayDiff === 0) return `Today ${timeStr}`
  if (dayDiff === 1) return `Tomorrow ${timeStr}`
  if (dayDiff > 1 && dayDiff < 7) return `${DAY_NAMES[target.getDay()]} ${timeStr}`
  if (target.getFullYear() === now.getFullYear()) {
    return `${MONTH_NAMES[target.getMonth()]} ${target.getDate()} ${timeStr}`
  }
  return `${MONTH_NAMES[target.getMonth()]} ${target.getDate()}, ${target.getFullYear()} ${timeStr}`
}

function resetText(window, nowMs) {
  var now, secs, occurrence, cd
  if (!window) return ""
  now = (typeof nowMs === "number" && nowMs > 0) ? nowMs : Date.now()
  secs = (typeof window.resetsInS === "number") ? window.resetsInS : -1
  if (window.resetsAtMs > 0) {
    secs = Math.max(0, Math.round((window.resetsAtMs - now) / 1000))
  }
  occurrence = window.resetsAtMs > 0 ? formatResetOccurrence(window.resetsAtMs, now) : ""
  cd = countdown(secs)

  if (occurrence && cd) {
    if (cd === "now") return `Resets ${occurrence} (now)`
    return `Resets ${occurrence} (in ${cd})`
  }
  if (occurrence) return `Resets ${occurrence}`
  if (cd) return cd === "now" ? "resetting now" : `resets in ${cd}`
  return ""
}

function windowTooltip(window, nowMs) {
  var parts, reset
  if (!window) return ""
  parts = []
  if (typeof window.remainingPct === "number" && window.remainingPct >= 0) {
    parts.push(`${window.label || window.name || "Window"}: ${window.remainingPct.toFixed(1)}% remaining`)
  }
  reset = resetText(window, nowMs)
  if (reset) parts.push(reset)
  return parts.join("\n")
}

function percentText(window) {
  if (!window || window.remainingPct < 0) return "—"
  return `${Math.round(window.remainingPct)}%`
}

function ageText(observedAtMs, nowMs) {
  var seconds
  if (!observedAtMs) return "never"
  seconds = Math.max(0, Math.round((nowMs - observedAtMs) / 1000))
  if (seconds < 90) return "just now"
  return `${countdown(seconds)} ago`
}

function isStale(observedAtMs, nowMs, staleAfterMin) {
  if (!observedAtMs) return true
  return (nowMs - observedAtMs) > staleAfterMin * 60000
}

// One tooltip line per provider, plus the freshness of the whole document. A provider that has
// token history adds it — the tooltip is the one place the bar reports activity without the panel
// being open.
function tooltip(providers, observedAtMs, nowMs) {
  var parts, i, p, best, line
  if (!providers.length) return "TMOS usage — no collector output yet"
  parts = []
  for (i = 0; i < providers.length; i++) {
    p = providers[i]
    best = tightest([p])
    line = `${p.name}: ${best ? `${Math.round(best.remainingPct)}% left (${best.window.label})${staleSuffix(p)}` : (p.statusLabel || "—")}`
    if (p.stats && p.stats.available && p.stats.todayText) line += ` · ${p.stats.todayText}`
    parts.push(line)
  }
  return `${parts.join("\n")}\nread ${ageText(observedAtMs, nowMs)}`
}

// The hover detail on a day row: what the bar height cannot say — the exact count, and for today
// the prompts and sessions that produced it.
function dayTooltip(day) {
  var text
  if (!day) return ""
  text = `${day.label} · ${day.tokens} tokens`
  if (day.today) text += ` · ${day.prompts} prompts · ${day.sessions} sessions`
  return text
}
