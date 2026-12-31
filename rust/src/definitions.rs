use crate::http_guard::{http_json, HttpError};
use crate::schema::{
    add_duration_secs, display_path, env_or_file_key, expand_tilde, from_epoch,
    is_valid_window_name, json_num, now_utc, parse_iso, plugin_dir, read_json, record, round_2,
    scrub, unknown, window, window_for_duration, window_order, Balance, TIMEOUT_S,
};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

pub const DEFINITION_VERSION: i64 = 1;
pub const DEFINITION_MAX_BYTES: u64 = 64 * 1024;

const SECRET_KEYS: &[&str] = &[
    "token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "password",
    "bearer",
    "authorization",
];

const HEADER_DENY: &[&str] = &["authorization", "cookie", "proxy-authorization"];
const RESET_FORMATS: &[&str] = &["iso", "epoch_s", "epoch_ms", "duration_s"];

fn def_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,62}$").expect("valid regex"))
}

fn dotted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_-]*(?:\.[A-Za-z0-9_][A-Za-z0-9_-]*)*$")
            .expect("valid regex")
    })
}

fn env_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z][A-Z0-9_]*$").expect("valid regex"))
}

fn currency_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z]{3}$").expect("valid regex"))
}

#[derive(Debug, Clone)]
pub struct ResetSpec {
    pub path: String,
    pub format: String,
}

#[derive(Debug, Clone)]
pub enum WindowSpec {
    Percent {
        window: Option<String>,
        window_from_duration: Option<String>,
        path: String,
        reset: Option<ResetSpec>,
    },
    Ratio {
        window: Option<String>,
        window_from_duration: Option<String>,
        used: String,
        cap: String,
        reset: Option<ResetSpec>,
    },
    Map {
        from: String,
        keys: BTreeMap<String, String>,
        percent: String,
        reset: Option<ResetSpec>,
        status: Option<String>,
    },
    List {
        from: String,
        by: String,
        keys: BTreeMap<String, String>,
        percent: String,
        reset: Option<ResetSpec>,
        status: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum CredentialSpec {
    None,
    Env { name: String, files: Vec<PathBuf> },
    JsonFile { path: PathBuf, field: String },
}

#[derive(Debug, Clone)]
pub struct BalanceSpec {
    pub remaining: String,
    pub funded: Option<String>,
    pub currency: String,
    pub currency_path: Option<String>,
    pub estimated: bool,
}

#[derive(Debug, Clone)]
pub struct DefinitionSpec {
    pub id: String,
    pub label: Option<String>,
    pub origin: String,
    pub url: String,
    pub base_url_env: Option<String>,
    pub headers: HashMap<String, String>,
    pub timeout_s: f64,
    pub credential: CredentialSpec,
    pub windows: Vec<WindowSpec>,
    pub balance: Option<BalanceSpec>,
    pub plan_path: Option<String>,
}

fn clean_str(val: Option<&Value>) -> Option<String> {
    let s = val?.as_str()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn dig<'a>(document: &'a Value, path: &str) -> Option<&'a Value> {
    let mut node = document;
    for part in path.split('.') {
        node = node.as_object()?.get(part)?;
    }
    Some(node)
}

fn extra_keys(obj: &Map<String, Value>, allowed: &[&str]) -> Vec<String> {
    let allowed_set: HashSet<&str> = allowed.iter().copied().collect();
    let mut extras: Vec<String> = obj
        .keys()
        .filter(|k| !allowed_set.contains(k.as_str()))
        .cloned()
        .collect();
    extras.sort();
    extras
}

fn extra_message(extra: &[String], where_ctx: &str) -> String {
    let prefix = if where_ctx.is_empty() {
        String::new()
    } else {
        format!("{where_ctx}: ")
    };
    if let Some(secret_key) = extra
        .iter()
        .find(|k| SECRET_KEYS.contains(&k.to_ascii_lowercase().as_str()))
    {
        return format!(
            "{prefix}unsupported key '{secret_key}': a definition names a credential, it never inlines one"
        );
    }
    let quoted: Vec<String> = extra.iter().map(|k| format!("'{k}'")).collect();
    format!("{prefix}unsupported key(s) {}", quoted.join(", "))
}

pub fn definition_error_id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    format!("definition:{stem}")
}

