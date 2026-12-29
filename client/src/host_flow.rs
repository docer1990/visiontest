mod observations;
mod video;
use crate::host_dispatch::{ExecutionOutput, finish_span};
use crate::protocol::{FRAME, read_stdin};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};
use visiontest::actions::action_response;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::{HostHttp, HttpError};
use visiontest::host_operations::{
    OperationStop, RpcSession, check_health, rpc_deadline, send_rpc_if,
};
use visiontest::inspection::{InspectionKind, InspectionOutput};
use visiontest::read_operations::{Platform, RpcOutcome};
use visiontest::trace::{Span, Stage};

const STEP_BUDGET: Duration = Duration::from_secs(35);
const FLOW_BUDGET: Duration = Duration::from_secs(120);
const FILE_READ_BUDGET: Duration = Duration::from_secs(5);

const MAX_STEPS: usize = 4096;
const MAX_STEP_TOKENS: usize = 64;
const DIAGNOSTIC_FRAGMENT_BYTES: usize = 256;
pub const HELP: &str = "Usage: visiontest [--standalone] flow -p <android|ios> (--step COMMAND ... | --file PATH | --stdin) [--json]
  -p, --platform PLATFORM
  --step-timeout MS  Per step (default 35000)
  --timeout MS       Whole flow including target discovery (default 120000)
  --observe KIND     Final observation (repeatable)
  --on-failure KIND  Failure evidence (repeatable)
  --evidence-timeout MS  Total evidence budget (default 5000)
  --record           Require a screen recording
  --bundle-id ID     iOS app for hierarchy and interactive-elements observations
  --compact [--type TYPE] [--region X,Y,W,H] [--include-bounds]
  Kinds: screenshot, hierarchy, interactive-elements.
  Steps: UI actions, wait_for_element, screenshot.
  Up to 4096 steps and 64 tokens per step. Use --file for regular files and --stdin for streams.";

pub fn help_requested(args: &[String]) -> bool {
    let args = if args.first().is_some_and(|s| s == "--standalone") {
        &args[1..]
    } else {
        args
    };
    let mut args = args.iter().map(String::as_str);
    if args.next() != Some("flow") {
        return false;
    }
    while let Some(arg) = args.next() {
        match arg {
            "-h" | "--help" => return true,
            "-p" | "--platform" | "--step" | "--file" | "--step-timeout" | "--timeout"
            | "--observe" | "--on-failure" | "--bundle-id" | "--region" | "--type"
            | "--evidence-timeout" => {
                args.next();
            }
            _ => {}
        }
    }
    false
}

pub fn preflight_code(error: &anyhow::Error) -> u8 {
    error
        .downcast_ref::<visiontest::host_cli::ParseFailure>()
        .map_or(2, |e| e.code)
}

struct Step {
    name: String,
    command: HostCommand,
}

enum Input {
    Inline(Vec<Step>),
    File(String),
    Stdin,
}

#[derive(Default)]
pub struct RunContext<'a> {
    pub environment: Option<&'a BTreeMap<String, String>>,
    pub trace: Option<&'a Span>,
}

pub struct Flow {
    pub platform: Platform,
    pub invalidate_session: Option<fn()>,
    json: bool,
    input: Input,
    step_budget: Duration,
    flow_budget: Duration,
    evidence_budget: Duration,
    record: bool,
    observations: Box<Observations>,
    cwd: PathBuf,
    artifacts: PathBuf,
}

struct Observations {
    finals: Vec<&'static str>,
    evidence: Vec<&'static str>,
    interactive: HostCommand,
    hierarchy: HostCommand,
}

struct Failure {
    code: u8,
    kind: &'static str,
    stop: Option<OperationStop>,
    message: String,
    uncertain: bool,
    result: Value,
}

impl Failure {
    fn new(code: u8, kind: &'static str, message: impl Into<String>) -> Self {
        let mut message = message.into();
        message.truncate(message.floor_char_boundary(4096));
        Self {
            code,
            kind,
            stop: None,
            message,
            uncertain: false,
            result: Value::Null,
        }
    }

    fn step_timeout() -> Self {
        Self::new(1, "TimeoutException", "Flow step deadline exceeded")
    }

    fn from_http(error: HttpError) -> Self {
        let kind = match error {
            HttpError::Deadline { .. } => "TimeoutException",
            HttpError::Cancelled { .. } => "InterruptedException",
            HttpError::Status { .. } => "CommandExecutionException",
            HttpError::Transport { .. } | HttpError::BodyTooLarge => "IOException",
        };
        let mut failure = Self::new(1, kind, error.to_string());
        failure.uncertain = error.possibly_dispatched();
        failure
    }

    fn error(&self) -> Value {
        json!({"type": self.kind, "message": self.message})
    }
}

impl Flow {
    pub fn recording_requested(&self) -> bool {
        self.record
    }

    pub fn mutates_device(&self) -> bool {
        let Input::Inline(steps) = &self.input else {
            unreachable!("flow inputs must be prepared")
        };
        steps.iter().any(|step| step.command.is_action())
    }

    pub fn requires_stdin(&self) -> bool {
        matches!(self.input, Input::Stdin)
    }

    pub fn prepare(
        &mut self,
        cwd: &Path,
        cancelled: &dyn Fn() -> bool,
        read: &mut dyn FnMut() -> Result<Vec<u8>>,
    ) -> Result<()> {
        self.cwd = cwd.to_owned();
        self.artifacts = cwd
            .join("flow-artifacts")
            .join(uuid::Uuid::new_v4().to_string());
        let bytes = match &self.input {
            Input::Inline(_) => return Ok(()),
            Input::File(file) => {
                let path = cwd.join(file);
                load_file(cancelled, FILE_READ_BUDGET, move || read_flow_file(&path))
                    .with_context(|| format!("Cannot read flow file: {file}"))?
            }
            Input::Stdin => read()?,
        };
        let text = std::str::from_utf8(&bytes).context("Flow input must be UTF-8")?;
        self.input = Input::Inline(prepare_steps(self.platform, [text])?);
        Ok(())
    }

