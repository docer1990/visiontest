use super::{Context, Operation, Result, failure, uncertain};
use crate::host_process::normalize;
use crate::read_operations::Platform;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

struct Startup {
    process: Child,
    confirmed: bool,
}

#[derive(Default)]
struct Session {
    child: Option<Startup>,
    interrupted: Option<std::process::ExitStatus>,
    config: BTreeMap<String, String>,
    targets: [Option<String>; 2],
}

impl Session {
    // A health timeout leaves the child pending. Keep its signal exit even if
    // target admission invalidates the session before the next start.
    fn refresh(&mut self) -> std::io::Result<()> {
        if let Some(child) = &mut self.child
            && let Some(status) = child.process.try_wait()?
        {
            if !child.confirmed && status.code().is_none() {
                self.interrupted = Some(status);
            }
            self.child = None;
        }
        Ok(())
    }

    fn retire(&mut self) -> std::io::Result<bool> {
        self.refresh()?;
        let Some(child) = &mut self.child else {
            return Ok(false);
        };
        child.process.kill()?;
        child.process.wait()?;
        self.child = None;
        Ok(true)
    }

    fn stop(&mut self) -> std::io::Result<bool> {
        let stopped = self.retire()?;
        self.interrupted = None;
        Ok(stopped)
    }

    fn prepare_start(&mut self, healthy: bool) -> Result<()> {
        if healthy {
            self.refresh()
        } else {
            self.retire().map(|_| ())
        }
        .map_err(|error| super::OperationFailure::uncertain_mutation(error.to_string()))?;
        if let Some(status) = self.interrupted.take() {
            return Err(super::OperationFailure::uncertain_mutation(format!(
                "xcodebuild terminated by {status} before startup was confirmed"
            )));
        }
        if let Some(child) = &mut self.child {
            child.confirmed = true;
        }
        Ok(())
    }

    fn invalidate(&mut self) {
        let _ = self.retire();
        self.targets = [None, None];
    }
}

// One serialized daemon or MCP session owns the host process.
static SESSION: LazyLock<Mutex<Session>> = LazyLock::new(Mutex::default);

pub(super) fn execute(ctx: &Context<'_>, op: &Operation) -> Result<String> {
    if matches!(op, Operation::Stop) {
        let mut session = SESSION.lock().unwrap();
        ctx.check()?;
        return Ok(
            if session.stop().map_err(|error| failure(error.to_string()))? {
                "iOS automation server stopped successfully."
            } else {
                "iOS automation server is not running."
            }
            .into(),
        );
    }
    let running = ctx.healthy();
    ctx.check()?;
    match op {
        Operation::Status => {
            ctx.operation_outcome(running);
            Ok(if running {
                "iOS automation server is running and accessible at localhost:9009"
            } else {
                "iOS automation server is not running. Use 'ios_start_automation_server' to start it."
            }
            .into())
        }
        Operation::Start => start(ctx, running),
        _ => unreachable!("only iOS lifecycle operations reach this module"),
    }
}

pub(super) fn cleanup() {
    SESSION.lock().unwrap().invalidate();
}

fn start(ctx: &Context<'_>, running: bool) -> Result<String> {
    const PROJECT: &str = "ios-automation-server/IOSAutomationServer.xcodeproj";
    let mut session = SESSION.lock().unwrap();
    ctx.check()?;
    session.prepare_start(running)?;
    if running {
        return Ok("iOS automation server is already running on localhost:9009".into());
    }
    let bundle = bundle(&ctx.install_dir());
    let override_path = ctx
        .environment
        .get("VISION_TEST_IOS_PROJECT_PATH")
        .map(|path| normalize(&ctx.cwd.join(path)));
    if let Some(path) = override_path.as_ref().filter(|path| !valid_project(path)) {
        (ctx.warn)(&format!(
            "VISION_TEST_IOS_PROJECT_PATH is not a valid .xcodeproj directory: {}",
            path.display()
        ));
    }
    let source = project(
        [
            override_path,
            Some(ctx.cwd.join(PROJECT)),
            super::project_root(ctx.cwd).map(|root| root.join(PROJECT)),
            super::code_root().map(|root| root.join(PROJECT)),
        ]
        .into_iter()
        .flatten(),
    );
    if bundle.is_none() && source.is_none() {
        ctx.operation_outcome(false);
        return Ok("Neither pre-built iOS test bundle nor Xcode source project found. To fix: re-run install.sh on macOS to download the pre-built bundle, or clone the VisionTest repository and set VISION_TEST_IOS_PROJECT_PATH to build from source.".into());
    }
    let udid = super::devices::simulator_udid(ctx)?;
    launch(
        ctx,
        &mut session.child,
        &udid,
        bundle.as_deref(),
        source.as_deref(),
    )
}

