use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::host_http::{HostHttp, HttpError};
use visiontest::read_operations::{Platform, RpcOutcome, parse_automation_response};

const COMMAND: &str = "tap_by_coordinates";
const STEP_BUDGET: Duration = Duration::from_secs(35);
const FLOW_BUDGET: Duration = Duration::from_secs(120);
const HEALTH_BUDGET: Duration = Duration::from_secs(5);
const RPC_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
struct Tap {
    x: i32,
    y: i32,
}

struct Flow {
    platform: Platform,
    json: bool,
    steps: Vec<Tap>,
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

pub fn run(args: &[String], cancelled: &AtomicBool) -> Result<u8> {
    let flow = match parse(args) {
        Ok(flow) => flow,
        Err(error) => {
            writeln!(io::stderr().lock(), "{error:#}")?;
            return Ok(2);
        }
    };
    let http = HostHttp::for_platform(flow.platform)?;
    let (report, failure) = execute(&flow, &http, cancelled);
    let mut stdout = io::stdout().lock();
    if flow.json {
        writeln!(stdout, "{report}")?;
    } else {
        write_text(&mut stdout, &report, failure.as_ref())?;
    }
    if let Some(failure) = failure {
        writeln!(io::stderr().lock(), "{}", failure.message)?;
        Ok(failure.code)
    } else {
        Ok(0)
    }
}

fn parse(args: &[String]) -> Result<Flow> {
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
    let mut steps = Vec::new();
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
                for line in value
                    .split(['\r', '\n'])
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                {
                    let step = parse_step(line).with_context(|| {
                        format!("Invalid flow step {}: {line}", steps.len() + 1)
                    })?;
                    steps.push(step);
                }
            }
            flag if flag.starts_with('-') => bail!("no such option {flag}"),
            _ => bail!("unexpected argument {argument}"),
        }
    }
    let platform = platform.context("missing option --platform")?;
    ensure!(!steps.is_empty(), "Flow must contain at least one step");
    Ok(Flow {
        platform,
        json,
        steps,
    })
}

fn parse_step(line: &str) -> Result<Tap> {
    let words = tokenize(line)?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let (x, y) = match words.as_slice() {
        [COMMAND, x, y] | [COMMAND, "--", x, y] => (*x, *y),
        [COMMAND, ..] => bail!("tap_by_coordinates requires an X and a Y coordinate"),
        _ => bail!("Only tap_by_coordinates is available in experimental standalone Rust flows"),
    };
    Ok(Tap {
        x: x.parse()
            .context("X coordinate must be a signed 32-bit integer")?,
        y: y.parse()
            .context("Y coordinate must be a signed 32-bit integer")?,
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
    let mut failure = None;
    let mut failed_step = None;
    let mut skipped = Vec::new();
    let mut steps = Vec::with_capacity(flow.steps.len());
    let deadline = Instant::now() + FLOW_BUDGET;
    for (index, tap) in flow.steps.iter().enumerate() {
        let id = format!("step-{}", index + 1);
        let (status, certainty, result, error) = if failure.is_some() {
            skipped.push(id.clone());
            ("skipped", "not_executed", Value::Null, Value::Null)
        } else {
            match perform_tap(
                tap,
                http,
                deadline.min(Instant::now() + STEP_BUDGET),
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
            "id": id, "command": COMMAND, "status": status, "certainty": certainty,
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

fn perform_tap(
    tap: &Tap,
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
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "ui.tapByCoordinates",
        "params": {"x": tap.x, "y": tap.y}
    });
    let raw = http
        .post_json(
            request.to_string().as_bytes(),
            deadline.min(Instant::now() + RPC_BUDGET),
            cancelled,
        )
        .map_err(Failure::from_http)?;
    classify_response(&raw)
}

fn classify_response(raw: &[u8]) -> Result<Value, Failure> {
    let malformed = |message: String| {
        let mut failure = Failure::new(1, "CommandExecutionException", message);
        failure.uncertain = true;
        failure
    };
    match parse_automation_response(raw).map_err(|error| malformed(error.to_string()))? {
        RpcOutcome::Error(error) => {
            let message = error["message"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "RpcError", message);
            failure.result = json!({"error": error});
            Err(failure)
        }
        RpcOutcome::Result(result) => {
            let success = result["success"]
                .as_bool()
                .ok_or_else(|| malformed("Automation result.success must be a boolean".into()))?;
            if !result.get("error").is_none_or(Value::is_string) {
                return Err(malformed("Automation result.error must be a string".into()));
            }
            if success {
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
        assert_eq!(flow.steps, vec![Tap { x: -1, y: 0 }]);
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
