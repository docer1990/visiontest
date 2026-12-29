mod host_daemon;
mod host_dispatch;
mod host_flow;
mod host_init;
mod host_mcp;
mod protocol;
mod runtime;

use anyhow::{Context, Result, ensure};
use protocol::{Connection, valid_build};
use runtime::Runtime;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;
use std::{env, fs};
use visiontest::host_operations::OperationStop;
use visiontest::read_operations::Platform;
use visiontest::trace::{DIAGNOSTIC, Session, Span};

const BUILD: &str = include_str!(concat!(env!("OUT_DIR"), "/daemon-build.sha256"));
const VERSION: &str = include_str!(concat!(env!("OUT_DIR"), "/version"));
const HELP: &str = include_str!(concat!(env!("OUT_DIR"), "/help"));
const LIFECYCLE_USAGE: &str = "Usage: visiontest daemon {start|status|stop} [--json]";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "Daemon communication failed: {error:#}"
            );
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    Kotlin,
    Lifecycle(&'a [String]),
    Execute,
    StartServer,
}

fn route(arguments: &[String]) -> Route<'_> {
    if arguments.is_empty() || matches!(arguments[0].as_str(), "serve" | "--internal-daemon-host") {
        return Route::Kotlin;
    }
    let mut kotlin_lifecycle = false;
    let mut root_local = false;
    let mut cursor = arguments.iter().enumerate();
    while let Some((index, argument)) = cursor.next() {
        match argument.as_str() {
            "--" => break,
            "--standalone" | "--help" | "-h" | "--version" => root_local = true,
            "--trace-performance" => {
                kotlin_lifecycle = true;
                cursor.next();
            }
            option if option.starts_with("--trace-performance=") => kotlin_lifecycle = true,
            option if option.starts_with('-') => kotlin_lifecycle = true,
            "init" => return Route::Kotlin,
            "daemon" if root_local || kotlin_lifecycle => return Route::Kotlin,
            "daemon" => return Route::Lifecycle(&arguments[index + 1..]),
            file if file.starts_with('@') && !file.starts_with("@@") => return Route::Kotlin,
            "start_automation_server" if !root_local => return Route::StartServer,
            _ => break,
        }
    }
    if root_local {
        Route::Kotlin
    } else {
        Route::Execute
    }
}

fn run() -> Result<u8> {
    let entry = Instant::now();
    let arguments = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("Command arguments must be UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    if env::var_os("VISIONTEST_EXPERIMENTAL_RUST_HOST").is_some_and(|value| value == "1") {
        return run_rust_host(arguments, entry);
    }
    let version = VERSION.trim();
    let build = BUILD.trim();
    ensure!(
        valid_build(build) && !version.is_empty(),
        "Unbound client; build it with client/build-client.sh"
    );
    match arguments.as_slice() {
        [arg] if matches!(arg.as_str(), "--help" | "-h") => {
            print!("{HELP}");
            return Ok(0);
        }
        [arg] if arg == "--version" => {
            println!("visiontest version {version}");
            return Ok(0);
        }
        _ => (),
    }

    let route = route(&arguments);
    if let Route::Lifecycle(action) = &route {
        match &action.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            [] | ["-h"] | ["--help"] => {
                println!("{LIFECYCLE_USAGE}");
                return Ok(0);
            }
            ["start" | "status" | "stop"] | ["start" | "status" | "stop", "--json"] => (),
            _ => {
                eprintln!("{LIFECYCLE_USAGE}");
                return Ok(2);
            }
        }
    }
    let jar = jar_path()?;
    verify_jar(&jar, build)?;
    if arguments == ["--internal-check-install"] {
        return Ok(0);
    }
    if route == Route::Kotlin {
        return Err(java(&jar).args(&arguments).exec())
            .context("Cannot launch Java; set JAVA_HOME or add java to PATH");
    }

    let interrupted = install_signal_handlers(true)?;
    let runtime = Runtime::new()?;
    let start = || {
        runtime.start(&interrupted, || {
            java(&jar)
                .arg("--internal-daemon-host")
                .env("VISIONTEST_DAEMON_DIR", runtime.directory())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("Cannot start daemon; set JAVA_HOME or add java to PATH")?;
            Ok(())
        })
    };
    let connect = |stream, execution| -> Result<_> {
        let connection = Connection::new(stream, &interrupted)?;
        connection.handshake(version, build, execution)?;
        Ok(connection)
    };

    match route {
        Route::Lifecycle(action) if action[0] == "start" => {
            connect(start()?, true)?;
            let pid = runtime.pid()?;
            if action.len() == 2 {
                println!("{}", json!({"running": true, "pid": pid}));
            } else {
                println!("Daemon running (PID {pid}).");
            }
            Ok(0)
        }
        Route::Lifecycle(action) => {
            let kind = action[0].as_str();
            let response = runtime
                .connect()?
                .map(|stream| connect(stream, false)?.control(kind))
                .transpose()?;
            print_lifecycle(action, response)?;
            Ok(0)
        }
        Route::Execute | Route::StartServer => {
            let show_progress = route == Route::StartServer
                && io::stderr().is_terminal()
                && env::var_os("TERM").is_none_or(|term| term != "dumb");
            let request = execution_request(arguments)?;
            connect(start()?, true)?.execute(request, show_progress)
        }
        Route::Kotlin => unreachable!(),
    }
}

