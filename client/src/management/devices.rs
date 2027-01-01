use super::{
    Context, Operation, OperationFailure, Result, failure, no_device, reported_error, uncertain,
};
use crate::read_operations::Platform;
use crate::trace::Stage;
use serde_json::{Value, json};
use std::collections::HashSet;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use std::time::Duration;

pub(super) fn execute(ctx: &Context<'_>, op: &Operation, json: bool) -> Result<String> {
    match ctx.platform {
        Platform::Android => android(ctx, op, json),
        Platform::Ios => ios(ctx, op, json),
    }
}

fn device_json(fields: &[(&str, Option<&str>)]) -> String {
    use serde::Serializer;
    let mut buffer = Vec::new();
    serde_json::Serializer::new(&mut buffer)
        .collect_map(fields.iter().copied())
        .unwrap();
    String::from_utf8(buffer).unwrap()
}

fn app_list(platform: Platform, apps: Vec<&str>, json: bool) -> String {
    if json {
        json!({"apps":apps}).to_string()
    } else if apps.is_empty() {
        match platform {
            Platform::Android => "No apps found on the device",
            Platform::Ios => "No apps found on the iOS device",
        }
        .into()
    } else {
        format!("Found these apps: {}", apps.join(", "))
    }
}

fn app_info(platform: Platform, id: &str, raw: &str, json: bool) -> String {
    if json {
        return json!({"id":id, "rawInfo":raw}).to_string();
    }
    match platform {
        Platform::Android => android_info(id, raw),
        Platform::Ios => format!("App Information for {id}:\n{raw}"),
    }
}

pub(super) fn android_serial(ctx: &Context<'_>) -> Result<String> {
    if let Some(serial) = ctx.target {
        return Ok(serial.into());
    }
    ctx.timed(Stage::DeviceDiscovery, |ctx| {
        for delay in [0, 500, 1000] {
            ctx.sleep(Duration::from_millis(delay))?;
            let inventory = ctx.adb(&["devices"]).map_err(|error| {
                ctx.check()
                    .err()
                    .unwrap_or_else(|| OperationFailure::adb_init(error.stop))
            })?;
            let devices = crate::target_admission::android_inventory(&inventory)
                .map_err(|error| failure(error.to_string()))?;
            if let Some(serial) = devices.into_iter().next() {
                return Ok(serial);
            }
        }
        Err(no_device("no Android devices available"))
    })
}