fn def_row(row_id: &str, origin: &str, reason: &str, status: &str) -> Value {
    let mut row = unknown(row_id, reason, "api", status);
    if let Some(obj) = row.as_object_mut() {
        obj.insert("definition".to_string(), Value::String(origin.to_string()));
    }
    row
}

fn format_json_repr(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => format!("'{s}'"),
        Some(other) => other.to_string(),
    }
}

pub fn definitions_dirs() -> Vec<PathBuf> {
    if let Ok(ov) = env::var("TMOS_USAGE_PROVIDERS_DIR") {
        let trimmed = ov.trim();
        if !trimmed.is_empty() {
            return env::split_paths(trimmed)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| expand_tilde(&p.to_string_lossy()))
                .collect();
        }
    }
    let mut dirs = Vec::new();
    if let Some(root) = plugin_dir() {
        dirs.push(root.join("providers.d"));
    }
    dirs.push(expand_tilde("~/.config/tmos-ai-usage/providers.d"));
    dirs
}

fn validate_window(raw: &Value, index: usize) -> Result<WindowSpec, String> {
    let ctx = format!("windows[{index}]");
    let Some(obj) = raw.as_object() else {
        return Err(format!("{ctx} must be an object"));
    };
    let kind = clean_str(obj.get("kind"));
    let allowed: &[&str] = match kind.as_deref() {
        Some("percent") => &["kind", "window", "window_from_duration", "path", "reset"],
        Some("ratio") => &[
            "kind",
            "window",
            "window_from_duration",
            "used",
            "cap",
            "reset",
        ],
        Some("map") => &["kind", "from", "keys", "percent", "reset", "status"],
        Some("list") => &["kind", "from", "by", "keys", "percent", "reset", "status"],
        _ => {
            return Err(format!(
                "{ctx}.kind is {}; the supported mappings are list, map, percent, ratio",
                format_json_repr(obj.get("kind"))
            ));
        }
    };
    let extras = extra_keys(obj, allowed);
    if !extras.is_empty() {
        return Err(format!("{ctx}: {}", extra_message(&extras, "")));
    }

    let window_name = clean_str(obj.get("window"));
    if let Some(ref wn) = window_name {
        if !is_valid_window_name(wn) {
            return Err(format!("{ctx}.window must be one of 5h, week, month"));
        }
    }
    let from_duration = clean_str(obj.get("window_from_duration"));
    if let Some(ref fd) = from_duration {
        if !dotted_re().is_match(fd) {
            return Err(format!(
                "{ctx}.window_from_duration must be a dotted path into the response"
            ));
        }
    }

    let kind_str = kind.as_deref().unwrap_or("");
    if kind_str == "percent" || kind_str == "ratio" {
        if window_name.is_none() && from_duration.is_none() {
            return Err(format!(
                "{ctx} needs `window`, or `window_from_duration` for a provider that names a window by its length"
            ));
        }
        if window_name.is_some() && from_duration.is_some() {
            return Err(format!(
                "{ctx} sets both `window` and `window_from_duration`; keep one"
            ));
        }
    }

    let reset_spec = if let Some(reset_val) = obj.get("reset").filter(|v| !v.is_null()) {
        let Some(robj) = reset_val.as_object() else {
            return Err(format!(
                "{ctx}.reset must be an object like {{'path': 'resets_at', 'format': 'iso'}}"
            ));
        };
        let r_extras = extra_keys(robj, &["path", "format"]);
        if !r_extras.is_empty() {
            return Err(format!("{ctx}.reset: {}", extra_message(&r_extras, "")));
        }
        let path = clean_str(robj.get("path"));
        let fmt = clean_str(robj.get("format"));
        let Some(p) = path.filter(|s| dotted_re().is_match(s)) else {
            return Err(format!(
                "{ctx}.reset.path must be a dotted path into the response"
            ));
        };
        let Some(f) = fmt.filter(|s| RESET_FORMATS.contains(&s.as_str())) else {
            return Err(format!(
                "{ctx}.reset.format must be one of {}",
                RESET_FORMATS.join(", ")
            ));
        };
        Some(ResetSpec { path: p, format: f })
    } else {
        None
    };

    if kind_str == "percent" {
        let Some(path) = clean_str(obj.get("path")).filter(|s| dotted_re().is_match(s)) else {
            return Err(format!(
                "{ctx}.path must be a dotted path into the response"
            ));
        };
        return Ok(WindowSpec::Percent {
            window: window_name,
            window_from_duration: from_duration,
            path,
            reset: reset_spec,
        });
    }

    if kind_str == "ratio" {
        let Some(used) = clean_str(obj.get("used")).filter(|s| dotted_re().is_match(s)) else {
            return Err(format!(
                "{ctx}.used must be a dotted path into the response"
            ));
        };
        let Some(cap) = clean_str(obj.get("cap")).filter(|s| dotted_re().is_match(s)) else {
            return Err(format!("{ctx}.cap must be a dotted path into the response"));
        };
        return Ok(WindowSpec::Ratio {
            window: window_name,
            window_from_duration: from_duration,
            used,
            cap,
            reset: reset_spec,
        });
    }

    let Some(container) = clean_str(obj.get("from")).filter(|s| dotted_re().is_match(s)) else {
        return Err(format!(
            "{ctx}.from must be a dotted path to the object or array of windows"
        ));
    };
    let Some(raw_keys) = obj
        .get("keys")
        .and_then(|v| v.as_object())
        .filter(|m| !m.is_empty())
    else {
        return Err(format!(
            "{ctx}.keys must map the provider's own field to a window, for example {{\"five_hour\": \"5h\"}}"
        ));
    };
    let mut keys = BTreeMap::new();
    let mut target_windows = HashSet::new();
    for (k, v) in raw_keys {
        if k.trim().is_empty() {
            return Err(format!("{ctx}.keys has a non-string field name"));
        }
        let Some(wn) = v.as_str().filter(|s| is_valid_window_name(s)) else {
            return Err(format!("{ctx}.keys['{k}'] must be one of 5h, week, month"));
        };
        if !target_windows.insert(wn.to_string()) {
            return Err(format!(
                "{ctx}.keys maps two provider fields onto the same window"
            ));
        }
        keys.insert(k.clone(), wn.to_string());
    }
    let Some(percent) = clean_str(obj.get("percent")).filter(|s| dotted_re().is_match(s)) else {
        return Err(format!(
            "{ctx}.percent must be a dotted path inside each item"
        ));
    };
    let status = clean_str(obj.get("status"));
    if let Some(ref st) = status {
        if !dotted_re().is_match(st) {
            return Err(format!(
                "{ctx}.status must be a dotted path inside each item"
            ));
        }
    }

    if kind_str == "map" {
        Ok(WindowSpec::Map {
            from: container,
            keys,
            percent,
            reset: reset_spec,
            status,
        })
    } else {
        let Some(by) = clean_str(obj.get("by")).filter(|s| dotted_re().is_match(s)) else {
            return Err(format!(
                "{ctx}.by must be a dotted path naming the field that selects the window"
            ));
        };
        Ok(WindowSpec::List {
            from: container,
            by,
            keys,
            percent,
            reset: reset_spec,
            status,
        })
    }
}

