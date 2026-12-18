use clap::Parser;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tmos_ai_usage::collectors::{builtin_source, run_builtin_collector, BUILTIN_IDS};
use tmos_ai_usage::definitions::{
    collect_definition, credential_text, definition_failure, definition_url, load_definitions,
    resolve_credential, window_names, DefinitionSpec,
};
use tmos_ai_usage::http_guard::HttpError;
use tmos_ai_usage::ranking::attach_subscription_value;
use tmos_ai_usage::schema::{
    default_state_dir, expand_tilde, scrub, try_lock_exclusive, unknown, write_cache_atomic,
};

#[derive(Parser, Debug)]
#[command(
    name = "tmos-ai-usage",
    about = "Collect AI subscription usage windows for tmos.usage."
)]
struct Cli {
    /// Collect once and write the cache
    #[arg(long)]
    once: bool,

    /// Print the document (or the probe) on stdout
    #[arg(long)]
    json: bool,

    /// Limit the run to one provider (repeatable); a definition id works too
    #[arg(long)]
    only: Vec<String>,

    /// Skip the local transcript scan (limits only, no token history)
    #[arg(long)]
    no_stats: bool,

    /// List every provider TMOS would collect, built-in or definition; no network
    #[arg(long)]
    list_providers: bool,

    /// Read one provider now and show what came back and where it came from
    #[arg(long, value_name = "ID")]
    probe: Option<String>,

    /// Parse fixtures offline; no network
    #[arg(long)]
    selftest: bool,

    /// Write the cache here instead of the plugin's own state directory
    #[arg(long)]
    state_dir: Option<String>,

    /// Use bundled deal observations without a public documentation fetch
    #[arg(long)]
    no_offer_refresh: bool,

    /// Skip optional Console service-account export
    #[arg(long)]
    no_console_report: bool,
}

fn list_providers(specs: &[DefinitionSpec], definition_rows: &[Value], as_json: bool) -> i32 {
    let mut rows: Vec<Value> = Vec::new();
    let mut sorted_builtins = BUILTIN_IDS;
    sorted_builtins.sort();
    for pid in sorted_builtins {
        let (cred, ep) = builtin_source(pid);
        rows.push(json!({
            "provider": pid,
            "kind": "built-in",
            "origin": "tmos-ai-usage (rust)",
            "credential": cred,
            "endpoint": ep,
            "windows": "the provider's own",
            "problem": "",
        }));
    }
    for spec in specs {
        rows.push(json!({
            "provider": spec.id,
            "kind": "definition",
            "origin": spec.origin,
            "credential": credential_text(&spec.credential),
            "endpoint": spec.url,
            "windows": window_names(spec).join(","),
            "problem": "",
        }));
    }
    for row in definition_rows {
        rows.push(json!({
            "provider": row.get("provider").and_then(|v| v.as_str()).unwrap_or(""),
            "kind": "problem",
            "origin": row.get("definition").and_then(|v| v.as_str()).unwrap_or(""),
            "credential": "",
            "endpoint": "",
            "windows": "",
            "problem": row.get("note").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "providers": rows })).unwrap_or_default()
        );
        return 0;
    }

    for row in &rows {
        let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let prov = row.get("provider").and_then(|v| v.as_str()).unwrap_or("");
        let orig = row.get("origin").and_then(|v| v.as_str()).unwrap_or("");
        println!("{kind:<10} {prov:<20} {orig}");
        let ep = row.get("endpoint").and_then(|v| v.as_str()).unwrap_or("");
        let ep_val = if ep.is_empty() {
            String::new()
        } else {
            format!("GET {ep}")
        };
        for (label, value) in [
            ("credential", row.get("credential").and_then(|v| v.as_str()).unwrap_or("")),
            ("endpoint", ep_val.as_str()),
            ("windows", row.get("windows").and_then(|v| v.as_str()).unwrap_or("")),
            ("problem", row.get("problem").and_then(|v| v.as_str()).unwrap_or("")),
        ] {
            if !value.is_empty() {
                println!("{:<10} {:<20} {:<11}{value}", "", "", format!("{label}:"));
            }
        }
    }
    println!(
        "\n{} built-in adapter(s), {} usable definition(s), {} definition(s) that cannot be used.",
        BUILTIN_IDS.len(),
        specs.len(),
        definition_rows.len()
    );
    0
}

fn print_probe(row: &Value) {
    let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("unknown");
    let note = row.get("note").and_then(|v| v.as_str()).unwrap_or("");
    if note.is_empty() {
        println!("status:     {status}");
    } else {
        println!("status:     {status}  ({note})");
    }
    if let Some(plan) = row.get("plan").and_then(|v| v.as_str()) {
        println!("plan:       {plan}");
    }
    let windows = row.get("windows").and_then(|v| v.as_array());
    if let Some(arr) = windows.filter(|a| !a.is_empty()) {
        for item in arr {
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let used = item.get("used_pct").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let rem = item
                .get("remaining_pct")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let reset = match (
                item.get("resets_at").and_then(|v| v.as_str()),
                item.get("resets_in_s").and_then(|v| v.as_i64()),
            ) {
                (Some(at), Some(in_s)) => format!("resets {at} (in {in_s}s)"),
                _ => "no reset published".to_string(),
            };
            println!("window      {name:<5} {used:>5.1}% used, {rem:>5.1}% left, {reset}");
        }
    } else {
        println!("windows     none");
    }
    if let Some(bal) = row.get("balance").and_then(|v| v.as_object()) {
        let rem = bal.get("remaining").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let funded = bal
            .get("funded")
            .and_then(|v| v.as_f64())
            .map(|f| format!(" of {f}"))
            .unwrap_or_default();
        let currency = bal
            .get("currency")
            .and_then(|v| v.as_str())
            .unwrap_or("USD");
        let tail = if bal.get("estimated").and_then(|v| v.as_bool()) == Some(true) {
            " (estimated)"
        } else {
            ""
        };
        println!("balance     {rem}{funded} {currency}{tail}");
    }
}

