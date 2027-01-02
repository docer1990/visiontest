use super::{Context, Operation, Result, failure, uncertain};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::Mutex;
use std::time::Duration;

const GRADLE_APK: &str =
    "automation-server/build/outputs/apk/androidTest/debug/automation-server-debug-androidTest.apk";
const INSTALLED_APK: &str = "automation-server-test.apk";
const ENDPOINT: &str = "tcp:9008";
const POLL: Duration = Duration::from_millis(500);
const TEST_PACKAGE: &str = "dev.visiontest.automationserver.test";
const PACKAGE: &str = "dev.visiontest.automationserver";

pub(super) fn execute(ctx: &Context<'_>, op: &Operation) -> Result<String> {
    lifecycle(ctx, op, || ctx.healthy())
}

fn lifecycle(
    ctx: &Context<'_>,
    op: &Operation,
    mut healthy: impl FnMut() -> bool,
) -> Result<String> {
    let mut probe = || {
        ctx.check()?;
        let running = healthy();
        ctx.check()?;
        Ok(running)
    };
    match op {
        Operation::Status => {
            let running = probe()?;
            ctx.operation_outcome(running);
            Ok(if running {
                "Automation server is running and accessible at localhost:9008"
            } else {
                "Automation server is not running. Use 'start_automation_server' to start it."
            }
            .into())
        }
        Operation::Install => install(ctx, &ctx.android_device()?),
        Operation::Start => start(ctx, &ctx.android_device()?, probe),
        Operation::Stop => stop(ctx, &ctx.android_device()?, probe),
        _ => unreachable!("expected an Android lifecycle operation"),
    }
}

fn adb(ctx: &Context<'_>, device: &str, args: &[&str]) -> Result<()> {
    let mut command = vec!["-s", device];
    command.extend_from_slice(args);
    ctx.launch_adb(&command).map(|_| ()).map_err(|mut error| {
        if error.http_status.is_some() {
            error.message = match args {
                ["shell", shell @ ..] => format!("Error executing command: {}", shell.join(" ")),
                _ => format!("ADB command failed: {}", args.join(" ")),
            };
        }
        error
    })
}

fn install(ctx: &Context<'_>, device: &str) -> Result<String> {
    let explicit = ctx
        .environment
        .get("VISION_TEST_APK_PATH")
        .map(|path| crate::host_process::normalize(&ctx.cwd.join(path)));
    if let Some(path) = explicit.as_ref().filter(|path| !path.is_file()) {
        (ctx.warn)(&format!(
            "VISION_TEST_APK_PATH set but file not found: {}",
            path.display()
        ));
    }
    let roots = [
        Some(ctx.cwd.to_owned()),
        super::code_root(),
        super::project_root(ctx.cwd),
    ];
    let Some(test) = test_apk(explicit, roots.into_iter().flatten(), ctx.install_dir()) else {
        ctx.operation_outcome(false);
        return Ok(concat!(
            "Automation server APK not found. Re-run install.sh to download APKs, or ",
            "set VISION_TEST_APK_PATH environment variable. To build from source: ",
            "./gradlew :automation-server:assembleDebug :automation-server:assembleDebugAndroidTest"
        )
        .into());
    };
    let Some(main) = main_apk(&test) else {
        ctx.operation_outcome(false);
        return Ok(format!(
            concat!(
                "Main APK not found at the expected path derived from test APK: {}. ",
                "Ensure the main automation-server APK is built/installed ",
                "(e.g., via :automation-server:assembleDebug), or re-run install.sh or set VISION_TEST_APK_PATH."
            ),
            test.display()
        ));
    };
    for path in [apk_argument(&main)?, apk_argument(&test)?] {
        adb(ctx, device, &["install", "-r", path])?;
    }
    Ok(format!(
        "Automation server APKs installed successfully on device {device}. Use 'start_automation_server' to start the server."
    ))
}

fn apk_argument(path: &Path) -> Result<&str> {
    let invalid = |message| super::OperationFailure::before_dispatch(2, message);
    let path = path
        .to_str()
        .filter(|s| s.ends_with(".apk"))
        .ok_or_else(|| invalid("Install path must be an APK file"))?;
    if path.contains([
        ';', '|', '&', '$', '(', ')', '<', '>', '`', '\\', '"', '\'', '\n', '\r',
    ]) {
        return Err(invalid("APK path contains dangerous characters"));
    }
    Ok(path)
}

// ADB may outlive the daemon. Only explicit device teardown terminates a live client.
static INSTRUMENTATION: Mutex<Instrumentation> = Mutex::new(Instrumentation {
    children: BTreeMap::new(),
    interrupted: BTreeMap::new(),
});