fn android(ctx: &Context<'_>, op: &Operation, json: bool) -> Result<String> {
    if matches!(op, Operation::List) {
        let list = || {
            ctx.adb(&[
                "-s",
                &android_serial(ctx)?,
                "shell",
                "pm",
                "list",
                "packages",
            ])
        };
        let mut result = list();
        for delay in [500, 1000] {
            if result.is_ok() {
                break;
            }
            ctx.sleep(Duration::from_millis(delay))?;
            result = list();
        }
        ctx.check()?;
        return match result {
            Ok(raw) => Ok(app_list(ctx.platform, android_apps(&raw), json)),
            Err(_) => reported_error(
                ctx,
                OperationFailure::read("Error listing apps"),
                "Failed to list apps",
                "ERR_APP_LIST",
            ),
        };
    }
    let serial = android_serial(ctx)?;
    match op {
        Operation::Available => {
            let raw = ctx
                .adb(&["-s", &serial, "shell", "getprop"])
                .map_err(|mut err| {
                    if err.http_status.is_some() {
                        err.message = "Error executing command: getprop".into();
                    }
                    err
                })?;
            let prop = |key: &str| {
                let prefix = format!("[{key}]: [");
                raw.lines().find_map(|line| {
                    line.strip_prefix(&prefix)?
                        .split_once(']')
                        .map(|(value, _)| value)
                        .filter(|value| !value.is_empty() && *value != "Unknown")
                })
            };
            let model = prop("ro.product.model");
            let os = prop("ro.build.version.release");
            let sdk = prop("ro.build.version.sdk");
            if json {
                Ok(device_json(&[
                    ("id", Some(&serial)),
                    ("name", Some(&serial)),
                    ("type", Some("ANDROID")),
                    ("state", Some("DEVICE")),
                    ("modelName", model),
                    ("osVersion", os),
                    ("sdkVersion", sdk),
                ]))
            } else {
                Ok(format!(
                    "Device found:\nSerial: {serial}\nModel: {}\nAndroid Version: {}\nSDK Version: {}\nState: DEVICE",
                    model.unwrap_or("Unknown"),
                    os.unwrap_or("Unknown"),
                    sdk.unwrap_or("Unknown")
                ))
            }
        }
        Operation::Info(id) => match ctx.adb(&["-s", &serial, "shell", "dumpsys", "package", id]) {
            Err(err) if err.http_status.is_some() => reported_error(
                ctx,
                OperationFailure::read(format!("Cannot find information for {id}")),
                "Failed to get app information",
                "ERR_APP_INFO",
            ),
            Err(err) => Err(err),
            Ok(raw) if raw.contains("Unable to find package") => reported_error(
                ctx,
                OperationFailure::read(format!("Package not found: {id}")),
                "Package not found",
                "ERR_PKG_NOT_FOUND",
            ),
            Ok(raw) => Ok(app_info(ctx.platform, id, &raw, json)),
        },
        Operation::Launch(id) => {
            let args = [
                "monkey",
                "-p",
                id,
                "-c",
                "android.intent.category.LAUNCHER",
                "1",
            ];
            let raw = ctx
                .launch_adb(&[&["-s", &serial, "shell"][..], &args].concat())
                .map_err(|mut err| {
                    if err.http_status.is_some() {
                        ctx.operation_outcome(false);
                        err.message = format!("Error executing command: {}", args.join(" "));
                    }
                    err
                })?
                .to_ascii_lowercase();
            if [
                "error:",
                "exception:",
                "does not exist",
                "crashed",
                "monkey aborted",
            ]
            .iter()
            .any(|marker| raw.contains(marker))
            {
                ctx.operation_outcome(false);
                return reported_error(
                    ctx,
                    OperationFailure::confirmed_process(format!("Error launching app: {id}")),
                    "Command execution failed (code: -1)",
                    "ERR_CMD_FAILED",
                );
            }
            ctx.operation_outcome(true);
            Ok(format!("Successfully launched the app: {id}"))
        }
        _ => unreachable!("only device operations reach this module"),
    }
}

// simctl's runtime order matters when more than one device is booted.
// A serde_json::Value object would sort runtime keys before selection.
enum Inventory {
    Root,
    Runtimes,
}

impl<'de> DeserializeSeed<'de> for Inventory {
    type Value = Vec<(String, Value)>;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Inventory {
    type Value = Vec<(String, Value)>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a simctl device inventory")
    }

    fn visit_map<M: MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        let mut runtimes = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            match self {
                Self::Root if key == "devices" => runtimes = map.next_value_seed(Self::Runtimes)?,
                Self::Runtimes if key.contains(".iOS-") => runtimes.push((key, map.next_value()?)),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(runtimes)
    }
}

pub(crate) struct Simulator {
    pub(crate) id: String,
    name: String,
    pub(crate) state: String,
    model: String,
    os: String,
}

fn simulator(ctx: &Context<'_>) -> Result<Simulator> {
    ctx.timed(Stage::DeviceDiscovery, |ctx| {
        let output = simctl(
            ctx,
            &["list", "devices", "available", "--json"],
            "Failed to list devices",
        )?;
        select_simulator(&output, ctx.target)
    })
}