fn print_lifecycle(action: &[String], response: Option<Value>) -> Result<()> {
    match action[0].as_str() {
        "stop" => {
            let accepted = response
                .map(|value| {
                    value["accepted"]
                        .as_bool()
                        .context("Invalid daemon stop response")
                })
                .transpose()?
                .unwrap_or(false);
            if action.len() == 2 {
                writeln!(io::stdout().lock(), "{}", json!({"accepted": accepted}))?;
            } else if accepted {
                writeln!(io::stdout().lock(), "Daemon stopping.")?;
            } else {
                writeln!(io::stdout().lock(), "Daemon stopped.")?;
            }
        }
        _ => {
            let status = match response {
                Some(mut value) if value["details"].is_object() => value["details"].take(),
                Some(_) => anyhow::bail!("Invalid daemon status response"),
                None => json!({"running": false}),
            };
            if action.len() == 2 {
                writeln!(io::stdout().lock(), "{status}")?;
            } else if status.get("pid").is_some() {
                writeln!(
                    io::stdout().lock(),
                    "Daemon running (PID {}, compatible={}).",
                    status["pid"],
                    status["compatible"]
                )?;
                if status["fenced"] == true {
                    writeln!(
                        io::stdout().lock(),
                        "Platform fenced. Restart the native backend and daemon before further actions."
                    )?;
                }
            } else {
                writeln!(io::stdout().lock(), "Daemon stopped.")?;
            }
        }
    }
    Ok(())
}

fn jar_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("VISIONTEST_JAR") {
        return Ok(PathBuf::from(path));
    }
    let binary = env::current_exe()?.canonicalize()?;
    Ok(binary.with_file_name("visiontest.jar"))
}

fn verify_jar(path: &Path, build: &str) -> Result<()> {
    let verify = || -> Result<()> {
        let mut zip = zip::ZipArchive::new(fs::File::open(path)?)?;
        let mut value = String::new();
        zip.by_name("daemon-build.sha256")?
            .take(256)
            .read_to_string(&mut value)?;
        ensure!(
            value.trim() == build,
            "JAR build differs from the client build"
        );
        Ok(())
    };
    verify().with_context(|| {
        format!(
            "Cannot use {}; reinstall the matching visiontest executable and JAR",
            path.display()
        )
    })
}

fn java(jar: &Path) -> Command {
    let executable = env::var_os("JAVA_HOME")
        .filter(|path| !path.is_empty())
        .map_or_else(
            || PathBuf::from("java"),
            |path| PathBuf::from(path).join("bin/java"),
        );
    let mut command = Command::new(executable);
    command.arg("-jar").arg(jar);
    command
}