    pub fn deadline(&self) -> Instant {
        Instant::now() + self.flow_budget
    }

    fn admission_deadline(&self, start: Instant, deadline: Instant) -> Instant {
        if self.record {
            deadline.min(start + Duration::from_secs(10))
        } else {
            deadline
        }
    }

    pub fn run(
        self,
        cancelled: &AtomicBool,
        deadline: Instant,
        admit: impl FnOnce(
            Instant,
        )
            -> Result<Option<String>, visiontest::host_operations::OperationFailure>,
        can_send: &dyn Fn() -> bool,
        on_uncertain: impl FnOnce(),
        context: RunContext,
    ) -> ExecutionOutput {
        let startup = self.admission_deadline(Instant::now(), deadline);
        let admission = if Instant::now() >= startup {
            Err(Failure::new(
                1,
                "TimeoutException",
                "Flow deadline exceeded before target discovery",
            ))
        } else {
            let result = admit(startup);
            if Instant::now() >= startup {
                Err(Failure::new(
                    1,
                    "TimeoutException",
                    "Flow deadline exceeded during target discovery",
                ))
            } else {
                result.map_err(|e| Failure {
                    stop: e.stop,
                    ..Failure::new(e.code, "AdmissionError", e.message)
                })
            }
        };
        let operation = context.trace.map(|t| t.child(Stage::Operation));
        let backend = admission.and_then(|target| {
            HostHttp::traced(self.platform, operation.as_ref())
                .map(|http| (http, target))
                .map_err(|e| Failure::new(1, "IOException", e.to_string()))
        });
        let (report, failure, received_reply) = if self.record {
            let environment;
            let env = if let Some(env) = context.environment {
                env
            } else {
                environment = crate::caller_environment();
                &environment
            };
            self.recorded(backend, cancelled, deadline, startup, can_send, env)
        } else {
            execute(
                &self,
                backend.map(|(http, _)| http),
                cancelled,
                deadline,
                can_send,
                None,
            )
        };
        let stop = failure.as_ref().and_then(|f| match f.kind {
            "TimeoutException" => Some(OperationStop::Timeout),
            "InterruptedException" => Some(OperationStop::Cancelled),
            _ => f.stop,
        });
        if let Some(span) = operation {
            if !failure.as_ref().is_some_and(|f| f.uncertain) {
                span.operation_outcome(failure.is_none());
            }
            finish_span(&span, failure.as_ref().map_or(0, |f| f.code), stop);
        }
        if failure.as_ref().is_some_and(|f| f.uncertain) {
            on_uncertain();
        }
        let stdout = if self.json {
            format!("{report}\n")
        } else {
            let mut output = Vec::new();
            write_text(&mut output, &report, failure.as_ref())
                .expect("writing to a vector succeeds");
            String::from_utf8(output).expect("flow report is UTF-8")
        };
        let streams = match failure {
            Some(failure) => {
                let mut diagnostic = failure.message;
                if let Some(message) = report["recording"]["error"]["message"].as_str()
                    && message != diagnostic
                {
                    diagnostic.push('\n');
                    diagnostic.push_str(message);
                }
                (failure.code, stdout, diagnostic)
            }
            None => (0, stdout, String::new()),
        };
        ExecutionOutput {
            stop,
            streams,
            received_reply,
        }
    }
}

fn load_file(
    cancelled: &dyn Fn() -> bool,
    timeout: Duration,
    read: impl FnOnce() -> Result<Vec<u8>> + Send + 'static,
) -> Result<Vec<u8>> {
    // A blocked filesystem syscall may outlive its request. Bound detached
    // readers and never join them on the daemon worker or during shutdown.
    static READERS: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            READERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
    ensure!(!cancelled(), "Flow file read cancelled");
    let active = READERS.fetch_add(1, Ordering::Relaxed);
    let slot = Slot;
    ensure!(
        active < 2,
        "Flow file readers busy. Use --stdin or retry later"
    );
    let deadline = Instant::now() + timeout;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("visiontest-flow-file".into())
        .spawn(move || {
            let result = read();
            drop(slot);
            let _ = sender.send(result);
        })?;
    loop {
        ensure!(!cancelled(), "Flow file read cancelled");
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "Timed out reading flow file");
        match receiver.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(bytes) => {
                ensure!(!cancelled(), "Flow file read cancelled");
                ensure!(Instant::now() < deadline, "Timed out reading flow file");
                return bytes;
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => bail!("Flow file reader stopped"),
        }
    }
}

fn read_flow_file(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        input.metadata()?.is_file(),
        "Expected a regular flow file; use --stdin for streams"
    );
    input.take((FRAME + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FRAME, "Flow file exceeds 8 MiB");
    Ok(bytes)
}

pub fn run_standalone(
    args: &[String],
    cancelled: &std::sync::Arc<AtomicBool>,
    trace: &mut crate::CliTrace,
) -> Result<u8> {
    let mut received_reply = false;
    let (code, stdout, stderr) = match parse(args) {
        Ok(mut flow) => match flow.prepare(
            &std::env::current_dir()?,
            &|| cancelled.load(Ordering::Acquire),
            &mut || read_standalone_input(cancelled),
        ) {
            Ok(()) => {
                trace.platform = Some(flow.platform);
                trace.start(0);
                let deadline = flow.deadline();
                let output = flow.run(
                    cancelled,
                    deadline,
                    |_| Ok(None),
                    &|| true,
                    || {},
                    RunContext {
                        environment: None,
                        trace: trace.span.as_ref(),
                    },
                );
                trace.stop = output.stop;
                received_reply = output.received_reply;
                output.streams
            }
            Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
        },
        Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
    };
    crate::bound_output_on_interrupt(cancelled)?;
    let written = crate::write_standalone_output(&stdout, received_reply);
    if !stderr.is_empty() {
        let _ = writeln!(io::stderr().lock(), "{stderr}");
    }
    if let Err(error) = written {
        let _ = writeln!(io::stderr().lock(), "{error:#}");
        return Ok(1);
    }
    Ok(code)
}

