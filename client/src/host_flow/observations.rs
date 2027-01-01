use super::reporting::bounded_result;
use super::{Failure, Flow, video};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::HostHttp;
use visiontest::host_operations::{FailureState, RpcSession, flow_read};

pub(super) fn read(
    flow: &Flow,
    command: &HostCommand,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: &dyn Fn() -> bool,
) -> Result<Value, Failure> {
    let result = flow_read(
        command,
        RpcSession {
            http,
            invalidate: flow.invalidate_session.as_ref().map(|f| f as &dyn Fn()),
        },
        &flow.cwd,
        &flow.artifacts,
        deadline,
        cancelled,
        can_send,
    )
    .map_err(|error| Failure {
        result: error.result,
        stop: error.stop,
        ..Failure::new(FailureState::Read, error.code, error.kind, error.message)
    })?;
    let unsatisfied = matches!(command, HostCommand::Inspection(inspection) if inspection.is_wait())
        && result["satisfied"] == false;
    let (kind, message) = if result["error"].is_object() {
        (
            "RpcError",
            result["error"]["message"]
                .as_str()
                .unwrap_or("Operation failed"),
        )
    } else if result["success"] == false || unsatisfied {
        let fallback = match command {
            HostCommand::Hierarchy { .. } => "Hierarchy collection failed",
            HostCommand::Inspection(_) if unsatisfied => "Element wait condition was not satisfied",
            HostCommand::Inspection(_) => "Interactive element collection failed",
            _ => "Operation failed",
        };
        (
            "OperationFailure",
            result["error"].as_str().unwrap_or(fallback),
        )
    } else {
        return Ok(result);
    };
    let mut failure = Failure::new(FailureState::Read, 1, kind, message);
    failure.result = result;
    Err(failure)
}

impl Flow {
    fn observe(
        &self,
        kind: &str,
        http: &HostHttp,
        deadline: Instant,
        cancelled: &AtomicBool,
        can_send: &dyn Fn() -> bool,
    ) -> Result<Value, Failure> {
        let screenshot;
        let command = match kind {
            "screenshot" => {
                let path = self.artifacts.join(format!("{}.png", uuid::Uuid::new_v4()));
                screenshot = HostCommand::Screenshot {
                    platform: self.platform,
                    output: Some(path.to_string_lossy().into_owned()),
                };
                &screenshot
            }
            "hierarchy" => &self.observations.hierarchy,
            "interactive-elements" => &self.observations.interactive,
            _ => unreachable!("validated observation"),
        };
        read(self, command, http, deadline, cancelled, can_send)
    }
}

pub(super) struct Collector<'a> {
    pub flow: &'a Flow,
    pub http: Option<&'a HostHttp>,
    pub cancelled: &'a AtomicBool,
    pub can_send: &'a dyn Fn() -> bool,
    pub monitor: Option<&'a video::Monitor>,
    pub remaining: &'a mut usize,
}

impl Collector<'_> {
    pub fn collect(
        &mut self,
        deadline: Instant,
        failure: &mut Option<Failure>,
        evidence: bool,
    ) -> Vec<Value> {
        let options = &self.flow.observations;
        let kinds = if evidence {
            &options.evidence
        } else {
            &options.finals
        };
        let mut stopped = failure.is_some() != evidence;
        let mut records = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let (status, result, error) = match self.http {
                Some(http)
                    if !stopped && (!evidence || !self.cancelled.load(Ordering::Acquire)) =>
                {
                    match self
                        .flow
                        .observe(kind, http, deadline, self.cancelled, self.can_send)
                    {
                        Ok(result) => ("succeeded", result, Value::Null),
                        Err(mut error) => {
                            if !evidence {
                                error = video::interruption(error, self.monitor);
                            }
                            let result = error.result.take();
                            let diagnostic = error.error();
                            if !evidence {
                                *failure = Some(error);
                                stopped = true;
                            }
                            ("failed", result, diagnostic)
                        }
                    }
                }
                _ => ("skipped", Value::Null, Value::Null),
            };
            let result = bounded_result(result, self.remaining);
            let error = bounded_result(error, self.remaining);
            records.push(json!({"kind":kind,"status":status,"result":result,"error":error}));
            stopped |= evidence && Instant::now() >= deadline;
        }
        records
    }
}