struct Instrumentation {
    children: BTreeMap<String, AdbClient>,
    interrupted: BTreeMap<String, ExitStatus>,
}

struct AdbClient {
    child: Child,
    starting: bool,
}

impl Instrumentation {
    // Only the reaper removes children, so an empty map always means we need a new reaper.
    fn reap(&mut self) {
        self.children.retain(|device, client| {
            let Ok(Some(status)) = client.child.try_wait() else {
                return true;
            };
            if client.starting && status.code().is_none() {
                self.interrupted.insert(device.clone(), status);
            }
            false
        });
    }

    fn check_startup(&mut self, device: &str) -> Result<bool> {
        let interrupted = |status: ExitStatus| {
            super::OperationFailure::uncertain_mutation(format!(
                "ADB instrumentation on {device} terminated by {status}"
            ))
        };
        if let Some(status) = self.interrupted.remove(device) {
            return Err(interrupted(status));
        }
        let Some(client) = self.children.get_mut(device) else {
            return Ok(false);
        };
        match client
            .child
            .try_wait()
            .map_err(|e| super::OperationFailure::uncertain_mutation(e.to_string()))?
        {
            None => Ok(true),
            Some(status) if client.starting && status.code().is_none() => {
                client.starting = false;
                Err(interrupted(status))
            }
            Some(_) => Ok(false),
        }
    }

    fn confirmed(&mut self, device: &str) {
        self.interrupted.remove(device);
        if let Some(client) = self.children.get_mut(device) {
            client.starting = false;
        }
    }
}

fn ensure_instrumentation(ctx: &Context<'_>, device: &str) -> Result<()> {
    let mut state = INSTRUMENTATION.lock().unwrap();
    if state.check_startup(device)? {
        return Ok(());
    }
    let child = ctx.spawn_adb(&[
        "-s", device, "shell", "am", "instrument", "-w", "-e", "port", "9008", "-e", "class",
        "dev.visiontest.automationserver.AutomationServerTest#runAutomationServer",
        "dev.visiontest.automationserver.test/dev.visiontest.automationserver.AutomationInstrumentationRunner",
    ])?;
    let first = state.children.is_empty();
    state.children.insert(
        device.to_owned(),
        AdbClient {
            child,
            starting: true,
        },
    );
    if first {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(POLL);
                let mut state = INSTRUMENTATION.lock().unwrap();
                state.reap();
                if state.children.is_empty() {
                    break;
                }
            }
        });
    }
    Ok(())
}

fn start(
    ctx: &Context<'_>,
    device: &str,
    mut probe: impl FnMut() -> Result<bool>,
) -> Result<String> {
    // A previous launch may have lost ADB after its last readiness poll.
    // Check that evidence under the same lock before accepting any health result.
    let ready = |healthy: bool| -> Result<bool> {
        let mut state = INSTRUMENTATION.lock().unwrap();
        state.check_startup(device)?;
        if healthy {
            state.confirmed(device);
        }
        Ok(healthy)
    };
    if ready(probe()?)? {
        return Ok("Automation server is already running on localhost:9008".into());
    }
    adb(ctx, device, &["forward", ENDPOINT, ENDPOINT])?;
    ensure_instrumentation(ctx, device)?;
    for _ in 0..10 {
        ctx.sleep(POLL).map_err(uncertain)?;
        if ready(probe().map_err(uncertain)?)? {
            return Ok(format!(
                "Automation server started successfully on device {device}. Server is listening on localhost:9008"
            ));
        }
    }
    Ok("Automation server may not have started properly. Check device logs with: adb logcat | grep AutomationServer".into())
}

fn stop(
    ctx: &Context<'_>,
    device: &str,
    mut probe: impl FnMut() -> Result<bool>,
) -> Result<String> {
    let was_running = probe()?;
    for package in [TEST_PACKAGE, PACKAGE] {
        adb(ctx, device, &["shell", "am", "force-stop", package])?;
    }
    {
        let mut state = INSTRUMENTATION.lock().unwrap();
        state.confirmed(device);
        if let Some(AdbClient { child, .. }) = state.children.get_mut(device) {
            if child
                .try_wait()
                .map_err(|e| failure(e.to_string()))?
                .is_none()
            {
                child.kill().map_err(|e| failure(e.to_string()))?;
            }
            child.wait().map_err(|e| failure(e.to_string()))?;
        }
    }
    if let Err(removal) = adb(ctx, device, &["forward", "--remove", ENDPOINT]) {
        if removal.http_status.is_none() {
            return Err(removal);
        }
        let forwards = ctx.adb(&["-s", device, "forward", "--list"]);
        ctx.check()?;
        if !forwards.is_ok_and(|output| !has_forward(&output)) {
            return Err(removal);
        }
    }
    if !was_running {
        return Ok("Automation server was not running. Cleaned up any leftover port forwarding for tcp:9008.".into());
    }
    for _ in 0..6 {
        if !probe()? {
            return Ok("Automation server stopped successfully. Port forwarding for tcp:9008 removed. Use 'start_automation_server' to start it again.".into());
        }
        ctx.sleep(POLL)?;
    }
    Ok("Automation server processes were force-stopped but the server still responds on localhost:9008. Another process may be bound to the port — check with 'adb forward --list'.".into())
}

