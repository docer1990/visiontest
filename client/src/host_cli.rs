use crate::actions::{
    Action, ActionOutput, DIRECTIONS, DISTANCES, ElementAction, SPEEDS, alert_action, key_params,
};
use crate::inspection::{Inspection, InspectionKind, InspectionOutput};
use crate::management::{Kind, Operation};
use crate::read_operations::Platform;
use serde_json::{Map, Value, json};

#[derive(Debug)]
pub enum HostCommand {
    Management {
        platform: Platform,
        op: Operation,
        json: bool,
    },
    Inspection(Inspection),
    Action {
        platform: Platform,
        action: Action,
        params: Value,
        output: ActionOutput,
    },
    DeviceInfo {
        platform: Platform,
        json: bool,
    },
    Hierarchy {
        platform: Platform,
        bundle_id: Option<String>,
    },
    Screenshot {
        platform: Platform,
        output: Option<String>,
    },
}

#[derive(Debug)]
pub struct ParseFailure {
    pub code: u8,
    pub message: String,
}

impl std::fmt::Display for ParseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ParseFailure {}

impl From<String> for ParseFailure {
    fn from(message: String) -> Self {
        Self { code: 2, message }
    }
}

impl From<&str> for ParseFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

pub fn parse_command(arguments: &[String]) -> Result<HostCommand, ParseFailure> {
    let (command, options) = arguments.split_first().ok_or("missing command")?;
    parse(command, options, None)
}

pub fn parse_flow_step(
    command: &str,
    options: &[String],
    platform: Platform,
) -> Result<HostCommand, ParseFailure> {
    parse(command, options, Some(platform))
}