fn read_standalone_input(cancelled: &AtomicBool) -> Result<Vec<u8>> {
    let receiver = read_stdin()?;
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        ensure!(!cancelled.load(Ordering::Relaxed), "Flow input cancelled");
        ensure!(Instant::now() < deadline, "Timed out reading flow stdin");
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(bytes) => return bytes,
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => bail!("Cannot read flow stdin"),
        }
    }
}

pub fn parse(args: &[String]) -> Result<Flow> {
    let args = if args.first().is_some_and(|arg| arg == "--standalone") {
        &args[1..]
    } else {
        args
    };
    ensure!(
        args.first().is_some_and(|arg| arg == "flow"),
        "missing flow command"
    );
    let mut options = args[1..].iter().map(String::as_str);
    let mut platform = None;
    let mut json = false;
    let mut lines = Vec::new();
    let mut file = None;
    let mut stdin = false;
    let mut step_budget = STEP_BUDGET;
    let mut flow_budget = FLOW_BUDGET;
    let mut record = false;
    let mut evidence_budget = Duration::from_secs(5);
    let mut finals = Vec::new();
    let mut evidence = Vec::new();
    let mut inspection = json!({});
    while let Some(argument) = options.next() {
        let (option, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(option, value)| (option, Some(value)));
        match option {
            "-p" | "--platform" => {
                let value = inline
                    .or_else(|| options.next())
                    .with_context(|| format!("option {option} requires a value"))?;
                platform = Some(match value {
                    "android" => Platform::Android,
                    "ios" => Platform::Ios,
                    _ => bail!(
                        "invalid value for {option}: invalid choice: {value}. (choose from android, ios)"
                    ),
                });
            }
            "--json" if inline.is_none() => json = true,
            "--step" => {
                let value = inline
                    .or_else(|| options.next())
                    .context("option --step requires a value")?;
                lines.push(value);
            }
            "--stdin" if inline.is_none() => stdin = true,
            "--file" => {
                let value = inline
                    .or_else(|| options.next())
                    .context("option --file requires a value")?;
                file = Some(value);
            }
            "--record" if inline.is_none() => record = true,
            "--compact" if inline.is_none() => inspection["compact"] = json!(true),
            "--include-bounds" if inline.is_none() => inspection["includeBounds"] = json!(true),
            "--bundle-id" | "--type" | "--region" => {
                let key = if option == "--bundle-id" {
                    "bundleId"
                } else {
                    &option[2..]
                };
                inspection[key] = json!(
                    inline
                        .or_else(|| options.next())
                        .with_context(|| format!("option {option} requires a value"))?
                );
            }
            "--observe" | "--on-failure" => {
                let kind = match inline.or_else(|| options.next()) {
                    Some("screenshot") => "screenshot",
                    Some("hierarchy") => "hierarchy",
                    Some("interactive-elements") => "interactive-elements",
                    _ => bail!(
                        "Observation kinds must be screenshot, hierarchy, or interactive-elements"
                    ),
                };
                ensure!(
                    finals.len() + evidence.len() < MAX_STEPS,
                    "Too many flow observations"
                );
                if option == "--observe" {
                    finals.push(kind);
                } else {
                    evidence.push(kind);
                }
            }
            "--evidence-timeout" | "--step-timeout" | "--timeout" => {
                let max = if option == "--evidence-timeout" {
                    30000
                } else {
                    3600000
                };
                let value = inline
                    .or_else(|| options.next())
                    .with_context(|| format!("option {option} requires a value"))?;
                let millis = value
                    .parse::<u64>()
                    .ok()
                    .filter(|value| (1..=max).contains(value))
                    .with_context(|| format!("{option} must be between 1 and {max}"))?;
                let budget = if option == "--evidence-timeout" {
                    &mut evidence_budget
                } else if option == "--step-timeout" {
                    &mut step_budget
                } else {
                    &mut flow_budget
                };
                *budget = Duration::from_millis(millis);
            }
            flag if flag.starts_with('-') => bail!("no such option {flag}"),
            _ => bail!("unexpected argument {argument}"),
        }
    }
    let platform = platform.context("missing option --platform")?;
    ensure!(
        [!lines.is_empty(), file.is_some(), stdin]
            .into_iter()
            .filter(|source| *source)
            .count()
            == 1,
        "Specify exactly one flow input source: --step, --file, or --stdin"
    );
    let interactive = HostCommand::inspection(
        platform,
        InspectionKind::Interactive,
        Some(&inspection),
        InspectionOutput::Json,
    )
    .map_err(anyhow::Error::msg)?;
    ensure!(
        inspection["compact"] != true
            || finals.contains(&"interactive-elements")
            || evidence.contains(&"interactive-elements"),
        "Compact flow options require an interactive-elements observation or failure evidence request"
    );
    let hierarchy = HostCommand::Hierarchy {
        platform,
        bundle_id: inspection["bundleId"].as_str().map(str::to_owned),
    };
    let input = if let Some(file) = file {
        ensure!(!file.trim().is_empty(), "Flow file path must not be blank");
        Input::File(file.to_owned())
    } else if stdin {
        Input::Stdin
    } else {
        Input::Inline(prepare_steps(platform, lines)?)
    };
    Ok(Flow {
        platform,
        invalidate_session: None,
        json,
        input,
        step_budget,
        flow_budget,
        evidence_budget,
        record,
        observations: Box::new(Observations {
            finals,
            evidence,
            interactive,
            hierarchy,
        }),
        cwd: PathBuf::new(),
        artifacts: PathBuf::new(),
    })
}

