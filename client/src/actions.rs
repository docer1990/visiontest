use crate::read_operations::{Platform, RpcOutcome, parse_outcome};
use anyhow::{Context, Result, ensure};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value, json};

const ACTION_ID: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionOutput {
    Text,
    Json,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementAction {
    Tap,
    InputText,
    LongPress,
    DoubleTap,
    Swipe,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Element(ElementAction),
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
            "tap_on_element" => Self::Element(ElementAction::Tap),
            "long_press" => Self::Element(ElementAction::LongPress),
            "double_tap" => Self::Element(ElementAction::DoubleTap),
            "input_text" => Self::Element(ElementAction::InputText),
            "swipe_on_element" => Self::Element(ElementAction::Swipe),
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
            Self::Element(ElementAction::Tap) => "ui.tapOnElement",
            Self::Element(ElementAction::InputText) => "ui.inputText",
            Self::Element(ElementAction::LongPress) => "ui.longPress",
            Self::Element(ElementAction::DoubleTap) => "ui.doubleTap",
            Self::Element(ElementAction::Swipe) => "ui.swipeOnElement",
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
        json!({"jsonrpc": "2.0", "method": method, "params": params, "id": ACTION_ID})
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

// Inspect envelope keys before a JSON map can overwrite earlier values.
#[derive(Clone, Copy)]
enum ActionEnvelope {
    Root,
    Result,
    Error,
}

impl<'de> DeserializeSeed<'de> for ActionEnvelope {
    type Value = Map<String, Value>;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ActionEnvelope {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON-RPC action response")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
        let mut body = Map::new();
        while let Some(key) = fields.next_key::<String>()? {
            let outcome_field = match self {
                Self::Root => matches!(key.as_str(), "jsonrpc" | "id" | "result" | "error"),
                Self::Result => matches!(key.as_str(), "success" | "error"),
                Self::Error => matches!(key.as_str(), "code" | "message" | "data"),
            };
            if outcome_field && body.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "Duplicate JSON-RPC field {key}"
                )));
            }
            let value = match (self, key.as_str()) {
                (Self::Root, "result") => Value::Object(fields.next_value_seed(Self::Result)?),
                (Self::Root, "error") => Value::Object(fields.next_value_seed(Self::Error)?),
                _ => fields.next_value()?,
            };
            body.insert(key, value);
        }
        Ok(body)
    }
}

// With arbitrary_precision, serde_json interprets an object with this key as a number.
// Decode strings before Value loses the distinction, including Unicode-escaped keys.
pub fn has_reserved_number_key(mut raw: &[u8]) -> bool {
    if !raw.contains(&b'$') && !raw.contains(&b'\\') {
        return false;
    }
    while let Some(start) = raw.iter().position(|&byte| byte == b'"') {
        let mut strings = serde_json::Deserializer::from_slice(&raw[start..]).into_iter::<String>();
        let Some(Ok(token)) = strings.next() else {
            return false; // The JSON parser will reject the malformed string.
        };
        raw = &raw[start + strings.byte_offset()..];
        if token == "$serde_json::private::Number" && raw.trim_ascii_start().starts_with(b":") {
            return true;
        }
    }
    false
}

// Compare the significant digits and decimal scale separately. Never round
// through f64 or expand an exponent supplied by the backend.
fn matches_action_id(id: &serde_json::Number) -> bool {
    if let Some(integer) = id.as_u64() {
        return integer == ACTION_ID;
    }
    let (mantissa, exponent) = match id.as_str().split_once(['e', 'E']) {
        Some((mantissa, exponent)) => {
            let Ok(exponent) = exponent.parse::<i64>() else {
                return false;
            };
            (mantissa, exponent)
        }
        None => (id.as_str(), 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = whole
        .bytes()
        .chain(fraction.bytes())
        .skip_while(|&d| d == b'0');
    let target = ACTION_ID.to_string();
    let significant = target.trim_end_matches('0');
    if !significant.bytes().all(|d| digits.next() == Some(d)) {
        return false;
    }
    // Each remaining zero shifts the required exponent one place to the left.
    let mut required = fraction.len() as i64 + (target.len() - significant.len()) as i64;
    for digit in digits {
        if digit != b'0' {
            return false;
        }
        required -= 1;
    }
    exponent == required
}

pub(crate) fn parse_response_envelope(raw: &[u8]) -> Result<Map<String, Value>> {
    ensure!(!has_reserved_number_key(raw), "Reserved JSON number key");
    let mut decoder = serde_json::Deserializer::from_slice(raw);
    let body = decoder
        .deserialize_map(ActionEnvelope::Root)
        .context("Malformed automation response")?;
    decoder.end().context("Malformed automation response")?;
    Ok(body)
}

pub fn action_response(raw: &[u8]) -> Result<RpcOutcome> {
    let body = parse_response_envelope(raw)?;
    ensure!(
        body.get("jsonrpc") == Some(&json!("2.0")),
        "Invalid JSON-RPC version"
    );
    let id = body
        .get("id")
        .and_then(Value::as_number)
        .context("Missing or invalid JSON-RPC action ID")?;
    ensure!(matches_action_id(id), "Mismatched JSON-RPC action ID");
    ensure!(
        body.contains_key("result") != body.contains_key("error"),
        "JSON-RPC action response must contain exactly one of result or error"
    );
    let outcome = parse_outcome(body)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_ids_match_by_exact_decimal_value() {
        for id in [
            "1",
            "1.0",
            "1.00",
            "1e0",
            "1E+00",
            "10e-1",
            "0.0100e2",
            "100.00e-2",
        ] {
            let raw = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"success":true}}}}"#);
            assert!(action_response(raw.as_bytes()).is_ok(), "{id}");
        }
        for id in [
            "0",
            "-1",
            "0.1",
            "1e1",
            "1e-1",
            "10e-2",
            "0.99999999999999999",
            "1.00000000000000001",
            "100000000000000001e-17",
            "1e9223372036854775807",
            "1e-9223372036854775808",
            "1e9999999999999999999999",
            r#""1""#,
        ] {
            let raw = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"success":true}}}}"#);
            assert!(action_response(raw.as_bytes()).is_err(), "{id}");
        }
    }

    #[test]
    fn private_number_objects_cannot_confirm_actions() {
        for raw in [
            r#"{"jsonrpc":"2.0","id":{"$serde_json::private::Number":"1"},"result":{"success":true}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":{"$serde_json::private::Number":"2"},"message":"bad"}}"#,
        ] {
            assert!(action_response(raw.as_bytes()).is_err(), "{raw}");
        }
    }
}
