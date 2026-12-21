use crate::actions::has_reserved_number_key;
use crate::compact::Compact;
use crate::read_operations::{Platform, RpcOutcome, parse_automation_response};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

const SELECTORS: [&str; 5] = [
    "text",
    "textContains",
    "resourceId",
    "className",
    "contentDescription",
];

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

pub(crate) struct Arguments<'a>(Option<&'a Value>);

impl<'a> Arguments<'a> {
    fn get(&self, key: &str) -> Option<&'a Value> {
        self.0?.get(key)
    }

    pub(crate) fn string(&self, key: &str) -> Result<Option<&'a str>, String> {
        self.get(key)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| format!("Parameter '{key}' must be a string"))
            })
            .transpose()
    }

    pub(crate) fn flag(&self, key: &str) -> Result<bool, String> {
        self.get(key).map_or(Ok(false), |value| {
            value.as_bool().ok_or_else(|| {
                format!(
                    "Parameter '{key}' must be true or false, got '{}'",
                    shown(value)
                )
            })
        })
    }

    fn timeout(&self) -> Result<i32, String> {
        let Some(value) = self.get("timeoutMs") else {
            return Ok(10_000);
        };
        let timeout = integer(value).ok_or_else(|| {
            format!(
                "Parameter 'timeoutMs' must be an integer, got '{}'",
                shown(value)
            )
        })?;
        if !(1..=30_000).contains(&timeout) {
            return Err(format!(
                "timeoutMs must be between 1 and 30000, got {timeout}"
            ));
        }
        Ok(timeout)
    }
}

fn shown(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn integer(value: &Value) -> Option<i32> {
    i32::try_from(value.as_i64()?).ok()
}

fn parse_inspection_response(response: &[u8]) -> Result<RpcOutcome> {
    ensure!(
        !has_reserved_number_key(response),
        "Reserved JSON number key"
    );
    parse_automation_response(response)
}

impl Inspection {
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
            let mut present = false;
            let mut blank = false;
            for key in SELECTORS {
                if let Some(value) = args.string(key)? {
                    let empty = value.trim().is_empty();
                    blank |= empty;
                    present |= !empty || output == InspectionOutput::Mcp;
                    params[key] = json!(value);
                }
            }
            if !present {
                let message = if matches!(kind, InspectionKind::Find)
                    && output != InspectionOutput::Mcp
                {
                    "At least one element selector is required"
                } else {
                    "At least one selector required (text, textContains, resourceId, className, or contentDescription)"
                };
                return Err(message.into());
            }
            if blank {
                return Err("Element selectors must not be blank".into());
            }
            if let InspectionKind::Wait { gone } = kind {
                Operation::Wait {
                    gone,
                    timeout: Duration::from_millis(args.timeout()? as u64),
                }
            } else {
                Operation::Find
            }
        };
        if let Some(bundle) = args.string("bundleId")? {
            let option = if output == InspectionOutput::Mcp {
                "bundleId"
            } else {
                "--bundle-id"
            };
            if matches!(platform, Platform::Android) {
                return Err(format!("{option} is only supported on iOS"));
            }
            if bundle.trim().is_empty() {
                return Err(format!("{option} must not be blank"));
            }
            params["bundleId"] = json!(bundle);
        }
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

    pub(crate) fn render(&self, response: &[u8]) -> Result<String> {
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
        let result = match parse_inspection_response(response)? {
            RpcOutcome::Error(error) => return Ok(json!({"error":error}).to_string()),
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
                return Ok(compact.project(self.platform, elements)?.to_string());
            }
        } else {
            validate_find(self.platform, &result)?;
        }
        Ok(result.to_string())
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
            let result = inspection.render(raw.as_bytes()).unwrap();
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