fn parse(
    command: &str,
    options: &[String],
    flow_platform: Option<Platform>,
) -> Result<HostCommand, ParseFailure> {
    let action = Action::from_command(command);
    let management = if flow_platform.is_none() {
        Kind::from_command(command)
    } else {
        None
    };
    let mut inspection = if flow_platform.is_none() || command == "wait_for_element" {
        inspection_kind(command)
    } else {
        None
    };
    let mut arguments = json!({});
    if action.is_none()
        && management.is_none()
        && inspection.is_none()
        && !matches!(
            command,
            "get_device_info" | "screenshot" | "get_ui_hierarchy"
        )
    {
        return Err(format!("no such command {command}").into());
    }
    let mut platform = flow_platform;
    let mut json = false;
    let mut output = None;
    let mut bundle_id = None;
    let mut options = options.iter().map(String::as_str);
    let mut positional = Vec::new();
    let mut steps = 20;
    let mut button_label = None;
    let mut swipe = None;
    let mut end_options = false;
    while let Some(argument) = options.next() {
        if end_options {
            positional.push(argument);
            continue;
        }
        if argument == "--" && (action.is_some() || management.is_some()) {
            end_options = true;
            continue;
        }
        let (option, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(option, value)| (option, Some(value)));
        if flow_platform.is_some() && matches!(option, "--platform" | "-p" | "--json") {
            return Err(format!("Flow steps cannot specify {option}").into());
        }
        if let Some(key) = element_option(inspection, action, option) {
            let value = inline
                .or_else(|| options.next())
                .ok_or_else(|| format!("option {option} requires a value"))?;
            arguments[key] = if matches!(key, "timeoutMs" | "x" | "y") {
                json!(value.parse::<i32>().map_err(|_| format!(
                    "invalid value for {option}: {value} is not a valid integer"
                ))?)
            } else {
                json!(value)
            };
            continue;
        }
        match option {
            "-p" | "--platform" => {
                let value = inline
                    .or_else(|| options.next())
                    .ok_or_else(|| format!("option {option} requires a value"))?;
                platform = Some(match value {
                    "android" => Platform::Android,
                    "ios" => Platform::Ios,
                    _ => {
                        return Err(format!(
                            "invalid value for {option}: invalid choice: {value}. (choose from android, ios)"
                        ).into());
                    }
                });
            }
            "--json"
                if (management.is_some_and(Kind::accepts_json)
                    || command == "get_device_info"
                    || action.is_some()
                    || inspection.is_some())
                    && inline.is_none() =>
            {
                json = true
            }
            "--gone"
                if matches!(inspection, Some(InspectionKind::Wait { .. })) && inline.is_none() =>
            {
                inspection = Some(InspectionKind::Wait { gone: true });
            }
            "--include-disabled" | "--include-bounds" | "--compact"
                if matches!(inspection, Some(InspectionKind::Interactive)) && inline.is_none() =>
            {
                let key = match option {
                    "--include-disabled" => "includeDisabled",
                    "--include-bounds" => "includeBounds",
                    _ => "compact",
                };
                arguments[key] = json!(true);
            }
            "--output" if command == "screenshot" => {
                let value = inline
                    .or_else(|| options.next())
                    .ok_or("option --output requires a value")?;
                if value.contains('\0') {
                    return Err("invalid screenshot output path".into());
                }
                output = Some(value.to_owned());
            }
            "--bundle-id"
                if command == "get_ui_hierarchy" || action.is_some_and(Action::app_scoped) =>
            {
                let value = inline
                    .or_else(|| options.next())
                    .ok_or("option --bundle-id requires a value")?;
                bundle_id = Some(value.to_owned());
            }
            "--steps" if matches!(action, Some(Action::Swipe)) => {
                let value = inline
                    .or_else(|| options.next())
                    .ok_or("option --steps requires a value")?;
                steps = value.parse::<i32>().map_err(|_| {
                    format!("invalid value for --steps: {value} is not a valid integer")
                })?;
            }
            "--distance" | "--speed" if matches!(action, Some(Action::SwipeDirection)) => {
                let (distance, speed) = swipe.get_or_insert(("medium", "normal"));
                let value = inline
                    .or_else(|| options.next())
                    .ok_or_else(|| format!("option {option} requires a value"))?;
                if option == "--distance" {
                    *distance = choice(option, value, &DISTANCES)?;
                } else {
                    *speed = choice(option, value, &SPEEDS)?;
                }
            }
            "--button-label" if matches!(action, Some(Action::HandleAlert)) => {
                button_label = Some(
                    inline
                        .or_else(|| options.next())
                        .ok_or("option --button-label requires a value")?,
                );
            }
            _ if management.is_some() && !argument.starts_with('-') => positional.push(argument),
            _ if action.is_some()
                && (!argument.starts_with('-') || argument.parse::<i32>().is_ok()) =>
            {
                positional.push(argument);
            }
            option if option.starts_with('-') => {
                return Err(format!("no such option {option}").into());
            }
            _ => return Err(format!("unexpected argument {argument}").into()),
        }
    }
    let platform = platform.ok_or("missing option --platform")?;
    if let Some(kind) = management {
        if kind == Kind::Install && matches!(platform, Platform::Ios) {
            return Err(ParseFailure {
                code: 5,
                message: "'install_automation_server' is only supported on Android.".into(),
            });
        }
        let count = usize::from(kind.id_key(platform).is_some());
        if let Some(extra) = positional.get(count) {
            return Err(format!("unexpected argument {extra}").into());
        }
        let op = kind.prepare(platform, positional.first().copied())?;
        return Ok(HostCommand::Management { platform, op, json });
    }
    if let Some(kind) = inspection {
        let output = if json {
            InspectionOutput::Json
        } else {
            InspectionOutput::Text
        };
        return Ok(HostCommand::inspection(
            platform,
            kind,
            Some(&arguments),
            output,
        )?);
    }
    if let Some(action) = action {
        if let Some(message) = action.platform_error(platform) {
            return Err(ParseFailure {
                code: 5,
                message: message.into(),
            });
        }
        let output = if json {
            ActionOutput::Json
        } else {
            ActionOutput::Text
        };
        if let Action::Element(kind) = action {
            match (kind, positional.as_slice()) {
                (ElementAction::InputText, [text]) => arguments["text"] = json!(text),
                (ElementAction::Swipe, [direction]) => {
                    let errors = [
                        choice("<DIRECTION>", direction, &DIRECTIONS).err(),
                        arguments["speed"]
                            .as_str()
                            .and_then(|speed| choice("--speed", speed, &SPEEDS).err()),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                    if !errors.is_empty() {
                        return Err(errors.join("\n").into());
                    }
                    arguments["direction"] = json!(direction);
                }
                (ElementAction::InputText, []) => return Err("missing argument text".into()),
                (ElementAction::Swipe, []) => return Err("missing argument direction".into()),
                (_, []) => (),
                (_, extras) => {
                    return Err(format!("unexpected argument {}", extras.last().unwrap()).into());
                }
            }
            return Ok(HostCommand::element_action(
                platform,
                kind,
                Some(&arguments),
                output,
            )?);
        }
        let mut params = action_params(action, &positional, steps, bundle_id, button_label)?;
        if matches!(action, Action::SwipeDirection) {
            let (distance, speed) = swipe.unwrap_or(("medium", "normal"));
            params["distance"] = json!(distance);
            params["speed"] = json!(speed);
        }
        return Ok(HostCommand::Action {
            platform,
            action,
            params,
            output,
        });
    }
    Ok(match command {
        "screenshot" => HostCommand::Screenshot { platform, output },
        "get_ui_hierarchy" => {
            if let Some(id) = &bundle_id {
                if matches!(platform, Platform::Android) {
                    return Err("--bundle-id is only supported on iOS".into());
                }
                if id.trim().is_empty() {
                    return Err("--bundle-id must not be blank".into());
                }
            }
            HostCommand::Hierarchy {
                platform,
                bundle_id,
            }
        }
        _ => HostCommand::DeviceInfo { platform, json },
    })
}

fn inspection_kind(command: &str) -> Option<InspectionKind> {
    match command {
        "find_element" => Some(InspectionKind::Find),
        "get_interactive_elements" => Some(InspectionKind::Interactive),
        "wait_for_element" => Some(InspectionKind::Wait { gone: false }),
        _ => None,
    }
}

fn element_option(
    inspection: Option<InspectionKind>,
    action: Option<Action>,
    option: &str,
) -> Option<&'static str> {
    match (inspection, action, option) {
        (None, Some(Action::Element(_)), "--bundle-id") => Some("bundleId"),
        (_, Some(Action::Element(ElementAction::Swipe)), "--speed") => Some("speed"),
        (_, Some(Action::Element(ElementAction::Swipe)), "--timeout") => None,
        (_, Some(Action::Element(_)), "--timeout") => Some("timeoutMs"),
        (_, Some(Action::Element(ElementAction::LongPress | ElementAction::DoubleTap)), "--x") => {
            Some("x")
        }
        (_, Some(Action::Element(ElementAction::LongPress | ElementAction::DoubleTap)), "--y") => {
            Some("y")
        }
        (_, Some(Action::Element(ElementAction::InputText)), _) => match option {
            "--target-text" => Some("targetText"),
            "--target-text-contains" => Some("targetTextContains"),
            "--target-resource-id" => Some("targetResourceId"),
            "--target-class-name" => Some("targetClassName"),
            "--target-content-description" => Some("targetContentDescription"),
            _ => None,
        },
        (_, Some(Action::Element(_)), _) => selector_option(option),
        _ => match (inspection?, option) {
            (_, "--bundle-id") => Some("bundleId"),
            (InspectionKind::Interactive, "--type") => Some("type"),
            (InspectionKind::Interactive, "--region") => Some("region"),
            (InspectionKind::Interactive, _) => None,
            (InspectionKind::Wait { .. }, "--timeout") => Some("timeoutMs"),
            _ => selector_option(option),
        },
    }
}