fn prepare_steps<'a>(
    platform: Platform,
    lines: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Step>> {
    let steps = lines
        .into_iter()
        .flat_map(|line| line.split(['\r', '\n']))
        .map(str::trim_start)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .enumerate()
        .map(|(index, line)| {
            ensure!(index < MAX_STEPS, "Flow exceeds {MAX_STEPS} steps");
            parse_step(platform, line).with_context(|| {
                // A rejected line can span the entire input. Keep diagnostics bounded.
                let end = line.floor_char_boundary(DIAGNOSTIC_FRAGMENT_BYTES);
                let suffix = if end < line.len() { "…" } else { "" };
                format!("Invalid flow step {}: {}{suffix}", index + 1, &line[..end])
            })
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(!steps.is_empty(), "Flow must contain at least one step");
    Ok(steps)
}

fn parse_step(platform: Platform, line: &str) -> Result<Step> {
    let words = tokenize(line)?;
    let (name, args) = words.split_first().context("missing flow step command")?;
    let command =
        visiontest::host_cli::parse_flow_step(name, args, platform).map_err(|mut error| {
            // Keep the reason after a quoted argument and retain the typed exit code.
            if error.message.len() > 2 * DIAGNOSTIC_FRAGMENT_BYTES {
                let from = error.message.floor_char_boundary(DIAGNOSTIC_FRAGMENT_BYTES);
                let to = error
                    .message
                    .ceil_char_boundary(error.message.len() - DIAGNOSTIC_FRAGMENT_BYTES);
                error.message.replace_range(from..to, "…");
            }
            error
        })?;
    ensure!(
        command.is_action()
            || matches!(
                command,
                HostCommand::Screenshot { .. } | HostCommand::Inspection(_)
            ),
        "Unsupported experimental Rust flow step: {name}"
    );
    Ok(Step {
        name: name.clone(),
        command,
    })
}

fn tokenize(line: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = None::<String>;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if token.is_none() && !ch.is_whitespace() {
            ensure!(
                tokens.len() < MAX_STEP_TOKENS,
                "Flow step exceeds {MAX_STEP_TOKENS} tokens"
            );
        }
        match (quote, ch) {
            (state, '\\') if state != Some('\'') => {
                let escaped = chars.next().context("Dangling escape in flow step")?;
                token.get_or_insert_with(String::new).push(escaped);
            }
            (Some(current), ch) if current == ch => quote = None,
            (None, '\'' | '"') => {
                quote = Some(ch);
                token.get_or_insert_with(String::new);
            }
            (None, ch) if ch.is_whitespace() => tokens.extend(token.take()),
            _ => token.get_or_insert_with(String::new).push(ch),
        }
    }
    ensure!(quote.is_none(), "Unclosed quote in flow step");
    tokens.extend(token);
    Ok(tokens)
}

fn execute(
    flow: &Flow,
    backend: Result<HostHttp, Failure>,
    cancelled: &AtomicBool,
    deadline: Instant,
    can_send: &dyn Fn() -> bool,
    monitor: Option<&video::Monitor>,
) -> (Value, Option<Failure>, bool) {
    let Input::Inline(prepared) = &flow.input else {
        unreachable!("flow inputs must be prepared")
    };
    let (http, mut failure) = match backend {
        Ok(http) => (Some(http), None),
        Err(error) => (None, Some(error)),
    };
    // Reserve room for step metadata, skipped IDs and duplicated error diagnostics.
    let mut remaining = crate::protocol::OUTPUT * 3 / 4;
    let mut received_reply = false;
    let mut failed_step = None;
    let mut skipped = Vec::new();
    let mut steps = Vec::with_capacity(prepared.len());

    let active = monitor.map_or(cancelled, video::Monitor::cancelled);
    let allowed = || {
        !cancelled.load(Ordering::Acquire)
            && can_send()
            && monitor.and_then(video::Monitor::check).is_none()
    };
    for (index, step) in prepared.iter().enumerate() {
        if failure.is_none() {
            failure = monitor.and_then(video::Monitor::check);
        }
        let id = format!("step-{}", index + 1);
        let (status, certainty, result, error) = if failure.is_some() {
            skipped.push(id.clone());
            ("skipped", "not_executed", Value::Null, Value::Null)
        } else {
            match perform_step(
                flow,
                &step.command,
                http.as_ref().expect("admitted flow"),
                deadline.min(Instant::now() + flow.step_budget),
                active,
                &allowed,
            ) {
                Ok(result) => ("succeeded", "confirmed", result, Value::Null),
                Err(mut outcome) => {
                    outcome = video::interruption(outcome, monitor);
                    if outcome.uncertain {
                        outcome
                            .message
                            .push_str("; action outcome is uncertain, do not replay");
                    }
                    let (status, certainty) = if outcome.uncertain {
                        ("uncertain", "unknown")
                    } else {
                        ("failed", "confirmed")
                    };
                    let report = (status, certainty, outcome.result.take(), outcome.error());
                    failure = Some(outcome);
                    failed_step = Some(id.clone());
                    report
                }
            }
        };
        // The output-loss warning concerns actions, including confirmed failures.
        received_reply |= step.command.is_action() && !result.is_null();
        let result = bounded_result(result, &mut remaining);
        steps.push(json!({
            "id": id, "command": step.name, "status": status, "certainty": certainty,
            "result": result, "error": error
        }));
    }
    if failure.is_none() {
        failure = monitor.and_then(video::Monitor::check);
    }
    let mut collector = observations::Collector {
        flow,
        http: http.as_ref(),
        cancelled: active,
        can_send: &allowed,
        monitor,
        remaining: &mut remaining,
    };
    let observations = collector.collect(deadline, &mut failure, false);
    if failure.is_none() {
        failure = monitor.and_then(video::Monitor::check);
    }
    collector.cancelled = cancelled;
    collector.can_send = can_send;
    let evidence = collector.collect(Instant::now() + flow.evidence_budget, &mut failure, true);
    (
        json!({
            "schemaVersion": 1,
            "platform": match flow.platform { Platform::Android => "android", Platform::Ios => "ios" },
            "success": failure.is_none(),
            "exitCode": failure.as_ref().map_or(0, |failure| failure.code),
            "steps": steps,
            "failedStep": failed_step,
            "skippedSteps": skipped,
            "observations": observations,
            "evidence": evidence,
            "error": failure.as_ref().map(Failure::error)
        }),
        failure,
        received_reply,
    )
}

fn bounded_result(result: Value, remaining: &mut usize) -> Value {
    if result.is_null() {
        return result;
    }
    let size = result.to_string().len();
    if size > *remaining {
        json!({"omitted": "flow report size limit"})
    } else {
        *remaining -= size;
        result
    }
}

fn perform_step(
    flow: &Flow,
    command: &HostCommand,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: &dyn Fn() -> bool,
) -> Result<Value, Failure> {
    if !command.is_action() {
        return observations::read(flow, command, http, deadline, cancelled, can_send);
    }
    let readiness = check_health(command.platform(), http, deadline, cancelled);
    if cancelled.load(Ordering::Relaxed) {
        return Err(Failure::new(
            1,
            "InterruptedException",
            "Flow execution cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(Failure::step_timeout());
    }
    readiness.map_err(|error| Failure {
        stop: error.stop,
        ..Failure::new(
            3,
            "CliExit",
            "Automation server is not running. Run 'start_automation_server' first.",
        )
    })?;
    let raw = send_rpc_if(
        &RpcSession {
            http,
            invalidate: None,
        },
        &command.request(),
        rpc_deadline(command, deadline),
        cancelled,
        can_send,
        http.trace(),
    )
    .map_err(Failure::from_http)?;
    classify_response(&raw, deadline)
}

fn classify_response(raw: &[u8], deadline: Instant) -> Result<Value, Failure> {
    let malformed = |message: String| {
        let mut failure = Failure::new(1, "CommandExecutionException", message);
        failure.uncertain = true;
        failure
    };
    let outcome = match action_response(raw).map_err(|error| malformed(error.to_string()))? {
        RpcOutcome::Error(error) => {
            let message = error["message"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "RpcError", message);
            failure.result = json!({"error": error});
            Err(failure)
        }
        RpcOutcome::Result(result) if result["success"] == true => Ok(result),
        RpcOutcome::Result(result) => {
            let message = result["error"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "OperationFailure", message);
            failure.result = result;
            Err(failure)
        }
    };
    if Instant::now() >= deadline {
        let mut timeout = Failure::step_timeout();
        timeout.result = outcome.unwrap_or_else(|failure| failure.result);
        return Err(timeout);
    }
    outcome
}

fn write_text(mut output: impl Write, report: &Value, failure: Option<&Failure>) -> io::Result<()> {
    let steps = report["steps"].as_array().unwrap();
    let completed = steps
        .iter()
        .filter(|step| step["status"] == "succeeded")
        .count();
    let skipped = report["skippedSteps"].as_array().unwrap().len();
    let status = if failure.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    write!(
        output,
        "Flow {status}: {completed} completed, {skipped} skipped"
    )?;
    if let Some(failure) = failure {
        if let Some(id) = report["failedStep"].as_str() {
            write!(output, "; failed step {id}")?;
        }
        write!(output, ". {}", failure.message)?;
        if failure.uncertain {
            write!(
                output,
                ". The action effect is unknown. Inspect the UI before retrying."
            )?;
        }
    }
    for step in steps {
        if let Some(path) = step["result"]["path"].as_str() {
            write!(output, "\n{path}")?;
        }
    }
    for (field, label) in [("observations", "Final"), ("evidence", "Evidence")] {
        for record in report[field].as_array().into_iter().flatten() {
            write!(
                output,
                "\n{label} {}: {record}",
                record["kind"].as_str().unwrap()
            )?;
        }
    }
    if let Some(status) = report["recording"]["status"].as_str() {
        write!(output, "\nRecording {status}")?;
        if let Some(error) = report["recording"]["error"]["message"].as_str() {
            write!(output, ". {error}")?;
        }
        if let Some(path) = report["recording"]["path"].as_str() {
            write!(output, "\n{path}")?;
        }
    }
    writeln!(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn only_mutating_flows_require_an_unfenced_platform() {
        for (line, expected) in [
            ("screenshot", false),
            ("wait_for_element --text hello", false),
            ("screenshot\npress_home", true),
        ] {
            let flow = parse(&words(&["flow", "-p", "ios", "--step", line])).unwrap();
            assert_eq!(flow.mutates_device(), expected);
        }
    }

    #[test]
    fn preflight_reads_and_observations() {
        let base = ["flow", "-p", "ios", "--step", "press_home"];
        let valid = [
            "--step",
            "wait_for_element --gone --text Done --timeout 100",
            "--step",
            "screenshot --output 'my image.png'",
            "--record",
            "--observe",
            "hierarchy",
            "--on-failure=interactive-elements",
            "--compact",
            "--include-bounds",
            "--region=0,0,20,20",
            "--bundle-id",
            "org.demo",
            "--evidence-timeout=30000",
        ];
        parse(&words(&[&base[..], &valid].concat())).unwrap();
        for bad in [
            &["--step", "wait_for_element --gone"][..],
            &["--step", "screenshot --json"],
            &["--step", "get_ui_hierarchy"],
            &["--step", "wait_for_element --text abc -p ios"],
            &["--on-failure", "abc"],
            &["--observe", "hierarchy", "--compact"],
            &["--observe", "interactive-elements", "--type", "Button"],
            &["--evidence-timeout=30001"],
            &["--evidence-timeout=0"],
            &["--bundle-id", " "],
            &["--record=true"],
        ] {
            assert!(
                parse(&words(&[&base[..], bad].concat())).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn cancellation_cannot_silently_skip_required_observations() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "press_home",
            "--observe",
            "hierarchy",
        ]))
        .unwrap();
        let http = HostHttp::for_platform(Platform::Ios).unwrap();
        let mut failure = None;
        let cancelled = AtomicBool::new(true);
        let mut remaining = 1000;
        let mut collector = observations::Collector {
            flow: &flow,
            http: Some(&http),
            cancelled: &cancelled,
            can_send: &|| false,
            remaining: &mut remaining,
            monitor: None,
        };
        let records = collector.collect(flow.deadline(), &mut failure, false);
        assert_eq!(failure.unwrap().kind, "InterruptedException");
        assert_eq!(records[0]["status"], "failed");
    }

    #[test]
    fn large_observation_diagnostics_leave_space_for_the_report() {
        let failure = Failure::new(1, "RpcError", "界".repeat(8192));
        assert!(failure.message.len() <= 4096);
        assert!(failure.message.starts_with('界'));
    }

    #[test]
    fn recording_discovery_uses_the_startup_deadline() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "android",
            "--step",
            "press_home",
            "--record",
        ]))
        .unwrap();
        let start = Instant::now();
        let overall = start + Duration::from_secs(120);
        let limit = flow.admission_deadline(start, overall);
        assert_eq!(limit, start + Duration::from_secs(10));
        assert_eq!(
            flow.admission_deadline(start, start + Duration::from_secs(1)),
            start + Duration::from_secs(1)
        );
    }

    #[test]
    fn recorder_startup_preserves_cancellation_after_admission() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "press_home",
            "--record",
            "--json",
        ]))
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let deadline = flow.deadline();
        let output = flow.run(
            &cancelled,
            deadline,
            |_| {
                cancelled.store(true, Ordering::Release);
                Ok(Some("admitted".into()))
            },
            &|| false,
            || unreachable!(),
            RunContext::default(),
        );
        let (code, stdout, stderr) = output.streams;
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(code, 1);
        assert_eq!(stderr, "Recording cancelled");
        assert_eq!(report["recording"]["phase"], "start");
        assert_eq!(report["error"]["type"], "RecordingException");
        assert_eq!(report["steps"][0]["status"], "skipped");
        assert_eq!(output.stop, Some(OperationStop::Cancelled));
    }

    #[test]
    fn failed_recording_admission_skips_all_requested_reads() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "android",
            "--step",
            "screenshot",
            "--record",
            "--observe",
            "hierarchy",
            "--on-failure",
            "screenshot",
            "--json",
        ]))
        .unwrap();
        let output = flow.run(
            &AtomicBool::new(false),
            Instant::now(),
            |_| unreachable!(),
            &|| false,
            || unreachable!(),
            RunContext::default(),
        );
        let report: Value = serde_json::from_str(&output.streams.1).unwrap();
        assert_eq!(report["recording"]["phase"], "start");
        for key in ["steps", "observations", "evidence"] {
            assert_eq!(report[key][0]["status"], "skipped");
        }
    }

    #[test]
    fn stalled_file_does_not_hold_worker_after_timeout_or_cancellation() {
        for cancel in [false, true] {
            let closed = AtomicBool::new(false);
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let cancelled = || crate::host_daemon::file_cancelled(&closed, &server);
            let (release, stalled) = std::sync::mpsc::channel::<()>();
            let timeout = if cancel {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(50)
            };
            let started = Instant::now();
            let result = load_file(&cancelled, timeout, move || {
                if cancel {
                    drop(client);
                }
                let _ = stalled.recv_timeout(Duration::from_secs(2));
                Ok(vec![])
            });
            drop(release);
            assert!(started.elapsed() < Duration::from_secs(1));
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains(if cancel { "cancelled" } else { "Timed out" }),
                "{message}"
            );
        }
    }

    #[test]
    fn tokenizer_bounds_tokens_before_parsing_the_rest_of_a_step() {
        let limit = "'' ".repeat(64);
        assert_eq!(tokenize(&limit).unwrap().len(), 64);
        for extra in ["x", "'' ", "a 'unterminated"] {
            let error = tokenize(&format!("{limit}{extra}")).unwrap_err();
            assert!(error.to_string().contains("64 tokens"), "{error}");
        }
        let oversized = "界 ".repeat(1024);
        let Err(error) = prepare_steps(Platform::Ios, [oversized.as_str()]) else {
            panic!("excessive tokens were accepted");
        };
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.len() < 512 && diagnostic.contains("…: Flow step exceeds 64 tokens"));
        let label = "word ".repeat(100);
        assert_eq!(tokenize(&format!("'{label}'")).unwrap(), [label]);
    }

    #[test]
    fn step_errors_bound_the_preview_and_the_parser_detail() {
        let huge = "界".repeat(8192);
        for line in [format!("tap_by_coordinates {huge} 1"), huge] {
            let Err(error) = prepare_steps(Platform::Ios, [line.as_str()]) else {
                panic!("invalid step accepted");
            };
            let text = format!("{error:#}");
            assert!(text.starts_with("Invalid flow step 1: "));
            assert!(text.len() < 1024, "diagnostic length {}", text.len());
            assert!(text.contains("is not a valid integer") || text.contains("no such command"));
            assert_eq!(preflight_code(&error), 2);
        }
        let Err(error) = prepare_steps(Platform::Ios, ["press_back"]) else {
            panic!("Android-only step accepted");
        };
        assert_eq!(preflight_code(&error), 5);
    }

    #[test]
    fn admission_error_is_visible_in_text_without_a_failed_step() {
        let flow = parse(&words(&["flow", "-p", "ios", "--step", "press_home"])).unwrap();
        let deadline = flow.deadline();
        let output = flow.run(
            &AtomicBool::new(false),
            deadline,
            |_| {
                Err(visiontest::host_operations::OperationFailure {
                    received_reply: false,
                    code: 4,
                    message: "No available simulator".into(),
                    stop: None,
                    http_status: None,
                    mcp_failure: None,
                    uncertain: false,
                })
            },
            &|| unreachable!(),
            || unreachable!(),
            RunContext::default(),
        );
        let (code, stdout, stderr) = output.streams;
        assert_eq!(code, 4);
        assert_eq!(
            stdout,
            "Flow failed: 0 completed, 1 skipped. No available simulator\n"
        );
        assert_eq!(stderr, "No available simulator");
    }

    #[test]
    fn report_budget_preserves_space_for_diagnostics() {
        let mut budget = 5;
        assert_eq!(bounded_result(json!("abc"), &mut budget), json!("abc"));
        assert_eq!(budget, 0);
        assert_eq!(bounded_result(Value::Null, &mut budget), Value::Null);
        assert!(bounded_result(json!({"large":true}), &mut budget)["omitted"].is_string());
    }

    #[test]
    fn preflight_preserves_escaped_trailing_space_in_alert_label() {
        let steps = prepare_steps(
            Platform::Ios,
            [r"  handle_alert accept --button-label Continue\ "],
        )
        .unwrap();
        assert_eq!(
            steps[0].command.request()["params"]["buttonLabel"],
            "Continue "
        );
    }

    #[test]
    fn preflight_checks_all_steps_and_signed_coordinates() {
        let options = words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "tap_by_coordinates -1 0",
            "--step",
            "tap_by_coordinates 2147483648 2",
            "--json",
        ]);
        assert!(parse(&options).is_err());
        let options = words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "tap_by_coordinates '-1' 0",
            "--json",
        ]);
        let flow = parse(&options).unwrap();
        let Input::Inline(steps) = flow.input else {
            panic!("expected inline input")
        };
        assert_eq!(
            steps[0].command.request()["params"],
            json!({"x": -1, "y": 0})
        );
    }

    fn serve_reply(raw: &str, trace: Option<&Span>) -> (HostHttp, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http = HostHttp::new(listener.local_addr().unwrap())
            .unwrap()
            .with_trace(trace);
        let raw = raw.to_owned();
        let server = thread::spawn(move || {
            for (method, body) in [("GET /health", ""), ("POST /jsonrpc", raw.as_str())] {
                let (mut socket, _) = listener.accept().unwrap();
                assert!(read_request(&mut socket).0.starts_with(method));
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (http, server)
    }

    #[test]
    fn interactive_observations_preserve_unrelated_satisfied_fields() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "press_home",
            "--observe",
            "interactive-elements",
        ]))
        .unwrap();
        let result = json!({"success":true,"count":0,"elements":[],"satisfied":false});
        let (http, server) = serve_reply(&json!({"result":result}).to_string(), None);
        let observation = observations::read(
            &flow,
            &flow.observations.interactive,
            &http,
            flow.deadline(),
            &AtomicBool::new(false),
            &|| true,
        );
        server.join().unwrap();
        assert_eq!(observation.ok(), Some(result));
    }

    #[test]
    fn action_response_trace_preserves_returned_failures_and_uncertainty() {
        let flow = parse(&words(&["flow", "-p", "ios", "--step", "press_home"])).unwrap();
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let session =
            visiontest::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
        let nested = |n| {
            format!(
                r#"{{"result":{{"success":true,"text":"\"[[[","extra":{}0{}}}}}"#,
                "[".repeat(n),
                "]".repeat(n)
            )
        };
        let cases = [
            (r#"{"result":{"success":true}}"#, "success", "succeeded"),
            (r#"{"result":{"success":false}}"#, "failure", "failed"),
            (
                r#"{"error":{"code":-1,"message":"blocked"}}"#,
                "failure",
                "failed",
            ),
            (r#"{"result":{"success":"true"}}"#, "unknown", "uncertain"),
            (
                r#"{"result":{"success":true},"error":null}"#,
                "unknown",
                "uncertain",
            ),
            (
                r#"{"result":{"success":false,"success":true}}"#,
                "unknown",
                "uncertain",
            ),
            (
                r#"{"result":{"success":true,"extra":{"$serde_json::private::Number":"5"}}}"#,
                "unknown",
                "uncertain",
            ),
            ("{", "unknown", "uncertain"),
            (&nested(62), "success", "succeeded"),
            (&nested(63), "unknown", "succeeded"),
        ];
        for (body, _, status) in cases {
            let trace = session.invocation("flow", Some(Platform::Ios)).unwrap();
            let raw = body.replacen('{', r#"{"jsonrpc":"2.0","id":1,"#, 1);
            let (http, server) = serve_reply(&raw, Some(&trace));
            let (report, _, _) = execute(
                &flow,
                Ok(http),
                &AtomicBool::new(false),
                flow.deadline(),
                &|| true,
                None,
            );
            server.join().unwrap();
            assert_eq!(report["steps"][0]["status"], status);
            trace.finish(0);
        }
        assert!(session.close());
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let responses = contents
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["stage"] == "response.process")
            .map(|event| {
                assert_eq!(event["outcome"], "returned");
                event["operationOutcome"].clone()
            })
            .collect::<Vec<_>>();
        assert_eq!(responses, cases.map(|(_, outcome, _)| outcome));
    }

    #[test]
    fn accepted_post_disconnect_reports_uncertain_and_does_not_send_second_tap() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http = HostHttp::new(listener.local_addr().unwrap()).unwrap();
        let server = thread::spawn(move || {
            let (mut health, _) = listener.accept().unwrap();
            let (method, body) = read_request(&mut health);
            assert_eq!(method, "GET /health HTTP/1.1");
            assert!(body.is_empty());
            health
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            drop(health);
            let (mut mutation, _) = listener.accept().unwrap();
            let (method, bytes) = read_request(&mut mutation);
            assert_eq!(method, "POST /jsonrpc HTTP/1.1");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"jsonrpc":"2.0","id":1,"method":"ui.tapByCoordinates","params":{"x":100,"y":200}})
            );
            drop(mutation);
            listener
        });
        let flow = parse(&words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "tap_by_coordinates 100 200",
            "--step",
            "tap_by_coordinates 300 400",
            "--json",
        ]))
        .unwrap();
        let (report, failure, received_reply) = execute(
            &flow,
            Ok(http),
            &AtomicBool::new(false),
            flow.deadline(),
            &|| true,
            None,
        );
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        assert_eq!(report["exitCode"], 1);
        assert_eq!(report["failedStep"], "step-1");
        assert_eq!(report["steps"][0]["status"], "uncertain");
        assert_eq!(report["steps"][0]["certainty"], "unknown");
        assert_eq!(report["steps"][1]["status"], "skipped");
        assert_eq!(report["skippedSteps"], json!(["step-2"]));
        assert!(!received_reply);
        assert!(failure.unwrap().uncertain);
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("do not replay")
        );
    }

    #[test]
    fn discovery_failure_after_flow_deadline_reports_timeout() {
        let flow = parse(&words(&[
            "flow",
            "-p",
            "ios",
            "--step",
            "press_home",
            "--json",
        ]))
        .unwrap();
        let deadline = Instant::now() + Duration::from_millis(20);
        let output = flow.run(
            &AtomicBool::new(false),
            deadline,
            |_| {
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                Err(visiontest::host_operations::OperationFailure {
                    received_reply: false,
                    code: 4,
                    message: "No available simulator".into(),
                    stop: None,
                    http_status: None,
                    mcp_failure: None,
                    uncertain: false,
                })
            },
            &|| unreachable!(),
            || unreachable!(),
            RunContext::default(),
        );
        let (code, stdout, stderr) = output.streams;
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["error"]["type"], "TimeoutException", "{stderr}");
        assert_eq!(code, 1);
        assert_eq!(report["skippedSteps"], json!(["step-1"]));
        assert!(!output.received_reply);
    }

    #[test]
    fn late_validated_replies_time_out_with_confirmed_evidence() {
        let expired = Instant::now();
        for reply in [
            json!({"result":{"success":true,"details":"done"}}),
            json!({"result":{"success":false,"error":"outside viewport"}}),
            json!({"error":{"code":-32000,"message":"outside viewport"}}),
        ] {
            let mut envelope = reply.clone();
            envelope["jsonrpc"] = json!("2.0");
            envelope["id"] = json!(1);
            let failure = classify_response(&serde_json::to_vec(&envelope).unwrap(), expired)
                .expect_err("late reply must stop the flow");
            assert_eq!(failure.kind, "TimeoutException");
            assert!(!failure.uncertain);
            assert_eq!(
                failure.result,
                reply.get("result").unwrap_or(&reply).clone()
            );
        }
        let malformed = br#"{"jsonrpc":"2.0","id":1,"result":{"success":"true"}}"#;
        let failure = classify_response(malformed, expired).unwrap_err();
        assert!(failure.uncertain);
        assert!(failure.result.is_null());
    }

    #[test]
    fn regression_only_matching_action_replies_confirm_dispatch() {
        let deadline = Instant::now() + STEP_BUDGET;
        for raw in [
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":true},"error":null}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"bad"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":false,"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":true,"error":null,"error":"bad"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"a","message":"b"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"id":1,"result":{"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":false},"result":{"success":true}}"#,
            r#"{"jsonrpc":"1.0","jsonrpc":"2.0","id":1,"result":{"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":null,"error":{"code":-1,"message":"bad"}}"#,
            r#"{"jsonrpc":"1.0","id":1,"result":{"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":{"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":"1","error":{"code":-1,"message":"bad"}}"#,
            r#"{"jsonrpc":"2.0","id":1.00000000000000001,"result":{"success":true}}"#,
            r#"{"result":{"success":true}}"#,
        ] {
            assert!(
                classify_response(raw.as_bytes(), deadline)
                    .err()
                    .is_some_and(|f| f.uncertain),
                "{raw}"
            );
        }
        assert!(
            classify_response(
                br#"{"jsonrpc":"2.0","id":1.0,"result":{"success":true}}"#,
                deadline
            )
            .is_ok()
        );
    }

    #[test]
    fn regression_http_diagnostic_is_bounded() {
        let error = HttpError::Status {
            code: 503,
            body: vec![0xff; 65536],
        };
        assert!(error.to_string().len() < 8192);
    }

    #[test]
    fn confirmed_errors_and_malformed_action_responses_remain_distinct() {
        for (raw, expected) in [
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"success":false,"error":"outside viewport"}}"#,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.0,"error":{"code":-32000,"message":"outside viewport"}}"#,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"success":"false"}}"#,
                true,
            ),
        ] {
            let result = classify_response(raw.as_bytes(), Instant::now() + STEP_BUDGET)
                .err()
                .unwrap();
            assert_eq!(result.uncertain, expected, "{raw}");
        }
    }

    fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut method = String::new();
        reader.read_line(&mut method).unwrap();
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; size];
        reader.read_exact(&mut body).unwrap();
        (method.trim_end().into(), body)
    }
}
