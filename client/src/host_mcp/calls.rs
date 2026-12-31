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
            if result.as_ref().is_err_and(|error| error.uncertain) {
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
                Err(error) if !error.uncertain && Instant::now() >= deadline => {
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
mod tests {
    use super::*;
    use visiontest::trace::Session;

    #[test]
    fn directional_swipe_validates_options_before_dispatch() {
        for key in ["distance", "speed"] {
            let args = json!({"direction":"up", (key):"turbo"});
            assert!(
                action_arguments(Action::SwipeDirection, Some(&args))
                    .unwrap_err()
                    .contains(key)
            );
        }
        let args = json!({"direction":"up","distance":"LoNG","speed":"FAST"});
        assert_eq!(
            action_arguments(Action::SwipeDirection, Some(&args)).unwrap(),
            args
        );
    }

    #[test]
    fn management_schemas_budgets_and_preflight() {
        for (name, timeout) in [
            ("ios_start_automation_server", 200_000),
            ("start_automation_server", 30_000),
            ("stop_automation_server", 30_000),
            ("ios_stop_automation_server", 10_000),
            ("install_automation_server", 10_000),
        ] {
            let Dispatch::ToolCall(_, call) = prepare_call(json!(1), &json!({"name":name})) else {
                panic!("{name}")
            };
            assert_eq!(call.timeout_ms, timeout);
            assert!(call.command.is_action());
        }
        for (name, key) in [
            ("info_app_android", "packageName"),
            ("launch_app_android", "packageName"),
            ("ios_info_app", "bundleId"),
            ("ios_launch_app", "bundleId"),
        ] {
            let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
            assert_eq!(
                tool.schema()["inputSchema"],
                json!({"type":"object","properties":{},"required":[key]})
            );
            for args in [json!({}), json!({key:123}), json!({key:"x..app"})] {
                let Dispatch::Reply(reply) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":args}))
                else {
                    panic!("{name}")
                };
                assert!(reply.to_string().contains("ERR_INVALID_ARG"));
            }
        }
    }

    #[test]
    fn element_action_budgets_and_validation() {
        for (name, args, ms) in [
            ("ios_tap_on_element", json!({"text":"Go"}), 45000),
            ("android_input_text", json!({"text":""}), 45000),
            (
                "android_swipe_on_element",
                json!({"text":"Go","direction":"left"}),
                10000,
            ),
        ] {
            let Dispatch::ToolCall(_, call) =
                prepare_call(json!(1), &json!({"name":name,"arguments":args}))
            else {
                panic!("{name}")
            };
            assert_eq!(call.timeout_ms, ms);
            assert!(call.queue_deadline <= Instant::now() + Duration::from_secs(10));
            assert!(call.command.is_action());
        }
        for (name, args) in [
            ("ios_long_press", json!({"x":1})),
            ("android_double_tap", json!({"x":1,"y":1,"text":"Go"})),
            ("ios_input_text", json!({"text":"","timeoutMs":5})),
        ] {
            let Dispatch::Reply(reply) =
                prepare_call(json!(1), &json!({"name":name,"arguments":args}))
            else {
                panic!("{name}")
            };
            assert!(reply.to_string().contains("ERR_INVALID_ARG"));
        }
    }

    #[test]
    fn invalid_inspection_arguments_reply_before_queueing() {
        for (name, arguments, reason) in [
            (
                "find_element",
                json!({"text":true}),
                "Parameter 'text' must be a string",
            ),
            (
                "ios_find_element",
                json!({"bundleId":"app"}),
                "At least one selector required (text, textContains, resourceId, className, or contentDescription)",
            ),
            (
                "get_interactive_elements",
                json!({"region":"0,0,1,1"}),
                "type, region and includeBounds require compact",
            ),
            (
                "ios_get_interactive_elements",
                json!({"bundleId":" "}),
                "bundleId must not be blank",
            ),
            (
                "wait_for_element",
                json!({"text":"Save", "timeoutMs":0}),
                "timeoutMs must be between 1 and 30000, got 0",
            ),
            (
                "ios_wait_until_gone",
                json!({"bundleId":"app", "resourceId":" "}),
                "Element selectors must not be blank",
            ),
        ] {
            let Dispatch::Reply(reply) =
                prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
            else {
                panic!("{name} queued invalid arguments");
            };
            assert_eq!(reply["result"], invalid_argument(reason), "{name}");
        }
    }

    #[test]
    fn inspection_calls_prepare_native_requests_with_kotlin_budgets() {
        for prefix in ["", "ios_"] {
            for (name, arguments, method, params) in [
                (
                    "find_element",
                    json!({"text":"Save"}),
                    "ui.findElement",
                    json!({"text":"Save"}),
                ),
                (
                    "get_interactive_elements",
                    json!({"compact":true,"type":"Button","includeDisabled":true}),
                    "ui.getInteractiveElements",
                    json!({"includeDisabled":true}),
                ),
            ] {
                let name = format!("{prefix}{name}");
                let Dispatch::ToolCall(_, call) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
                else {
                    panic!("{name} did not queue");
                };
                assert_eq!(call.timeout_ms, 30_000);
                assert_eq!(
                    matches!(call.command.platform(), Platform::Ios),
                    prefix == "ios_"
                );
                let request = call.command.request();
                assert_eq!(request["method"], method);
                assert_eq!(request["params"], params);
            }
        }
    }

    #[test]
    fn trace_distinguishes_rpc_stops_from_failed_readiness_before_tool_deadline() {
        for (code, stop, outcome, uncertain) in [
            (1, OperationStop::Timeout, "timeout", true),
            (1, OperationStop::Cancelled, "cancelled", false),
            (3, OperationStop::Timeout, "thrown", false),
        ] {
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let session = Session::open(&path, "mcp", "test", Instant::now()).unwrap();
            let args = json!({"name":"tap_on_element","arguments":{"text":"Save","timeoutMs":100}});
            let Dispatch::ToolCall(_, mut call) = prepare_call(json!(1), &args) else {
                panic!("expected tap");
            };
            call.trace = session.invocation(call.name, Some(Platform::Android));
            let fences = Fences::default();
            let message = if uncertain {
                "RPC deadline exceeded; action outcome is uncertain, do not replay"
            } else if code == 3 {
                "server unavailable"
            } else {
                "ADB initialization failed: Unable to start ADB [Code: ERR_ADB_INIT]"
            };
            let result = call.run(
                &mut |_, deadline, _, _, _| {
                    assert!(Instant::now() < deadline);
                    Err(OperationFailure {
                        code,
                        stop: Some(stop),
                        message: message.into(),
                        uncertain,
                        received_reply: false,
                        http_status: None,
                        mcp_failure: None,
                    })
                },
                &AtomicBool::new(false),
                &fences,
            );
            assert_eq!(
                result,
                text_result(&format!("Error: {message} [Code: ERR_UNKNOWN]"))
            );
            assert_eq!(
                fences.platform(Platform::Android).load(Ordering::Acquire),
                uncertain
            );
            assert!(session.close());
            let contents = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let events: Vec<Value> = contents
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for name in ["operation", "invocation"] {
                let event = events.iter().find(|e| e["stage"] == name).unwrap();
                assert_eq!(event["outcome"], outcome, "{event}");
                if code == 3 {
                    assert_eq!(event["errorCategory"], "unreachable");
                }
            }
        }
    }

    #[test]
    fn wait_tools_preserve_raw_appearance_and_describe_disappearance() {
        let found = r#"{"jsonrpc":"2.0", "id":1, "result":{"found":true, "extra":42}}"#;
        let absent = r#"{"jsonrpc":"2.0", "id":1, "result":{"found":false}}"#;
        for (prefix, selectors, gone) in [
            (
                "",
                json!({"text":"Save"}),
                "Element is no longer present (text='Save').",
            ),
            (
                "ios_",
                json!({"text":"Save","bundleId":"app"}),
                "Element is no longer present (text='Save', bundleId='app').",
            ),
        ] {
            for (name, raw, expected) in [
                ("wait_for_element", found, found),
                ("wait_until_gone", absent, gone),
            ] {
                let mut arguments = selectors.clone();
                arguments["timeoutMs"] = json!(150);
                let name = format!("{prefix}{name}");
                let Dispatch::ToolCall(_, call) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
                else {
                    panic!("{name} did not queue");
                };
                assert_eq!(call.timeout_ms, 35_000);
                let result = call.run(
                    &mut |command, _, _, _, _| {
                        assert_eq!(command.request()["method"], "ui.findElement");
                        assert_eq!(command.request()["params"], selectors);
                        Ok(command
                            .render(raw.as_bytes(), std::path::Path::new("."))
                            .unwrap())
                    },
                    &AtomicBool::new(false),
                    &Fences::default(),
                );
                assert_eq!(result, text_result(expected), "{name}");
            }
        }
    }

    #[test]
    fn queued_action_keeps_its_execution_budget_but_expires_in_queue() {
        let prepare = || {
            let Dispatch::ToolCall(_, call) =
                prepare_call(json!(1), &json!({"name":"ios_press_home"}))
            else {
                unreachable!()
            };
            call
        };
        let cancelled = AtomicBool::new(false);
        let fences = Fences::default();
        let mut call = prepare();
        call.queue_deadline = Instant::now() + Duration::from_secs(1);
        let start = Instant::now();
        let mut observed = None;
        call.run(
            &mut |_, deadline, _, _, _| {
                observed = Some(deadline);
                Ok("ok".into())
            },
            &cancelled,
            &fences,
        );
        assert!(observed.unwrap() >= start + Duration::from_secs(10));

        let mut expired = prepare();
        expired.queue_deadline = Instant::now();
        let result = expired.run(
            &mut |_, _, _, _, _| panic!("expired action dispatched"),
            &cancelled,
            &fences,
        );
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ERR_TIMEOUT")
        );
        assert!(!fences.platform(Platform::Ios).load(Ordering::Acquire));
    }
}
