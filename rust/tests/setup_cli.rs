//! Integration tests for `tmos-ai-usage-setup`, porting every onboarding rule and edge case.

mod common;

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

struct FixturePlugin {
    _dir: tempfile::TempDir,
    _plugin_dir: tempfile::TempDir,
    root: PathBuf,
    plugin: PathBuf,
    home: PathBuf,
    state: PathBuf,
}

impl FixturePlugin {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let plugin_dir = common::target_tempdir();
        let root = dir.path().to_path_buf();
        let plugin = plugin_dir.path().join("plugin");
        let bin_dir = plugin.join("bin");
        let pi_dir = plugin.join("integration/pi");
        let home = root.join("home");
        let state = root.join("state");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&pi_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();

        let task_bin = bin_dir.join("tmos-ai-task");
        fs::write(&task_bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&task_bin, fs::Permissions::from_mode(0o755)).unwrap();

        for (name, body) in [
            ("index.js", "// index\n"),
            ("observer.js", "// observer\n"),
            ("package.json", "{\"name\":\"tmos-ai-usage\"}\n"),
            ("pi-turn-writer", "#!/bin/sh\nexit 0\n"),
        ] {
            let p = pi_dir.join(name);
            fs::write(&p, body).unwrap();
            if name == "pi-turn-writer" {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        Self {
            _dir: dir,
            _plugin_dir: plugin_dir,
            root,
            plugin,
            home,
            state,
        }
    }

    fn invoke(&self, action: &str, extra_env: &[(&str, &str)]) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"));
        cmd.args([action, "--state-dir"])
            .arg(&self.state)
            .arg("--plugin-dir")
            .arg(&self.plugin)
            .env("HOME", &self.home)
            .env_remove("PI_CODING_AGENT_DIR");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.stderr.is_empty(),
            "CLI output must stay on stdout only; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code().unwrap_or(-1), parsed)
    }
}

