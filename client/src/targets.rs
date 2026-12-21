use crate::actions::{ActionOutput, DIRECTIONS, ElementAction, SPEEDS};
use crate::read_operations::Platform;
use serde_json::{Value, json};

pub(crate) const SELECTORS: [&str; 5] = [
    "text",
    "textContains",
    "resourceId",
    "className",
    "contentDescription",
];

pub(crate) struct Arguments<'a>(pub(crate) Option<&'a Value>);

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

    fn int(&self, key: &str) -> Result<Option<i32>, String> {
        self.get(key)
            .map(|value| {
                integer(value).ok_or_else(|| {
                    format!(
                        "Parameter '{key}' must be an integer, got '{}'",
                        shown(value)
                    )
                })
            })
            .transpose()
    }

    pub(crate) fn timeout(&self) -> Result<i32, String> {
        let timeout = self.int("timeoutMs")?.unwrap_or(10_000);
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

pub(crate) fn integer(value: &Value) -> Option<i32> {
    i32::try_from(value.as_i64()?).ok()
}

pub(crate) const MISSING_SELECTORS: &str = "At least one selector required (text, textContains, resourceId, className, or contentDescription)";
const INPUT_SELECTORS: [&str; 5] = [
    "targetText",
    "targetTextContains",
    "targetResourceId",
    "targetClassName",
    "targetContentDescription",
];

impl Arguments<'_> {
    fn selectors(&self, input: bool) -> Result<Value, String> {
        let mut params = json!({});
        for key in if input { INPUT_SELECTORS } else { SELECTORS } {
            if let Some(value) = self.string(key)? {
                params[key] = json!(value);
            }
        }
        Ok(params)
    }

    pub(crate) fn required_selectors(&self, missing: &str, mcp: bool) -> Result<Value, String> {
        let params = self.selectors(false)?;
        let selectors = params.as_object().unwrap();
        let blank = |value: &Value| value.as_str().unwrap().trim().is_empty();
        if selectors.is_empty() || (!mcp && selectors.values().all(blank)) {
            return Err(missing.into());
        }
        if selectors.values().any(blank) {
            return Err("Element selectors must not be blank".into());
        }
        Ok(params)
    }

    pub(crate) fn scope(
        &self,
        params: &mut Value,
        platform: Platform,
        mcp: bool,
    ) -> Result<(), String> {
        if let Some(bundle) = self.string("bundleId")? {
            let option = if mcp { "bundleId" } else { "--bundle-id" };
            if matches!(platform, Platform::Android) {
                return Err(format!("{option} is only supported on iOS"));
            }
            if bundle.trim().is_empty() {
                return Err(format!("{option} must not be blank"));
            }
            params["bundleId"] = json!(bundle);
        }
        Ok(())
    }

    pub(crate) fn action_params(
        &self,
        platform: Platform,
        kind: ElementAction,
        output: ActionOutput,
    ) -> Result<Value, String> {
        let mcp = output == ActionOutput::Mcp;
        let input = kind == ElementAction::InputText;
        let gesture = matches!(kind, ElementAction::LongPress | ElementAction::DoubleTap);
        let mut params = if !input && !gesture && !mcp {
            self.required_selectors("At least one element selector is required", false)?
        } else {
            self.selectors(input)?
        };
        let targeted = !params.as_object().unwrap().is_empty();
        if !targeted && !gesture && !input {
            return Err(MISSING_SELECTORS.into());
        }
        for (key, input_key) in SELECTORS.into_iter().zip(INPUT_SELECTORS) {
            if params[if input { input_key } else { key }]
                .as_str()
                .is_some_and(|s| s.trim().is_empty())
            {
                return Err(format!("{key} must not be blank"));
            }
        }
        self.scope(&mut params, platform, mcp)?;
        if gesture {
            let (x, y) = (self.int("x")?, self.int("y")?);
            if (x.is_some() || y.is_some()) == targeted {
                return Err("Provide exactly one target: coordinates or selectors".into());
            }
            if !targeted {
                let (Some(x), Some(y)) = (x, y) else {
                    return Err("Both x and y are required".into());
                };
                if x < 0 || y < 0 {
                    return Err("Coordinates must be nonnegative".into());
                }
                if self.get("timeoutMs").is_some() {
                    return Err("timeoutMs is only valid with selectors".into());
                }
                if params.get("bundleId").is_some() {
                    let option = if mcp { "bundleId" } else { "--bundle-id" };
                    return Err(format!("{option} is only valid with selectors"));
                }
                params["x"] = json!(x);
                params["y"] = json!(y);
            }
        } else if self.get("x").is_some() || self.get("y").is_some() {
            return Err("Coordinates are only valid for long_press and double_tap".into());
        }
        if input {
            params["text"] = json!(
                self.string("text")?
                    .ok_or("Missing required parameter 'text'")?
            );
        }
        if kind == ElementAction::Swipe {
            let direction = self
                .string("direction")?
                .ok_or("Missing required parameter 'direction'")?;
            let speed = self.string("speed")?.unwrap_or("normal");
            for (key, value, choices) in [
                ("direction", direction, &DIRECTIONS[..]),
                ("speed", speed, &SPEEDS[..]),
            ] {
                if !choices
                    .iter()
                    .any(|choice| choice.eq_ignore_ascii_case(value))
                {
                    return Err(format!(
                        "Invalid {key} '{value}'. Must be one of: {}",
                        choices.join(", ")
                    ));
                }
                params[key] = json!(value);
            }
            if self.get("timeoutMs").is_some() {
                return Err("swipe_on_element does not accept timeoutMs".into());
            }
        } else if targeted {
            let timeout = self.timeout().map_err(|error| {
                if !mcp && kind == ElementAction::Tap {
                    "--timeout must be between 1 and 30000".into()
                } else {
                    error
                }
            })?;
            params["timeoutMs"] = json!(timeout);
        } else if self.get("timeoutMs").is_some() {
            return Err("timeoutMs is only valid with selectors".into());
        }
        Ok(params)
    }
}
