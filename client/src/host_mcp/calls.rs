use super::catalog::{TOOLS, ToolOperation};
use super::{Dispatch, failure, success};
use crate::host_daemon::Fences;
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::actions::{
    Action, DIRECTIONS, DISTANCES, ElementAction, SPEEDS, alert_action, key_params,
};
use visiontest::host_cli::HostCommand;
use visiontest::host_operations::{OperationFailure, OperationStop};
use visiontest::inspection::{InspectionKind, InspectionOutput};
use visiontest::management::Kind;
use visiontest::read_operations::Platform;
use visiontest::trace::{Span, Stage};

pub(super) struct PreparedCall {
    pub(super) trace: Option<Span>,
    command: HostCommand,
    name: &'static str,
    timeout_ms: u64,
    pub(super) queue_deadline: Instant,
}

impl PreparedCall {
    fn queue_budget_ms(command: &HostCommand, timeout_ms: u64) -> u64 {
        if command.is_action() {
            10_000
        } else {
            timeout_ms
        }
    }

    fn timeout_message(name: &str, timeout_ms: u64) -> String {
        format!(
            "Operation timed out: Tool '{name}' timed out after {timeout_ms}ms [Code: ERR_TIMEOUT]"
        )
    }

    pub(super) fn queue_timeout_result(&self) -> Value {
        text_result(&Self::timeout_message(
            self.name,
            Self::queue_budget_ms(&self.command, self.timeout_ms),
        ))
    }

    pub(super) fn run(
        self,
        execute: &mut impl FnMut(
            HostCommand,
            Instant,
            &AtomicBool,
            bool,
            Option<&Span>,
        ) -> Result<String, OperationFailure>,
        cancelled: &AtomicBool,
        fences: &Fences,
    ) -> Value {
        let platform = self.command.platform();
        let fence = fences.platform(platform);
        let action = self.command.is_action();
        let started = Instant::now();
        let fenced = fence.load(Ordering::Acquire);
        let text = if action && fenced {
            if let Some(span) = &self.trace {
                span.finish(1);
            }
            visiontest::management::MCP_FENCED.into()
        } else if started >= self.queue_deadline {
            if let Some(span) = &self.trace {
                span.timeout();
            }
            Self::timeout_message(
                self.name,
                Self::queue_budget_ms(&self.command, self.timeout_ms),
            )
        } else {
            // Record dispatch uncertainty even when the worker suppresses a cancelled reply.
            let deadline = if action {
                started + Duration::from_millis(self.timeout_ms)
            } else {
                self.queue_deadline
            };
            let operation = self.trace.as_ref().map(|t| t.child(Stage::Operation));
            let result = execute(
                self.command,
                deadline,
                cancelled,
                fenced,
                operation.as_ref(),
            );
            let error = result.as_ref().err();
            let code = error.map_or(0, |e| e.code);
            let stop = if cancelled.load(Ordering::Acquire) {
                Some(OperationStop::Cancelled)
            } else {
                // A failed readiness probe is translated into an unreachable server.
                error
                    .filter(|e| e.code != 3)
                    .and_then(|e| e.stop)
                    .or_else(|| {
                        (error.is_some() && Instant::now() >= deadline)
                            .then_some(OperationStop::Timeout)
                    })
            };
            for span in operation.iter().chain(self.trace.iter()) {
                crate::host_dispatch::finish_span(span, code, stop);
            }
            if result
                .as_ref()
                .is_err_and(|error| error.state().requires_fence())
            {
                fence.store(true, Ordering::Release);
            }
            match result {
                Ok(text) => text,
                Err(OperationFailure {
                    mcp_failure: Some(kind),
                    message,
                    ..
                }) => kind.render(&message),
                Err(error) if fenced && error.message == visiontest::management::MCP_FENCED => {
                    error.message
                }
                Err(error) if !error.state().requires_fence() && Instant::now() >= deadline => {
                    Self::timeout_message(self.name, self.timeout_ms)
                }
                Err(error) if error.code == 4 => match platform {
                    Platform::Android => "No Android device available [Code: ERR_NO_DEVICE]".into(),
                    Platform::Ios => format!(
                        "No iOS simulator available: {} [Code: ERR_NO_SIMULATOR]",
                        error.message
                    ),
                },
                Err(error) if error.code == 2 => format!(
                    "Invalid argument: {} [Code: ERR_INVALID_ARG]",
                    error.message
                ),
                Err(error) => match error.http_status {
                    Some(status) => format!(
                        "Command execution failed (code: {status}): {} [Code: ERR_CMD_FAILED]",
                        error.message
                    ),
                    None => format!("Error: {} [Code: ERR_UNKNOWN]", error.message),
                },
            }
        };
        text_result(&text)
    }
}