pub(crate) fn select_simulator(output: &str, target: Option<&str>) -> Result<Simulator> {
    let invalid = || failure("Malformed simctl device inventory");
    let mut de = serde_json::Deserializer::from_str(output);
    let runtimes = Inventory::Root
        .deserialize(&mut de)
        .map_err(|_| invalid())?;
    de.end().map_err(|_| invalid())?;
    let mut selected: Option<Simulator> = None;
    for (runtime, entries) in runtimes {
        let os = runtime.rsplit_once("iOS-").unwrap().1.replace('-', ".");
        for device in entries.as_array().ok_or_else(invalid)? {
            let device = device.as_object().ok_or_else(invalid)?;
            let field = |key: &str, fallback: &str| match device.get(key) {
                Some(Value::Array(_) | Value::Object(_)) => Err(invalid()),
                Some(Value::String(value)) => Ok(value.clone()),
                Some(value) => Ok(value.to_string()),
                None => Ok(fallback.to_owned()),
            };
            let id = match device.get("udid") {
                Some(Value::String(id)) => id.clone(),
                Some(_) => return Err(invalid()),
                None => String::new(),
            };
            let name = field("name", "Unknown")?;
            let state = field("state", "Unknown")?;
            let model = field("deviceTypeIdentifier", "Unknown")?;
            let eligible = match target {
                Some(target) => id == target && state == "Booted",
                None => state == "Booted" || state == "Shutdown",
            };
            if eligible
                && selected
                    .as_ref()
                    .is_none_or(|current| current.state == "Shutdown" && state == "Booted")
            {
                selected = Some(Simulator {
                    id,
                    name,
                    state,
                    model: model.rsplit('.').next().unwrap().into(),
                    os: os.clone(),
                });
            }
        }
    }
    selected.ok_or_else(|| no_device("No iOS simulator available"))
}

pub(super) fn simulator_udid(ctx: &Context<'_>) -> Result<String> {
    let id = simulator(ctx)?.id;
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(failure("Missing or invalid simulator UDID"));
    }
    Ok(id)
}

fn simctl(ctx: &Context<'_>, args: &[&str], label: &str) -> Result<String> {
    ctx.simctl(args).map_err(|mut err| {
        if err.http_status.is_some() {
            err.message = format!("{label}: {}", err.message);
        }
        err
    })
}

fn ios(ctx: &Context<'_>, op: &Operation, json: bool) -> Result<String> {
    if matches!(op, Operation::Available) {
        let Simulator {
            id,
            name,
            state,
            os,
            model,
        } = simulator(ctx)?;
        return if json {
            Ok(device_json(&[
                ("id", Some(&id)),
                ("name", Some(&name)),
                ("type", Some("IOS_SIMULATOR")),
                ("state", Some(&state)),
                ("osVersion", Some(&os)),
                ("modelName", Some(&model)),
            ]))
        } else {
            Ok(format!(
                "iOS Device found:\nID: {id}\nName: {name}\nType: IOS_SIMULATOR\nState: {state}\nOS Version: {os}\nModel: {model}"
            ))
        };
    }
    let target = if let Some(id) = ctx.target {
        id.to_owned()
    } else {
        let device = simulator(ctx)?;
        if device.state == "Shutdown" {
            simctl(ctx, &["boot", &device.id], "Failed to boot simulator")?;
            simctl(
                ctx,
                &["bootstatus", &device.id, "-b"],
                "Failed waiting for simulator boot",
            )
            .map_err(|error| {
                // Boot was dispatched. Only a confirmed bootstatus exit resolves readiness.
                if error.http_status.is_some() || error.state().requires_fence() {
                    error
                } else {
                    uncertain(error)
                }
            })?;
        }
        device.id
    };
    match op {
        Operation::List => {
            let raw = simctl(ctx, &["listapps", &target], "Failed to list apps")?;
            Ok(app_list(ctx.platform, ios_apps(&raw), json))
        }
        Operation::Info(id) => match ctx.simctl(&["get_app_container", &target, id]) {
            Err(err) if err.http_status.is_some() => reported_error(
                ctx,
                OperationFailure::read(format!("App not found: {id}")),
                "App not found",
                "ERR_APP_NOT_FOUND",
            ),
            Err(err) => Err(err),
            Ok(path) => Ok(app_info(
                ctx.platform,
                id,
                &format!("Bundle ID: {id}\nContainer Path: {path}"),
                json,
            )),
        },
        Operation::Launch(id) => {
            simctl(ctx, &["launch", &target, id], "Failed to launch app").inspect_err(|err| {
                if err.http_status.is_some() {
                    ctx.operation_outcome(false);
                }
            })?;
            ctx.operation_outcome(true);
            Ok(format!("Successfully launched the iOS app: {id}"))
        }
        _ => unreachable!("only device operations reach this module"),
    }
}