fn caller_environment() -> BTreeMap<String, String> {
    env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn execution_request(arguments: Vec<String>) -> Result<Value> {
    let environment = caller_environment();
    let (mut width, mut height) = (0, 0);
    let interactive = io::stdout().is_terminal();
    if interactive && io::stdin().is_terminal() {
        // SAFETY: ioctl fills the winsize at the supplied writable address.
        let mut dimensions: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut dimensions) } == 0 {
            width = dimensions.ws_col;
            height = dimensions.ws_row;
        }
    }
    let dimension = |measured, name, default| {
        if (1..=10_000).contains(&measured) {
            return measured;
        }
        environment
            .get(name)
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|value| (1..=10_000).contains(value))
            .unwrap_or(default)
    };

    let mut logging = BTreeMap::new();
    let mut routing = BTreeMap::new();
    for name in ["JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS", "_JAVA_OPTIONS"] {
        if let Some(options) = environment.get(name) {
            ensure!(
                !options.chars().any(|character| {
                    matches!(character, '#' | '\\')
                        || (character.is_control() && !matches!(character, '\t' | '\n'))
                        || (character.is_whitespace() && !character.is_ascii())
                }),
                "Ambiguous {name} syntax requires --standalone",
            );
            for option in shlex::split(options).with_context(|| format!("Invalid {name}"))? {
                ensure!(
                    ![
                        "@",
                        "-XX:VMOptionsFile=",
                        "-XX:Flags=",
                        "-javaagent:",
                        "-agentlib:",
                        "-agentpath:",
                        "-Xrun",
                    ]
                    .iter()
                    .any(|prefix| option.starts_with(prefix)),
                    "Option files and Java agents in {name} require --standalone",
                );
                if let Some(property) = option.strip_prefix("-D") {
                    let (key, value) = property.split_once('=').unwrap_or((property, ""));
                    if key.starts_with("org.slf4j.simpleLogger.") {
                        logging.insert(key.to_owned(), value.to_owned());
                    }
                    if key == "ANDROID_ADB_SERVER_PORT" {
                        routing.insert(key.to_owned(), value.to_owned());
                    }
                }
            }
        }
    }
    let cwd = env::current_dir()?;
    Ok(json!({
        "arguments": arguments, "cwd": cwd.to_str().context("Caller directory must be UTF-8")?,
        "loggingProperties": logging, "routingProperties": routing,
        "terminal": {
            "width": dimension(width, "COLUMNS", 79),
            "height": dimension(height, "LINES", 24),
            "interactive": interactive
        },
        "environment": environment
    }))
}

fn write_standalone_output(output: &str, confirmed_action: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(output.as_bytes()).and_then(|()| stdout.flush()).context(
        if confirmed_action {
            "Action reply received but stdout failed. Please do not replay the action to recover the output"
        } else {
            "Cannot write standalone output"
        }
    )
}

fn standalone_output_code(output: &str, confirmed_action: bool) -> u8 {
    match write_standalone_output(output, confirmed_action) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "{error:#}");
            1
        }
    }
}

fn trace_operation(command: &str) -> &'static str {
    match command {
        "--help" | "-h" => "help",
        "--version" => "version",
        "daemon" | "serve" => "other",
        _ => include_str!("root_help.txt")
            .lines()
            .filter_map(|line| line.strip_prefix("  ")?.split_ascii_whitespace().next())
            .find(|name| !name.starts_with('-') && *name == command)
            .unwrap_or("other"),
    }
}

struct CliTrace<'a> {
    path: Option<String>,
    entry: Instant,
    version: &'a str,
    operation: &'static str,
    platform: Option<Platform>,
    span: Option<Span>,
    stop: Option<OperationStop>,
    failed: bool,
}
impl CliTrace<'_> {
    fn start(&mut self, code: u8) {
        let Some(path) = self.path.take() else {
            return;
        };
        match Session::open(Path::new(&path), "cli", self.version, self.entry) {
            Ok(session) => {
                self.span = session.invocation(self.operation, self.platform);
                if let Some(span) = &self.span {
                    span.prepared(code);
                }
            }
            Err(_) => self.failed = true,
        }
    }

    fn forward(&mut self, request: &mut Value) {
        if let Some(path) = self.path.take() {
            request["tracePath"] = Value::from(path);
            request["traceClientPrepareNs"] = json!(self.entry.elapsed().as_nanos());
            request["tracePlatform"] = json!(self.platform.map(|p| match p {
                Platform::Android => "android",
                Platform::Ios => "ios",
            }));
        }
    }

    fn finish(mut self, code: u8) {
        self.start(code);
        if let Some(span) = self.span {
            host_dispatch::finish_span(&span, code, self.stop);
            self.failed = !span.close_session();
        }
        if self.failed {
            let _ = writeln!(io::stderr().lock(), "{DIAGNOSTIC}");
        }
    }
}