fn test_apk(
    explicit: Option<PathBuf>,
    roots: impl IntoIterator<Item = PathBuf>,
    install: PathBuf,
) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| path.is_file()) {
        return Some(path);
    }
    roots
        .into_iter()
        .map(|root| root.join(GRADLE_APK))
        .chain([install.join(INSTALLED_APK)])
        .find(|path| path.is_file())
}

fn has_forward(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(ENDPOINT))
}

fn main_apk(test: &Path) -> Option<PathBuf> {
    if !test.ends_with(INSTALLED_APK) {
        let derived = PathBuf::from(test.to_str()?.replacen("androidTest/", "", 1).replacen(
            "-androidTest",
            "",
            1,
        ));
        if derived != test && derived.is_file() {
            return Some(derived);
        }
    }
    let sibling = test.with_file_name("automation-server.apk");
    (sibling != test && sibling.is_file()).then_some(sibling)
}

#[cfg(test)]
mod tests {
    use super::super::Mode;
    use super::*;
    use crate::read_operations::Platform;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    fn with_adb(script: &str, test: impl FnOnce(&mut Context<'_>)) {
        let root = std::env::temp_dir().join(format!("visiontest-adb-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        // A parallel fork can keep a freshly written executable busy on Linux (ETXTBSY).
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/fake-adb.sh");
        symlink(fixture, root.join("adb")).unwrap();
        fs::write(root.join("behavior.sh"), script).unwrap();
        let environment = [
            ("PATH".into(), root.display().to_string()),
            (
                "VISION_TEST_APK_PATH".into(),
                format!("absent/../{INSTALLED_APK}"),
            ),
        ]
        .into();
        test(&mut Context {
            platform: Platform::Android,
            cwd: &root,
            environment: &environment,
            target: Some("emulator"),
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: &AtomicBool::new(false),
            trace: None,
            fenced: false,
            warn: &|_| {},
            can_send: &|| true,
            mode: Mode::Daemon,
        });
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn install_checks_the_pair_before_sending_main_then_test() {
        with_adb("exit 0", |ctx| {
            let test = ctx.cwd.join(INSTALLED_APK);
            let main = ctx.cwd.join("automation-server.apk");
            fs::write(&test, []).unwrap();
            let install = || execute(ctx, &Operation::Install).unwrap();
            assert!(install().starts_with("Main APK not found"));
            assert!(!ctx.cwd.join("calls").exists());
            fs::write(&main, []).unwrap();
            assert!(install().contains("installed successfully on device emulator."));
            assert_eq!(
                fs::read_to_string(ctx.cwd.join("calls")).unwrap(),
                format!(
                    "-s emulator install -r {}\n-s emulator install -r {}\n",
                    main.display(),
                    test.display()
                )
            );
        });
    }

    #[test]
    fn status_only_needs_health_and_honors_cancellation() {
        with_adb("exit 20", |ctx| {
            ctx.target = None;
            let status = |running| lifecycle(ctx, &Operation::Status, || running);
            assert_eq!(
                status(true).unwrap(),
                "Automation server is running and accessible at localhost:9008"
            );
            assert_eq!(
                status(false).unwrap(),
                "Automation server is not running. Use 'start_automation_server' to start it."
            );
            ctx.cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(status(false).is_err());
            assert!(!ctx.cwd.join("calls").exists());
        });
    }

    #[test]
    fn expired_forward_is_uncertain_and_never_replayed_or_followed_by_instrumentation() {
        with_adb("exec /bin/sleep 10", |ctx| {
            ctx.deadline = Instant::now() + Duration::from_millis(400);
            let error = lifecycle(ctx, &Operation::Start, || false).unwrap_err();
            assert!(error.state().requires_fence());
            assert_eq!(
                fs::read_to_string(ctx.cwd.join("calls")).unwrap(),
                "-s emulator forward tcp:9008 tcp:9008\n"
            );
        });
    }

    #[test]
    fn install_stops_at_a_failed_main_apk_and_checks_paths_before_dispatch() {
        with_adb("exit 3", |ctx| {
            fs::write(ctx.cwd.join(INSTALLED_APK), []).unwrap();
            fs::write(ctx.cwd.join("automation-server.apk"), []).unwrap();
            let error = execute(ctx, &Operation::Install).unwrap_err();
            assert_eq!(error.http_status, Some(3));
            let calls = fs::read_to_string(ctx.cwd.join("calls")).unwrap();
            assert_eq!(calls.lines().count(), 1);
            assert!(calls.ends_with("/automation-server.apk\n"));
            assert_eq!(
                apk_argument(Path::new("/test;bad.apk")).unwrap_err().code,
                2
            );
            assert_eq!(apk_argument(Path::new("/test.zip")).unwrap_err().code, 2);
        });
    }

    #[test]
    fn stop_cleans_both_packages_and_verifies_failed_forward_removal() {
        with_adb(
            r#"case "$*" in
            *--remove*) exit 7 ;;
            *--list*) if [ -f fails ]; then exit 6; fi
                      if [ -f present ]; then echo "other tcp:9008 tcp:9008"; fi ;;
        esac"#,
            |ctx| {
                let stop = || lifecycle(ctx, &Operation::Stop, || false);
                assert!(stop().unwrap().contains("was not running"));
                assert_eq!(
                    fs::read_to_string(ctx.cwd.join("calls")).unwrap(),
                    concat!(
                        "-s emulator shell am force-stop dev.visiontest.automationserver.test\n",
                        "-s emulator shell am force-stop dev.visiontest.automationserver\n",
                        "-s emulator forward --remove tcp:9008\n",
                        "-s emulator forward --list\n"
                    )
                );
                fs::write(ctx.cwd.join("present"), []).unwrap();
                let error = stop().unwrap_err();
                assert_eq!(error.http_status, Some(7));
                assert_eq!(
                    error.message,
                    "ADB command failed: forward --remove tcp:9008"
                );
                fs::write(ctx.cwd.join("fails"), []).unwrap();
                assert_eq!(stop().unwrap_err().http_status, Some(7));
            },
        );
    }

    #[test]
    fn stop_confirms_a_running_server_has_gone_down() {
        with_adb("exit 0", |ctx| {
            let mut health = [true, false].into_iter();
            let result = lifecycle(ctx, &Operation::Stop, || health.next().unwrap()).unwrap();
            assert_eq!(
                result,
                "Automation server stopped successfully. Port forwarding for tcp:9008 removed. Use 'start_automation_server' to start it again."
            );
        });
    }

    #[test]
    fn healthy_retry_does_not_hide_a_reaped_startup_signal() {
        use std::os::unix::process::ExitStatusExt;
        with_adb("exit 0", |ctx| {
            let device = "late-signal";
            INSTRUMENTATION
                .lock()
                .unwrap()
                .interrupted
                .insert(device.into(), ExitStatus::from_raw(libc::SIGTERM));
            let error = start(ctx, device, || Ok(true)).unwrap_err();
            assert!(error.state().requires_fence() && error.message.contains("do not replay"));
            assert!(!ctx.cwd.join("calls").exists());
        });
    }

    #[test]
    fn only_signalled_unconfirmed_exits_survive_reaping_for_their_device() {
        let exited = |script: &str, starting| {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .spawn()
                .unwrap();
            child.wait().unwrap();
            AdbClient { child, starting }
        };
        let mut state = Instrumentation {
            children: [
                ("pending".into(), exited("kill -TERM $$", true)),
                ("confirmed".into(), exited("kill -TERM $$", false)),
                ("normal".into(), exited("exit 1", true)),
                ("direct".into(), exited("kill -TERM $$", true)),
            ]
            .into(),
            interrupted: BTreeMap::new(),
        };
        assert!(
            state
                .check_startup("direct")
                .unwrap_err()
                .state()
                .requires_fence()
        );
        state.reap();
        assert!(state.children.is_empty());
        assert_eq!(state.interrupted.len(), 1);
        assert!(!state.check_startup("normal").unwrap());
        assert!(!state.check_startup("confirmed").unwrap());
        let error = state.check_startup("pending").unwrap_err();
        assert!(error.state().requires_fence() && error.message.contains("do not replay"));
        assert!(state.interrupted.is_empty());
    }

    #[test]
    fn interrupted_startup_poll_is_uncertain_after_instrumentation() {
        with_adb("exit 0", |ctx| {
            let mut initial = true;
            let error = start(ctx, "probe-cancel", || {
                if !initial {
                    ctx.cancelled
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                initial = false;
                ctx.check()?;
                Ok(false)
            })
            .unwrap_err();
            assert!(
                error.state().requires_fence() && error.message.contains("do not replay"),
                "{error:?}"
            );
        });
    }

    #[test]
    fn interrupted_startup_sleep_is_uncertain_after_instrumentation() {
        with_adb("exit 0", |ctx| {
            let calls = ctx.cwd.join("calls");
            let connected = || {
                !fs::read_to_string(&calls)
                    .unwrap_or_default()
                    .contains("am instrument")
            };
            let local = Context {
                can_send: &connected,
                ..*ctx
            };
            let error = start(&local, "sleep-cancel", || Ok(false)).unwrap_err();
            assert!(
                error.state().requires_fence() && error.message.contains("do not replay"),
                "{error:?}"
            );
        });
    }

    #[test]
    fn pending_instrumentation_is_reused_until_stop() {
        with_adb(
            r#"case "$*" in *"am instrument"*) exec /bin/sleep 8;; esac"#,
            |ctx| {
                ctx.target = Some("pending-device");
                let starts = || {
                    fs::read_to_string(ctx.cwd.join("calls"))
                        .unwrap()
                        .matches("am instrument")
                        .count()
                };
                for expected in [1, 1, 2] {
                    if expected == 2 {
                        lifecycle(ctx, &Operation::Stop, || false).unwrap();
                    }
                    let mut health = [false, true].into_iter();
                    lifecycle(ctx, &Operation::Start, || health.next().unwrap()).unwrap();
                    assert_eq!(starts(), expected);
                }
                lifecycle(ctx, &Operation::Stop, || false).unwrap();
            },
        );
    }

    #[test]
    fn start_is_idempotent_and_forwards_before_instrumentation() {
        with_adb("exit 0", |ctx| {
            let running = lifecycle(ctx, &Operation::Start, || true).unwrap();
            assert_eq!(
                running,
                "Automation server is already running on localhost:9008"
            );
            assert!(!ctx.cwd.join("calls").exists());
            let mut health = [false, true].into_iter();
            let started = lifecycle(ctx, &Operation::Start, || health.next().unwrap()).unwrap();
            assert!(started.contains("started successfully on device emulator"));
            let calls = fs::read_to_string(ctx.cwd.join("calls")).unwrap();
            assert!(calls.starts_with("-s emulator forward tcp:9008 tcp:9008\n-s emulator shell am instrument -w -e port 9008 -e class "));
            assert!(calls.ends_with("dev.visiontest.automationserver.test/dev.visiontest.automationserver.AutomationInstrumentationRunner\n"));
        });
    }

    #[test]
    fn discovery_prefers_override_then_source_roots_then_installed_artifacts() {
        let root =
            std::env::temp_dir().join(format!("visiontest-discovery-{}", uuid::Uuid::new_v4()));
        let explicit = root.join("custom.apk");
        let source = root.join(GRADLE_APK);
        let installed = root.join(INSTALLED_APK);
        let discover = || test_apk(Some(explicit.clone()), [root.clone()], root.clone());
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        assert_eq!(discover(), None);
        fs::write(&installed, []).unwrap();
        assert_eq!(discover(), Some(installed));
        fs::write(&source, []).unwrap();
        assert_eq!(discover(), Some(source));
        fs::write(&explicit, []).unwrap();
        assert_eq!(discover(), Some(explicit));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verifies_only_the_local_forward_endpoint() {
        assert!(!has_forward(
            "serial tcp:9010 tcp:9008\nother tcp:90080 tcp:9008"
        ));
        assert!(has_forward(
            "serial tcp:9001 tcp:9001\n other\ttcp:9008 tcp:9010"
        ));
    }

    #[test]
    fn resolves_gradle_and_installed_pairs_without_reusing_the_test_apk() {
        let root = std::env::temp_dir().join(format!("visiontest-apks-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("androidTest/debug")).unwrap();
        fs::create_dir_all(root.join("debug")).unwrap();
        for (test, main) in [
            ("automation-server-test.apk", "automation-server.apk"),
            (
                "androidTest/debug/automation-server-debug-androidTest.apk",
                "debug/automation-server-debug.apk",
            ),
        ] {
            let (test, main) = (root.join(test), root.join(main));
            fs::write(&test, []).unwrap();
            assert_eq!(main_apk(&test), None);
            fs::write(&main, []).unwrap();
            assert_eq!(main_apk(&test), Some(main));
        }
        fs::remove_dir_all(root).unwrap();
    }
}