pub(super) fn check_config(cwd: &Path, environment: &BTreeMap<String, String>) {
    let resolve = |path: &str| normalize(&cwd.join(path)).display().to_string();
    let mut config = BTreeMap::new();
    for (key, value) in environment {
        let value = match key.as_str() {
            "PATH" => value.split(':').map(resolve).collect::<Vec<_>>().join(":"),
            "VISIONTEST_DIR" if !value.trim().is_empty() => resolve(value.trim()),
            "VISION_TEST_APK_PATH" | "VISION_TEST_IOS_PROJECT_PATH" => resolve(value),
            "HOME" | "TMPDIR" | "DEVELOPER_DIR" | "SDKROOT" | "TOOLCHAINS" => value.clone(),
            key if key.starts_with("ANDROID_") || key.starts_with("ADB_") => value.clone(),
            _ => continue,
        };
        config.insert(key.clone(), value);
    }
    let mut session = SESSION.lock().unwrap();
    if session.config != config {
        session.invalidate();
        session.config = config;
    }
}

pub(super) fn admit(platform: Platform, target: &str) {
    let mut session = SESSION.lock().unwrap();
    let index = platform as usize;
    if session.targets[index]
        .as_deref()
        .is_some_and(|last| last != target)
    {
        session.invalidate();
    }
    session.targets[index] = Some(target.to_owned());
}

fn launch(
    ctx: &Context<'_>,
    owned: &mut Option<Startup>,
    udid: &str,
    bundle: Option<&Path>,
    source: Option<&Path>,
) -> Result<String> {
    let mut attempts = [
        bundle.map(|path| (path, true, "pre-built bundle")),
        source.map(|path| {
            (
                path,
                false,
                if bundle.is_some() {
                    "source build fallback"
                } else {
                    "source build"
                },
            )
        }),
    ]
    .into_iter()
    .flatten()
    .peekable();
    'launch: while let Some((path, prebuilt, label)) = attempts.next() {
        let mut command = ctx.command("xcodebuild")?;
        configure(&mut command, path, prebuilt, udid);
        ctx.check()?;
        let child = ctx.timed(crate::trace::Stage::ProcessLaunch, |_| {
            command
                .spawn()
                .map_err(|error| failure(format!("Unable to launch xcodebuild: {error}")))
        })?;
        let child = owned.insert(Startup {
            process: child,
            confirmed: false,
        });
        let polls = if prebuilt { 30 } else { 60 };
        for _ in 0..polls {
            ctx.sleep(Duration::from_secs(2)).map_err(uncertain)?;
            let healthy = ctx.healthy();
            ctx.check().map_err(uncertain)?;
            if let Some(status) = child
                .process
                .try_wait()
                .map_err(|error| super::OperationFailure::uncertain_mutation(error.to_string()))?
            {
                *owned = None;
                let Some(code) = status.code() else {
                    return Err(super::OperationFailure::uncertain_mutation(format!(
                        "xcodebuild ({label}) terminated by {status}"
                    )));
                };
                if attempts.peek().is_some() {
                    continue 'launch;
                }
                return Ok(format!(
                    "xcodebuild ({label}) exited with code {code} before the server started. Run manually to see errors:\n{}",
                    manual_command(&command)
                ));
            }
            if healthy {
                child.confirmed = true;
                return Ok(format!(
                    "iOS automation server started successfully ({label}). Server is listening on localhost:9009"
                ));
            }
        }
        return Ok(format!(
            "iOS automation server did not respond after {}s. xcodebuild may still be building. Check with 'ios_automation_server_status' or run xcodebuild manually to see output.",
            polls * 2
        ));
    }
    unreachable!("launch requires a bundle or source project")
}

fn configure(command: &mut Command, path: &Path, prebuilt: bool, udid: &str) {
    if prebuilt {
        command
            .args(["test-without-building", "-xctestrun"])
            .arg(path);
    } else {
        command
            .args(["test", "-project"])
            .arg(path)
            .args(["-scheme", "IOSAutomationServer"]);
    }
    command.arg("-destination")
        .arg(format!("platform=iOS Simulator,id={udid}"))
        .arg("-only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer");
}

fn manual_command(command: &Command) -> String {
    let mut text = String::from("xcodebuild");
    for arg in command.get_args() {
        let arg = arg.to_string_lossy();
        text.push(' ');
        if arg
            .chars()
            .any(|c| c.is_whitespace() || "()&|;*?<>$!`\"'\\".contains(c))
        {
            text.push('\'');
            text.push_str(&arg.replace('\'', "'\\''"));
            text.push('\'');
        } else {
            text.push_str(&arg);
        }
    }
    text
}