fn run_rust_host(mut arguments: Vec<String>, entry: Instant) -> Result<u8> {
    let version = if VERSION.trim().is_empty() {
        env!("CARGO_PKG_VERSION")
    } else {
        VERSION.trim()
    };
    if arguments.is_empty() || arguments[0] == "serve" {
        host_mcp::serve(version, install_signal_handlers(true)?.as_ref(), entry)?;
        return Ok(0);
    }
    let mut path = None;
    let mut index = 0;
    while let Some(arg) = arguments.get(index) {
        if arg == "--standalone" {
            index += 1;
            continue;
        }
        let value = if arg == "--trace-performance" {
            arguments.remove(index);
            (index < arguments.len()).then(|| arguments.remove(index))
        } else if let Some(path) = arg.strip_prefix("--trace-performance=") {
            let path = path.to_owned();
            arguments.remove(index);
            Some(path)
        } else {
            break;
        };
        let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
            let _ = writeln!(
                io::stderr().lock(),
                "--trace-performance must specify a nonblank local path"
            );
            return Ok(2);
        };
        path = Some(value);
    }
    let command = arguments.get(index).map_or("", String::as_str);
    let mut trace = CliTrace {
        path,
        version,
        entry,
        operation: trace_operation(command),
        platform: None,
        span: None,
        stop: None,
        failed: false,
    };
    let result = run_host_command(arguments, version, &mut trace);
    trace.finish(result.as_ref().copied().unwrap_or(1));
    result
}

fn run_host_command(arguments: Vec<String>, version: &str, trace: &mut CliTrace<'_>) -> Result<u8> {
    use sha2::{Digest, Sha256};
    if arguments.first().is_some_and(|command| command == "init") {
        return host_init::run(&arguments, &env::current_dir()?, version, |code| {
            trace.start(code)
        });
    }
    if host_flow::help_requested(&arguments) {
        return Ok(standalone_output_code(
            &format!("{}\n", host_flow::HELP),
            false,
        ));
    }
    let internal_daemon = arguments == ["--internal-rust-daemon-host"];
    if matches!(arguments.as_slice(), [mode, command, ..] if mode == "--standalone" && command == "flow")
    {
        // Recording cleanup can outlive the blocked-output watchdog.
        let interrupted = install_signal_handlers(false)?;
        return host_flow::run_standalone(&arguments, &interrupted, trace);
    }
    let interrupted = install_signal_handlers(!internal_daemon)?;

    match arguments.as_slice() {
        [arg] if arg == "--version" => {
            writeln!(io::stdout().lock(), "visiontest version {version}")?;
            return Ok(0);
        }
        [arg] if matches!(arg.as_str(), "--help" | "-h") => {
            io::stdout()
                .lock()
                .write_all(include_bytes!("root_help.txt"))?;
            return Ok(0);
        }
        _ => (),
    }

    if let Some((mode, commands)) = arguments.split_first()
        && mode == "--standalone"
    {
        if let Some(help) = visiontest::host_cli::command_help(commands) {
            return Ok(standalone_output_code(&help, false));
        }
        let command = match visiontest::host_cli::parse_command(commands) {
            Ok(command) => command,
            Err(error) => {
                let _ = writeln!(io::stderr().lock(), "{}", error.message);
                return Ok(error.code);
            }
        };
        let cwd = env::current_dir()?;
        trace.platform = Some(command.platform());
        trace.start(0);
        let action = command.is_action();
        return Ok(
            match host_dispatch::run_operation(
                command,
                &cwd,
                &interrupted,
                || true,
                &caller_environment(),
                host_dispatch::CliMode::Standalone,
                trace.span.as_ref(),
            ) {
                Ok(mut output) => {
                    output.push('\n');
                    standalone_output_code(&output, action)
                }
                Err(error) => {
                    let _ = writeln!(io::stderr().lock(), "{}", error.message);
                    trace.stop = error.stop;
                    error.code
                }
            },
        );
    }

    // Local help and argument errors must not depend on the daemon directory
    // or on being able to reopen the executable for the build handshake.
    let route = route(&arguments);
    let stdin_flow = if let Route::Lifecycle(action) = &route {
        let words = action.iter().map(String::as_str).collect::<Vec<_>>();
        match words.as_slice() {
            [] | ["-h"] | ["--help"] => {
                writeln!(io::stdout().lock(), "{LIFECYCLE_USAGE}")?;
                return Ok(0);
            }
            ["start" | "status" | "stop"] | ["start" | "status" | "stop", "--json"] => {
                trace.start(0);
                false
            }
            _ => {
                let _ = writeln!(io::stderr().lock(), "{LIFECYCLE_USAGE}");
                return Ok(2);
            }
        }
    } else if internal_daemon {
        false
    } else if arguments.first().is_some_and(|arg| arg == "flow") {
        match host_flow::parse(&arguments) {
            Ok(flow) => {
                trace.platform = Some(flow.platform);
                flow.requires_stdin()
            }
            Err(error) => {
                let _ = writeln!(io::stderr().lock(), "{error:#}");
                return Ok(host_flow::preflight_code(&error));
            }
        }
    } else {
        if let Some(help) = visiontest::host_cli::command_help(&arguments) {
            write!(io::stdout().lock(), "{help}")?;
            return Ok(0);
        }
        match visiontest::host_cli::parse_command(&arguments) {
            Ok(command) => trace.platform = Some(command.platform()),
            Err(error) => {
                let _ = writeln!(io::stderr().lock(), "{}", error.message);
                return Ok(error.code);
            }
        }
        false
    };

    let executable = env::current_exe()?;
    let mut digest = Sha256::new();
    digest.update(b"visiontest experimental Rust daemon\0");
    io::copy(&mut fs::File::open(&executable)?, &mut digest)?;
    let build = format!("{:x}", digest.finalize());
    let runtime = Runtime::new()?;
    if internal_daemon {
        host_daemon::serve(
            &runtime,
            version,
            &build,
            &interrupted,
            host_dispatch::execute,
        )?;
        return Ok(0);
    }
    let connect = |stream, execution| -> Result<_> {
        let connection = Connection::new(stream, &interrupted)?;
        connection.handshake(version, &build, execution)?;
        Ok(connection)
    };
    let start = || {
        runtime.start(&interrupted, || {
            let mut command = Command::new(&executable);
            // SAFETY: the child calls only async-signal-safe functions before exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command
                .arg("--internal-rust-daemon-host")
                .env("VISIONTEST_DAEMON_DIR", runtime.directory())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            Ok(())
        })
    };
    match route {
        Route::Lifecycle(action) if action[0] == "start" => {
            connect(start()?, true)?;
            let pid = runtime.pid()?;
            if action.len() == 2 {
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    json!({"running": true, "pid": pid})
                )?;
            } else {
                writeln!(io::stdout().lock(), "Daemon running (PID {pid}).")?;
            }
            Ok(0)
        }
        Route::Lifecycle(action) => {
            let response = runtime
                .connect()?
                .map(|stream| connect(stream, false)?.control(&action[0]))
                .transpose()?;
            print_lifecycle(action, response)?;
            Ok(0)
        }
        _ => {
            let show_progress = route == Route::StartServer
                && io::stderr().is_terminal()
                && env::var_os("TERM").is_none_or(|term| term != "dumb");
            let mut request = execution_request(arguments)?;
            let connection = connect(start()?, true)?;
            trace.forward(&mut request);
            if stdin_flow {
                connection.execute_stdin_flow(request)
            } else {
                connection.execute(request, show_progress)
            }
        }
    }
}