fn copy_dir_files(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        fs::copy(entry.path(), &target).unwrap();
        let mode = entry.metadata().unwrap().mode() & 0o777;
        fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
fn status_is_read_only_and_returns_exact_nine_keys() {
    let fx = FixturePlugin::new();
    let (code, doc) = fx.invoke("status", &[]);
    assert_eq!(code, 0);
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["initialized"], false);
    assert_eq!(doc["completed"], false);
    let keys: BTreeSet<String> = doc.as_object().unwrap().keys().cloned().collect();
    let expected: BTreeSet<String> = [
        "schema_version",
        "initialized",
        "completed",
        "task_command",
        "pi_observer",
        "state_dir",
        "reports_dir",
        "outcome_dir",
        "message",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(keys, expected);
    assert_eq!(
        doc["reports_dir"],
        fx.state.join("imports").to_str().unwrap()
    );
    assert_eq!(
        doc["outcome_dir"],
        fx.state.join("outcome-events").to_str().unwrap()
    );
    assert!(!fx.state.exists());
}

#[test]
fn initialize_creates_private_dirs_is_idempotent_and_preserves_other_state() {
    let fx = FixturePlugin::new();
    let (code, first) = fx.invoke("initialize", &[]);
    assert_eq!(code, 0);
    assert_eq!(first["initialized"], true);
    assert_eq!(first["completed"], false);
    for dir in [
        fx.state.clone(),
        fx.state.join("imports"),
        fx.state.join("outcome-events"),
    ] {
        assert_eq!(fs::symlink_metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }
    let setup_file = fx.state.join("setup.json");
    assert_eq!(
        fs::symlink_metadata(&setup_file).unwrap().mode() & 0o777,
        0o600
    );
    let subs = fx.state.join("subscriptions.json");
    fs::write(&subs, r#"{"opencode-go":{"price":12}}"#).unwrap();
    fs::set_permissions(&subs, fs::Permissions::from_mode(0o600)).unwrap();
    let original = fs::read(&subs).unwrap();

    let (code2, second) = fx.invoke("initialize", &[]);
    assert_eq!(code2, 0);
    assert_eq!(second["initialized"], true);
    assert_eq!(fs::read(&subs).unwrap(), original);
    let saved: Value = serde_json::from_slice(&fs::read(&setup_file).unwrap()).unwrap();
    assert_eq!(saved["completed"], false);
}

#[test]
fn finish_requires_initialization_and_never_claims_evidence_complete() {
    let fx = FixturePlugin::new();
    let (code, err) = fx.invoke("finish", &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err["error"],
        "initialize the private state directory before finishing setup"
    );
    let (c_init, _) = fx.invoke("initialize", &[]);
    assert_eq!(c_init, 0);
    let (c_fin, finished) = fx.invoke("finish", &[]);
    assert_eq!(c_fin, 0);
    assert_eq!(finished["initialized"], true);
    assert_eq!(finished["completed"], true);
    let saved: Value =
        serde_json::from_slice(&fs::read(fx.state.join("setup.json")).unwrap()).unwrap();
    assert_eq!(saved["completed"], true);
    assert!(saved.get("metrics_complete").is_none());
    assert!(finished["message"]
        .as_str()
        .unwrap()
        .contains("does not mark any usage or task evidence complete"));
}

#[test]
fn task_command_install_conflict_symlink_ancestor_and_safe_removal() {
    let fx = FixturePlugin::new();
    let dest = fx.home.join(".local/bin/tmos-ai-task");
    let source = fx.plugin.join("bin/tmos-ai-task");

    let (code, res) = fx.invoke("install-task-command", &[]);
    assert_eq!(code, 0);
    assert_eq!(res["task_command"]["installed"], true);
    assert!(fs::symlink_metadata(&dest)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::canonicalize(&dest).unwrap(),
        fs::canonicalize(&source).unwrap()
    );

    // Idempotent reinstall.
    let (code_again, again) = fx.invoke("install-task-command", &[]);
    assert_eq!(code_again, 0);
    assert_eq!(again["task_command"]["installed"], true);

    // Managed removal.
    let (code_rm, removed) = fx.invoke("remove-task-command", &[]);
    assert_eq!(code_rm, 0);
    assert!(!dest.exists());
    assert!(removed["message"].as_str().unwrap().contains("Removed"));

    // Repeated removal says not installed.
    let (_, repeated) = fx.invoke("remove-task-command", &[]);
    assert!(repeated["message"]
        .as_str()
        .unwrap()
        .contains("not installed"));

    // Conflict with user file leaves file untouched on both install and remove.
    fs::write(&dest, "unrelated command\n").unwrap();
    let (code_c, conflict) = fx.invoke("install-task-command", &[]);
    assert_eq!(code_c, 0);
    assert_eq!(conflict["task_command"]["installed"], false);
    assert!(conflict["task_command"]["reason"]
        .as_str()
        .unwrap()
        .contains("conflict"));
    assert_eq!(fs::read_to_string(&dest).unwrap(), "unrelated command\n");

    let (_, rm_conflict) = fx.invoke("remove-task-command", &[]);
    assert!(rm_conflict["message"]
        .as_str()
        .unwrap()
        .contains("Conflict"));
    assert_eq!(fs::read_to_string(&dest).unwrap(), "unrelated command\n");

    // Symlink pointing elsewhere is also preserved on remove.
    fs::remove_file(&dest).unwrap();
    let other = fx.root.join("other-tool");
    fs::write(&other, "#!/bin/sh\n").unwrap();
    symlink(&other, &dest).unwrap();
    let (_, rm_other) = fx.invoke("remove-task-command", &[]);
    assert!(rm_other["message"]
        .as_str()
        .unwrap()
        .contains("points elsewhere"));
    assert!(fs::symlink_metadata(&dest)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn task_install_refuses_symlink_ancestor_with_stdout_json() {
    let fx = FixturePlugin::new();
    let outside = fx.root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, fx.home.join(".local")).unwrap();

    let (code, err) = fx.invoke("install-task-command", &[]);
    assert_eq!(code, 2);
    assert_eq!(err["error"], "path contains a symlink component");
    assert!(!outside.join("bin").exists());
}

#[test]
fn pi_observer_installs_respects_configured_agent_tree_checks_and_safe_removal() {
    let fx = FixturePlugin::new();
    let agent = fx.home.join("worker-agent");
    let fake_bin = fx.root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_pi = fake_bin.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700)).unwrap();

    let env = [
        ("PI_CODING_AGENT_DIR", agent.to_str().unwrap()),
        ("PATH", fake_bin.to_str().unwrap()),
    ];
    let (code, res) = fx.invoke("install-pi-observer", &env);
    assert_eq!(code, 0);
    assert_eq!(res["pi_observer"]["installed"], true);
    assert_eq!(res["pi_observer"]["available"], true);
    assert!(res["pi_observer"]["reason"]
        .as_str()
        .unwrap()
        .contains("new Pi session or /reload"));

    let dest = agent.join("extensions/tmos-ai-usage");
    assert!(fs::symlink_metadata(&dest)
        .unwrap()
        .file_type()
        .is_symlink());

    // Remove managed symlink.
    let (c_rm, removed) = fx.invoke("remove-pi-observer", &env);
    assert_eq!(c_rm, 0);
    assert!(fs::symlink_metadata(&dest).is_err());
    assert!(removed["message"].as_str().unwrap().contains("Removed"));

    // Identical copied tree with extra oversized file is accepted; tampered required file conflicts.
    copy_dir_files(&fx.plugin.join("integration/pi"), &dest);
    let extra = dest.join("local-extra.bin");
    fs::write(&extra, vec![b'x'; 2 * 1024 * 1024 + 1]).unwrap();
    let (_, accepted) = fx.invoke("install-pi-observer", &env);
    assert_eq!(accepted["pi_observer"]["installed"], true);
    assert_eq!(fs::metadata(&extra).unwrap().len(), 2 * 1024 * 1024 + 1);

    // Removing a copied tree refuses and leaves it intact.
    let (_, refused) = fx.invoke("remove-pi-observer", &env);
    assert!(refused["message"].as_str().unwrap().contains("Conflict"));
    assert!(dest.is_dir());

    // Tampering a required file reports conflict without overwriting.
    fs::write(dest.join("index.js"), "tampered\n").unwrap();
    let (_, conflict) = fx.invoke("install-pi-observer", &env);
    assert_eq!(conflict["pi_observer"]["installed"], false);
    assert!(conflict["pi_observer"]["reason"]
        .as_str()
        .unwrap()
        .contains("conflict"));
    assert_eq!(
        fs::read_to_string(dest.join("index.js")).unwrap(),
        "tampered\n"
    );
}

#[test]
fn relative_pi_agent_env_falls_back_to_default_with_explanation_and_auto_plugin_dir_works() {
    let fx = FixturePlugin::new();
    let fake_bin = fx.root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_pi = fake_bin.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700)).unwrap();

    // Stage the compiled setup binary via hard link under <plugin>/bin/tmos-ai-usage-setup and omit --plugin-dir.
    let placed_bin = fx.plugin.join("bin/tmos-ai-usage-setup");
    common::link_executable(
        Path::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup")),
        &placed_bin,
    );

    let out = Command::new(&placed_bin)
        .args(["status", "--state-dir"])
        .arg(&fx.state)
        .env("HOME", &fx.home)
        .env("PI_CODING_AGENT_DIR", "relative-agent")
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["pi_observer"]["available"], true);
    assert!(doc["pi_observer"]["reason"]
        .as_str()
        .unwrap()
        .contains("not absolute"));
}