pub fn validate_definition(document: &Value, origin: &str) -> Result<DefinitionSpec, String> {
    let Some(obj) = document.as_object() else {
        return Err("not a JSON object".to_string());
    };
    let version = obj.get("definition_version");
    if version.and_then(|v| v.as_i64()) != Some(DEFINITION_VERSION) {
        return Err(format!(
            "definition_version must be {DEFINITION_VERSION}, got {}",
            format_json_repr(version)
        ));
    }
    let Some(provider_id) = clean_str(obj.get("id")).filter(|s| def_id_re().is_match(s)) else {
        return Err("`id` must be a lowercase name such as \"acme\" or \"acme-ai\"".to_string());
    };
    let extras = extra_keys(
        obj,
        &[
            "definition_version",
            "id",
            "label",
            "endpoint",
            "windows",
            "balance",
            "plan_path",
            "_source",
        ],
    );
    if !extras.is_empty() {
        return Err(extra_message(&extras, ""));
    }
    let label = clean_str(obj.get("label"));
    if label.as_ref().is_some_and(|l| l.chars().count() > 60) {
        return Err("`label` is longer than 60 characters".to_string());
    }

    let Some(endpoint) = obj.get("endpoint").and_then(|v| v.as_object()) else {
        return Err("`endpoint` must be an object".to_string());
    };
    let ep_extras = extra_keys(
        endpoint,
        &["url", "base_url_env", "credential", "headers", "timeout_s"],
    );
    if !ep_extras.is_empty() {
        return Err(extra_message(&ep_extras, "endpoint"));
    }
    let Some(url) = clean_str(endpoint.get("url")) else {
        return Err("`endpoint.url` is required".to_string());
    };
    let scheme = Url::parse(&url)
        .map(|u| u.scheme().to_ascii_lowercase())
        .unwrap_or_default();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "`endpoint.url` must be http(s); {} is not read",
            if scheme.is_empty() { "that" } else { &scheme }
        ));
    }
    let base_url_env = clean_str(endpoint.get("base_url_env"));
    if let Some(ref b) = base_url_env {
        if !env_name_re().is_match(b) {
            return Err(format!(
                "`endpoint.base_url_env` must be an env var name, got '{b}'"
            ));
        }
    }

    let mut headers = HashMap::new();
    if let Some(hval) = endpoint.get("headers").filter(|v| !v.is_null()) {
        let Some(hobj) = hval.as_object() else {
            return Err("`endpoint.headers` must be an object of string values".to_string());
        };
        let mut denied = Vec::new();
        for (k, v) in hobj {
            let Some(vs) = v.as_str() else {
                return Err("`endpoint.headers` must be an object of string values".to_string());
            };
            if HEADER_DENY.contains(&k.to_ascii_lowercase().as_str()) {
                denied.push(k.clone());
            }
            headers.insert(k.clone(), vs.to_string());
        }
        if !denied.is_empty() {
            denied.sort();
            return Err(format!(
                "`endpoint.headers.{}` may not be set by a definition; name a credential instead",
                denied[0]
            ));
        }
    }

    let timeout_s = match endpoint.get("timeout_s") {
        None => TIMEOUT_S,
        Some(v) => match json_num(v) {
            Some(t) if t > 0.0 && t <= 30.0 => t,
            _ => {
                return Err(
                    "`endpoint.timeout_s` must be a number of seconds in (0, 30]".to_string(),
                );
            }
        },
    };

    let Some(cred) = endpoint.get("credential").and_then(|v| v.as_object()) else {
        return Err(
            "`endpoint.credential` is required: {kind: env|json_file|none, ...}".to_string(),
        );
    };
    let cred_kind = clean_str(cred.get("kind"));
    let credential = match cred_kind.as_deref() {
        Some("none") => {
            if cred.len() != 1 {
                return Err("credential kind `none` takes no other keys".to_string());
            }
            CredentialSpec::None
        }
        Some("env") => {
            let c_extras = extra_keys(cred, &["kind", "name", "files"]);
            if !c_extras.is_empty() {
                return Err(extra_message(&c_extras, "credential"));
            }
            let Some(name) = clean_str(cred.get("name")).filter(|s| env_name_re().is_match(s))
            else {
                return Err(
                    "credential kind `env` needs an uppercase env var name in `name`".to_string(),
                );
            };
            let mut files = Vec::new();
            if let Some(fval) = cred.get("files") {
                let Some(arr) = fval.as_array() else {
                    return Err("`credential.files` must be a list of env-file paths".to_string());
                };
                for item in arr {
                    let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                        return Err(
                            "`credential.files` must be a list of env-file paths".to_string()
                        );
                    };
                    files.push(expand_tilde(s));
                }
            }
            CredentialSpec::Env { name, files }
        }
        Some("json_file") => {
            let c_extras = extra_keys(cred, &["kind", "path", "field"]);
            if !c_extras.is_empty() {
                return Err(extra_message(&c_extras, "credential"));
            }
            let Some(path) = clean_str(cred.get("path")) else {
                return Err("credential kind `json_file` needs `path`".to_string());
            };
            let Some(field) = clean_str(cred.get("field")).filter(|s| dotted_re().is_match(s))
            else {
                return Err("credential kind `json_file` needs a dotted `field`".to_string());
            };
            CredentialSpec::JsonFile {
                path: expand_tilde(&path),
                field,
            }
        }
        _ => {
            return Err(format!(
                "unsupported credential kind {} (env | json_file | none)",
                format_json_repr(cred.get("kind"))
            ));
        }
    };

    let Some(raw_windows) = obj
        .get("windows")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
    else {
        return Err("`windows` must be a non-empty array".to_string());
    };
    let mut windows = Vec::new();
    let mut seen_windows = HashSet::new();
    for (idx, rw) in raw_windows.iter().enumerate() {
        let wspec = validate_window(rw, idx)?;
        let declared_name = match &wspec {
            WindowSpec::Percent { window, .. } | WindowSpec::Ratio { window, .. } => {
                window.as_deref()
            }
            _ => None,
        };
        if let Some(wn) = declared_name {
            if !seen_windows.insert(wn.to_string()) {
                return Err(format!("windows[{idx}] repeats window '{wn}'"));
            }
        }
        windows.push(wspec);
    }

    let balance = if let Some(bval) = obj.get("balance").filter(|v| !v.is_null()) {
        let Some(bobj) = bval.as_object() else {
            return Err("`balance` must be an object".to_string());
        };
        let b_extras = extra_keys(
            bobj,
            &[
                "remaining",
                "funded",
                "currency",
                "currency_path",
                "estimated",
            ],
        );
        if !b_extras.is_empty() {
            return Err(extra_message(&b_extras, "balance"));
        }
        let Some(remaining) = clean_str(bobj.get("remaining")).filter(|s| dotted_re().is_match(s))
        else {
            return Err("`balance.remaining` must be a dotted path into the response".to_string());
        };
        let funded = clean_str(bobj.get("funded"));
        if let Some(ref f) = funded {
            if !dotted_re().is_match(f) {
                return Err("`balance.funded` must be a dotted path into the response".to_string());
            }
        }
        let currency = clean_str(bobj.get("currency")).unwrap_or_else(|| "USD".to_string());
        if !currency_re().is_match(&currency) {
            return Err("`balance.currency` must be a three-letter code".to_string());
        }
        let currency_path = clean_str(bobj.get("currency_path"));
        if let Some(ref cp) = currency_path {
            if !dotted_re().is_match(cp) {
                return Err(
                    "`balance.currency_path` must be a dotted path into the response".to_string(),
                );
            }
        }
        let estimated = match bobj.get("estimated") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => return Err("`balance.estimated` must be true or false".to_string()),
        };
        Some(BalanceSpec {
            remaining,
            funded,
            currency: currency.to_ascii_uppercase(),
            currency_path,
            estimated,
        })
    } else {
        None
    };

    let plan_path = clean_str(obj.get("plan_path"));
    if let Some(ref pp) = plan_path {
        if !dotted_re().is_match(pp) {
            return Err("`plan_path` must be a dotted path into the response".to_string());
        }
    }

    Ok(DefinitionSpec {
        id: provider_id,
        label,
        origin: origin.to_string(),
        url,
        base_url_env,
        headers,
        timeout_s,
        credential,
        windows,
        balance,
        plan_path,
    })
}

