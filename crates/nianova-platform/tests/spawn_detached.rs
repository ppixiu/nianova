//! Tests for `spawn_detached` on normal, missing, and transiently locked executables.

use std::fs;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nianova_platform::spawn_detached;
use tempfile::TempDir;

const CHILD_EXE: &str = "nianova-test-child.exe";
const CHILD_TEST: &str = "spawn_detached_launches_normal_child_process";
const MARKER: &str = "child-marker.txt";

fn child_args() -> [String; 2] {
    ["--exact".into(), CHILD_TEST.into()]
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
    let current = std::env::current_exe().unwrap();
    if current.file_name().is_some_and(|name| name == CHILD_EXE) {
        fs::write(MARKER, "ok").unwrap();
    } else {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join(CHILD_EXE);
        fs::copy(current, &child).unwrap();
        spawn_detached(&child, &child_args(), Some(dir.path())).unwrap();
        assert!(
            wait_for_file_content(&dir.path().join(MARKER), "ok", Duration::from_secs(10)),
            "detached child did not write its marker in the requested working directory"
        );
    }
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
    let exe_copy = dir.path().join(CHILD_EXE);
    fs::copy(std::env::current_exe().unwrap(), &exe_copy).unwrap();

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
    let result = spawn_detached(&exe_copy, &child_args(), Some(dir.path()));
    let elapsed = started.elapsed();
    locker.join().unwrap();
    result.expect("spawn_detached should retry past a 250ms share-mode(0) lock");

    assert!(
        elapsed < Duration::from_secs(5),
        "spawn_detached retry stalled too long: {elapsed:?}"
    );
    assert!(
        wait_for_file_content(&dir.path().join(MARKER), "ok", Duration::from_secs(10),),
        "detached child after lock release did not write marker file"
    );
}
