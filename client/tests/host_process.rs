#[path = "../src/host_process.rs"]
mod host_process;

use host_process::run_inventory;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[test]
fn uses_caller_environment_directory_and_path() {
    let cwd = std::env::temp_dir().join(format!("visiontest-process-{}", Uuid::new_v4()));
    fs::create_dir_all(cwd.join("tools")).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    // Executing a freshly written script can race with parallel process spawns on Linux.
    symlink("/bin/sh", cwd.join("tools/inventory")).unwrap();
    let environment = BTreeMap::from([
        ("PATH".into(), "tools".into()),
        ("MARKER".into(), "caller".into()),
    ]);
    let result = run_inventory(
        Path::new("inventory"),
        &[
            "-c",
            r#"printf '%s\n' "$PWD" "$1" "$MARKER" "${HOME-unset}"
               printf diagnostic >&2
               exit 7"#,
            "inventory",
            "$HOME; literal",
        ],
        &cwd,
        &environment,
        Instant::now() + Duration::from_secs(2),
        &AtomicBool::new(false),
    );
    fs::remove_dir_all(&cwd).unwrap();
    let result = result.unwrap();
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.stderr, b"diagnostic");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!("{}\n$HOME; literal\ncaller\nunset\n", cwd.display())
    );
}

#[test]
fn deadline_bounds_an_active_process() {
    let start = Instant::now();
    let error = run_inventory(
        Path::new("sleep"),
        &["5"],
        Path::new("/"),
        &BTreeMap::new(),
        start + Duration::from_millis(100),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("deadline"), "{error:#}");
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn cancellation_bounds_an_active_process() {
    let cancelled = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancelled.store(true, Ordering::Relaxed);
        });
        let error = run_inventory(
            Path::new("sleep"),
            &["5"],
            Path::new("/"),
            &BTreeMap::new(),
            start + Duration::from_secs(4),
            &cancelled,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
    });
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn bounds_subprocess_output() {
    let error = run_inventory(
        Path::new("/usr/bin/yes"),
        &[],
        Path::new("/"),
        &BTreeMap::new(),
        Instant::now() + Duration::from_secs(5),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("output exceeded"), "{error:#}");
}
