use crate::actions::has_reserved_number_key;
use crate::compact::Compact;
use crate::read_operations::{Platform, RpcOutcome, parse_automation_response};
use crate::targets::{Arguments, MISSING_SELECTORS, SELECTORS, integer};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub enum InspectionKind {
    Find,
    Interactive,
    Wait { gone: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectionOutput {
    Text,
    Json,
    Mcp,
}

#[derive(Debug)]
pub struct Inspection {
    pub(crate) platform: Platform,
    pub(crate) operation: Operation,
    params: Value,
    pub(crate) output: InspectionOutput,
}

#[derive(Debug)]
pub(crate) enum Operation {
    Find,
    Wait { gone: bool, timeout: Duration },
    Interactive(Option<Compact>),
}

#[derive(Debug, PartialEq)]
pub(crate) enum WaitCompletion<T> {
    Matched(T),
    Failed(T),
}

fn parse_inspection_response(response: &[u8]) -> Result<RpcOutcome> {
    ensure!(
        !has_reserved_number_key(response),
        "Reserved JSON number key"
    );
    parse_automation_response(response)
}

impl Inspection {
    pub fn is_wait(&self) -> bool {
        matches!(self.operation, Operation::Wait { .. })
    }

    pub(crate) fn new(
        platform: Platform,
        kind: InspectionKind,
        arguments: Option<&Value>,
        output: InspectionOutput,
    ) -> Result<Self, String> {
        let args = Arguments(arguments);
        let mut params = json!({});
        let operation = if matches!(kind, InspectionKind::Interactive) {
            let compact = Compact::parse(&args)?;
            if args.flag("includeDisabled")? {
                params["includeDisabled"] = json!(true);
            }
            Operation::Interactive(compact)
        } else {
            let missing = if matches!(kind, InspectionKind::Find) && output != InspectionOutput::Mcp
            {
                "At least one element selector is required"
            } else {
                MISSING_SELECTORS
            };
            params = args.required_selectors(missing, output == InspectionOutput::Mcp)?;
            if let InspectionKind::Wait { gone } = kind {
                Operation::Wait {
                    gone,
                    timeout: Duration::from_millis(args.timeout()? as u64),
                }
            } else {
                Operation::Find
            }
        };
        args.scope(&mut params, platform, output == InspectionOutput::Mcp)?;
        Ok(Self {
            platform,
            operation,
            params,
            output,
        })
    }

    pub(crate) fn request(&self) -> Value {
        let method = match self.operation {
            Operation::Interactive(_) => "ui.getInteractiveElements",
            _ => "ui.findElement",
        };
        json!({"jsonrpc":"2.0", "id":1, "method":method, "params":self.params})
    }

    pub(crate) fn describe(&self) -> String {
        SELECTORS
            .into_iter()
            .chain(["bundleId"])
            .filter_map(|key| {
                self.params[key]
                    .as_str()
                    .map(|value| format!("{key}='{value}'"))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn flow_wait(
        &self,
        response: &[u8],
        gone: bool,
    ) -> Result<Option<WaitCompletion<Value>>> {
        let mut result = self.structured_result(response)?;
        ensure!(
            result.get("success").is_none_or(Value::is_boolean),
            "Automation result.success must be boolean"
        );
        if result["error"].is_object() || result["success"] == false {
            return Ok(Some(WaitCompletion::Failed(result)));
        }
        if let Some(message) = result["error"].as_str() {
            bail!("{message}");
        }
        if result["found"] == gone {
            return Ok(None);
        }
        result["condition"] = json!(if gone { "gone" } else { "appeared" });
        result["satisfied"] = json!(true);
        Ok(Some(WaitCompletion::Matched(result)))
    }

    pub(crate) fn match_wait(&self, response: &[u8], gone: bool) -> Result<Option<String>> {
        let mut result = match parse_inspection_response(response)? {
            RpcOutcome::Error(error) => bail!("Automation server returned an error: {error}"),
            RpcOutcome::Result(result) => result,
        };
        let found = result["found"].as_bool().with_context(|| {
            let prefix = &response[..response.len().min(4096)];
            let text = prefix
                .utf8_chunks()
                .next()
                .map_or("", |chunk| chunk.valid());
            let suffix = if text.len() < response.len() {
                "…"
            } else {
                ""
            };
            format!("findElement response has no boolean 'found' field: {text}{suffix}")
        })?;
        if found == gone {
            return Ok(None);
        }
        let condition = if gone { "gone" } else { "appeared" };
        if self.output != InspectionOutput::Mcp {
            validate_find(self.platform, &result)?;
        }
        Ok(Some(match self.output {
            InspectionOutput::Text => format!("Element {condition}."),
            InspectionOutput::Json => {
                result["condition"] = json!(condition);
                result["satisfied"] = json!(true);
                result.to_string()
            }
            InspectionOutput::Mcp if gone => {
                format!("Element is no longer present ({}).", self.describe())
            }
            InspectionOutput::Mcp => String::from_utf8_lossy(response).into(),
        }))
    }

    pub(crate) fn render(
        &self,
        response: &[u8],
        trace: Option<&crate::trace::Span>,
    ) -> Result<String> {
        if let Operation::Wait { gone, .. } = self.operation {
            return self
                .match_wait(response, gone)?
                .context("Element wait condition not satisfied");
        }
        if self.output != InspectionOutput::Json
            && !matches!(self.operation, Operation::Interactive(Some(_)))
        {
            return Ok(String::from_utf8_lossy(response).into());
        }
        let result = self.structured_result(response)?;
        if let Some(trace) = trace {
            if result["error"].is_object() {
                trace.operation_outcome(false);
            } else if let Some(success) = result["success"].as_bool() {
                trace.operation_outcome(success);
            }
        }
        Ok(result.to_string())
    }

    pub(crate) fn structured_result(&self, response: &[u8]) -> Result<Value> {
        let result = match parse_inspection_response(response)? {
            RpcOutcome::Error(error) => return Ok(json!({"error":error})),
            RpcOutcome::Result(result) => result,
        };
        if let Operation::Interactive(compact) = &self.operation {
            ensure!(
                result.get("error").is_none_or(Value::is_string),
                "Automation result.error must be string"
            );
            ensure!(
                result["success"].is_boolean(),
                "Automation result.success must be boolean"
            );
            ensure!(
                integer(&result["count"]).is_some(),
                "Automation result.count must be integer"
            );
            let elements = result["elements"]
                .as_array()
                .context("Automation result.elements must be an array")?;
            for element in elements {
                ensure!(
                    element.is_object(),
                    "Automation result.elements entries must be objects"
                );
                validate_element(self.platform, element, true)?;
            }
            if let Some(compact) = compact
                && result["success"] == true
            {
                return compact.project(self.platform, elements);
            }
        } else {
            validate_find(self.platform, &result)?;
        }
        Ok(result)
    }
}

fn validate_find(platform: Platform, result: &Value) -> Result<()> {
    ensure!(
        result["found"].is_boolean(),
        "Automation result.found must be boolean"
    );
    validate_element(platform, result, false)?;
    ensure!(
        result.get("error").is_none_or(Value::is_string),
        "Automation result.error must be string"
    );
    Ok(())
}

fn validate_element(platform: Platform, element: &Value, interactive: bool) -> Result<()> {
    for key in [
        "text",
        "resourceId",
        "className",
        "contentDescription",
        "bounds",
        "value",
    ] {
        if key != "value" || matches!(platform, Platform::Ios) {
            ensure!(
                element.get(key).is_none_or(Value::is_string),
                "Automation result.{key} must be string"
            );
        }
    }
    let states = match (platform, interactive) {
        (Platform::Ios, _) => &["isEnabled"][..],
        (Platform::Android, false) => &["isEnabled", "isClickable"],
        (Platform::Android, true) => &[
            "isEnabled",
            "isClickable",
            "isCheckable",
            "isScrollable",
            "isLongClickable",
        ],
    };
    for key in states {
        ensure!(
            element.get(key).is_none_or(Value::is_boolean),
            "Automation result.{key} must be boolean"
        );
    }
    if interactive {
        for key in ["centerX", "centerY"] {
            ensure!(
                element
                    .get(key)
                    .is_none_or(|value| integer(value).is_some()),
                "Automation result.{key} must be integer"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_wait_checks_every_reply_before_deciding_to_poll_again() {
        for gone in [true, false] {
            let inspection = Inspection::new(
                Platform::Ios,
                InspectionKind::Wait { gone },
                Some(&json!({"text":"Save"})),
                InspectionOutput::Text,
            )
            .unwrap();
            let poll = |result: Value| {
                inspection.flow_wait(json!({"result":result}).to_string().as_bytes(), gone)
            };
            for found in [true, false] {
                let failed = json!({"found":found,"success":false});
                assert_eq!(
                    poll(failed.clone()).unwrap(),
                    Some(WaitCompletion::Failed(failed))
                );
                assert!(poll(json!({"found":found,"success":"false"})).is_err());
                assert!(poll(json!({"found":found,"value":42})).is_err());
                assert_eq!(
                    poll(json!({"found":found,"error":"lookup failed"}))
                        .unwrap_err()
                        .to_string(),
                    "lookup failed"
                );
            }
            assert!(poll(json!({"found":"false"})).is_err());
            assert_eq!(poll(json!({"found":gone})).unwrap(), None);
            assert_eq!(
                poll(json!({"found":!gone,"extra":[1,true]})).unwrap(),
                Some(WaitCompletion::Matched(
                    json!({"found":!gone,"extra":[1,true],"satisfied":true,
                    "condition": if gone { "gone" } else { "appeared" }})
                ))
            );
            assert_eq!(
                inspection
                    .flow_wait(br#"{"error":{"code":-1,"message":"blocked"}}"#, gone)
                    .unwrap(),
                Some(WaitCompletion::Failed(
                    json!({"error":{"code":-1,"message":"blocked"}})
                ))
            );
        }
    }

    #[test]
    fn mcp_wait_distinguishes_blank_selectors_from_absent_selectors() {
        let request = |args: Value| {
            Inspection::new(
                Platform::Ios,
                InspectionKind::Wait { gone: false },
                Some(&args),
                InspectionOutput::Mcp,
            )
            .unwrap_err()
        };
        assert_eq!(
            request(json!({"text":" "})),
            "Element selectors must not be blank"
        );
        assert!(request(json!({"bundleId":"app"})).starts_with("At least one selector required"));
    }

    #[test]
    fn mcp_wait_returns_raw_appearance_and_describes_disappearance() {
        let args = json!({"text":"Save", "resourceId":"submit", "bundleId":"app"});
        for gone in [false, true] {
            let inspection = Inspection::new(
                Platform::Ios,
                InspectionKind::Wait { gone },
                Some(&args),
                InspectionOutput::Mcp,
            )
            .unwrap();
            let raw = format!(r#"{{ "result": {{ "found": {} }} }}"#, !gone);
            let result = inspection.render(raw.as_bytes(), None).unwrap();
            assert_eq!(
                result,
                if gone {
                    "Element is no longer present (text='Save', resourceId='submit', bundleId='app')."
                } else {
                    &raw
                }
            );
        }
    }
}
