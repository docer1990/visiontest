use crate::protocol::{FRAME, read_stdin};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};
use visiontest::actions::action_response;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::{HostHttp, HttpError};
use visiontest::host_operations::send_rpc;
use visiontest::read_operations::{Platform, RpcOutcome};

const STEP_BUDGET: Duration = Duration::from_secs(35);
const FLOW_BUDGET: Duration = Duration::from_secs(120);
const HEALTH_BUDGET: Duration = Duration::from_secs(5);

struct Step {
    name: String,
    command: HostCommand,
}

enum Input {
    Inline(Vec<Step>),
    File(String),
    Stdin,
}

pub struct Flow {
    pub platform: Platform,
    json: bool,
    input: Input,
    step_budget: Duration,
    flow_budget: Duration,
}

struct Failure {
    code: u8,
    kind: &'static str,
    message: String,
    uncertain: bool,
    result: Value,
}

impl Failure {
    fn new(code: u8, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            kind,
            message: message.into(),
            uncertain: false,
            result: Value::Null,
        }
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
    pub fn prepare(&mut self, cwd: &Path, read: &mut dyn FnMut() -> Result<Vec<u8>>) -> Result<()> {
        let bytes = match &self.input {
            Input::Inline(_) => return Ok(()),
            Input::File(file) => read_flow_file(cwd, file)
                .with_context(|| format!("Cannot read flow file: {file}"))?,
            Input::Stdin => read()?,
        };
        let text = std::str::from_utf8(&bytes).context("Flow input must be UTF-8")?;
        self.input = Input::Inline(prepare_steps(self.platform, [text])?);
        Ok(())
    }

    pub fn run(self, cancelled: &AtomicBool) -> (u8, String, String) {
        let http = match HostHttp::for_platform(self.platform) {
            Ok(http) => http,
            Err(error) => return (1, String::new(), error.to_string()),
        };
        let (report, failure) = execute(&self, &http, cancelled);
        let stdout = if self.json {
            format!("{report}\n")
        } else {
            let mut output = Vec::new();
            write_text(&mut output, &report, failure.as_ref())
                .expect("writing to a vector succeeds");
            String::from_utf8(output).expect("flow report is UTF-8")
        };
        match failure {
            Some(failure) => (failure.code, stdout, failure.message),
            None => (0, stdout, String::new()),
        }
    }
}

