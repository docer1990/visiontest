// Isolate the lock owner from concurrent process tests. A child can inherit
// the locked descriptor between fork and exec even with close-on-exec.
#[test]
fn rejected_opens_do_not_release_the_same_daemons_trace_lock() {
    use std::time::Instant;
    use visiontest::trace::Session;

    let path = std::env::temp_dir().join(format!("vt-lock-{}", uuid::Uuid::new_v4()));
    let open = || Session::open(&path, "cli", "test", Instant::now());
    let session = open().unwrap();
    assert!(open().is_err());
    assert!(open().is_err());
    assert!(session.close());
    assert!(open().unwrap().close());
    std::fs::remove_file(path).unwrap();
}
