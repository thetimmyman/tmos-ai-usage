use serde_json::{json, Value};
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::tempdir;

const AT: &str = "2026-02-10T15:00:00Z";

fn scan(home: &Path, at: &str) -> Value {
    let state = home.join("state");
    let output = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .env("HOME", home)
        .env("TZ", "UTC")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .args(["antigravity", at])
        .arg(&state)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(!state.join("usage.json").exists());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_"));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn write_export(path: &Path, ts: &str, tokens: i64, mtime: u64) {
    let prompt = json!({"step_index":0, "type":"USER_INPUT", "source":"USER_EXPLICIT",
        "status":"DONE", "created_at":ts, "content":"PRIVATE_PROMPT"});
    let reply = json!({"step_index":1, "type":"PLANNER_RESPONSE", "source":"MODEL",
        "status":"DONE", "created_at":ts, "input_tokens":tokens, "output_tokens":20});
    fs::write(path, format!("{prompt}\n{reply}\n")).unwrap();
    File::open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime))
        .unwrap();
}

fn logs(home: &Path) -> std::path::PathBuf {
    let logs = home.join(".gemini/antigravity-cli/brain/id/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir(home.join("state")).unwrap();
    logs
}

#[test]
fn secondary_daily_file_never_replaces_or_inherits_the_primary() {
    let scratch = tempdir().unwrap();
    let home = scratch.path();
    let primary = logs(home);
    write_export(
        &primary.join("transcript_full.jsonl"),
        AT,
        100,
        1_770_735_000,
    );
    assert_eq!(scan(home, AT)["totals"]["tokens"], 120);
    let state = home.join("state");
    let daily = state.join("daily-antigravity.json");
    let before = fs::read(&daily).unwrap();
    let root = home.join("extra/brain");
    let other = root.join("id/.system_generated/logs");
    fs::create_dir_all(&other).unwrap();
    write_export(&other.join("transcript.jsonl"), AT, 11, 1_770_735_000);
    let out = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .env("HOME", home)
        .env("TZ", "UTC")
        .args(["antigravity", AT])
        .arg(&state)
        .args(["--account", "second", "--root"])
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["totals"]["tokens"], 31);
    assert!(state.join("daily-second.json").is_file());
    assert_eq!(fs::read(&daily).unwrap(), before);
}

#[test]
fn latest_step_beats_newer_file_and_exact_ties_keep_the_full_export() {
    let scratch = tempdir().unwrap();
    let home = scratch.path();
    let dir = logs(home);
    let full = dir.join("transcript_full.jsonl");
    let brief = dir.join("transcript.jsonl");
    let early = "2026-02-10T13:00:00.001001Z";
    let late = "2026-02-10T13:00:00.001002Z";
    write_export(&full, late, 100, 1_770_735_000);
    write_export(&brief, early, 700, 1_770_735_001);
    assert_eq!(scan(home, AT)["totals"]["tokens"], 120);
    write_export(
        &brief,
        "2026-02-10T13:00:00.001002+00:00",
        700,
        1_770_735_000,
    );
    assert_eq!(scan(home, AT)["totals"]["tokens"], 120);
    write_export(&full, early, 100, 1_770_735_002);
    assert_eq!(scan(home, AT)["totals"]["tokens"], 720);
}

#[test]
fn combine_only_subscription_activity_and_skip_warm_cache_rewrites() {
    let scratch = tempdir().unwrap();
    let home = scratch.path();
    let dir = logs(home);
    let full = dir.join("transcript_full.jsonl");
    write_export(&full, AT, 100, 1_770_735_000);
    let pi = home.join(".pi/agent/sessions/project");
    fs::create_dir_all(&pi).unwrap();
    let mut bytes = b"{\"type\":\"session\",\"id\":\"pi\"}\n\xff\n".to_vec();
    for (provider, input, output, read, write) in [
        ("google-ai-ultra", 200, 50, 30, 10),
        ("google-ai-ultra", 40, 10, 0, 0),
        ("openrouter", 1000, 0, 0, 0),
    ] {
        let prompt = json!({"type":"message","timestamp":null,
            "message":{"timestamp":AT,"role":"user","content":"PRIVATE_TEXT"}});
        let reply = json!({"type":"message","timestamp":AT,"message":{
            "role":"assistant","provider":provider,"model":"model",
            "usage":{"input":input,"output":output,"totalTokens":0,
                "cacheRead":read,"cacheWrite":write}}});
        bytes.extend_from_slice(format!("{prompt}\n{reply}\n").as_bytes());
    }
    fs::write(pi.join("one.jsonl"), bytes).unwrap();
    let stats = scan(home, AT);
    assert_eq!(stats["totals"]["tokens"], 460);
    assert_eq!(stats["totals"]["prompts"], 3);
    assert_eq!(stats["totals"]["sessions"], 2);
    assert_eq!(stats["scan"]["pi_prompts"], 2);
    assert!(stats["note"]
        .as_str()
        .unwrap()
        .contains("third-party monthly allowance"));
    let cache = home.join("state/stats-cache.json");
    File::open(&cache)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let warm = scan(home, AT);
    assert_eq!(warm["scan"]["files_cached"], 2);
    assert_eq!(warm["totals"], stats["totals"]);
    assert_eq!(
        fs::metadata(&cache).unwrap().modified().unwrap(),
        UNIX_EPOCH
    );
    fs::remove_file(&full).unwrap();
    assert_eq!(scan(home, AT)["totals"]["tokens"], 340);
    assert!(!fs::read_to_string(cache)
        .unwrap()
        .contains("transcript_full"));
    fs::write(
        home.join(".gemini/antigravity-cli/settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .unwrap();
    assert_eq!(scan(home, AT)["available"], false);
}

#[test]
fn a_future_export_is_reconsidered_when_its_time_arrives() {
    let scratch = tempdir().unwrap();
    let home = scratch.path();
    let file = logs(home).join("transcript.jsonl");
    write_export(&file, "2026-02-10T16:00:00Z", 100, 1_770_735_000);
    assert_ne!(scan(home, AT)["totals"]["tokens"], 120);
    assert_eq!(scan(home, "2026-02-10T16:00:00Z")["totals"]["tokens"], 120);
}
