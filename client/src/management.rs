mod android;
pub(crate) mod devices;
mod ios;

use crate::host_http::HostHttp;
use crate::host_operations::{McpFailure, OperationFailure, OperationStop};
use crate::host_process::{InventoryStop, collect_output, resolve_executable};
use crate::read_operations::Platform;
use crate::target_admission::caller_adb;
use crate::trace::{Span, Stage};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, OperationFailure>;

/// Upper bound for listing simulators when `CoreSimulator` is slow to respond.
pub const IOS_INVENTORY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum Operation {
    Available,
    List,
    Info(String),
    Launch(String),
    Install,
    Start,
    Stop,
    Status,
}

impl Operation {
    pub fn requires_target(&self, platform: Platform) -> bool {
        !matches!(self, Self::Available | Self::Status)
            && !matches!((platform, self), (Platform::Ios, Self::Stop))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Daemon,
    Standalone,
    Mcp,
}

pub const MCP_FENCED: &str = "Platform fenced after an uncertain action. Inspect the UI and restart the native backend and MCP session before further actions.";

pub struct Context<'a> {
    pub trace: Option<&'a crate::trace::Span>,
    pub platform: Platform,
    pub cwd: &'a Path,
    pub environment: &'a BTreeMap<String, String>,
    pub target: Option<&'a str>,
    pub deadline: Instant,
    pub cancelled: &'a AtomicBool,
    pub warn: &'a dyn Fn(&str),
    pub fenced: bool,
    pub can_send: &'a dyn Fn() -> bool,
    pub mode: Mode,
}

fn failure(message: impl Into<String>) -> OperationFailure {
    OperationFailure {
        code: 1,
        message: message.into(),
        uncertain: false,
        received_reply: false,
        stop: None,
        http_status: None,
        mcp_failure: None,
    }
}

fn uncertain(mut error: OperationFailure) -> OperationFailure {
    error.uncertain = true;
    error
        .message
        .push_str("; action outcome is uncertain, do not replay");
    error
}

fn no_device(message: impl Into<String>) -> OperationFailure {
    OperationFailure {
        code: 4,
        ..failure(message)
    }
}

fn reported_error(ctx: &Context<'_>, message: String, prefix: &str, code: &str) -> Result<String> {
    if ctx.mode == Mode::Mcp {
        Ok(format!("{prefix}: {message} [Code: {code}]"))
    } else {
        Err(failure(message))
    }
}

pub fn cleanup() {
    ios::cleanup();
}
pub fn admit(platform: Platform, target: &str) {
    ios::admit(platform, target);
}
pub fn check_config(cwd: &Path, env: &BTreeMap<String, String>) {
    ios::check_config(cwd, env)
}

fn project_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .take(10)
        .find(|dir| {
            ["settings.gradle.kts", "settings.gradle"]
                .iter()
                .any(|name| dir.join(name).is_file())
        })
        .map(Path::to_owned)
}

fn code_root() -> Option<PathBuf> {
    project_root(std::env::current_exe().ok()?.parent()?)
}

pub fn trace_output(
    parent: Option<&Span>,
    stage: Stage,
    run: impl FnOnce() -> anyhow::Result<Output>,
) -> anyhow::Result<Output> {
    let span = parent.map(|parent| parent.child(stage));
    let result = run();
    if let Some(span) = span {
        match &result {
            Ok(output) if stage == Stage::Simctl && output.status.code().is_some() => {
                span.operation_outcome(output.status.success());
                span.finish(0);
            }
            Ok(output) => span.finish(u8::from(!output.status.success())),
            Err(error) => match error.downcast_ref::<InventoryStop>() {
                Some(InventoryStop::Cancelled) => span.cancelled(),
                Some(InventoryStop::Timeout) => span.timeout(),
                None => span.finish(1),
            },
        }
    }
    result
}