fn selector_option(option: &str) -> Option<&'static str> {
    match option {
        "--text" => Some("text"),
        "--text-contains" => Some("textContains"),
        "--resource-id" => Some("resourceId"),
        "--class-name" => Some("className"),
        "--content-description" => Some("contentDescription"),
        _ => None,
    }
}

fn choice<'a>(name: &str, value: &'a str, choices: &[&str]) -> Result<&'a str, String> {
    if choices.contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "invalid value for {name}: invalid choice: {value}. (choose from {})",
            choices.join(", ")
        ))
    }
}

fn action_params(
    action: Action,
    args: &[&str],
    steps: i32,
    bundle_id: Option<String>,
    button_label: Option<&str>,
) -> Result<Value, String> {
    let required = match action {
        Action::PressKey => &["key"][..],
        Action::SwipeDirection => &["direction"][..],
        Action::HandleAlert => &["action"][..],
        _ => action.coordinates(),
    };
    if let Some(name) = required.get(args.len()) {
        return Err(format!("missing argument {}", name.to_ascii_lowercase()));
    }
    if let Some(extra) = args.get(required.len()) {
        return Err(format!("unexpected argument {extra}"));
    }
    let mut params = Map::new();
    for (&name, &value) in action.coordinates().iter().zip(args) {
        let coordinate = value.parse::<i32>().map_err(|_| {
            format!(
                "invalid value for {}: {value} is not a valid integer",
                name.to_ascii_lowercase()
            )
        })?;
        params.insert(name.into(), json!(coordinate));
    }
    match action {
        Action::Swipe => {
            if steps <= 0 {
                return Err("--steps must be positive".into());
            }
            params.insert("steps".into(), json!(steps));
        }
        Action::PressKey => {
            let key = args[0];
            return if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit()) {
                let code = key
                    .parse()
                    .map_err(|_| "Key code must be a nonnegative 32-bit integer")?;
                key_params(Some(code), None)
            } else {
                key_params(None, Some(key.into()))
            };
        }
        Action::SwipeDirection => {
            params.insert(
                "direction".into(),
                json!(choice("direction", args[0], &DIRECTIONS)?),
            );
        }
        Action::HandleAlert => {
            let value = args[0];
            if !matches!(value, "accept" | "dismiss") {
                return Err(format!(
                    "invalid value for action: invalid choice: {value}. (choose from accept, dismiss)"
                ));
            }
            params.insert("action".into(), json!(alert_action(value)?));
        }
        _ => (),
    }
    if let Some(bundle) = bundle_id {
        if bundle.trim().is_empty() {
            return Err("--bundle-id must not be blank".into());
        }
        params.insert("bundleId".into(), json!(bundle));
    }
    if let Some(button) = button_label {
        if button.trim().is_empty() {
            return Err("--button-label must not be blank".into());
        }
        params.insert("buttonLabel".into(), json!(button));
    }
    Ok(Value::Object(params))
}

