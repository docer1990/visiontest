use crate::read_operations::Platform;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub enum AdmissionError {
    NoTarget(String),
    Rejected(String),
    Inventory(anyhow::Error),
}

impl AdmissionError {
    pub fn stop(&self) -> Option<crate::host_operations::OperationStop> {
        match self {
            Self::Inventory(error) => crate::host_operations::OperationStop::from_inventory(error),
            _ => None,
        }
    }

    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NoTarget(_) => 4,
            Self::Rejected(_) | Self::Inventory(_) => 1,
        }
    }
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTarget(message) | Self::Rejected(message) => formatter.write_str(message),
            Self::Inventory(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for AdmissionError {}

pub fn admit_target(
    platform: Platform,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    routing_properties: &BTreeMap<String, String>,
    run_inventory: impl FnMut(&Path, &[&str]) -> Result<String, AdmissionError>,
) -> Result<String, AdmissionError> {
    admit_target_for(
        platform,
        cwd,
        environment,
        routing_properties,
        false,
        run_inventory,
    )
}

pub fn admit_target_for(
    platform: Platform,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    routing_properties: &BTreeMap<String, String>,
    recording: bool,
    mut run_inventory: impl FnMut(&Path, &[&str]) -> Result<String, AdmissionError>,
) -> Result<String, AdmissionError> {
    let (label, inventory) = match platform {
        Platform::Android => {
            check_adb_routing(environment, routing_properties)?;
            let adb = caller_adb(cwd, environment);
            let output = run_inventory(&adb, &["-H", "localhost", "-P", "5037", "devices"])?;
            ("usable Android device", android_inventory(output.trim())?)
        }
        Platform::Ios => {
            let output = run_inventory(
                Path::new("xcrun"),
                &["simctl", "list", "devices", "available", "--json"],
            )?;
            ("booted iOS simulator", ios_inventory(&output, recording)?)
        }
    };
    let target = match inventory.as_slice() {
        [] => {
            return Err(AdmissionError::NoTarget(format!(
                "Daemon requires one {label}; none available"
            )));
        }
        [target] => target,
        targets => {
            return Err(AdmissionError::Rejected(format!(
                "Daemon requires exactly one {label}; found {}: {}",
                targets.len(),
                targets.join(", ")
            )));
        }
    };
    if matches!(platform, Platform::Android) {
        if let Some(serial) = environment
            .get("ANDROID_SERIAL")
            .filter(|serial| !serial.trim().is_empty() && *serial != target)
        {
            return Err(unsupported_routing(format!(
                "ANDROID_SERIAL={serial} differs from admitted serial {target}"
            )));
        }
        let adb = caller_adb(cwd, environment);
        let output = run_inventory(
            &adb,
            &["-H", "localhost", "-P", "5037", "forward", "--list"],
        )?;
        check_forwards(&output, target)?;
    }
    Ok(target.clone())
}

pub(crate) fn caller_adb(cwd: &Path, environment: &BTreeMap<String, String>) -> PathBuf {
    ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .into_iter()
        .filter_map(|key| environment.get(key))
        .find(|sdk| !sdk.is_empty())
        .map_or_else(
            || PathBuf::from("adb"),
            |sdk| {
                let mut path = PathBuf::new();
                for component in cwd.join(sdk).components() {
                    if component == Component::ParentDir {
                        path.pop();
                    } else {
                        path.push(component);
                    }
                }
                path.join("platform-tools/adb")
            },
        )
}

pub fn check_adb_routing(
    environment: &BTreeMap<String, String>,
    routing_properties: &BTreeMap<String, String>,
) -> Result<(), AdmissionError> {
    if let Some(port) = routing_properties
        .get("ANDROID_ADB_SERVER_PORT")
        .filter(|port| *port != "5037")
    {
        return Err(unsupported_routing(format!(
            "caller JVM property ANDROID_ADB_SERVER_PORT={port}"
        )));
    }
    let local_addresses = ["localhost", "127.0.0.1", "::1"];
    for (name, allowed) in [
        (
            "ADB_SERVER_SOCKET",
            [
                "tcp:localhost:5037",
                "tcp:127.0.0.1:5037",
                "tcp:[::1]:5037",
                "tcp:5037",
            ]
            .as_slice(),
        ),
        ("ANDROID_ADB_SERVER_PORT", ["5037"].as_slice()),
        ("ANDROID_ADB_SERVER_ADDRESS", local_addresses.as_slice()),
        ("ADB_SERVER_HOST", local_addresses.as_slice()),
    ] {
        if let Some(value) = environment
            .get(name)
            .filter(|value| !allowed.contains(&value.as_str()))
        {
            return Err(unsupported_routing(format!("{name}={value}")));
        }
    }
    Ok(())
}

fn unsupported_routing(detail: String) -> AdmissionError {
    AdmissionError::Rejected(format!(
        "Daemon supports local ADB at localhost:5037; incompatible {detail}. Unset the override or use --standalone for this configuration."
    ))
}

pub(crate) fn android_inventory(output: &str) -> Result<Vec<String>, AdmissionError> {
    let invalid = |detail| AdmissionError::Rejected(format!("Malformed adb devices {detail}"));
    let mut lines = output.lines();
    if lines.next() != Some("List of devices attached") {
        return Err(invalid("header"));
    }

    let mut serials = HashSet::new();
    let mut devices = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (serial, state) = line
            .split_once('\t')
            .filter(|(serial, _)| !serial.is_empty() && !serial.contains(char::is_whitespace))
            .ok_or_else(|| invalid("entry"))?;
        match state {
            "device" => devices.push(serial.to_owned()),
            "offline" | "unauthorized" | "bootloader" | "recovery" | "sideload" | "host"
            | "connecting" | "no permissions" => (),
            state if state.starts_with("no permissions ") => (),
            _ => return Err(invalid("entry")),
        }
        if !serials.insert(serial) {
            return Err(invalid("duplicate serial"));
        }
    }
    Ok(devices)
}