fn bundle(install: &Path) -> Option<PathBuf> {
    fs::read_dir(install.join("ios-automation-server"))
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .ends_with(b".xctestrun")
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .min()
}

fn project(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|path| valid_project(path))
}

fn valid_project(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(b".xcodeproj"))
        && path.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_operations::Platform;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    fn context<'a>(
        cwd: &'a Path,
        environment: &'a std::collections::BTreeMap<String, String>,
    ) -> Context<'a> {
        static CANCELLED: AtomicBool = AtomicBool::new(false);
        Context {
            platform: Platform::Ios,
            cwd,
            environment,
            target: Some("A"),
            deadline: Instant::now() + Duration::from_secs(10),
            cancelled: &CANCELLED,
            trace: None,
            fenced: false,
            warn: &|_| {},
            can_send: &|| true,
            mode: super::super::Mode::Daemon,
        }
    }

    fn pending_startup() -> Session {
        Session {
            child: Some(Startup {
                process: Command::new("/bin/sleep").arg("15").spawn().unwrap(),
                confirmed: false,
            }),
            ..Session::default()
        }
    }

    fn signal_child(session: &mut Session) {
        let process = &mut session.child.as_mut().unwrap().process;
        process.kill().unwrap();
        assert!(process.wait().unwrap().code().is_none());
    }

    #[test]
    fn late_signal_blocks_replacement_and_healthy_retry_even_after_invalidation() {
        for healthy in [false, true] {
            for invalidate in [false, true] {
                let mut session = pending_startup();
                signal_child(&mut session);
                if invalidate {
                    session.invalidate();
                }
                let error = session.prepare_start(healthy).unwrap_err();
                assert!(
                    error.state().requires_fence() && error.message.contains("do not replay"),
                    "{error:?}"
                );
                assert!(session.child.is_none());
            }
        }
    }

    #[test]
    fn explicit_stop_and_exits_after_confirmation_do_not_fence_restarts() {
        let mut session = pending_startup();
        session.prepare_start(true).unwrap();
        signal_child(&mut session);
        session.prepare_start(false).unwrap();
        assert!(session.child.is_none());

        let mut session = pending_startup();
        signal_child(&mut session);
        assert!(!session.stop().unwrap());
        session.prepare_start(false).unwrap();

        let mut session = pending_startup();
        assert!(session.stop().unwrap());
        session.prepare_start(false).unwrap();
    }

    #[test]
    fn late_normal_exit_allows_replacement() {
        let mut process = Command::new("/bin/sh")
            .args(["-c", "exit 65"])
            .spawn()
            .unwrap();
        assert_eq!(process.wait().unwrap().code(), Some(65));
        let mut session = Session {
            child: Some(Startup {
                process,
                confirmed: false,
            }),
            ..Session::default()
        };
        session.prepare_start(false).unwrap();
        assert!(session.child.is_none());
    }

    #[test]
    fn interrupted_startup_does_not_retry_xcodebuild() {
        for script in ["kill -TERM $$", "exec /bin/sleep 10"] {
            let cwd =
                std::env::temp_dir().join(format!("visiontest-xcode-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&cwd).unwrap();
            let executable = cwd.join("xcodebuild");
            fs::write(
                &executable,
                format!("#!/bin/sh\necho $1 >> attempts\n{script}\n"),
            )
            .unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let env = [("PATH".into(), cwd.display().to_string())].into();
            let mut ctx = context(&cwd, &env);
            let connected = || !script.contains("sleep") || !cwd.join("attempts").exists();
            ctx.can_send = &connected;
            let mut session = Session::default();
            let result = launch(
                &ctx,
                &mut session.child,
                "selected-udid",
                Some(Path::new("A.xctestrun")),
                Some(Path::new("A.xcodeproj")),
            );
            session.stop().unwrap();
            let attempts = fs::read_to_string(cwd.join("attempts")).unwrap();
            fs::remove_dir_all(cwd).unwrap();
            assert_eq!(attempts, "test-without-building\n");
            let error = result.unwrap_err();
            assert!(
                error.state().requires_fence() && error.message.contains("do not replay"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn early_bundle_exit_falls_back_once_and_reports_source_exit() {
        let cwd = std::env::temp_dir().join(format!("visiontest-xcode-{}", std::process::id()));
        fs::create_dir(&cwd).unwrap();
        let executable = cwd.join("xcodebuild");
        fs::write(&executable, "#!/bin/sh\necho \"$1\" >> attempts\nexit 65\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let env = [("PATH".into(), cwd.display().to_string())].into();
        let ctx = context(&cwd, &env);
        let mut session = Session::default();
        let result = launch(
            &ctx,
            &mut session.child,
            "selected-udid",
            Some(Path::new("A.xctestrun")),
            Some(Path::new("A.xcodeproj")),
        )
        .unwrap();
        assert!(result.starts_with("xcodebuild (source build fallback) exited with code 65 before the server started. Run manually to see errors:\nxcodebuild test -project A.xcodeproj"), "{result}");
        assert!(session.child.is_none());
        assert_eq!(
            fs::read_to_string(cwd.join("attempts")).unwrap(),
            "test-without-building\ntest\n"
        );
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn xcodebuild_pins_simulator_udid_and_quotes_diagnostics() {
        let mut command = Command::new("/usr/bin/xcodebuild");
        configure(
            &mut command,
            Path::new("/tmp/Joe's A B.xctestrun"),
            true,
            "selected-udid",
        );
        assert_eq!(
            manual_command(&command),
            "xcodebuild test-without-building -xctestrun '/tmp/Joe'\\''s A B.xctestrun' -destination 'platform=iOS Simulator,id=selected-udid' -only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer"
        );
        let mut command = Command::new("/usr/bin/xcodebuild");
        configure(
            &mut command,
            Path::new("/tmp/A.xcodeproj"),
            false,
            "selected-udid",
        );
        assert_eq!(
            manual_command(&command),
            "xcodebuild test -project /tmp/A.xcodeproj -scheme IOSAutomationServer -destination 'platform=iOS Simulator,id=selected-udid' -only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer"
        );
    }

    #[test]
    fn stop_and_target_change_reap_only_the_owned_child_once() {
        let env = Default::default();
        let mut ctx = context(Path::new("/"), &env);
        ctx.target = None;
        let spawn = || Command::new("/bin/sleep").arg("4").spawn().unwrap();
        let mut unrelated = spawn();
        let start = || {
            SESSION.lock().unwrap().child = Some(Startup {
                process: spawn(),
                confirmed: false,
            });
        };
        start();
        admit(Platform::Ios, "A");
        assert_eq!(
            execute(&ctx, &Operation::Stop).unwrap(),
            "iOS automation server stopped successfully."
        );
        assert_eq!(
            execute(&ctx, &Operation::Stop).unwrap(),
            "iOS automation server is not running."
        );
        start();
        admit(Platform::Ios, "B");
        assert!(SESSION.lock().unwrap().child.is_none());
        admit(Platform::Android, "C");
        start();
        admit(Platform::Android, "C");
        assert!(SESSION.lock().unwrap().child.is_some());
        admit(Platform::Android, "D");
        assert!(SESSION.lock().unwrap().child.is_none());
        let config = [
            ("PATH".into(), "/bin".into()),
            ("VISIONTEST_DIR".into(), " ./bundle ".into()),
        ]
        .into();
        check_config(Path::new("/first"), &config);
        start();
        check_config(
            Path::new("/second"),
            &[
                ("PATH".into(), "/bin".into()),
                ("VISIONTEST_DIR".into(), "/first/bundle".into()),
                ("LOG_LEVEL".into(), "trace".into()),
            ]
            .into(),
        );
        assert!(SESSION.lock().unwrap().child.is_some());
        check_config(Path::new("/second"), &config);
        assert!(SESSION.lock().unwrap().child.is_none());
        start();
        cleanup();
        assert!(SESSION.lock().unwrap().child.is_none());
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    #[test]
    fn discovery_uses_first_regular_bundle_and_first_valid_project() {
        let root = std::env::temp_dir().join(format!("visiontest-ios-{}", std::process::id()));
        let installed = root.join("ios-automation-server");
        fs::create_dir_all(installed.join("0.xctestrun")).unwrap();
        fs::write(root.join("outside.xctestrun"), []).unwrap();
        assert_eq!(bundle(&root), None);
        for name in ["Z.xctestrun", "A.xctestrun", "1.xctestrun.txt"] {
            fs::write(installed.join(name), []).unwrap();
        }
        assert_eq!(bundle(&root), Some(installed.join("A.xctestrun")));
        let explicit = root.join("Override.xcodeproj");
        let checkout = installed.join("IOSAutomationServer.xcodeproj");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(&explicit, []).unwrap();
        let candidates = || [root.clone(), explicit.clone(), checkout.clone()];
        assert_eq!(project(candidates()), Some(checkout.clone()));
        fs::remove_file(&explicit).unwrap();
        fs::create_dir(&explicit).unwrap();
        assert_eq!(project(candidates()), Some(explicit.clone()));
        fs::remove_dir_all(root).unwrap();
    }
}