#[derive(Debug)]
pub(crate) struct ConfirmedTapFailure(String);
impl std::fmt::Display for ConfirmedTapFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Element tap failed: {}", self.0)
    }
}
impl std::error::Error for ConfirmedTapFailure {}

impl HostCommand {
    pub fn element_action(
        platform: Platform,
        kind: ElementAction,
        arguments: Option<&Value>,
        output: ActionOutput,
    ) -> Result<Self, String> {
        let params = crate::targets::Arguments(arguments).action_params(platform, kind, output)?;
        Ok(Self::Action {
            platform,
            action: Action::Element(kind),
            params,
            output,
        })
    }

    pub fn inspection(
        platform: Platform,
        kind: InspectionKind,
        arguments: Option<&Value>,
        output: InspectionOutput,
    ) -> Result<Self, String> {
        Inspection::new(platform, kind, arguments, output).map(Self::Inspection)
    }

    pub fn platform(&self) -> Platform {
        match self {
            Self::Inspection(operation) => operation.platform,
            Self::Management { platform, .. }
            | Self::Action { platform, .. }
            | Self::DeviceInfo { platform, .. }
            | Self::Screenshot { platform, .. }
            | Self::Hierarchy { platform, .. } => *platform,
        }
    }

    pub fn is_action(&self) -> bool {
        matches!(
            self,
            Self::Action { .. }
                | Self::Management {
                    op: Operation::Launch(_)
                        | Operation::Install
                        | Operation::Start
                        | Operation::Stop,
                    ..
                }
        )
    }