fn definition_reset(
    reset_spec: Option<&ResetSpec>,
    anchor: &Value,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let rs = reset_spec?;
    let raw = dig(anchor, &rs.path)?;
    match rs.format.as_str() {
        "iso" => parse_iso(raw),
        "epoch_s" => from_epoch(raw, "s"),
        "epoch_ms" => from_epoch(raw, "ms"),
        "duration_s" => add_duration_secs(now, json_num(raw)?),
        _ => None,
    }
}

fn definition_notes(item: &Value, status_path: Option<&str>, name: &str, notes: &mut Vec<String>) {
    let Some(sp) = status_path else {
        return;
    };
    if let Some(raw) = dig(item, sp).and_then(|v| v.as_str()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("ok") {
            notes.push(format!("{name}:{}", scrub(trimmed)));
        }
    }
}

pub fn definition_reason(spec: &DefinitionSpec, reason: &str) -> String {
    format!("{reason} (see {})", spec.origin)
}

pub fn definition_failure(spec: &DefinitionSpec, reason: &str, status: &str) -> Value {
    let mut row = unknown(&spec.id, &definition_reason(spec, reason), "api", status);
    if let Some(obj) = row.as_object_mut() {
        if let Some(ref lbl) = spec.label {
            obj.insert("label".to_string(), Value::String(lbl.clone()));
        }
        obj.insert("definition".to_string(), Value::String(spec.origin.clone()));
    }
    row
}

