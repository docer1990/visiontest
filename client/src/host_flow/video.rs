use super::execution::execute;
use super::{Failure, Flow};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use visiontest::host_http::HostHttp;
use visiontest::host_operations::{ActionReplies, FailureState, OperationStop};
use visiontest::recording::{RecordingFailure, Session};

pub(super) fn interruption(error: Failure, monitor: Option<&Monitor>) -> Failure {
    if error.stop == Some(OperationStop::Cancelled)
        && let Some(message) = monitor.and_then(|m| m.error.get())
    {
        return recording_interruption(error, message);
    }
    error
}

fn recording_interruption(error: Failure, message: &str) -> Failure {
    Failure {
        result: error.result,
        ..Failure::new(error.state, 1, "RecordingException", message)
    }
}

pub(super) struct Monitor {
    session: Mutex<Session>,
    interrupted: AtomicBool,
    error: OnceLock<String>,
}

impl Monitor {
    pub fn check(&self) -> Option<Failure> {
        if self.error.get().is_none() {
            let mut session = self.session.lock().unwrap();
            if let Err(message) = session.check() {
                let _ = self.error.set(message);
                self.interrupted.store(true, Ordering::Release);
            }
        }
        self.error.get().map(|message| {
            Failure::new(
                FailureState::BeforeDispatch,
                1,
                "RecordingException",
                message,
            )
        })
    }

    pub fn cancelled(&self) -> &AtomicBool {
        &self.interrupted
    }

    fn watch<T>(&self, cancelled: &AtomicBool, run: impl FnOnce() -> T) -> T {
        // Interrupt an in-flight HTTP operation on early recorder exit. Evidence
        // still uses the caller's cancellation token and its own time budget.
        std::thread::scope(|scope| {
            let (done, receiver) = mpsc::channel::<()>();
            scope.spawn(move || {
                while let Err(RecvTimeoutError::Timeout) =
                    receiver.recv_timeout(Duration::from_millis(15))
                {
                    if cancelled.load(Ordering::Acquire) || self.check().is_some() {
                        self.interrupted.store(true, Ordering::Release);
                        break;
                    }
                }
            });
            let result = run();
            drop(done);
            result
        })
    }
}

impl From<RecordingFailure> for Failure {
    fn from(error: RecordingFailure) -> Self {
        Self {
            stop: error.stop,
            ..Self::new(
                FailureState::BeforeDispatch,
                error.code,
                "RecordingException",
                error.message,
            )
        }
    }
}

fn failed(phase: &str, error: &Failure, path: Option<PathBuf>) -> Value {
    json!({"status":"failed","phase":phase,"error":error.error(),"path":path})
}

impl Flow {
    pub(super) fn recorded(
        &self,
        backend: Result<(HostHttp, Option<String>), Failure>,
        cancelled: &AtomicBool,
        deadline: Instant,
        startup: Instant,
        can_send: &dyn Fn() -> bool,
        environment: &BTreeMap<String, String>,
    ) -> (Value, Option<Failure>, ActionReplies) {
        let session = backend.and_then(|(http, target)| {
            let mut budget = self.flow_budget;
            if !self.observations.evidence.is_empty() {
                budget += self.evidence_budget;
            }
            Session::start(
                self.platform,
                &self.cwd,
                &self.artifacts,
                environment,
                target.as_deref(),
                budget,
                startup,
                cancelled,
                http.trace(),
            )
            .map(|session| (http, session))
            .map_err(Failure::from)
        });
        let (http, session) = match session {
            Ok(pair) => pair,
            Err(error) => {
                let video = failed("start", &error, None);
                let (mut report, failure, received) =
                    execute(self, Err(error), cancelled, deadline, can_send, None);
                report["recording"] = video;
                return (report, failure, received);
            }
        };
        let monitor = Monitor {
            session: Mutex::new(session),
            interrupted: AtomicBool::new(false),
            error: OnceLock::new(),
        };
        let (mut report, mut failure, received) = monitor.watch(cancelled, || {
            execute(
                self,
                Ok(http),
                cancelled,
                deadline,
                can_send,
                Some(&monitor),
            )
        });
        let premature = monitor.check();
        let finalized = monitor.session.into_inner().unwrap().finish();
        apply_recording(&mut report, &mut failure, premature, finalized);
        (report, failure, received)
    }
}

fn apply_recording(
    report: &mut Value,
    failure: &mut Option<Failure>,
    premature: Option<Failure>,
    finalized: Result<PathBuf, RecordingFailure>,
) {
    let (phase, error, path) = match (premature, finalized) {
        (None, Ok(path)) => {
            report["recording"] =
                json!({"status":"succeeded","phase":null,"error":null,"path":path});
            return;
        }
        (None, Err(error)) => ("finalize", Failure::from(error), None),
        (Some(error), Ok(path)) => ("record", error, Some(path)),
        (Some(mut error), Err(finalization)) => {
            error.message.push_str(&format!(
                "\nRecording finalization failed. {}",
                finalization.message
            ));
            ("record", error, None)
        }
    };
    report["recording"] = failed(phase, &error, path);
    if failure.is_none() {
        report["success"] = json!(false);
        report["error"] = error.error();
        report["exitCode"] = json!(1);
        *failure = Some(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_exit_preserves_saved_screenshot_and_dispatch_certainty() {
        let saved = json!({"success": true, "path": "/tmp/saved.png"});
        for (result, state) in [
            (saved, FailureState::Read),
            (Value::Null, FailureState::UncertainMutation),
        ] {
            let interrupted = Failure {
                stop: Some(OperationStop::Cancelled),
                result: result.clone(),
                ..Failure::new(state, 1, "InterruptedException", "Flow execution cancelled")
            };
            let failure = recording_interruption(interrupted, "Recorder exited early");
            assert_eq!(failure.kind, "RecordingException");
            assert_eq!(failure.stop, None);
            assert!(failure.message.starts_with("Recorder exited early"));
            assert_eq!(
                failure.message.contains("do not replay"),
                state == FailureState::UncertainMutation
            );
            assert_eq!(failure.state, state);
            assert_eq!(failure.result, result);
        }
    }

    #[test]
    fn finalization_deadline_is_primary_only_after_successful_steps() {
        let message = "Recording deadline exceeded";
        for step_failed in [false, true] {
            let mut failure = step_failed
                .then(|| Failure::new(FailureState::Read, 4, "StepException", "step failed"));
            let mut report = json!({
                "success": !step_failed,
                "exitCode": if step_failed {4} else {0},
                "error": failure.as_ref().map(Failure::error),
            });
            let before = report.clone();
            apply_recording(
                &mut report,
                &mut failure,
                None,
                Err(RecordingFailure {
                    code: 1,
                    message: message.into(),
                    stop: Some(OperationStop::Timeout),
                }),
            );
            let error = json!({"type": "RecordingException", "message": message});
            assert_eq!(
                report["recording"],
                json!({
                    "status": "failed", "phase": "finalize", "error": error, "path": null
                })
            );
            let primary = failure.unwrap();
            assert_eq!(report["success"], false);
            if step_failed {
                assert_eq!(primary.stop, None);
                assert_eq!(primary.error(), before["error"]);
                assert_eq!(report["error"], before["error"]);
                assert_eq!(report["exitCode"], 4);
                assert_eq!(primary.code, 4);
            } else {
                assert_eq!(primary.stop, Some(OperationStop::Timeout));
                assert_eq!(report["error"], error);
                assert_eq!(report["exitCode"], 1);
                assert_eq!(primary.code, 1);
            }
        }
    }
}
