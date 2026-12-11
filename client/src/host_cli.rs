use crate::read_operations::Platform;

#[derive(Debug)]
pub enum ReadCommand {
    DeviceInfo {
        platform: Platform,
        json: bool,
    },
    Screenshot {
        platform: Platform,
        output: Option<String>,
    },
}

pub fn parse_read_command(arguments: &[String]) -> Result<ReadCommand, String> {
    let Some((command, options)) = arguments.split_first() else {
        return Err("missing command".into());
    };
    let screenshot = match command.as_str() {
        "get_device_info" => false,
        "screenshot" => true,
        command => return Err(format!("no such command {command}")),
    };
    let mut platform = None;
    let mut json = false;
    let mut output = None;
    let mut options = options.iter().map(String::as_str);
    while let Some(argument) = options.next() {
        let (option, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(option, value)| (option, Some(value)));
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
                        ));
                    }
                });
            }
            "--json" if !screenshot && inline.is_none() => json = true,
            "--output" if screenshot => {
                let value = inline
                    .or_else(|| options.next())
                    .ok_or("option --output requires a value")?;
                if value.contains('\0') {
                    return Err("invalid screenshot output path".into());
                }
                output = Some(value.to_owned());
            }
            option if option.starts_with('-') => return Err(format!("no such option {option}")),
            _ => return Err(format!("unexpected argument {argument}")),
        }
    }
    let platform = platform.ok_or("missing option --platform")?;
    Ok(if screenshot {
        ReadCommand::Screenshot { platform, output }
    } else {
        ReadCommand::DeviceInfo { platform, json }
    })
}

impl ReadCommand {
    pub fn platform(&self) -> Platform {
        match self {
            Self::DeviceInfo { platform, .. } | Self::Screenshot { platform, .. } => *platform,
        }
    }

    pub fn request(&self) -> serde_json::Value {
        use crate::read_operations::ReadOperation;
        match self {
            Self::DeviceInfo { .. } => ReadOperation::DeviceInfo.request(),
            Self::Screenshot { .. } => ReadOperation::Screenshot.request(),
        }
    }

    pub fn render(self, response: &[u8], cwd: &std::path::Path) -> anyhow::Result<String> {
        use crate::read_operations::{RpcOutcome, device_info, save_screenshot};
        match self {
            Self::DeviceInfo { json: false, .. } => Ok(String::from_utf8_lossy(response).into()),
            Self::DeviceInfo {
                platform,
                json: true,
            } => {
                let output = match device_info(platform, response)? {
                    RpcOutcome::Result(value) => value,
                    RpcOutcome::Error(value) => serde_json::json!({"error": value}),
                };
                Ok(output.to_string())
            }
            Self::Screenshot { platform, output } => {
                let path = match output.filter(|value| !value.trim().is_empty()) {
                    Some(output) => cwd.join(output),
                    None => cwd.join(default_screenshot_name(platform)?),
                };
                let mut normalized = std::path::PathBuf::new();
                for component in path.components() {
                    if component == std::path::Component::ParentDir {
                        normalized.pop();
                    } else {
                        normalized.push(component);
                    }
                }
                Ok(match save_screenshot(platform, response, &normalized) {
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

pub fn read_help(arguments: &[String]) -> Option<String> {
    let (command, options) = arguments.split_first()?;
    let mut options = options.iter().map(String::as_str);
    loop {
        match options.next()? {
            "-h" | "--help" => break,
            "-p" | "--platform" => {
                options.next();
            }
            "--output" if command == "screenshot" => {
                options.next();
            }
            _ => (),
        }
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