fn read_flow_file(cwd: &Path, file: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(cwd.join(file))?
        .take((FRAME + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FRAME, "Flow file exceeds 8 MiB");
    Ok(bytes)
}

pub fn run_standalone(args: &[String], cancelled: &AtomicBool) -> Result<u8> {
    let (code, stdout, stderr) = match parse(args) {
        Ok(mut flow) => match flow.prepare(&std::env::current_dir()?, &mut || {
            read_standalone_input(cancelled)
        }) {
            Ok(()) => flow.run(cancelled),
            Err(error) => (2, String::new(), error.to_string()),
        },
        Err(error) => (2, String::new(), error.to_string()),
    };
    io::stdout().lock().write_all(stdout.as_bytes())?;
    if !stderr.is_empty() {
        writeln!(io::stderr().lock(), "{stderr}")?;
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
            "--step-timeout" | "--timeout" => {
                let value = inline
                    .or_else(|| options.next())
                    .with_context(|| format!("option {option} requires a value"))?;
                let millis = value
                    .parse::<u64>()
                    .ok()
                    .filter(|value| (1..=3_600_000).contains(value))
                    .with_context(|| format!("{option} must be between 1 and 3600000"))?;
                let budget = if option == "--step-timeout" {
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
        json,
        input,
        step_budget,
        flow_budget,
    })
}

fn prepare_steps<'a>(
    platform: Platform,
    lines: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Step>> {
    let steps = lines
        .into_iter()
        .flat_map(|line| line.split(['\r', '\n']))
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .enumerate()
        .map(|(index, line)| {
            parse_step(platform, line)
                .with_context(|| format!("Invalid flow step {}: {line}", index + 1))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(!steps.is_empty(), "Flow must contain at least one step");
    Ok(steps)
}

fn parse_step(platform: Platform, line: &str) -> Result<Step> {
    let words = tokenize(line)?;
    let (name, args) = words.split_first().context("missing flow step command")?;
    let command = visiontest::host_cli::parse_flow_step(name, args, platform)
        .map_err(|error| anyhow::anyhow!(error.message))?;
    ensure!(
        command.is_action(),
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

fn execute(flow: &Flow, http: &HostHttp, cancelled: &AtomicBool) -> (Value, Option<Failure>) {
    let Input::Inline(prepared) = &flow.input else {
        unreachable!("flow inputs must be prepared")
    };
    let mut failure = None;
    let mut failed_step = None;
    let mut skipped = Vec::new();
    let mut steps = Vec::with_capacity(prepared.len());
    let deadline = Instant::now() + flow.flow_budget;
    for (index, step) in prepared.iter().enumerate() {
        let id = format!("step-{}", index + 1);
        let (status, certainty, result, error) = if failure.is_some() {
            skipped.push(id.clone());
            ("skipped", "not_executed", Value::Null, Value::Null)
        } else {
            match perform_step(
                &step.command,
                http,
                deadline.min(Instant::now() + flow.step_budget),
                cancelled,
            ) {
                Ok(result) => ("succeeded", "confirmed", result, Value::Null),
                Err(outcome) => {
                    let (status, certainty) = if outcome.uncertain {
                        ("uncertain", "unknown")
                    } else {
                        ("failed", "confirmed")
                    };
                    let report = (status, certainty, outcome.result.clone(), outcome.error());
                    failure = Some(outcome);
                    failed_step = Some(id.clone());
                    report
                }
            }
        };
        steps.push(json!({
            "id": id, "command": step.name, "status": status, "certainty": certainty,
            "result": result, "error": error
        }));
    }
    (
        json!({
            "schemaVersion": 1,
            "platform": match flow.platform { Platform::Android => "android", Platform::Ios => "ios" },
            "success": failure.is_none(),
            "exitCode": failure.as_ref().map_or(0, |failure| failure.code),
            "steps": steps,
            "failedStep": failed_step,
            "skippedSteps": skipped,
            "observations": [],
            "evidence": [],
            "error": failure.as_ref().map(Failure::error)
        }),
        failure,
    )
}

fn perform_step(
    command: &HostCommand,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Value, Failure> {
    let healthy = http
        .health(deadline.min(Instant::now() + HEALTH_BUDGET), cancelled)
        .unwrap_or(false);
    if cancelled.load(Ordering::Relaxed) {
        return Err(Failure::new(
            1,
            "InterruptedException",
            "Flow execution cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(Failure::new(
            1,
            "TimeoutException",
            "Flow step deadline exceeded",
        ));
    }
    if !healthy {
        return Err(Failure::new(
            3,
            "CliExit",
            "Automation server is not running. Run 'start_automation_server' first.",
        ));
    }
    let raw =
        send_rpc(http, &command.request(), deadline, cancelled).map_err(Failure::from_http)?;
    classify_response(&raw)
}

fn classify_response(raw: &[u8]) -> Result<Value, Failure> {
    let malformed = |message: String| {
        let mut failure = Failure::new(1, "CommandExecutionException", message);
        failure.uncertain = true;
        failure
    };
    match action_response(raw).map_err(|error| malformed(error.to_string()))? {
        RpcOutcome::Error(error) => {
            let message = error["message"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "RpcError", message);
            failure.result = json!({"error": error});
            Err(failure)
        }
        RpcOutcome::Result(result) => {
            if result["success"] == true {
                return Ok(result);
            }
            let message = result["error"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "OperationFailure", message);
            failure.result = result;
            Err(failure)
        }
    }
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
    if let (Some(failure), Some(id)) = (failure, report["failedStep"].as_str()) {
        write!(output, "; failed step {id}. {}", failure.message)?;
        if failure.uncertain {
            write!(
                output,
                ". The action effect is unknown. Inspect the UI before retrying."
            )?;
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
        let (report, failure) = execute(&flow, &http, &AtomicBool::new(false));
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
        assert!(failure.unwrap().uncertain);
    }

    #[test]
    fn confirmed_errors_and_malformed_action_responses_remain_distinct() {
        for (raw, expected) in [
            (
                r#"{"result":{"success":false,"error":"outside viewport"}}"#,
                false,
            ),
            (
                r#"{"error":{"code":-32000,"message":"outside viewport"}}"#,
                false,
            ),
            (r#"{"result":{"success":"false"}}"#, true),
        ] {
            let result = classify_response(raw.as_bytes()).err().unwrap();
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