impl Context<'_> {
    fn operation_outcome(&self, success: bool) {
        if let Some(span) = self.trace {
            span.operation_outcome(success);
        }
    }

    pub fn execute(&self, op: &Operation, json: bool) -> Result<String> {
        self.check()?;
        let result = match op {
            Operation::Available | Operation::List | Operation::Info(_) | Operation::Launch(_) => {
                devices::execute(self, op, json)
            }
            _ => match self.platform {
                Platform::Android => android::execute(self, op),
                Platform::Ios => ios::execute(self, op),
            },
        };
        match (self.platform, result) {
            (Platform::Android, Err(error))
                if self.mode == Mode::Mcp
                    && error.stop.is_none()
                    && matches!(error.mcp_failure, Some(McpFailure::AdbInit)) =>
            {
                Ok(McpFailure::AdbInit.render(&error.message))
            }
            (Platform::Ios, Err(error)) if error.http_status.is_some() => reported_error(
                self,
                error.message,
                "iOS simulator error",
                "ERR_IOS_SIMULATOR",
            ),
            (_, result) => result,
        }
    }

    fn install_dir(&self) -> PathBuf {
        if let Some(dir) = self
            .environment
            .get("VISIONTEST_DIR")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return crate::host_process::normalize(&self.cwd.join(dir));
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            return parent.to_owned();
        }
        self.cwd
            .join(self.environment.get("HOME").map_or(".", String::as_str))
            .join(".local/share/visiontest")
    }

    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) || !(self.can_send)() {
            Err(OperationFailure {
                stop: Some(OperationStop::Cancelled),
                ..failure("Request cancelled")
            })
        } else if Instant::now() >= self.deadline {
            Err(OperationFailure {
                stop: Some(OperationStop::Timeout),
                ..failure("Operation deadline exceeded")
            })
        } else {
            Ok(())
        }
    }

    fn healthy(&self) -> bool {
        self.check().is_ok()
            && HostHttp::traced(self.platform, self.trace).is_ok_and(|http| {
                http.health(
                    self.deadline.min(Instant::now() + Duration::from_secs(5)),
                    self.cancelled,
                )
                .unwrap_or(false)
            })
    }

    fn sleep(&self, duration: Duration) -> Result<()> {
        let until = Instant::now() + duration;
        loop {
            self.check()?;
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return Ok(());
            };
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }

    fn command(&self, program: &str) -> Result<Command> {
        self.check()?;
        let path = resolve_executable(Path::new(program), self.cwd, self.environment)
            .map_err(|e| failure(e.to_string()))?;
        let mut cmd = Command::new(path);
        cmd.current_dir(self.cwd)
            .env_clear()
            .envs(self.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    fn android_device(&self) -> Result<String> {
        devices::android_serial(self)
    }

    fn adb_command(&self, args: &[&str]) -> Result<Command> {
        let path = caller_adb(self.cwd, self.environment);
        let mut cmd = self.command(path.to_str().ok_or_else(|| failure("Invalid adb path"))?)?;
        if self.mode == Mode::Daemon {
            cmd.args(["-H", "localhost", "-P", "5037"]);
        }
        cmd.args(args);
        Ok(cmd)
    }

    fn timed<T>(&self, stage: Stage, run: impl FnOnce(&Context<'_>) -> Result<T>) -> Result<T> {
        let span = self.trace.map(|trace| trace.child(stage));
        let result = run(&Context {
            trace: span.as_ref(),
            ..*self
        });
        if let Some(span) = span {
            let error = result.as_ref().err();
            match error.and_then(|e| e.stop) {
                Some(OperationStop::Cancelled) => span.cancelled(),
                Some(OperationStop::Timeout) => span.timeout(),
                None if self.cancelled.load(Ordering::Acquire) => span.cancelled(),
                None if error.is_some() && Instant::now() >= self.deadline => span.timeout(),
                None => span.finish(error.map_or(0, |e| e.code)),
            }
        }
        result
    }

    fn spawn_adb(&self, args: &[&str]) -> Result<Child> {
        let mut cmd = self.adb_command(args)?;
        self.check()?;
        self.timed(Stage::ProcessLaunch, |_| {
            cmd.spawn().map_err(|e| failure(e.to_string()))
        })
    }

    fn adb(&self, args: &[&str]) -> Result<String> {
        self.output(Stage::Adb, &mut self.adb_command(args)?, false, 5)
    }

    fn launch_adb(&self, args: &[&str]) -> Result<String> {
        let timeout = match args {
            ["-s", _, "install" | "forward", ..] => 60,
            _ => 5,
        };
        self.output(Stage::Adb, &mut self.adb_command(args)?, true, timeout)
    }

    fn simctl(&self, args: &[&str]) -> Result<String> {
        let timeout = match args {
            ["list", "devices", "available", "--json"] => IOS_INVENTORY_TIMEOUT.as_secs(),
            ["bootstatus", ..] => 120,
            _ => 5,
        };
        let mutation = matches!(args.first(), Some(&("boot" | "bootstatus" | "launch")));
        if mutation && self.fenced {
            return Err(failure(MCP_FENCED));
        }
        self.output(
            Stage::Simctl,
            self.command("xcrun")?.arg("simctl").args(args),
            mutation,
            timeout,
        )
    }

    fn output(
        &self,
        stage: Stage,
        cmd: &mut Command,
        mutation: bool,
        timeout: u64,
    ) -> Result<String> {
        self.check()?;
        let mut dispatched = false;
        let output = trace_output(self.trace, stage, || {
            let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
            dispatched = true;
            let deadline = self
                .deadline
                .min(Instant::now() + Duration::from_secs(timeout));
            collect_output(&mut child, deadline, self.cancelled)
        })
        .map_err(|e| {
            let error = OperationFailure {
                stop: OperationStop::from_inventory(&e),
                ..failure(e.to_string())
            };
            if mutation && dispatched {
                uncertain(error)
            } else {
                error
            }
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if output.status.success() {
            return Ok(stdout);
        }
        if output.status.code().is_none() {
            let error = failure(format!("Command terminated by {}", output.status));
            return Err(if mutation { uncertain(error) } else { error });
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(OperationFailure {
            http_status: output
                .status
                .code()
                .and_then(|code| u16::try_from(code).ok()),
            ..failure(if stderr.trim().is_empty() {
                stdout
            } else {
                stderr.trim().to_owned()
            })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Available,
    List,
    Info,
    Launch,
    Install,
    Start,
    Stop,
    Status,
}

impl Kind {
    pub fn from_command(command: &str) -> Option<Self> {
        Some(match command {
            "available_device" => Self::Available,
            "list_apps" => Self::List,
            "info_app" => Self::Info,
            "launch_app" => Self::Launch,
            "install_automation_server" => Self::Install,
            "start_automation_server" => Self::Start,
            "stop_automation_server" => Self::Stop,
            "automation_server_status" => Self::Status,
            _ => return None,
        })
    }

    pub fn accepts_json(self) -> bool {
        matches!(self, Self::Available | Self::List | Self::Info)
    }
    pub fn id_key(self, platform: Platform) -> Option<&'static str> {
        matches!(self, Self::Info | Self::Launch).then_some(match platform {
            Platform::Android => "packageName",
            Platform::Ios => "bundleId",
        })
    }

    pub fn prepare(
        self,
        platform: Platform,
        id: Option<&str>,
    ) -> std::result::Result<Operation, String> {
        Ok(match self {
            Self::Info | Self::Launch => {
                let id = id.ok_or("missing argument id")?;
                validate_id(platform, id)?;
                if self == Self::Info {
                    Operation::Info(id.into())
                } else {
                    Operation::Launch(id.into())
                }
            }
            Self::Available => Operation::Available,
            Self::List => Operation::List,
            Self::Install => Operation::Install,
            Self::Start => Operation::Start,
            Self::Stop => Operation::Stop,
            Self::Status => Operation::Status,
        })
    }

    pub fn help(self, command: &str) -> String {
        let description = match self {
            Self::Available => "Describe the first available device",
            Self::List => "List installed apps",
            Self::Info => "Get app information",
            Self::Launch => "Launch an app by package/bundle ID",
            Self::Install => "Install automation server APKs (Android only)",
            Self::Start => "Start the automation server",
            Self::Stop => "Stop the automation server",
            Self::Status => "Check automation server status",
        };
        let (position, arguments) = match self {
            Self::Info => (
                " <id>",
                "\nArguments:\n  <id>  Package name (Android) / bundle ID (iOS)\n",
            ),
            Self::Launch => (
                " <id>",
                "\nArguments:\n  <id>  Package name (Android) or bundle ID (iOS)\n",
            ),
            _ => ("", ""),
        };
        let target = if self == Self::Install {
            "Target platform (android only)"
        } else {
            "Target platform: android or ios"
        };
        let json = if self.accepts_json() {
            "  --json                        Print a structured JSON object\n"
        } else {
            ""
        };
        format!(
            "Usage: visiontest {command} [<options>]{position}\n\n  {description}\n\nOptions:\n  -p, --platform=(android|ios)  {target}\n{json}  -h, --help                    Show this message and exit\n{arguments}"
        )
    }
}

fn validate_id(platform: Platform, id: &str) -> std::result::Result<(), String> {
    let ios = matches!(platform, Platform::Ios);
    if id.contains('.')
        && id.split('.').enumerate().all(|(index, part)| {
            let mut bytes = part.bytes();
            (ios || index == 0 || part.len() >= 2)
                && bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || ios && b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || ios && b == b'-')
        })
    {
        Ok(())
    } else if ios {
        Err(format!("Invalid bundle ID format: {id}"))
    } else {
        Err(format!("Invalid package name: {id}"))
    }
}