fn probe(
    provider_id: &str,
    specs: &[DefinitionSpec],
    definition_rows: &[Value],
    state_dir: &Path,
    as_json: bool,
) -> i32 {
    let spec = specs.iter().find(|s| s.id == provider_id);
    let is_builtin = BUILTIN_IDS.contains(&provider_id);

    if spec.is_none() && !is_builtin {
        if let Some(broken) = definition_rows
            .iter()
            .find(|r| r.get("provider").and_then(|v| v.as_str()) == Some(provider_id))
        {
            println!("provider:   {provider_id}");
            println!(
                "origin:     definition {}",
                broken
                    .get("definition")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            println!(
                "status:     {}",
                broken
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error")
            );
            println!(
                "reason:     {}",
                broken.get("note").and_then(|v| v.as_str()).unwrap_or("")
            );
            return 0;
        }
        eprintln!("no provider '{provider_id}'; --list-providers shows what there is");
        return 2;
    }

    let row = if let Some(s) = spec {
        println!("provider:   {}", s.id);
        println!("origin:     definition {}", s.origin);
        println!(
            "label:      {}",
            s.label.as_deref().unwrap_or(s.id.as_str())
        );
        println!("credential: {}", credential_text(&s.credential));
        match resolve_credential(&s.credential) {
            Ok(_) => println!("            -> readable"),
            Err(reason) => println!("            -> {reason}"),
        }
        println!("endpoint:   GET {}", definition_url(s));
        match collect_definition(s) {
            Ok(r) => r,
            Err(HttpError::HttpStatus { code, .. }) => {
                definition_failure(s, &format!("HTTP {code} from the endpoint"), "unknown")
            }
            Err(HttpError::Network(msg)) => {
                definition_failure(s, &format!("network unreachable ({msg})"), "unknown")
            }
            Err(other) => definition_failure(s, &other.to_string(), "error"),
        }
    } else {
        let (cred, ep) = builtin_source(provider_id);
        println!("provider:   {provider_id}");
        println!("origin:     built-in adapter in tmos-ai-usage");
        println!("credential: {cred}");
        if provider_id == "antigravity" {
            println!("command:    {ep}");
        } else {
            println!("endpoint:   GET {ep}");
        }
        match run_builtin_collector(provider_id, state_dir) {
            Ok(r) => r,
            Err(e) => unknown(provider_id, &e.to_string(), "api", "error"),
        }
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&row).unwrap_or_default());
        return 0;
    }
    print_probe(&row);
    0
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let (specs, definition_rows) = load_definitions(None, &BUILTIN_IDS);

    if cli.selftest {
        let code = tmos_ai_usage::selftest::run_selftest();
        return ExitCode::from(code as u8);
    }
    if cli.list_providers {
        let code = list_providers(&specs, &definition_rows, cli.json);
        return ExitCode::from(code as u8);
    }

    let state_dir: PathBuf = cli
        .state_dir
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_state_dir);

    if let Some(ref pid) = cli.probe {
        let code = probe(pid, &specs, &definition_rows, &state_dir, cli.json);
        return ExitCode::from(code as u8);
    }

    if !cli.once {
        eprintln!(
            "error: nothing to do: pass --once (optionally with --json), --list-providers, --probe ID, or --selftest"
        );
        return ExitCode::from(2);
    }

    if let Err(e) = std::fs::create_dir_all(&state_dir) {
        eprintln!(
            "warning: could not create {}: {}",
            state_dir.display(),
            scrub(&e.to_string())
        );
    }

    #[cfg(unix)]
    let _lock_guard = match try_lock_exclusive(&state_dir.join("collector.lock")) {
        Ok(Some(f)) => Some(f),
        Ok(None) => return ExitCode::SUCCESS,
        Err(_) => None,
    };

    let only_opt = if cli.only.is_empty() {
        None
    } else {
        Some(cli.only.as_slice())
    };
    let mut document = tmos_ai_usage::collect_all(only_opt, !cli.no_stats, &state_dir);
    attach_subscription_value(&mut document, &state_dir, None);

    let cache_path = state_dir.join("usage.json");
    if let Err(e) = write_cache_atomic(&document, &cache_path) {
        eprintln!(
            "warning: could not write {}: {}",
            cache_path.display(),
            scrub(&e.to_string())
        );
    }
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&document).unwrap_or_default()
        );
    }
    ExitCode::SUCCESS
}
