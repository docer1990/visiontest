use crate::read_operations::{Platform, RpcOutcome, parse_automation_response};
use anyhow::{Result, ensure};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Tap,
    Swipe,
    SwipeDirection,
    Home,
    Back,
    ClearText,
    PressKey,
    DismissKeyboard,
    HandleAlert,
}

impl Action {
    pub fn from_command(command: &str) -> Option<Self> {
        Some(match command {
            "tap_by_coordinates" => Self::Tap,
            "swipe" => Self::Swipe,
            "swipe_direction" => Self::SwipeDirection,
            "press_home" => Self::Home,
            "press_back" => Self::Back,
            "clear_text" => Self::ClearText,
            "press_key" => Self::PressKey,
            "dismiss_keyboard" => Self::DismissKeyboard,
            "handle_alert" => Self::HandleAlert,
            _ => return None,
        })
    }

    pub fn platform_error(self, platform: Platform) -> Option<&'static str> {
        match (self, platform) {
            (Self::Back, Platform::Ios) => Some("'press_back' is only supported on Android."),
            (Self::ClearText, Platform::Ios) => Some("'clear_text' is only supported on Android."),
            (Self::PressKey, Platform::Ios) => Some("'press_key' is only supported on Android."),
            (Self::DismissKeyboard, Platform::Android) => {
                Some("'dismiss_keyboard' is only supported on iOS.")
            }
            (Self::HandleAlert, Platform::Android) => {
                Some("'handle_alert' is only supported on iOS.")
            }
            _ => None,
        }
    }

    pub fn request(self, params: Value) -> Value {
        let method = match self {
            Self::Tap => "ui.tapByCoordinates",
            Self::Swipe => "ui.swipe",
            Self::SwipeDirection => "ui.swipeByDirection",
            Self::Home => "device.pressHome",
            Self::Back => "device.pressBack",
            Self::ClearText => "ui.clearText",
            Self::PressKey => "ui.pressKey",
            Self::DismissKeyboard => "ui.dismissKeyboard",
            Self::HandleAlert => "ui.handleAlert",
        };
        json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1})
    }

    pub fn coordinates(self) -> &'static [&'static str] {
        match self {
            Self::Tap => &["x", "y"],
            Self::Swipe => &["startX", "startY", "endX", "endY"],
            _ => &[],
        }
    }

    pub fn app_scoped(self) -> bool {
        matches!(self, Self::DismissKeyboard | Self::HandleAlert)
    }
}

pub const DIRECTIONS: [&str; 4] = ["up", "down", "left", "right"];
pub const DISTANCES: [&str; 3] = ["short", "medium", "long"];
pub const SPEEDS: [&str; 3] = ["slow", "normal", "fast"];

pub const KEY_ACTIONS: [&str; 5] = ["enter", "tab", "backspace", "delete", "escape"];

pub fn key_params(code: Option<i32>, action: Option<String>) -> Result<Value, String> {
    match (code, action) {
        (Some(code), None) if code >= 0 => Ok(json!({"keyCode": code})),
        (Some(_), None) => Err("keyCode must be nonnegative".into()),
        (None, Some(action)) => {
            let action = action.to_lowercase();
            if KEY_ACTIONS.contains(&action.as_str()) {
                Ok(json!({"action": action}))
            } else {
                Err(format!("action must be one of: {}", KEY_ACTIONS.join(", ")))
            }
        }
        _ => Err("Provide exactly one of keyCode or action".into()),
    }
}

pub fn alert_action(action: &str) -> Result<String, String> {
    let action = action.to_lowercase();
    if matches!(action.as_str(), "accept" | "dismiss") {
        Ok(action)
    } else {
        Err("action must be accept or dismiss".into())
    }
}

pub fn render_action_json(raw: &[u8]) -> Result<String> {
    let output = match action_response(raw)? {
        RpcOutcome::Result(value) => value,
        RpcOutcome::Error(error) => json!({"error": error}),
    };
    Ok(output.to_string())
}

pub fn action_response(raw: &[u8]) -> Result<RpcOutcome> {
    let outcome = parse_automation_response(raw)?;
    if let RpcOutcome::Result(value) = &outcome {
        ensure!(
            value["success"].is_boolean(),
            "Automation result.success must be boolean"
        );
        ensure!(
            value.get("error").is_none_or(Value::is_string),
            "Automation result.error must be string"
        );
    }
    Ok(outcome)
}