    pub fn request(&self) -> serde_json::Value {
        use crate::read_operations::ReadOperation;
        match self {
            Self::Management { .. } => unreachable!("Host operations do not use JSON-RPC"),
            Self::Inspection(operation) => operation.request(),
            Self::Action { action, params, .. } => action.request(params.clone()),
            Self::DeviceInfo { .. } => ReadOperation::DeviceInfo.request(),
            Self::Screenshot { .. } => ReadOperation::Screenshot.request(),
            Self::Hierarchy { bundle_id, .. } => {
                ReadOperation::Hierarchy(bundle_id.as_deref()).request()
            }
        }
    }

    pub fn render(self, response: &[u8], cwd: &std::path::Path) -> anyhow::Result<String> {
        self.render_traced(response, cwd, None)
    }

    pub(crate) fn render_traced(
        self,
        response: &[u8],
        cwd: &std::path::Path,
        trace: Option<&crate::trace::Span>,
    ) -> anyhow::Result<String> {
        use crate::read_operations::{RpcOutcome, device_info, save_screenshot_traced};
        let mark = |outcome: &RpcOutcome| {
            if let Some(trace) = trace {
                trace.operation_outcome(
                    matches!(outcome,RpcOutcome::Result(value) if value["success"] == true),
                );
            }
        };
        match self {
            Self::Management { .. } => {
                anyhow::bail!("Unexpected JSON-RPC response for host operation")
            }
            Self::Inspection(operation) => operation.render(response, trace),
            Self::Action { action, output, .. } => {
                let outcome = crate::actions::action_response(response)?;
                mark(&outcome);
                if output == ActionOutput::Json {
                    return Ok(match outcome {
                        RpcOutcome::Result(value) => value,
                        RpcOutcome::Error(error) => json!({"error": error}),
                    }
                    .to_string());
                }
                if matches!(action, Action::Element(ElementAction::Tap)) {
                    let reason = match &outcome {
                        RpcOutcome::Result(value) if value["success"] == true => {
                            return Ok(String::from_utf8_lossy(response).into_owned());
                        }
                        RpcOutcome::Result(value) => value["error"].as_str(),
                        RpcOutcome::Error(value) => value["message"].as_str(),
                    }
                    .unwrap_or("automation server reported an unsuccessful operation");
                    return Err(ConfirmedTapFailure(reason.to_owned()).into());
                }
                Ok(String::from_utf8_lossy(response).into())
            }
            Self::DeviceInfo { json: false, .. } | Self::Hierarchy { .. } => {
                Ok(String::from_utf8_lossy(response).into())
            }
            Self::DeviceInfo {
                platform,
                json: true,
            } => {
                let outcome = device_info(platform, response)?;
                mark(&outcome);
                let output = match outcome {
                    RpcOutcome::Result(value) => value,
                    RpcOutcome::Error(value) => serde_json::json!({"error": value}),
                };
                Ok(output.to_string())
            }
            Self::Screenshot { platform, output } => {
                let output = match output.filter(|value| !value.trim().is_empty()) {
                    Some(output) => output,
                    None => default_screenshot_name(platform)?,
                };
                let normalized = crate::read_operations::screenshot_target(cwd, &output);
                let saved = save_screenshot_traced(platform, response, &normalized, trace);
                if let Some(trace) = trace {
                    trace.operation_outcome(saved.is_ok());
                }
                Ok(match saved {
                    Ok(()) => format!("Screenshot saved to {}", normalized.display()),
                    Err(error) => error.to_string(),
                })
            }
        }
    }
}

