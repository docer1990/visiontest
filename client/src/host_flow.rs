mod execution;
mod observations;
mod preflight;
mod reporting;
mod video;

pub use execution::run_standalone;
pub use preflight::{HELP, help_requested, parse, preflight_code};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::HttpError;
use visiontest::host_operations::{FailureState, OperationStop};
use visiontest::read_operations::Platform;
use visiontest::trace::Span;

const STEP_BUDGET: Duration = Duration::from_secs(35);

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
    state: FailureState,
    result: Value,
}

impl Failure {
    fn new(state: FailureState, code: u8, kind: &'static str, message: impl Into<String>) -> Self {
        let mut message = message.into();
        message.truncate(message.floor_char_boundary(4096));
        Self {
            code,
            kind,
            stop: None,
            message: state.diagnostic(message),
            state,
            result: Value::Null,
        }
    }

    fn timeout(state: FailureState, message: &str) -> Self {
        Self {
            stop: Some(OperationStop::Timeout),
            ..Self::new(state, 1, "TimeoutException", message)
        }
    }

    fn from_action_http(error: &HttpError) -> Self {
        Self {
            stop: OperationStop::from_http(error),
            ..Self::new(
                FailureState::for_action(error),
                1,
                error.flow_kind(),
                error.to_string(),
            )
        }
    }

    fn error(&self) -> Value {
        json!({"type": self.kind, "message": self.message})
    }
}

#[cfg(test)]
fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}