fn android_info(id: &str, raw: &str) -> String {
    let field = |key: &str, digits: bool| {
        raw.match_indices(key)
            .map(|(index, _)| &raw[index + key.len()..])
            .map(|rest| {
                rest.split(|c: char| {
                    if digits {
                        !c.is_ascii_digit()
                    } else {
                        c.is_whitespace()
                    }
                })
                .next()
                .unwrap()
            })
            .find(|value| !value.is_empty())
            .unwrap_or("Unknown")
    };
    let permissions = raw
        .split_once("grantedPermissions:")
        .and_then(|(_, rest)| rest.split_once("\n\n"))
        .map(|(section, _)| {
            section
                .lines()
                .filter(|line| line.contains("permission."))
                .take(10)
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n  - ")
        });
    format!(
        "App Information for {id}:\n-------------------------\nVersion: {} (Code: {})\nSDK: Target={}, Minimum={}\nInstallation:\n  - First Installed: {}\n  - Last Updated: {}\n\nKey Permissions (first 10):\n  - {}\n{}",
        field("versionName=", false),
        field("versionCode=", true),
        field("targetSdk=", true),
        field("minSdk=", true),
        field("firstInstallTime=", false),
        field("lastUpdateTime=", false),
        permissions.as_deref().unwrap_or("None"),
        if permissions.is_some() {
            "\n[Additional permissions omitted for brevity]"
        } else {
            ""
        },
    )
}

fn ios_apps(raw: &str) -> Vec<&str> {
    let mut seen = HashSet::new();
    raw.match_indices('"')
        .filter_map(|(index, _)| {
            let (key, tail) = raw[index + 1..].split_once('"')?;
            (tail.trim_start().starts_with(['=', ':'])
                && key.starts_with(|c: char| c.is_ascii_alphabetic())
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && key
                    .as_bytes()
                    .windows(2)
                    .any(|pair| pair[0] == b'.' && pair[1].is_ascii_alphabetic())
                && seen.insert(key))
            .then_some(key)
        })
        .collect()
}