fn ios_inventory(output: &str, recording: bool) -> Result<Vec<String>, AdmissionError> {
    let invalid = || AdmissionError::Rejected("Malformed simctl device inventory".into());
    let root: Value = serde_json::from_str(output).map_err(|_| invalid())?;
    let Some(devices) = root.as_object().ok_or_else(invalid)?.get("devices") else {
        return Ok(Vec::new());
    };
    let mut serials = HashSet::new();
    let mut targets = Vec::new();
    for (runtime, entries) in devices.as_object().ok_or_else(invalid)? {
        if !runtime.contains(".iOS-") {
            continue;
        }
        for entry in entries.as_array().ok_or_else(invalid)? {
            let entry = entry.as_object().ok_or_else(invalid)?;
            for field in ["udid", "state", "name", "deviceTypeIdentifier"] {
                if matches!(entry.get(field), Some(Value::Array(_) | Value::Object(_))) {
                    return Err(invalid());
                }
            }
            if entry.get("state").and_then(Value::as_str) != Some("Booted") {
                continue;
            }
            let serial = match entry.get("udid") {
                Some(Value::String(serial)) if !recording || !serial.trim().is_empty() => {
                    serial.clone()
                }
                _ if recording => return Err(invalid()),
                Some(value) => value.to_string(),
                None => String::new(),
            };
            if serials.insert(serial.clone()) {
                targets.push(serial);
            }
        }
    }
    Ok(targets)
}

fn check_forwards(output: &str, target: &str) -> Result<(), AdmissionError> {
    let mut owners = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(serial), Some("tcp:9008"), Some(_)) =
            (fields.next(), fields.next(), fields.next())
            && !owners.contains(&serial)
        {
            owners.push(serial);
        }
    }
    if owners.iter().any(|owner| *owner != target) {
        return Err(AdmissionError::Rejected(format!(
            "ADB tcp:9008 forward belongs to {}, but admitted Android serial is {target}",
            owners.join(", ")
        )));
    }
    Ok(())
}