fn default_screenshot_name(platform: Platform) -> anyhow::Result<String> {
    let platform = match platform {
        Platform::Android => "android",
        Platform::Ios => "ios",
    };
    let mut time = std::mem::MaybeUninit::uninit();
    let mut timestamp = [0; 16];
    // SAFETY: localtime_r initializes the supplied tm on success, and strftime bounds its write.
    let length = unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        let local = libc::localtime_r(&seconds, time.as_mut_ptr());
        anyhow::ensure!(!local.is_null(), "Cannot determine screenshot timestamp");
        libc::strftime(
            timestamp.as_mut_ptr().cast(),
            timestamp.len(),
            c"%Y%m%d_%H%M%S".as_ptr(),
            local,
        )
    };
    anyhow::ensure!(length == 15, "Cannot format screenshot timestamp");
    let timestamp = std::str::from_utf8(&timestamp[..length])?;
    Ok(format!("screenshots/{platform}_screenshot_{timestamp}.png"))
}

pub fn command_help(arguments: &[String]) -> Option<String> {
    let (command, options) = arguments.split_first()?;
    let inspection = inspection_kind(command);
    let action = Action::from_command(command);
    let mut options = options.iter().map(String::as_str);
    loop {
        match options.next()? {
            "-h" | "--help" => break,
            option if element_option(inspection, action, option).is_some() => {
                options.next();
            }
            "-p" | "--platform" => {
                options.next();
            }
            "--output" if command == "screenshot" => {
                options.next();
            }
            "--" if action.is_some() || Kind::from_command(command).is_some() => return None,
            "--distance" | "--speed" if matches!(action, Some(Action::SwipeDirection)) => {
                options.next();
            }
            "--steps" if matches!(action, Some(Action::Swipe)) => {
                options.next();
            }
            "--button-label" if matches!(action, Some(Action::HandleAlert)) => {
                options.next();
            }
            "--bundle-id"
                if command == "get_ui_hierarchy" || action.is_some_and(Action::app_scoped) =>
            {
                options.next();
            }
            _ => (),
        }
    }
    if let Some(kind) = Kind::from_command(command) {
        return Some(kind.help(command));
    }
    if let Some(kind) = inspection {
        return Some(inspection_help(kind).into());
    }
    if let Some(action) = action {
        return Some(action_help(command, action));
    }
    if command == "get_ui_hierarchy" {
        return Some(
            concat!(
                "Usage: visiontest get_ui_hierarchy [<options>]\n\n",
                "  Get full UI hierarchy XML\n\n",
                "iOS app scope:\n",
                "  --bundle-id=<text>  Target app bundle ID on iOS; omit only for Springboard\n\n",
                "Options:\n",
                "  -p, --platform=(android|ios)  Target platform: android or ios\n",
                "  -h, --help                    Show this message and exit\n",
            )
            .into(),
        );
    }
    let (description, option) = match command.as_str() {
        "get_device_info" => (
            "Get device display info",
            "--json                        Print a structured JSON object",
        ),
        "screenshot" => (
            "Capture a screenshot",
            "--output=<text>               Output file path for the screenshot PNG",
        ),
        _ => return None,
    };
    Some(format!(
        "Usage: visiontest {command} [<options>]\n\n  {description}\n\nOptions:\n  -p, --platform=(android|ios)  Target platform: android or ios\n  {option}\n  -h, --help                    Show this message and exit\n"
    ))
}