fn android_apps(raw: &str) -> Vec<&str> {
    let mut seen = HashSet::new();
    raw.lines()
        .filter_map(|line| line.trim_end().strip_prefix("package:"))
        .filter(|id| seen.insert(*id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::Mode;
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::PermissionsExt,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    fn with_tool(platform: Platform, script: &str, test: impl FnOnce(Context<'_>)) {
        let cwd = std::env::temp_dir().join(format!("visiontest-devices-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&cwd).unwrap();
        let name = match platform {
            Platform::Android => "adb",
            Platform::Ios => "xcrun",
        };
        let tool = cwd.join(name);
        fs::write(&tool, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        let environment = BTreeMap::from([("PATH".into(), cwd.to_str().unwrap().to_owned())]);
        test(Context {
            platform,
            cwd: &cwd,
            environment: &environment,
            target: None,
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: &AtomicBool::new(false),
            trace: None,
            fenced: false,
            warn: &|_| {},
            can_send: &|| true,
            mode: Mode::Standalone,
        });
        fs::remove_dir_all(cwd).unwrap();
    }

    fn traced(ctx: Context<'_>, run: impl FnOnce(&Context<'_>)) -> Vec<Value> {
        let path = ctx.cwd.join("trace.jsonl");
        let mode = if ctx.mode == Mode::Mcp { "mcp" } else { "cli" };
        let session = crate::trace::Session::open(&path, mode, "test", Instant::now()).unwrap();
        let invocation = session
            .invocation("available_device", Some(ctx.platform))
            .unwrap();
        run(&Context {
            trace: Some(&invocation),
            ..ctx
        });
        invocation.finish(0);
        assert!(session.close());
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event.get("stage").is_some())
            .collect()
    }

    #[test]
    fn trace_discovery_parents_only_the_inventory_subprocess() {
        for mode in [Mode::Standalone, Mode::Mcp] {
            for (platform, stage, script) in [
                (
                    Platform::Android,
                    "adb",
                    r#"if [ "$1" = devices ]; then printf 'List of devices attached\nA\tdevice\n'; fi"#,
                ),
                (
                    Platform::Ios,
                    "simctl",
                    r#"echo '{"devices":{"x.iOS-26":[{"udid":"A","state":"Booted"}]}}'"#,
                ),
            ] {
                with_tool(platform, script, |ctx| {
                    let spans = traced(Context { mode, ..ctx }, |ctx| {
                        assert!(
                            ctx.execute(&Operation::Available, true)
                                .unwrap()
                                .contains("\"id\":\"A\"")
                        );
                    });
                    let discovery = spans
                        .iter()
                        .find(|s| s["stage"] == "device.discovery")
                        .unwrap();
                    assert_eq!(discovery["operationOutcome"], "unknown");
                    assert_eq!(spans[0]["stage"], stage);
                    assert_eq!(spans[0]["parentSpanId"], discovery["spanId"]);
                    if matches!(platform, Platform::Android) {
                        assert_eq!(spans[2]["stage"], "adb");
                        assert_eq!(spans[2]["parentSpanId"], discovery["parentSpanId"]);
                    }
                });
            }
        }
    }

    #[test]
    fn trace_simctl_classifies_exits_before_inventory_error_handling() {
        for (script, outcome) in [
            ("echo 'list failed' >&2; exit 23", "failure"),
            ("echo '{\"devices\":{}}'", "success"),
        ] {
            with_tool(Platform::Ios, script, |ctx| {
                let spans = traced(ctx, |ctx| {
                    let error = ctx.execute(&Operation::Available, false).unwrap_err();
                    if outcome == "failure" {
                        assert_eq!(error.message, "Failed to list devices: list failed");
                    } else {
                        assert_eq!(error.code, 4);
                    }
                });
                assert_eq!(spans[0]["stage"], "simctl");
                assert_eq!(spans[0]["operationOutcome"], outcome);
                assert_eq!(spans[0]["outcome"], "returned");
                assert!(spans[0].get("errorCategory").is_none());
                assert_eq!(spans[1]["operationOutcome"], "unknown");
                assert_eq!(spans[1]["outcome"], "thrown");
            });
        }
    }

    #[test]
    fn trace_nonzero_adb_exit_remains_a_thrown_failure() {
        with_tool(Platform::Android, "exit 7", |ctx| {
            let spans = traced(ctx, |ctx| {
                let error = ctx.execute(&Operation::Available, false).unwrap_err();
                assert_eq!(error.message, "Unable to start ADB");
            });
            assert_eq!(spans[0]["stage"], "adb");
            assert_eq!(spans[0]["outcome"], "thrown");
            assert_eq!(spans[0]["operationOutcome"], "unknown");
        });
    }

    #[test]
    fn trace_inner_timeout_precedes_the_command_deadline() {
        with_tool(Platform::Ios, "exec /bin/sleep 10", |ctx| {
            let spans = traced(ctx, |ctx| {
                let mut cmd = ctx.command("xcrun").unwrap();
                let error = ctx.output(Stage::Simctl, &mut cmd, true, 0).unwrap_err();
                assert!(error.state().requires_fence());
                assert!(
                    error
                        .message
                        .contains("Inventory command deadline exceeded")
                );
                assert!(Instant::now() < ctx.deadline);
            });
            assert_eq!(spans[0]["stage"], "simctl");
            assert_eq!(spans[0]["outcome"], "timeout");
            assert_eq!(spans[0]["operationOutcome"], "unknown");
            assert!(spans[0].get("errorCategory").is_none());
        });
    }

    #[test]
    fn trace_cancelled_inventory_is_distinct_from_a_timeout() {
        with_tool(Platform::Android, "exit 1", |ctx| {
            let spans = traced(ctx, |ctx| {
                let error = crate::management::trace_output(ctx.trace, Stage::Adb, || {
                    crate::host_process::run_inventory(
                        std::path::Path::new("adb"),
                        &["devices"],
                        ctx.cwd,
                        ctx.environment,
                        ctx.deadline,
                        &AtomicBool::new(true),
                    )
                })
                .unwrap_err();
                assert_eq!(error.to_string(), "Inventory command cancelled");
            });
            assert_eq!(spans[0]["outcome"], "cancelled");
            assert!(spans[0].get("errorCategory").is_none());
        });
    }

    #[test]
    fn android_uses_first_usable_for_diagnostics_and_admitted_serial_for_apps() {
        with_tool(
            Platform::Android,
            r#"
            case "$*" in
            *devices) printf 'List of devices attached\nA\toffline\nB\tdevice\nC\tdevice\n';;
            *"-s B shell getprop") printf '[ro.product.model]: [Pixel]\n[ro.build.version.release]: [16]\n';;
            *"-s C shell pm list packages") echo package:dev.demo;;
            *"-s C shell dumpsys package dev.demo") echo 'versionName=1';;
            *"-s C shell monkey -p dev.demo -c android.intent.category.LAUNCHER 1") echo 'Monkey aborted';;
            *) exit 5;;
            esac"#,
            |mut ctx| {
                assert_eq!(android_serial(&ctx).unwrap(), "B");
                let result = ctx.execute(&Operation::Available, true).unwrap();
                assert_eq!(
                    result,
                    r#"{"id":"B","name":"B","type":"ANDROID","state":"DEVICE","modelName":"Pixel","osVersion":"16","sdkVersion":null}"#
                );
                assert_eq!(
                    ctx.execute(&Operation::Available, false).unwrap(),
                    "Device found:\nSerial: B\nModel: Pixel\nAndroid Version: 16\nSDK Version: Unknown\nState: DEVICE"
                );
                ctx.mode = Mode::Daemon;
                ctx.target = Some("C");
                assert_eq!(
                    ctx.execute(&Operation::List, true).unwrap(),
                    r#"{"apps":["dev.demo"]}"#
                );
                assert_eq!(
                    ctx.execute(&Operation::Info("dev.demo".into()), true)
                        .unwrap(),
                    r#"{"id":"dev.demo","rawInfo":"versionName=1"}"#
                );
                let launch = Operation::Launch("dev.demo".into());
                let err = ctx.execute(&launch, false).unwrap_err();
                assert_eq!(err.message, "Error launching app: dev.demo");
                assert_eq!(
                    err.state(),
                    crate::host_operations::FailureState::ConfirmedProcess
                );
                assert!(!err.state().replies().received());
                assert!(!err.state().requires_fence());
                ctx.mode = Mode::Mcp;
                assert_eq!(
                    ctx.execute(&launch, false).unwrap(),
                    "Command execution failed (code: -1): Error launching app: dev.demo [Code: ERR_CMD_FAILED]"
                );
            },
        );
    }

    #[test]
    fn ios_preserves_runtime_order_and_pins_admitted_simulator() {
        with_tool(
            Platform::Ios,
            r#"
            case "$*" in
            "simctl list devices available --json") echo '{"devices":{
                "x.tvOS-18":[{"udid":"BAD","state":"Booted"}],
                "x.iOS-26-1":[{"udid":"A","state":"Shutdown"},{"udid":"B","name":"Phone","state":"Booted","deviceTypeIdentifier":"x.Phone-1"}],
                "x.iOS-18":[{"udid":"C","name":"Phone","state":"Booted"}]}}';;
            "simctl listapps B") echo '{"dev.demo" = { };}';;
            "simctl get_app_container C dev.demo") echo '/Apps/demo';;
            "simctl launch C dev.demo") echo 'dev.demo: 123';;
            *) exit 5;;
            esac"#,
            |mut ctx| {
                assert_eq!(simulator_udid(&ctx).unwrap(), "B");
                let raw = ctx.execute(&Operation::Available, true).unwrap();
                assert_eq!(
                    raw,
                    r#"{"id":"B","name":"Phone","type":"IOS_SIMULATOR","state":"Booted","osVersion":"26.1","modelName":"Phone-1"}"#
                );
                assert_eq!(
                    ctx.execute(&Operation::List, false).unwrap(),
                    "Found these apps: dev.demo"
                );
                ctx.target = Some("C");
                ctx.mode = Mode::Daemon;
                assert_eq!(simulator_udid(&ctx).unwrap(), "C");
                assert_eq!(
                    ctx.execute(&Operation::Info("dev.demo".into()), false)
                        .unwrap(),
                    "App Information for dev.demo:\nBundle ID: dev.demo\nContainer Path: /Apps/demo"
                );
                assert_eq!(
                    ctx.execute(&Operation::Launch("dev.demo".into()), false)
                        .unwrap(),
                    "Successfully launched the iOS app: dev.demo"
                );
            },
        );
    }

    #[test]
    fn xcode_destination_requires_a_simulator_identifier() {
        for fields in [
            json!({}),
            json!({"udid":null}),
            json!({"udid":42}),
            json!({"udid":true}),
            json!({"udid":"A,name=Phone"}),
        ] {
            let mut device = fields;
            device["name"] = json!("Phone");
            device["state"] = json!("Booted");
            let inventory = json!({"devices":{"x.iOS-26":[device]}});
            with_tool(Platform::Ios, &format!("echo '{inventory}'"), |ctx| {
                assert!(simulator_udid(&ctx).is_err(), "{inventory}");
            });
        }
    }

    #[test]
    fn ios_diagnostic_leaves_shutdown_simulator_alone_and_apps_wait_for_boot() {
        with_tool(
            Platform::Ios,
            r#"
            case "$*" in
            "simctl list devices available --json") echo '{"devices":{"x.iOS-26":[{"udid":"A","state":"Shutdown"}]}}';;
            "simctl boot A") echo yes > boot;;
            "simctl bootstatus A -b") test -f boot; echo yes > ready;;
            "simctl listapps A") test -f ready;;
            *) exit 5;;
            esac"#,
            |ctx| {
                assert_eq!(
                    ctx.execute(&Operation::Available, false).unwrap(),
                    "iOS Device found:\nID: A\nName: Unknown\nType: IOS_SIMULATOR\nState: Shutdown\nOS Version: 26\nModel: Unknown"
                );
                assert!(!ctx.cwd.join("boot").exists());
                assert_eq!(
                    ctx.execute(&Operation::List, false).unwrap(),
                    "No apps found on the iOS device"
                );
            },
        );
    }

    #[test]
    fn cancellation_between_boot_and_bootstatus_leaves_startup_uncertain() {
        with_tool(
            Platform::Ios,
            r#"
            case "$2" in
            list) echo '{"devices":{"x.iOS-26":[{"udid":"A","state":"Shutdown"}]}}';;
            boot) echo boot > attempts;;
            *) echo "$2" >> attempts;;
            esac"#,
            |ctx| {
                let attempts = ctx.cwd.join("attempts");
                let connected = || !attempts.exists();
                let ctx = Context {
                    mode: Mode::Mcp,
                    can_send: &connected,
                    ..ctx
                };
                let error = ctx.execute(&Operation::List, false).unwrap_err();
                assert_eq!(fs::read_to_string(attempts).unwrap(), "boot\n");
                assert!(
                    error.state().requires_fence() && error.message.contains("do not replay"),
                    "{error:?}"
                );
                assert!(error.message.contains("Request cancelled"));
            },
        );
    }

    #[test]
    fn confirmed_bootstatus_failure_keeps_the_simulator_error() {
        with_tool(
            Platform::Ios,
            r#"
            case "$2" in
            list) echo '{"devices":{"x.iOS-26":[{"udid":"A","state":"Shutdown"}]}}';;
            boot) exit 0;;
            bootstatus) echo 'boot failed' >&2; exit 23;;
            *) exit 5;;
            esac"#,
            |mut ctx| {
                ctx.mode = Mode::Mcp;
                assert_eq!(
                    ctx.execute(&Operation::List, false).unwrap(),
                    "iOS simulator error: Failed waiting for simulator boot: boot failed [Code: ERR_IOS_SIMULATOR]"
                );
            },
        );
    }

    #[test]
    fn ios_missing_app_is_distinct_from_failed_launch() {
        with_tool(
            Platform::Ios,
            "echo 'not installed' >&2; exit 2",
            |mut ctx| {
                ctx.target = Some("C");
                let info = Operation::Info("dev.demo".into());
                let err = ctx.execute(&info, true).unwrap_err();
                assert_eq!(err.state(), crate::host_operations::FailureState::Read);
                assert_eq!(
                    (err.code, err.message.as_str()),
                    (1, "App not found: dev.demo")
                );
                ctx.mode = Mode::Mcp;
                assert_eq!(
                    ctx.execute(&info, false).unwrap(),
                    "App not found: App not found: dev.demo [Code: ERR_APP_NOT_FOUND]"
                );
                assert_eq!(
                    ctx.execute(&Operation::Launch("dev.demo".into()), false)
                        .unwrap(),
                    "iOS simulator error: Failed to launch app: not installed [Code: ERR_IOS_SIMULATOR]"
                );
            },
        );
    }

    #[test]
    fn signal_during_launch_is_uncertain_without_replay() {
        for platform in [Platform::Android, Platform::Ios] {
            with_tool(
                platform,
                "echo launch >> calls; kill -TERM $$",
                |mut ctx| {
                    ctx.target = Some("device");
                    let err = ctx
                        .execute(&Operation::Launch("dev.demo".into()), false)
                        .unwrap_err();
                    assert!(err.state().requires_fence(), "{err:?}");
                    assert!(err.message.contains("do not replay"));
                    assert_eq!(
                        fs::read_to_string(ctx.cwd.join("calls")).unwrap(),
                        "launch\n"
                    );
                },
            );
        }
    }

    #[test]
    fn missing_adb_preserves_initialization_error() {
        with_tool(Platform::Android, "exit 1", |mut ctx| {
            let err = ctx.execute(&Operation::Available, false).unwrap_err();
            assert_eq!(err.message, "Unable to start ADB");
            ctx.mode = Mode::Mcp;
            assert_eq!(
                ctx.execute(&Operation::Available, false).unwrap(),
                "ADB initialization failed: Unable to start ADB [Code: ERR_ADB_INIT]"
            );
        });
    }

    #[test]
    fn package_summary_uses_first_values_and_limits_permissions() {
        let grants = (1..=11)
            .map(|i| format!("    android.permission.{i}\n"))
            .collect::<String>();
        let raw = format!(
            "versionName=1.2 beta\nversionCode=34 minSdk=23 targetSdk=35\nfirstInstallTime=2026-02-01 09:00\nversionName=unused\ngrantedPermissions:\n{grants}\n"
        );
        let text = android_info("dev.demo", &raw);
        assert!(text.starts_with("App Information for dev.demo:\n-------------------------\nVersion: 1.2 (Code: 34)\nSDK: Target=35, Minimum=23\nInstallation:\n  - First Installed: 2026-02-01\n  - Last Updated: Unknown\n\nKey Permissions (first 10):\n  - android.permission.1\n"));
        assert!(text.ends_with(
            "  - android.permission.10\n\n[Additional permissions omitted for brevity]"
        ));
        assert!(android_info("dev.demo", "").ends_with("  - None\n"));
    }

    #[test]
    fn app_lists_keep_first_occurrences_and_ignore_non_keys() {
        assert_eq!(
            android_apps("package:dev.first\r\nnoise\npackage:dev.second \npackage:dev.first"),
            ["dev.first", "dev.second"]
        );
        assert_eq!(
            ios_apps(
                r#"{ "dev.one" = { "Name" = "not.a.key"; }; "org.abc-1":{}, "dev.one" = {}; "1.invalid" = {}; }"#
            ),
            ["dev.one", "org.abc-1"]
        );
    }
}