#[test]
fn setup_rejects_empty_state_dir_bad_permissions_and_oversized_or_corrupt_setup_json() {
    let fx = FixturePlugin::new();

    // Empty state dir.
    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
        .args(["status", "--state-dir", "   ", "--plugin-dir"])
        .arg(&fx.plugin)
        .env("HOME", &fx.home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err["error"], "state directory is required");

    // Group-writable non-sticky ancestor refused.
    let shared = fx.root.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o775)).unwrap();
    let bad_state = shared.join("state");
    let out_shared = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
        .args(["initialize", "--state-dir"])
        .arg(&bad_state)
        .arg("--plugin-dir")
        .arg(&fx.plugin)
        .env("HOME", &fx.home)
        .output()
        .unwrap();
    assert_eq!(out_shared.status.code(), Some(2));
    let e_shared: Value = serde_json::from_slice(&out_shared.stdout).unwrap();
    assert_eq!(
        e_shared["error"],
        "path ancestor has unsafe ownership or permissions"
    );

    // Non-private state_dir refused.
    fs::create_dir(&fx.state).unwrap();
    fs::set_permissions(&fx.state, fs::Permissions::from_mode(0o755)).unwrap();
    let (c1, e1) = fx.invoke("status", &[]);
    assert_eq!(c1, 2);
    assert_eq!(e1["error"], "state directory must be private and owned");

    // Private state_dir, world-readable setup.json refused.
    fs::set_permissions(&fx.state, fs::Permissions::from_mode(0o700)).unwrap();
    let setup_file = fx.state.join("setup.json");
    fs::write(
        &setup_file,
        r#"{"schema_version":1,"initialized":true,"completed":false}"#,
    )
    .unwrap();
    fs::set_permissions(&setup_file, fs::Permissions::from_mode(0o644)).unwrap();
    let (c2, e2) = fx.invoke("status", &[]);
    assert_eq!(c2, 2);
    assert_eq!(
        e2["error"],
        "setup state must be a private owned regular file"
    );

    // Bad UTF-8 / invalid JSON refused with sanitized message.
    fs::set_permissions(&setup_file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&setup_file, b"\xff\xfe{not json").unwrap();
    let (c3, e3) = fx.invoke("status", &[]);
    assert_eq!(c3, 2);
    assert_eq!(
        e3["error"],
        "Setup data is invalid; inspect the private setup state and retry."
    );

    // Exact 64 KiB + 1 byte setup.json refused.
    let mut padded = b"{\"schema_version\":1,\"initialized\":true,\"completed\":false}".to_vec();
    padded.resize(64 * 1024 + 1, b' ');
    fs::write(&setup_file, &padded).unwrap();
    let (c4, e4) = fx.invoke("status", &[]);
    assert_eq!(c4, 2);
    assert_eq!(
        e4["error"],
        "setup state must be a private owned regular file"
    );

    // Exact 64 KiB setup.json accepted.
    padded.truncate(64 * 1024);
    fs::write(&setup_file, &padded).unwrap();
    let (c5, ok5) = fx.invoke("status", &[]);
    assert_eq!(c5, 0);
    assert_eq!(ok5["initialized"], true);

    // Invalid setup.json schema shapes rejected.
    for invalid in [
        r#"{"schema_version":true,"initialized":true,"completed":false}"#,
        r#"{"schema_version":1,"initialized":1,"completed":false}"#,
        r#"[]"#,
    ] {
        fs::write(&setup_file, invalid).unwrap();
        let (code, err) = fx.invoke("status", &[]);
        assert_eq!(code, 2);
        assert_eq!(err["error"], "setup state is invalid");
    }
}