pub fn parse_definition(
    spec: &DefinitionSpec,
    payload: &Value,
    now: Option<DateTime<Utc>>,
) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let mut out = if !payload.is_object() {
        unknown(
            &spec.id,
            &definition_reason(
                spec,
                "the endpoint returned a JSON document that is not an object",
            ),
            "api",
            "unknown",
        )
    } else {
        let mut rows = Vec::new();
        let mut notes = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for wspec in &spec.windows {
            match wspec {
                WindowSpec::Percent {
                    window: wn,
                    window_from_duration: fd,
                    path,
                    reset,
                } => {
                    let name = if let Some(fdp) = fd {
                        dig(payload, fdp)
                            .and_then(window_for_duration)
                            .map(String::from)
                    } else {
                        wn.clone()
                    };
                    let used = dig(payload, path).and_then(json_num);
                    if let (Some(n), Some(u)) = (name, used) {
                        if seen.insert(n.clone()) {
                            rows.push(window(
                                &n,
                                u,
                                definition_reset(reset.as_ref(), payload, now),
                                now,
                            ));
                        }
                    }
                }
                WindowSpec::Ratio {
                    window: wn,
                    window_from_duration: fd,
                    used: used_path,
                    cap: cap_path,
                    reset,
                } => {
                    let name = if let Some(fdp) = fd {
                        dig(payload, fdp)
                            .and_then(window_for_duration)
                            .map(String::from)
                    } else {
                        wn.clone()
                    };
                    let used = dig(payload, used_path).and_then(json_num);
                    let cap = dig(payload, cap_path).and_then(json_num);
                    if let (Some(n), Some(u), Some(c)) = (name, used, cap) {
                        if c > 0.0 && seen.insert(n.clone()) {
                            rows.push(window(
                                &n,
                                u / c * 100.0,
                                definition_reset(reset.as_ref(), payload, now),
                                now,
                            ));
                        }
                    }
                }
                WindowSpec::Map {
                    from,
                    keys,
                    percent,
                    reset,
                    status,
                } => {
                    if let Some(container) = dig(payload, from).and_then(|v| v.as_object()) {
                        for (k, target_name) in keys {
                            if seen.contains(target_name) {
                                continue;
                            }
                            let Some(item) = container.get(k).filter(|v| v.is_object()) else {
                                continue;
                            };
                            let Some(pct) = dig(item, percent).and_then(json_num) else {
                                continue;
                            };
                            seen.insert(target_name.clone());
                            rows.push(window(
                                target_name,
                                pct,
                                definition_reset(reset.as_ref(), item, now),
                                now,
                            ));
                            definition_notes(item, status.as_deref(), target_name, &mut notes);
                        }
                    }
                }
                WindowSpec::List {
                    from,
                    by,
                    keys,
                    percent,
                    reset,
                    status,
                } => {
                    if let Some(container) = dig(payload, from).and_then(|v| v.as_array()) {
                        for item in container {
                            if !item.is_object() {
                                continue;
                            }
                            let Some(raw_by) = dig(item, by).and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let Some(target_name) = keys.get(raw_by) else {
                                continue;
                            };
                            if seen.contains(target_name) {
                                continue;
                            }
                            let Some(pct) = dig(item, percent).and_then(json_num) else {
                                continue;
                            };
                            seen.insert(target_name.clone());
                            rows.push(window(
                                target_name,
                                pct,
                                definition_reset(reset.as_ref(), item, now),
                                now,
                            ));
                            definition_notes(item, status.as_deref(), target_name, &mut notes);
                        }
                    }
                }
            }
        }

        if rows.is_empty() {
            unknown(
                &spec.id,
                &definition_reason(
                    spec,
                    "no configured window carried a number in the response",
                ),
                "api",
                "unknown",
            )
        } else {
            let mut rec = record(
                &spec.id,
                "ok",
                "api",
                None,
                rows,
                &notes.join("; "),
                Some(now),
            );
            if let Some(obj) = rec.as_object_mut() {
                if let Some(ref pp) = spec.plan_path {
                    if let Some(raw_plan) = dig(payload, pp).and_then(|v| v.as_str()) {
                        if !raw_plan.trim().is_empty() {
                            obj.insert("plan".to_string(), Value::String(scrub(raw_plan)));
                        }
                    }
                }
                if let Some(ref bspec) = spec.balance {
                    if let Some(remaining) = dig(payload, &bspec.remaining).and_then(json_num) {
                        let mut currency = bspec.currency.clone();
                        if let Some(ref cp) = bspec.currency_path {
                            if let Some(rc) = dig(payload, cp).and_then(|v| v.as_str()) {
                                let trimmed = rc.trim();
                                if currency_re().is_match(trimmed) {
                                    currency = trimmed.to_ascii_uppercase();
                                }
                            }
                        }
                        let funded = bspec
                            .funded
                            .as_deref()
                            .and_then(|fp| dig(payload, fp))
                            .and_then(json_num);
                        let bal = Balance {
                            remaining: round_2(remaining),
                            funded: funded.map(round_2),
                            spent: funded.map(|f| round_2((f - remaining).max(0.0))),
                            currency,
                            estimated: bspec.estimated,
                        };
                        obj.insert(
                            "balance".to_string(),
                            serde_json::to_value(bal).unwrap_or(Value::Null),
                        );
                    }
                }
            }
            rec
        }
    };

    if let Some(obj) = out.as_object_mut() {
        if let Some(ref lbl) = spec.label {
            obj.insert("label".to_string(), Value::String(lbl.clone()));
        }
        obj.insert("definition".to_string(), Value::String(spec.origin.clone()));
    }
    out
}

