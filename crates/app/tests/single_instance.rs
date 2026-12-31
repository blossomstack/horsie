// A second `horsie` on a data dir that another instance owns asks that instance to show its
// window and exits 0 before touching the data dir (#HorsieDev/213). The lock is taken before
// any GUI code runs, so this needs no display and runs on every OS.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "horsie-single-instance-{label}-{}",
        horsie_core::new_id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    TempDir(dir)
}

fn launch(data_dir: &std::path::Path) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_horsie"))
        .env("HORSIE_DATA_DIR", data_dir)
        .env("HORSIE_LOG_FILE", data_dir.join("second.log"))
        .env("RUST_LOG", "info")
        // Never bind a listener or reach a display, even if the guard regressed.
        .env_remove("HORSIE_BIND")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn horsie")
}

fn wait_with_timeout(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("second instance did not exit within {timeout:?}; it started instead");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn second_instance_on_the_same_data_dir_asks_the_first_to_show_and_exits() {
    let dir = temp_dir("busy");
    let _first = horsie_core::InstanceLock::try_acquire(&dir.0)
        .expect("lock")
        .expect("the test holds the data dir like a running app");

    let mut second = launch(&dir.0);
    let status = wait_with_timeout(&mut second, Duration::from_secs(30));
    let log = std::fs::read_to_string(dir.0.join("second.log")).unwrap_or_default();
    assert!(status.success(), "second instance exited with {status}; log:\n{log}");

    assert!(
        dir.0.join(horsie_core::SHOW_REQUEST_FILENAME).exists(),
        "the running instance was asked to show its window; log:\n{log}"
    );
    assert!(
        !dir.0.join(horsie_core::DB_FILENAME).exists(),
        "the second instance must not open the store; log:\n{log}"
    );
    assert!(log.contains("another Horsie instance owns this data dir"), "log:\n{log}");
}

#[test]
fn a_quitting_owner_is_waited_for_instead_of_shown() {
    let dir = temp_dir("quitting");
    let first = horsie_core::InstanceLock::try_acquire(&dir.0)
        .expect("lock")
        .expect("the test holds the data dir like a running app");
    // The owner was asked to quit (as a deploy does before relaunching).
    std::fs::write(horsie_core::shutdown_request_path(&dir.0), b"").expect("request shutdown");

    let mut second = launch(&dir.0);
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        second.try_wait().expect("try_wait").is_none(),
        "the relaunch waits while the owner quits"
    );
    assert!(!dir.0.join(horsie_core::SHOW_REQUEST_FILENAME).exists());
    // Once the owner is gone, the relaunch takes over the data dir. Stop it right after it
    // takes the lock: past that point it would start the full app.
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.0.join(horsie_core::DB_FILENAME).exists() {
        if let Some(status) = second.try_wait().expect("try_wait") {
            let log = std::fs::read_to_string(dir.0.join("second.log")).unwrap_or_default();
            panic!("relaunch exited ({status}) instead of starting; log:\n{log}");
        }
        assert!(Instant::now() < deadline, "relaunch never opened the store");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = second.kill();
    let _ = second.wait();
    assert!(!dir.0.join(horsie_core::SHOW_REQUEST_FILENAME).exists());
}