#[test]
fn setup_agrees_with_pi_activity_for_tilde_and_handles_dangling_symlinks() {
    let fx = FixturePlugin::new();
    let fake_bin = fx.root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_pi = fake_bin.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700)).unwrap();

    // Tilde PI_CODING_AGENT_DIR expands under HOME just like pi_activity::agent_dir.
    let env = [
        ("PI_CODING_AGENT_DIR", "~/tilde-agent"),
        ("PATH", fake_bin.to_str().unwrap()),
    ];
    let (c_inst, res) = fx.invoke("install-pi-observer", &env);
    assert_eq!(c_inst, 0);
    assert_eq!(res["pi_observer"]["installed"], true);
    let expected_dest = fx.home.join("tilde-agent/extensions/tmos-ai-usage");
    assert!(fs::symlink_metadata(&expected_dest)
        .unwrap()
        .file_type()
        .is_symlink());

    // Dangling managed task symlink is still removed cleanly; dangling foreign symlink is kept.
    let (c_task, _) = fx.invoke("install-task-command", &[]);
    assert_eq!(c_task, 0);
    let task_src = fx.plugin.join("bin/tmos-ai-task");
    let task_dest = fx.home.join(".local/bin/tmos-ai-task");
    fs::remove_file(&task_src).unwrap();
    let (c_rm, rm_doc) = fx.invoke("remove-task-command", &[]);
    assert_eq!(c_rm, 0);
    assert!(rm_doc["message"].as_str().unwrap().contains("Removed"));
    assert!(fs::symlink_metadata(&task_dest).is_err());

    symlink(fx.root.join("nonexistent-other"), &task_dest).unwrap();
    let (c_rm2, rm_doc2) = fx.invoke("remove-task-command", &[]);
    assert_eq!(c_rm2, 0);
    assert!(rm_doc2["message"]
        .as_str()
        .unwrap()
        .contains("points elsewhere"));
    assert!(fs::symlink_metadata(&task_dest)
        .unwrap()
        .file_type()
        .is_symlink());
}