pub fn credential_text(credential: &CredentialSpec) -> String {
    match credential {
        CredentialSpec::None => "none (public endpoint)".to_string(),
        CredentialSpec::Env { name, files } => {
            let mut parts = vec![format!("${name}")];
            for f in files {
                parts.push(display_path(f));
            }
            parts.join(" or ")
        }
        CredentialSpec::JsonFile { path, field } => {
            format!("{} [{field}]", display_path(path))
        }
    }
}

pub fn resolve_credential(credential: &CredentialSpec) -> Result<Option<String>, String> {
    match credential {
        CredentialSpec::None => Ok(None),
        CredentialSpec::Env { name, files } => match env_or_file_key(name, files) {
            Some(tok) => Ok(Some(tok)),
            None => {
                let where_list: Vec<String> = files.iter().map(|p| display_path(p)).collect();
                let where_str = if where_list.is_empty() {
                    "any env file".to_string()
                } else {
                    where_list.join(", ")
                };
                Err(format!("${name} is not set and is not in {where_str}"))
            }
        },
        CredentialSpec::JsonFile { path, field } => {
            let Some(doc) = read_json(path) else {
                return Err(format!("{} is missing or is not JSON", display_path(path)));
            };
            match dig(&doc, field).and_then(|v| v.as_str()).map(str::trim) {
                Some(v) if !v.is_empty() => Ok(Some(v.to_string())),
                _ => Err(format!("{} carries no {field}", display_path(path))),
            }
        }
    }
}

