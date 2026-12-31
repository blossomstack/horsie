// Unix-only: exercises the bash dev scripts in scripts/ (#HorsieDev/211).
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn script_path(name: &str) -> PathBuf {
    repo_root().join("scripts").join(name)
}

#[test]
fn scripts_pass_bash_syntax_check() {
    for name in ["restart-ti.sh", "test-instance.sh"] {
        let path = script_path(name);
        assert!(path.is_file(), "missing script: {}", path.display());

        let output = Command::new("bash")
            .arg("-n")
            .arg(&path)
            .output()
            .expect("failed to invoke bash -n");
        assert!(
            output.status.success(),
            "bash -n failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn restart_ti_help_and_dry_run() {
    let script = script_path("restart-ti.sh");

    let help = Command::new(&script)
        .arg("--help")
        .output()
        .expect("failed to run restart-ti.sh --help");
    assert!(
        help.status.success(),
        "restart-ti.sh --help failed: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("Usage: scripts/restart-ti.sh"));
    assert!(help_stdout.contains("--dry-run"));
    assert!(help_stdout.contains("--skip-tests"));
    assert!(help_stdout.contains("--skip-build"));

    let isolated_dir = std::env::temp_dir().join("ti-restart-dryrun-test");
    let dry_run = Command::new(&script)
        .args([
            "--profile",
            "debug",
            "--data-dir",
            isolated_dir.to_str().unwrap(),
            "--window-title",
            "Horsie [DRY]",
            "--skip-tests",
            "--skip-build",
            "--dry-run",
        ])
        .output()
        .expect("failed to run restart-ti.sh --dry-run");
    assert!(
        dry_run.status.success(),
        "restart-ti.sh --dry-run failed: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let out = String::from_utf8_lossy(&dry_run.stdout);
    assert!(out.contains("Horsie Graceful Restart (dry-run)"));
    assert!(out.contains("Profile:        debug"));
    assert!(out.contains("Pre-flight test: SKIPPED (--skip-tests)"));
    assert!(out.contains("Build step:     SKIPPED (--skip-build or --binary)"));
    assert!(out.contains("target/debug/horsie"));
    assert!(out.contains("Window title:   Horsie [DRY]"));
    assert!(out.contains("Launch command:"));
    assert!(
        !isolated_dir.exists(),
        "dry-run must not create data dir on disk"
    );
}

#[test]
fn restart_ti_rejects_invalid_profile() {
    let script = script_path("restart-ti.sh");
    let out = Command::new(&script)
        .args(["--profile", "nightly", "--dry-run"])
        .output()
        .expect("failed to run restart-ti.sh");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--profile must be 'release' or 'debug'"));
}

#[test]
fn test_instance_help_dry_run_and_status() {
    let script = script_path("test-instance.sh");

    let help = Command::new(&script)
        .arg("--help")
        .output()
        .expect("failed to run test-instance.sh --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("Usage: scripts/test-instance.sh"));
    assert!(help_stdout.contains("start"));
    assert!(help_stdout.contains("stop"));
    assert!(help_stdout.contains("status"));

    let isolated_dir = std::env::temp_dir().join("ti-test-instance-dryrun");

    let start_dry = Command::new(&script)
        .args([
            "start",
            "--build",
            "--profile",
            "release",
            "--data-dir",
            isolated_dir.to_str().unwrap(),
            "--title",
            "Horsie [SMOKE]",
            "--dry-run",
        ])
        .output()
        .expect("failed to run test-instance.sh start --dry-run");
    assert!(
        start_dry.status.success(),
        "start --dry-run failed: {}",
        String::from_utf8_lossy(&start_dry.stderr)
    );
    let start_out = String::from_utf8_lossy(&start_dry.stdout);
    assert!(start_out.contains("Horsie Test Instance: start (dry-run)"));
    assert!(start_out.contains("cargo build --release -p horsie-app"));
    assert!(start_out.contains("Window title:   Horsie [SMOKE]"));
    assert!(!isolated_dir.exists());

    let stop_dry = Command::new(&script)
        .args([
            "stop",
            "--clean",
            "--data-dir",
            isolated_dir.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("failed to run test-instance.sh stop --dry-run");
    assert!(stop_dry.status.success());
    let stop_out = String::from_utf8_lossy(&stop_dry.stdout);
    assert!(stop_out.contains("Horsie Test Instance: stop (dry-run)"));
    assert!(stop_out.contains("Cleanup:"));

    let status = Command::new(&script)
        .args(["status", "--data-dir", isolated_dir.to_str().unwrap()])
        .output()
        .expect("failed to run test-instance.sh status");
    assert!(status.status.success());
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("Status:         stopped"));
}

#[test]
fn test_instance_refuses_live_data_dir() {
    let script = script_path("test-instance.sh");
    for live_dir in ["~/.horsie", "~/.ti"] {
        let out = Command::new(&script)
            .args(["clean", "--data-dir", live_dir, "--dry-run"])
            .output()
            .expect("failed to run test-instance.sh");
        assert!(
            !out.status.success(),
            "test-instance.sh must refuse to operate on {live_dir}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("refusing to operate on unsafe/live data dir"));
    }
}
