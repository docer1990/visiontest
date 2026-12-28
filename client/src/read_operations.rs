use crate::trace::{Metric, Span, Stage};
use anyhow::{Context, Result, ensure};
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, Engine};
use serde_json::{Map, Value, json};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub enum ReadOperation<'a> {
    DeviceInfo,
    Screenshot,
    Hierarchy(Option<&'a str>),
}

impl ReadOperation<'_> {
    pub fn request(self) -> Value {
        let (method, params) = match self {
            Self::DeviceInfo => ("device.getInfo", json!({})),
            Self::Screenshot => ("ui.screenshot", json!({})),
            Self::Hierarchy(bundle_id) => (
                "ui.dumpHierarchy",
                bundle_id.map_or_else(|| json!({}), |id| json!({"bundleId": id})),
            ),
        };
        json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1})
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RpcOutcome {
    Result(Value),
    Error(Value),
}

pub fn device_info(platform: Platform, response: &[u8]) -> Result<RpcOutcome> {
    let outcome = parse_automation_response(response)?;
    if let RpcOutcome::Result(result) = &outcome {
        validate_device_info(platform, result)?;
    }
    Ok(outcome)
}

pub fn parse_automation_response(response: &[u8]) -> Result<RpcOutcome> {
    parse_outcome(serde_json::from_slice(response).context("Malformed automation response")?)
}

pub(crate) fn parse_outcome(mut body: Map<String, Value>) -> Result<RpcOutcome> {
    if let Some(error) = body.remove("error").filter(|error| !error.is_null()) {
        ensure!(
            !body.contains_key("result")
                && integer(&error["code"]).is_some()
                && error.get("message").and_then(Value::as_str).is_some(),
            "Invalid automation error response"
        );
        return Ok(RpcOutcome::Error(error));
    }
    let result = body
        .remove("result")
        .filter(Value::is_object)
        .context("Automation response has no result object")?;
    Ok(RpcOutcome::Result(result))
}

fn integer(value: &Value) -> Option<i32> {
    i32::try_from(value.as_i64()?).ok()
}

fn validate_device_info(platform: Platform, result: &Value) -> Result<()> {
    ensure!(
        result["success"].is_boolean(),
        "Automation result.success must be boolean"
    );
    for field in ["displayWidth", "displayHeight", "displayRotation"] {
        ensure!(
            integer(&result[field]).is_some(),
            "Automation result.{field} must be integer"
        );
    }
    ensure!(
        result["productName"].is_string(),
        "Automation result.productName must be string"
    );
    match platform {
        Platform::Android => ensure!(
            integer(&result["sdkVersion"]).is_some(),
            "Automation result.sdkVersion must be integer"
        ),
        Platform::Ios => ensure!(
            result["osVersion"].is_string(),
            "Automation result.osVersion must be string"
        ),
    }
    ensure!(
        result.get("error").is_none_or(Value::is_string),
        "Automation result.error must be string"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum Platform {
    Android,
    Ios,
}

impl Platform {
    fn label(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::Ios => "iOS",
        }
    }

    fn outdated_artifact(self) -> String {
        let platform = self.label();
        let artifact = match self {
            Self::Android => "APK",
            Self::Ios => "bundle",
        };
        format!(
            "outdated {platform} automation server {artifact} — rebuild from source or update the installed {artifact}."
        )
    }
}

#[derive(Debug)]
pub enum ScreenshotError {
    Malformed(String),
    Rpc(String),
    Capture(String),
    InvalidPayload(String),
    Persistence(String),
}

impl fmt::Display for ScreenshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(message)
            | Self::Rpc(message)
            | Self::Capture(message)
            | Self::InvalidPayload(message)
            | Self::Persistence(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ScreenshotError {}

pub(crate) fn screenshot_target(cwd: &Path, output: &str) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in cwd.join(output).components() {
        if component == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component);
        }
    }
    normalized
}

pub fn save_screenshot(
    platform: Platform,
    response: &[u8],
    target: &Path,
) -> Result<(), ScreenshotError> {
    save_screenshot_traced(platform, response, target, None)
}

fn screenshot_stage<T>(
    parent: Option<&Span>,
    stage: Stage,
    run: impl FnOnce(Option<&Span>) -> Result<T, ScreenshotError>,
) -> Result<T, ScreenshotError> {
    let span = parent.map(|parent| parent.child(stage));
    let result = run(span.as_ref());
    if let Some(span) = span {
        span.operation_outcome(result.is_ok());
        span.finish(0);
    }
    result
}