fn action_help(command: &str, action: Action) -> String {
    if matches!(action, Action::SwipeDirection) {
        return concat!(
            "Usage: visiontest swipe_direction [<options>] <direction>\n\n",
            "  Swipe in a direction\n\nOptions:\n",
            "  --json                          Output one unwrapped JSON result object\n",
            "  -p, --platform=(android|ios)    Target platform: android or ios\n",
            "  --distance=(short|medium|long)  Swipe distance\n",
            "  --speed=(slow|normal|fast)      Swipe speed\n",
            "  -h, --help                      Show this message and exit\n",
            "\nArguments:\n  <direction>  Swipe direction: up, down, left, right\n",
        )
        .into();
    }
    let (positionals, description, arguments) = match action {
        Action::SwipeDirection => unreachable!(),
        Action::Element(kind) => return element_help(command, kind),
        Action::Tap => (
            " <x> <y>",
            "Tap at screen coordinates",
            "\nArguments:\n  <x>  X coordinate\n  <y>  Y coordinate\n",
        ),
        Action::Swipe => (
            " <startx> <starty> <endx> <endy>",
            "Swipe between screen coordinates",
            "",
        ),
        Action::Home => ("", "Press the home button", ""),
        Action::Back => ("", "Press the back button (Android only)", ""),
        Action::ClearText => ("", "Clear the focused editable field (Android only)", ""),
        Action::PressKey => (
            " <key>",
            "Press an Android key code or named action",
            "\nArguments:\n  <key>  Unsigned key code or enter, tab, backspace, delete, escape\n",
        ),
        Action::DismissKeyboard => ("", "Dismiss the visible software keyboard (iOS only)", ""),
        Action::HandleAlert => (
            " <action>",
            "Accept or dismiss an alert (iOS only)",
            "\nArguments:\n  <action>  Alert action\n",
        ),
    };
    let platform = if action.platform_error(Platform::Ios).is_some() {
        "--platform=android        Target platform (Android only)"
    } else if action.platform_error(Platform::Android).is_some() {
        "--platform=ios            Target platform (iOS only)"
    } else {
        "--platform=(android|ios)  Target platform: android or ios"
    };
    let scope = match action {
        Action::DismissKeyboard => {
            "iOS app scope:\n  --bundle-id=<text>  Target app bundle ID (default: active app)\n\n"
        }
        Action::HandleAlert => {
            "iOS app scope:\n  --bundle-id=<text>  Search this app (default: active app), then SpringBoard\n\n"
        }
        _ => "",
    };
    let extra_option = match action {
        Action::Swipe => "  --steps=<int>                 Positive swipe steps (default 20)\n",
        Action::HandleAlert => {
            "  --button-label=<text>         Exact label of the alert button to tap\n"
        }
        _ => "",
    };
    format!(
        "Usage: visiontest {command} [<options>]{positionals}\n\n  {description}\n\n{scope}Options:\n  --json                        Output one unwrapped JSON result object\n  -p, {platform}\n{extra_option}  -h, --help                    Show this message and exit\n{arguments}"
    )
}

fn inspection_help(kind: InspectionKind) -> &'static str {
    match kind {
        InspectionKind::Find => {
            "Usage: visiontest find_element [<options>]

  Find a UI element by selectors

Element selectors:
  --text=<text>                 Exact text match
  --text-contains=<text>        Partial text match
  --resource-id=<text>          Resource ID (Android) / accessibility
                                identifier (iOS)
  --class-name=<text>           Class name (Android) / element type (iOS)
  --content-description=<text>  Content description (Android) / label (iOS)

iOS app scope:
  --bundle-id=<text>  Target app bundle ID on iOS; omit only for Springboard

Options:
  -p, --platform=(android|ios)  Target platform: android or ios
  --json                        Print a structured JSON object
  -h, --help                    Show this message and exit
"
        }
        InspectionKind::Interactive => {
            "Usage: visiontest get_interactive_elements [<options>]

  Get interactive UI elements

iOS app scope:
  --bundle-id=<text>  Inspect this app (default: foreground app, then SpringBoard)

Compact inspection:
  --compact         Return compact-v1 JSON with selectors instead of native fields
                    and omit geometry unless --include-bounds is set
  --type=<text>     Exact native class name; requires --compact
  --region=<text>   Center region x,y,width,height in native units; requires
                    --compact
  --include-bounds  Keep bounds and centers; requires --compact

Options:
  -p, --platform=(android|ios)  Target platform: android or ios
  --include-disabled            Include disabled elements
  --json                        Print full native fields unless --compact is set
  -h, --help                    Show this message and exit
"
        }
        InspectionKind::Wait { .. } => {
            "Usage: visiontest wait_for_element [<options>]

  Wait for a UI element to appear (or disappear with --gone)

Options:
  -p, --platform=(android|ios)  Target platform: android or ios
  --text=<text>                 Exact text match
  --text-contains=<text>        Partial text match
  --resource-id=<text>          Resource ID (Android) / accessibility
                                identifier (iOS)
  --class-name=<text>           Class name (Android) / element type (iOS)
  --content-description=<text>  Content description (Android) / accessibility
                                label (iOS)
  --bundle-id=<text>            Bundle ID of the app to search in (iOS only)
  --timeout=<int>               Max wait in milliseconds (default 10000, max
                                30000)
  --gone                        Wait for the element to disappear instead
  --json                        Output the wait result as JSON
  -h, --help                    Show this message and exit
"
        }
    }
}