fn install_signal_handlers(bound_output_write: bool) -> Result<Arc<AtomicBool>> {
    let interrupted = Arc::new(AtomicBool::new(false));
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&interrupted))?;
    }
    if bound_output_write {
        bound_output_on_interrupt(&interrupted)?;
    }
    Ok(interrupted)
}

fn bound_output_on_interrupt(interrupted: &Arc<AtomicBool>) -> Result<()> {
    signal_hook::flag::register_conditional_shutdown(libc::SIGALRM, 1, Arc::clone(interrupted))?;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: alarm is async-signal-safe and bounds cancellation during a blocked write.
        unsafe {
            signal_hook::low_level::register(signal, || {
                libc::alarm(2);
            })?;
        }
    }
    if interrupted.load(std::sync::atomic::Ordering::Acquire) {
        // SAFETY: a signal may already have arrived during recording finalization.
        unsafe {
            libc::alarm(2);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_root_start_command_selects_startup_progress() {
        for args in [
            vec!["start_automation_server", "-p", "ios"],
            vec![
                "--trace-performance",
                "trace.jsonl",
                "start_automation_server",
                "-p",
                "ios",
            ],
        ] {
            let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            assert_eq!(route(&args), Route::StartServer);
        }
        let args = ["input_text", "start_automation_server"].map(String::from);
        assert_eq!(route(&args), Route::Execute);
    }

    #[test]
    fn command_arguments_never_select_a_launcher_route() {
        let cases = [
            (vec!["input_text", "--standalone"], Route::Execute),
            (vec!["flow", "--step", "daemon"], Route::Execute),
            (vec!["--", "daemon"], Route::Execute),
            (
                vec!["--trace-performance", "daemon", "flow"],
                Route::Execute,
            ),
            (vec!["--standalone", "flow"], Route::Kotlin),
            (vec!["@commands.txt"], Route::Kotlin),
            (vec!["@@commands.txt"], Route::Execute),
        ];
        for (args, expected) in cases {
            assert_eq!(
                route(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()),
                expected
            );
        }
    }
}
