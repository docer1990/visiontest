use super::{Flow, Input, Observations, STEP_BUDGET, Step};
use crate::protocol::{FRAME, read_stdin};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};
use visiontest::host_cli::HostCommand;
use visiontest::inspection::{InspectionKind, InspectionOutput};
use visiontest::read_operations::Platform;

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

pub(super) fn read_standalone_input(cancelled: &AtomicBool) -> Result<Vec<u8>> {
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
        "Unsupported flow step: {name}"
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_flow::words;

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
}