fn element_help(command: &str, kind: ElementAction) -> String {
    let (positional, description) = match kind {
        ElementAction::Tap => ("", "Tap a selected UI element"),
        ElementAction::InputText => (" <text>", "Type text into the focused or selected element"),
        ElementAction::LongPress => ("", "Long press at coordinates or on a selected element"),
        ElementAction::DoubleTap => ("", "Double tap at coordinates or on a selected element"),
        ElementAction::Swipe => (" <direction>", "Swipe inside a selected UI element"),
    };
    let target = match kind {
        ElementAction::Tap | ElementAction::Swipe => {
            "Element selectors:
  --text=<text>                 Exact text match
  --text-contains=<text>        Partial text match
  --resource-id=<text>          Resource ID (Android) / accessibility
                                identifier (iOS)
  --class-name=<text>           Class name (Android) / element type (iOS)
  --content-description=<text>  Content description (Android) / label (iOS)

iOS app scope:
  --bundle-id=<text>  Target app bundle ID on iOS; omit only for Springboard"
        }
        ElementAction::InputText => {
            "iOS app scope:
  --bundle-id=<text>  Target app bundle ID on iOS; omit only for Springboard

Input target selectors:
  --target-text=<text>           Exact target text match
  --target-text-contains=<text>  Partial target text match
  --target-resource-id=<text>    Resource ID / accessibility identifier
  --target-class-name=<text>     Class name / element type
  --target-content-description=<text>
                                 Content description / label
  --timeout=<int>                Selector wait in milliseconds (default 10000,
                                 range 1..30000)"
        }
        ElementAction::LongPress | ElementAction::DoubleTap => {
            "Interaction target:
  --text=<text>                 Exact target text match
  --text-contains=<text>        Partial target text match
  --resource-id=<text>          Resource ID / accessibility identifier
  --class-name=<text>           Class name / element type
  --content-description=<text>  Content description / label
  --timeout=<int>               Selector wait in milliseconds (default 10000,
                                range 1..30000)
  --x=<int>                     Screen X coordinate
  --y=<int>                     Screen Y coordinate
  --bundle-id=<text>            Target app bundle ID on iOS (selector targets
                                only)"
        }
    };
    let options = match kind {
        ElementAction::Tap => {
            "  --timeout=<int>               Max wait in milliseconds (default 10000, max
                                30000)\n"
        }
        ElementAction::Swipe => "  --speed=(slow|normal|fast)    Swipe speed\n",
        _ => "",
    };
    let arguments = if kind == ElementAction::InputText {
        "\nArguments:\n  <text>  Text to type\n"
    } else {
        ""
    };
    format!(
        "Usage: visiontest {command} [<options>]{positional}\n\n  {description}\n\n{target}\n\nOptions:\n  --json                        Output one unwrapped JSON result object\n  -p, --platform=(android|ios)  Target platform: android or ios\n{options}  -h, --help                    Show this message and exit\n{arguments}"
    )
}
