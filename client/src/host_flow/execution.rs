use super::preflight::read_standalone_input;
use super::reporting::bounded_result;
use super::{Failure, Flow, Input, RunContext, observations, parse, preflight_code, video};
use crate::host_dispatch::{ExecutionOutput, finish_span};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::actions::action_response;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::HostHttp;
use visiontest::host_operations::{
    ActionReplies, FailureState, OperationFailure, OperationStop, RpcSession, check_health,
    rpc_deadline, send_rpc_if,
};
use visiontest::read_operations::{Platform, RpcOutcome};
use visiontest::trace::Stage;

impl Flow {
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
        admit: impl FnOnce(Instant) -> Result<Option<String>, OperationFailure>,
        can_send: &dyn Fn() -> bool,
        on_uncertain: impl FnOnce(),
        context: RunContext,
    ) -> ExecutionOutput {
        let startup = self.admission_deadline(Instant::now(), deadline);
        let admission = if Instant::now() >= startup {
            Err(Failure::timeout(
                FailureState::BeforeDispatch,
                "Flow deadline exceeded before target discovery",
            ))
        } else {
            let result = admit(startup);
            if Instant::now() >= startup {
                Err(Failure::timeout(
                    FailureState::BeforeDispatch,
                    "Flow deadline exceeded during target discovery",
                ))
            } else {
                result.map_err(|e| Failure {
                    stop: e.stop,
                    ..Failure::new(e.state(), e.code, "AdmissionError", e.message)
                })
            }
        };
        let operation = context.trace.map(|t| t.child(Stage::Operation));
        let backend = admission.and_then(|target| {
            HostHttp::traced(self.platform, operation.as_ref())
                .map(|http| (http, target))
                .map_err(|e| {
                    Failure::new(
                        FailureState::BeforeDispatch,
                        1,
                        "IOException",
                        e.to_string(),
                    )
                })
        });
        let (report, failure, replies) = if self.record {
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
        let stop = failure.as_ref().and_then(|f| f.stop);
        if let Some(span) = operation {
            if let Some(outcome) = failure
                .as_ref()
                .map_or(Some(true), |f| f.state.trace_outcome())
            {
                span.operation_outcome(outcome);
            }
            finish_span(&span, failure.as_ref().map_or(0, |f| f.code), stop);
        }
        if failure.as_ref().is_some_and(|f| f.state.requires_fence()) {
            on_uncertain();
        }
        let streams = self.report_streams(&report, failure);
        ExecutionOutput {
            streams,
            stop,
            replies,
        }
    }
}

pub fn run_standalone(
    args: &[String],
    cancelled: &std::sync::Arc<AtomicBool>,
    trace: &mut crate::CliTrace,
) -> Result<u8> {
    let mut replies = ActionReplies::None;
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
                replies = output.replies;
                output.streams
            }
            Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
        },
        Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
    };
    crate::bound_output_on_interrupt(cancelled)?;
    let written = crate::write_standalone_output(&stdout, replies.received());
    if !stderr.is_empty() {
        let _ = writeln!(io::stderr().lock(), "{stderr}");
    }
    if let Err(error) = written {
        let _ = writeln!(io::stderr().lock(), "{error:#}");
        return Ok(1);
    }
    Ok(code)
}

pub(super) fn execute(
    flow: &Flow,
    backend: Result<HostHttp, Failure>,
    cancelled: &AtomicBool,
    deadline: Instant,
    can_send: &dyn Fn() -> bool,
    monitor: Option<&video::Monitor>,
) -> (Value, Option<Failure>, ActionReplies) {
    let Input::Inline(prepared) = &flow.input else {
        unreachable!("flow inputs must be prepared")
    };
    let (http, mut failure) = match backend {
        Ok(http) => (Some(http), None),
        Err(error) => (None, Some(error)),
    };
    // Reserve room for step metadata, skipped IDs and duplicated error diagnostics.
    let mut remaining = crate::protocol::OUTPUT * 3 / 4;
    let mut replies = ActionReplies::None;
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
                Ok((result, step_replies)) => {
                    replies.include(step_replies);
                    ("succeeded", "confirmed", result, Value::Null)
                }
                Err(outcome) => {
                    let mut outcome = video::interruption(outcome, monitor);
                    replies.include(outcome.state.replies());
                    let (status, certainty) = outcome.state.flow_status();
                    let report = (status, certainty, outcome.result.take(), outcome.error());
                    failure = Some(outcome);
                    failed_step = Some(id.clone());
                    report
                }
            }
        };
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
        replies,
    )
}

fn perform_step(
    flow: &Flow,
    command: &HostCommand,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: &dyn Fn() -> bool,
) -> Result<(Value, ActionReplies), Failure> {
    if !command.is_action() {
        return observations::read(flow, command, http, deadline, cancelled, can_send)
            .map(|result| (result, ActionReplies::None));
    }
    let readiness = check_health(command.platform(), http, deadline, cancelled);
    if cancelled.load(Ordering::Relaxed) {
        return Err(Failure {
            stop: Some(OperationStop::Cancelled),
            ..Failure::new(
                FailureState::BeforeDispatch,
                1,
                "InterruptedException",
                "Flow execution cancelled",
            )
        });
    }
    if Instant::now() >= deadline {
        return Err(Failure::timeout(
            FailureState::BeforeDispatch,
            "Flow step deadline exceeded",
        ));
    }
    readiness.map_err(|error| Failure {
        stop: error.stop,
        ..Failure::new(
            error.state(),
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
    .map_err(|error| Failure::from_action_http(&error))?;
    classify_response(&raw, deadline).map(|result| (result, ActionReplies::Received))
}

fn classify_response(raw: &[u8], deadline: Instant) -> Result<Value, Failure> {
    let response = action_response(raw).map_err(|error| {
        Failure::new(
            FailureState::UncertainMutation,
            1,
            "CommandExecutionException",
            error.to_string(),
        )
    })?;
    let outcome = match response {
        RpcOutcome::Error(error) => {
            let message = error["message"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(FailureState::ConfirmedAction, 1, "RpcError", message);
            failure.result = json!({"error": error});
            Err(failure)
        }
        RpcOutcome::Result(result) if result["success"] == true => Ok(result),
        RpcOutcome::Result(result) => {
            let message = result["error"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(
                FailureState::ConfirmedAction,
                1,
                "OperationFailure",
                message,
            );
            failure.result = result;
            Err(failure)
        }
    };
    if Instant::now() >= deadline {
        let mut timeout =
            Failure::timeout(FailureState::ConfirmedAction, "Flow step deadline exceeded");
        timeout.result = outcome.unwrap_or_else(|failure| failure.result);
        return Err(timeout);
    }
    outcome
}

#[cfg(test)]
mod tests;