pub(super) fn prepare_call(id: Value, params: &Value) -> Dispatch {
    let invalid = |message| Dispatch::Reply(failure(id.clone(), -32603, message));
    let Some(name) = params["name"].as_str() else {
        return invalid(
            "Field 'name' is required for type with serial name 'io.modelcontextprotocol.kotlin.sdk.CallToolRequest', but it was missing",
        );
    };
    let arguments = params.get("arguments");
    if let Some(value) = arguments.filter(|value| !value.is_object()) {
        let kind = match value {
            Value::Null => "JsonNull",
            Value::Array(_) => "JsonArray",
            _ => "JsonLiteral",
        };
        return invalid(&format!(
            "Expected JsonObject, but had {kind} as the serialized body of kotlin.collections.LinkedHashMap at element: $.arguments\nJSON input: {value}"
        ));
    }
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        return invalid(&format!("Tool not found: {name}"));
    };
    let optional_string = |key| match arguments.and_then(|arguments| arguments.get(key)) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("Parameter '{key}' must be a string")),
        None => Ok(None),
    };
    let invalid_argument_reply =
        |message: &str| Dispatch::Reply(success(&id, invalid_argument(message)));
    let (command, timeout_ms) = match tool.operation {
        ToolOperation::Management(kind) => {
            let platform = tool.platform;
            let id = if let Some(key) = kind.id_key(platform) {
                match optional_string(key) {
                    Ok(Some(value)) => Some(value),
                    Ok(None) => {
                        return invalid_argument_reply(&format!(
                            "Missing required parameter '{key}'"
                        ));
                    }
                    Err(message) => return invalid_argument_reply(&message),
                }
            } else {
                None
            };
            let op = match kind.prepare(platform, id.as_deref()) {
                Ok(op) => op,
                Err(message) => return invalid_argument_reply(&message),
            };
            let timeout = match (platform, kind) {
                (Platform::Ios, Kind::Start) => 200_000,
                (Platform::Android, Kind::Start | Kind::Stop) => 30_000,
                _ => 10_000,
            };
            (
                HostCommand::Management {
                    platform,
                    op,
                    json: false,
                },
                timeout,
            )
        }
        ToolOperation::Inspection(kind) => {
            let command = match HostCommand::inspection(
                tool.platform,
                kind,
                arguments,
                InspectionOutput::Mcp,
            ) {
                Ok(command) => command,
                Err(message) => return invalid_argument_reply(&message),
            };
            let timeout_ms = match kind {
                InspectionKind::Wait { .. } => 35_000,
                InspectionKind::Find | InspectionKind::Interactive => 30_000,
            };
            (command, timeout_ms)
        }
        ToolOperation::Screenshot => {
            let output = match optional_string("outputPath") {
                Ok(Some(path)) if path.contains('\0') => {
                    return invalid_argument_reply("Invalid screenshot output path");
                }
                Ok(output) => output,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                HostCommand::Screenshot {
                    platform: tool.platform,
                    output,
                },
                30_000,
            )
        }
        ToolOperation::Hierarchy => {
            let bundle_id = match tool.platform {
                Platform::Android
                    if arguments.is_some_and(|args| args.get("bundleId").is_some()) =>
                {
                    return invalid_argument_reply("bundleId is only supported on iOS");
                }
                Platform::Android => None,
                Platform::Ios => match optional_string("bundleId") {
                    Ok(Some(id)) if id.trim().is_empty() => {
                        return invalid_argument_reply("bundleId must not be blank");
                    }
                    Ok(bundle_id) => bundle_id,
                    Err(message) => return invalid_argument_reply(&message),
                },
            };
            (
                HostCommand::Hierarchy {
                    platform: tool.platform,
                    bundle_id,
                },
                30_000,
            )
        }
        ToolOperation::Action(Action::Element(kind)) => {
            let command = match HostCommand::element_action(
                tool.platform,
                kind,
                arguments,
                visiontest::actions::ActionOutput::Mcp,
            ) {
                Ok(command) => command,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                command,
                if kind == ElementAction::Swipe {
                    10_000
                } else {
                    45_000
                },
            )
        }
        ToolOperation::Action(action) => {
            let params = match action_arguments(action, arguments) {
                Ok(params) => params,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                HostCommand::Action {
                    platform: tool.platform,
                    action,
                    params,
                    output: visiontest::actions::ActionOutput::Mcp,
                },
                10_000,
            )
        }
        ToolOperation::DeviceInfo => (
            HostCommand::DeviceInfo {
                platform: tool.platform,
                json: false,
            },
            10_000,
        ),
    };
    let queue_ms = PreparedCall::queue_budget_ms(&command, timeout_ms);
    Dispatch::ToolCall(
        id,
        PreparedCall {
            trace: None,
            command,
            name: tool.name,
            timeout_ms,
            queue_deadline: Instant::now() + Duration::from_millis(queue_ms),
        },
    )
}