pub fn definition_url(spec: &DefinitionSpec) -> String {
    let Some(ref base_env) = spec.base_url_env else {
        return spec.url.clone();
    };
    let Ok(override_val) = env::var(base_env) else {
        return spec.url.clone();
    };
    let trimmed = override_val.trim();
    if trimmed.is_empty() {
        return spec.url.clone();
    }
    let (Ok(orig), Ok(mut rebuilt)) = (Url::parse(&spec.url), Url::parse(trimmed)) else {
        return trimmed.to_string();
    };
    rebuilt.set_path(orig.path());
    rebuilt.set_query(orig.query());
    rebuilt.set_fragment(orig.fragment());
    rebuilt.to_string()
}

pub fn collect_definition(spec: &DefinitionSpec) -> Result<Value, HttpError> {
    let token = match resolve_credential(&spec.credential) {
        Ok(tok) => tok,
        Err(reason) => return Ok(definition_failure(spec, &reason, "unauthenticated")),
    };
    let url = definition_url(spec);
    let headers = if spec.headers.is_empty() {
        None
    } else {
        Some(&spec.headers)
    };
    let payload = http_json(&url, token.as_deref(), headers, Some(spec.timeout_s))?;
    Ok(parse_definition(spec, &payload, None))
}

pub fn load_definitions(
    dirs: Option<&[PathBuf]>,
    builtin_ids: &[&str],
) -> (Vec<DefinitionSpec>, Vec<Value>) {
    let owned_dirs;
    let search_dirs: &[PathBuf] = match dirs {
        Some(d) => d,
        None => {
            owned_dirs = definitions_dirs();
            &owned_dirs
        }
    };
    let builtins: HashSet<&str> = builtin_ids.iter().copied().collect();
    let mut specs: BTreeMap<String, DefinitionSpec> = BTreeMap::new();
    let mut rows: Vec<Value> = Vec::new();

    for directory in search_dirs {
        let Ok(rd) = fs::read_dir(directory) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();

        for path in files {
            let origin = display_path(&path);
            let error_id = definition_error_id(&path);
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    rows.push(def_row(
                        &error_id,
                        &origin,
                        &format!("unreadable (OSError) (see {origin})"),
                        "error",
                    ));
                    continue;
                }
            };
            if meta.len() > DEFINITION_MAX_BYTES {
                rows.push(def_row(
                    &error_id,
                    &origin,
                    &format!("larger than {DEFINITION_MAX_BYTES} bytes; not read (see {origin})"),
                    "error",
                ));
                continue;
            }
            let raw = match fs::read_to_string(&path) {
                Ok(s) => s,
                Err(_) => {
                    rows.push(def_row(
                        &error_id,
                        &origin,
                        &format!("unreadable (OSError) (see {origin})"),
                        "error",
                    ));
                    continue;
                }
            };
            let document: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(exc) => {
                    rows.push(def_row(
                        &error_id,
                        &origin,
                        &format!("not JSON ({}) (see {origin})", scrub(&exc.to_string())),
                        "error",
                    ));
                    continue;
                }
            };
            let spec = match validate_definition(&document, &origin) {
                Ok(s) => s,
                Err(reason) => {
                    rows.push(def_row(
                        &error_id,
                        &origin,
                        &format!("{reason} (see {origin})"),
                        "error",
                    ));
                    continue;
                }
            };
            if builtins.contains(spec.id.as_str()) {
                rows.push(def_row(
                    &error_id,
                    &origin,
                    &format!(
                        "ignored — the built-in adapter '{}' wins on an id collision (see {origin})",
                        spec.id
                    ),
                    "error",
                ));
                continue;
            }
            if let Some(holder) = specs.get(&spec.id) {
                let holder_err_id = definition_error_id(Path::new(&holder.origin));
                rows.push(def_row(
                    &holder_err_id,
                    &holder.origin,
                    &format!(
                        "ignored — a definition read later defines id '{}' and wins (see {})",
                        spec.id, holder.origin
                    ),
                    "error",
                ));
            }
            specs.insert(spec.id.clone(), spec);
        }
    }

    (specs.into_values().collect(), rows)
}

pub fn window_names(spec: &DefinitionSpec) -> Vec<String> {
    let mut names = Vec::new();
    for wspec in &spec.windows {
        let declared: Vec<String> = match wspec {
            WindowSpec::Percent { window, .. } | WindowSpec::Ratio { window, .. } => {
                vec![window.clone().unwrap_or_else(|| "by length".to_string())]
            }
            WindowSpec::Map { keys, .. } | WindowSpec::List { keys, .. } => {
                let mut vals: Vec<String> = keys
                    .values()
                    .cloned()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                vals.sort_by_key(|n| window_order(n));
                vals
            }
        };
        for name in declared {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}
