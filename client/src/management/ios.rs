use super::{Context, Operation, Result, failure, uncertain};
use crate::host_process::normalize;
use crate::read_operations::Platform;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Session {
    child: Option<Child>,
    config: BTreeMap<String, String>,
    targets: [Option<String>; 2],
}

impl Session {
    fn invalidate(&mut self) {
        let _ = stop(&mut self.child);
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
            if stop(&mut session.child).map_err(|error| failure(error.to_string()))? {
                "iOS automation server stopped successfully."
            } else {
                "iOS automation server is not running."
            }
            .into(),
        );
    }
    let running = ctx.healthy();
    ctx.check()?;
    match (op, running) {
        (Operation::Status, true) => {
            Ok("iOS automation server is running and accessible at localhost:9009".into())
        }
        (Operation::Status, false) => Ok(
            "iOS automation server is not running. Use 'ios_start_automation_server' to start it."
                .into(),
        ),
        (Operation::Start, true) => {
            Ok("iOS automation server is already running on localhost:9009".into())
        }
        (Operation::Start, false) => start(ctx),
        _ => unreachable!("only iOS lifecycle operations reach this module"),
    }
}

pub(super) fn cleanup() {
    SESSION.lock().unwrap().invalidate();
}

fn start(ctx: &Context<'_>) -> Result<String> {
    const PROJECT: &str = "ios-automation-server/IOSAutomationServer.xcodeproj";
    let mut session = SESSION.lock().unwrap();
    ctx.check()?;
    stop(&mut session.child).map_err(|error| failure(error.to_string()))?;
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
        return Ok("Neither pre-built iOS test bundle nor Xcode source project found. To fix: re-run install.sh on macOS to download the pre-built bundle, or clone the VisionTest repository and set VISION_TEST_IOS_PROJECT_PATH to build from source.".into());
    }
    let name = super::devices::booted_name(ctx)?;
    launch(
        ctx,
        &mut session.child,
        &name,
        bundle.as_deref(),
        source.as_deref(),
    )
}

fn stop(owned: &mut Option<Child>) -> std::io::Result<bool> {
    let Some(child) = owned else {
        return Ok(false);
    };
    let running = child.try_wait()?.is_none();
    if running {
        child.kill()?;
        child.wait()?;
    }
    *owned = None;
    Ok(running)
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
    owned: &mut Option<Child>,
    name: &str,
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
        configure(&mut command, path, prebuilt, name);
        ctx.check()?;
        let child = command
            .spawn()
            .map_err(|error| failure(format!("Unable to launch xcodebuild: {error}")))?;
        let child = owned.insert(child);
        let polls = if prebuilt { 30 } else { 60 };
        for _ in 0..polls {
            ctx.sleep(Duration::from_secs(2)).map_err(uncertain)?;
            if let Some(status) = child
                .try_wait()
                .map_err(|error| uncertain(failure(error.to_string())))?
            {
                *owned = None;
                let Some(code) = status.code() else {
                    return Err(uncertain(failure(format!(
                        "xcodebuild ({label}) terminated by {status}"
                    ))));
                };
                if attempts.peek().is_some() {
                    continue 'launch;
                }
                return Ok(format!(
                    "xcodebuild ({label}) exited with code {code} before the server started. Run manually to see errors:\n{}",
                    manual_command(&command)
                ));
            }
            let healthy = ctx.healthy();
            ctx.check().map_err(uncertain)?;
            if healthy {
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

fn configure(command: &mut Command, path: &Path, prebuilt: bool, name: &str) {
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
        .arg(format!("platform=iOS Simulator,name={name}"))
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
            fenced: false,
            warn: &|_| {},
            can_send: &|| true,
            mode: super::super::Mode::Daemon,
        }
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
            let mut owned = None;
            let result = launch(
                &ctx,
                &mut owned,
                "Phone",
                Some(Path::new("A.xctestrun")),
                Some(Path::new("A.xcodeproj")),
            );
            stop(&mut owned).unwrap();
            let attempts = fs::read_to_string(cwd.join("attempts")).unwrap();
            fs::remove_dir_all(cwd).unwrap();
            assert_eq!(attempts, "test-without-building\n");
            let error = result.unwrap_err();
            assert!(
                error.uncertain && error.message.contains("do not replay"),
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
        let mut owned = None;
        let result = launch(
            &ctx,
            &mut owned,
            "Phone",
            Some(Path::new("A.xctestrun")),
            Some(Path::new("A.xcodeproj")),
        )
        .unwrap();
        assert!(result.starts_with("xcodebuild (source build fallback) exited with code 65 before the server started. Run manually to see errors:\nxcodebuild test -project A.xcodeproj"), "{result}");
        assert!(owned.is_none());
        assert_eq!(
            fs::read_to_string(cwd.join("attempts")).unwrap(),
            "test-without-building\ntest\n"
        );
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn xcodebuild_uses_simulator_name_and_quotes_diagnostics() {
        let mut command = Command::new("/usr/bin/xcodebuild");
        configure(
            &mut command,
            Path::new("/tmp/A B.xctestrun"),
            true,
            "Joe's iPhone",
        );
        assert_eq!(
            manual_command(&command),
            "xcodebuild test-without-building -xctestrun '/tmp/A B.xctestrun' -destination 'platform=iOS Simulator,name=Joe'\\''s iPhone' -only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer"
        );
        let mut command = Command::new("/usr/bin/xcodebuild");
        configure(&mut command, Path::new("/tmp/A.xcodeproj"), false, "Phone");
        assert_eq!(
            manual_command(&command),
            "xcodebuild test -project /tmp/A.xcodeproj -scheme IOSAutomationServer -destination 'platform=iOS Simulator,name=Phone' -only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer"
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
            SESSION.lock().unwrap().child = Some(spawn());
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
