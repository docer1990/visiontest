use super::*;
use std::sync::{Mutex, OnceLock, mpsc};
use visiontest::recording::Session;

pub(super) fn interruption(error: Failure, monitor: Option<&Monitor>) -> Failure {
    if error.kind == "InterruptedException"
        && let Some(message) = monitor.and_then(|m| m.error.get())
    {
        let mut recording = Failure::new(1, "RecordingException", message);
        recording.uncertain = error.uncertain;
        return recording;
    }
    error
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
        self.error
            .get()
            .map(|message| Failure::new(1, "RecordingException", message))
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
    ) -> (Value, Option<Failure>, bool) {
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
            .map_err(|error| Failure {
                stop: error.stop,
                ..Failure::new(error.code, "RecordingException", error.message)
            })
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
        let (phase, error, path) = match (premature, finalized) {
            (None, Ok(path)) => {
                report["recording"] =
                    json!({"status":"succeeded","phase":null,"error":null,"path":path});
                return (report, failure, received);
            }
            (None, Err(message)) => (
                "finalize",
                Failure::new(1, "RecordingException", message),
                None,
            ),
            (Some(error), Ok(path)) => ("record", error, Some(path)),
            (Some(mut error), Err(message)) => {
                error
                    .message
                    .push_str(&format!("\nRecording finalization failed. {message}"));
                ("record", error, None)
            }
        };
        report["recording"] = failed(phase, &error, path);
        if failure.is_none() {
            report["success"] = json!(false);
            report["error"] = error.error();
            report["exitCode"] = json!(1);
            failure = Some(error);
        }
        (report, failure, received)
    }
}