fn action_arguments(action: Action, arguments: Option<&Value>) -> Result<Value, String> {
    let get = |key| arguments.and_then(|arguments| arguments.get(key));
    let string = |key| match get(key) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("Parameter '{key}' must be a string")),
        None => Ok(None),
    };
    let integer = |key| {
        get(key)
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        let shown = value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_owned);
                        format!("Parameter '{key}' must be an integer, got '{shown}'")
                    })
            })
            .transpose()
    };

    let mut params = Map::new();
    for &key in action.coordinates() {
        let value = integer(key)?.ok_or_else(|| format!("Missing required parameter '{key}'"))?;
        params.insert(key.into(), json!(value));
    }
    match action {
        Action::Swipe => {
            let steps = integer("steps")?.unwrap_or(20);
            if steps <= 0 {
                return Err("steps must be positive".into());
            }
            params.insert("steps".into(), json!(steps));
        }
        Action::SwipeDirection => {
            let direction = string("direction")?.ok_or("Missing required parameter 'direction'")?;
            if !DIRECTIONS.contains(&direction.to_lowercase().as_str()) {
                return Err(format!(
                    "Invalid direction '{direction}'. Must be one of: {}",
                    DIRECTIONS.join(", ")
                ));
            }
            params.insert("direction".into(), json!(direction));
            for (key, choices, default) in [
                ("distance", DISTANCES, "medium"),
                ("speed", SPEEDS, "normal"),
            ] {
                let value = string(key)?.unwrap_or_else(|| default.into());
                if !choices
                    .iter()
                    .any(|choice| choice.eq_ignore_ascii_case(&value))
                {
                    return Err(format!(
                        "Invalid {key} '{value}'. Must be one of: {}",
                        choices.join(", ")
                    ));
                }
                params.insert(key.into(), json!(value));
            }
        }
        Action::ClearText
            if arguments
                .and_then(Value::as_object)
                .is_some_and(|obj| !obj.is_empty()) =>
        {
            return Err("android_clear_text does not accept arguments".into());
        }
        Action::PressKey => {
            if get("bundleId").is_some() {
                return Err("Android interactions do not support bundleId".into());
            }
            return key_params(integer("keyCode")?, string("action")?);
        }
        Action::HandleAlert => {
            let action = string("action")?.ok_or("Missing required parameter 'action'")?;
            params.insert("action".into(), json!(alert_action(&action)?));
            if let Some(label) = string("buttonLabel")? {
                if label.trim().is_empty() {
                    return Err("buttonLabel must not be blank".into());
                }
                params.insert("buttonLabel".into(), json!(label));
            }
        }
        _ => (),
    }
    if action.app_scoped()
        && let Some(bundle) = string("bundleId")?
    {
        if bundle.trim().is_empty() {
            return Err("bundleId must not be blank".into());
        }
        params.insert("bundleId".into(), json!(bundle));
    }
    Ok(Value::Object(params))
}

fn invalid_argument(message: &str) -> Value {
    text_result(&format!(
        "Invalid argument: {message} [Code: ERR_INVALID_ARG]"
    ))
}

fn text_result(text: &str) -> Value {
    json!({"content":[{"type":"text", "text":text}], "isError":false, "_meta":{}})
}

#[cfg(test)]
mod tests;