pub(crate) fn save_screenshot_traced(
    platform: Platform,
    response: &[u8],
    target: &Path,
    trace: Option<&Span>,
) -> Result<(), ScreenshotError> {
    let png = screenshot_stage(trace, Stage::ScreenshotParse, |_| {
        screenshot_payload(platform, response)
    })?;
    let bytes = screenshot_stage(trace, Stage::ScreenshotDecode, |span| {
        let bytes = decode_screenshot(platform, png)?;
        if let Some(span) = span {
            span.metric(Metric::DecodedBytes, bytes.len() as u64);
        }
        Ok(bytes)
    })?;
    screenshot_stage(trace, Stage::ScreenshotWrite, |_| {
        write_screenshot(target, &bytes)
    })
}

fn decode_screenshot(platform: Platform, png: String) -> Result<Vec<u8>, ScreenshotError> {
    // The existing Java decoder accepts omitted padding and nonzero final discarded bits.
    let padding = if png.ends_with('=') {
        DecodePaddingMode::RequireCanonical
    } else {
        DecodePaddingMode::RequireNone
    };
    let decoder = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(padding)
            .with_decode_allow_trailing_bits(true),
    );
    decoder.decode(png).map_err(|error| {
        let platform = platform.label();
        ScreenshotError::InvalidPayload(format!(
            "Screenshot failed: {platform} automation server returned invalid base64 PNG data ({error})."
        ))
    })
}

fn screenshot_payload(platform: Platform, response: &[u8]) -> Result<String, ScreenshotError> {
    let label = platform.label();
    let mut body: Map<String, Value> = serde_json::from_slice(response).map_err(|error| {
        ScreenshotError::Malformed(format!(
            "Screenshot failed: unable to parse response from {label} automation server ({error})."
        ))
    })?;
    if let Some(error) = body.remove("error").filter(|error| !error.is_null()) {
        return Err(screenshot_rpc_error(platform, &error));
    }
    let mut result = match body.remove("result") {
        None | Some(Value::Null) => return Err(malformed("response missing 'result' object.")),
        Some(Value::Object(result)) => result,
        Some(_) => return Err(malformed("response 'result' is not a JSON object.")),
    };
    match result.get("success") {
        Some(Value::Bool(true)) => (),
        Some(Value::Bool(false)) => {
            let error = error_message(result.get("error"));
            return Err(ScreenshotError::Capture(format!(
                "Screenshot failed on the {label} automation server: {error}"
            )));
        }
        Some(value) if value.is_string() || value.is_number() => {
            return Err(malformed(format!(
                "response 'result.success' is not a boolean (got: {value})."
            )));
        }
        _ => {
            return Err(malformed(
                "response 'result' has a missing or non-primitive 'success' field.",
            ));
        }
    }
    match result.remove("pngBase64") {
        Some(Value::String(png)) if !png.is_empty() => Ok(png),
        None | Some(Value::Null | Value::String(_)) => Err(malformed(format!(
            "response missing 'pngBase64'. This may indicate an {}",
            platform.outdated_artifact()
        ))),
        Some(value) => Err(malformed(format!(
            "response 'result.pngBase64' is not a string (got: {value})."
        ))),
    }
}

fn malformed(message: impl fmt::Display) -> ScreenshotError {
    ScreenshotError::Malformed(format!("Screenshot failed: {message}"))
}

fn error_message(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("unknown error")
}

fn screenshot_rpc_error(platform: Platform, error: &Value) -> ScreenshotError {
    let label = platform.label();
    if !error.is_object() {
        return malformed(format!(
            "{label} automation server returned a malformed error envelope."
        ));
    }
    let message = error_message(error.get("message"));
    ScreenshotError::Rpc(match integer(&error["code"]) {
        Some(-32601) => format!(
            "Screenshot failed: the {label} automation server does not recognize 'ui.screenshot' (JSON-RPC methodNotFound). This indicates an {}",
            platform.outdated_artifact()
        ),
        Some(code) => {
            format!(
                "Screenshot failed: {label} automation server returned error ({code}): {message}"
            )
        }
        None => {
            format!("Screenshot failed: {label} automation server returned an error: {message}")
        }
    })
}

fn write_screenshot(target: &Path, bytes: &[u8]) -> Result<(), ScreenshotError> {
    let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Err(ScreenshotError::Persistence(format!(
            "Screenshot failed: cannot determine parent directory for {}.",
            target.display()
        )));
    };
    fs::create_dir_all(parent).map_err(|error| {
        ScreenshotError::Persistence(format!(
            "Screenshot failed: unable to create parent directory {} ({error}).",
            parent.display()
        ))
    })?;

    let temporary = parent.join(format!(".visiontest-{}.png.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| {
            ScreenshotError::Persistence(format!(
                "Screenshot failed: unable to create temp file in {} ({error}).",
                parent.display()
            ))
        })?;

    let finalize = || -> io::Result<()> {
        file.write_all(bytes)?;
        drop(file);
        fs::rename(&temporary, target)
    };
    finalize().map_err(|error| {
        let _ = fs::remove_file(temporary);
        ScreenshotError::Persistence(format!(
            "Screenshot failed: unable to write PNG to {} ({error}).",
            target.display()
        ))
    })
}
