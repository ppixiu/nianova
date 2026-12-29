//! Tests for `spawn_detached` on normal, missing, and transiently locked executables.

#![cfg(target_os = "windows")]

use std::fs;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nianova_platform::spawn_detached;
use tempfile::TempDir;

fn system_cmd_exe() -> PathBuf {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    Path::new(&windir).join("System32").join("cmd.exe")
}

fn wait_for_file_content(path: &Path, expected: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && content.contains(expected)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn spawn_detached_launches_normal_child_process() {
    let dir = TempDir::new().unwrap();
    let cmd = system_cmd_exe();
    assert!(cmd.is_file());

    spawn_detached(
        &cmd,
        &["/C".to_owned(), "echo ok> marker.txt".to_owned()],
        Some(dir.path()),
    )
    .expect("spawn_detached should launch cmd.exe");

    assert!(
        wait_for_file_content(
            &dir.path().join("marker.txt"),
            "ok",
            Duration::from_secs(10)
        ),
        "detached child did not write marker file"
    );
}

#[test]
fn spawn_detached_missing_executable_fails_fast_without_retry_stall() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("does-not-exist-child.exe");

    let started = Instant::now();
    let err = spawn_detached(&missing, &[], Some(dir.path()))
        .expect_err("missing executable must fail to spawn");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "non-retryable missing exe error should fail fast, took {elapsed:?} (err={err:?})"
    );
}

#[test]
fn spawn_detached_retries_briefly_share_locked_executable() {
    let dir = TempDir::new().unwrap();
    let exe_copy = dir.path().join("child-copy.exe");
    fs::copy(system_cmd_exe(), &exe_copy).unwrap();

    let (locked_tx, locked_rx) = mpsc::channel();
    let lock_target = exe_copy.clone();
    let locker = std::thread::spawn(move || {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock_target)
            .unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        drop(file);
    });

    locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let started = Instant::now();
    let result = spawn_detached(
        &exe_copy,
        &[
            "/C".to_owned(),
            "echo locked_ok> lock_marker.txt".to_owned(),
        ],
        Some(dir.path()),
    );
    let elapsed = started.elapsed();
    locker.join().unwrap();
    result.expect("spawn_detached should retry past a 250ms share-mode(0) lock");

    assert!(
        elapsed < Duration::from_secs(5),
        "spawn_detached retry stalled too long: {elapsed:?}"
    );
    assert!(
        wait_for_file_content(
            &dir.path().join("lock_marker.txt"),
            "locked_ok",
            Duration::from_secs(10),
        ),
        "detached child after lock release did not write marker file"
    );
}
