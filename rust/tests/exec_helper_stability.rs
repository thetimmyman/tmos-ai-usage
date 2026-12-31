#![cfg(unix)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn concurrent_threads_start_staged_executables_and_scripts_without_etxtbsy() {
    const THREADS: usize = 12;
    const ITERS_PER_THREAD: usize = 30;

    let work = common::target_tempdir();
    assert!(work.path().starts_with(env!("CARGO_TARGET_TMPDIR")));
    let root = Arc::new(work.path().to_path_buf());
    let barrier = Arc::new(Barrier::new(THREADS));
    let setup_bin = Path::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"));

    let mut handles = Vec::with_capacity(THREADS);
    for tid in 0..THREADS {
        let root = Arc::clone(&root);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for iter in 0..ITERS_PER_THREAD {
                let staged = root.join(format!("setup-{tid}-{iter}"));
                common::link_executable(setup_bin, &staged);
                let out = Command::new(&staged)
                    .arg("--help")
                    .output()
                    .unwrap_or_else(|e| {
                        panic!("start staged binary failed at thread={tid} iter={iter}: {e}")
                    });
                assert!(
                    out.status.success(),
                    "staged binary exited nonzero at thread={tid} iter={iter}"
                );
                fs::remove_file(&staged).unwrap();

                let script = root.join(format!("script-{tid}-{iter}.sh"));
                common::write_script(&script, "#!/bin/sh\nexit 0\n", 0o700);
                let sout = Command::new(&script).output().unwrap_or_else(|e| {
                    panic!("start script failed at thread={tid} iter={iter}: {e}")
                });
                assert!(
                    sout.status.success(),
                    "script exited nonzero at thread={tid} iter={iter}"
                );
                fs::remove_file(&script).unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
}
