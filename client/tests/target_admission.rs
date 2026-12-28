use std::{collections::BTreeMap, path::Path};
use visiontest::{
    read_operations::Platform,
    target_admission::{AdmissionError, admit_target, admit_target_for},
};

#[test]
fn rejects_empty_or_ambiguous_android_inventory() {
    for (inventory, expected_code) in [
        ("List of devices attached\n", 4),
        ("List of devices attached\na\tdevice\nb\tdevice\n", 1),
    ] {
        let error = admit_target(
            Platform::Android,
            Path::new("/work"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            |executable, args| {
                assert_eq!(executable, Path::new("adb"));
                assert_eq!(args, ["-H", "localhost", "-P", "5037", "devices"]);
                Ok(inventory.into())
            },
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), expected_code);
    }
}

#[test]
fn checks_forward_ownership_using_the_callers_adb() {
    let environment = BTreeMap::from([("ANDROID_HOME".into(), "./missing/../sdk".into())]);
    for owner in ["one", "other"] {
        let result = admit_target(
            Platform::Android,
            Path::new("/work"),
            &environment,
            &BTreeMap::new(),
            |executable, args| {
                assert_eq!(executable, Path::new("/work/sdk/platform-tools/adb"));
                match args {
                    ["-H", "localhost", "-P", "5037", "devices"] => {
                        Ok("List of devices attached\nold\toffline\none\tdevice\n".into())
                    }
                    ["-H", "localhost", "-P", "5037", "forward", "--list"] => {
                        Ok(format!("{owner} tcp:9008 tcp:9008\n"))
                    }
                    _ => panic!("Unexpected ADB arguments {args:?}"),
                }
            },
        );
        if owner == "one" {
            assert_eq!(result.unwrap(), "one");
        } else {
            assert_eq!(result.unwrap_err().exit_code(), 1);
        }
    }
}

#[test]
fn checks_incompatible_adb_routing_before_inventory() {
    let environment = BTreeMap::from([("ADB_SERVER_SOCKET".into(), "tcp:elsewhere:5037".into())]);
    let error = admit_target(
        Platform::Android,
        Path::new("/work"),
        &environment,
        &BTreeMap::new(),
        |_, _| panic!("Inventory must not run when ADB routing is invalid"),
    )
    .unwrap_err();
    assert!(matches!(error, AdmissionError::Rejected(_)));
}

#[test]
fn admits_only_booted_ios_simulators() {
    let inventory = r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-27-2":[{"udid":"booted","state":"Booted"},{"udid":"off","state":"Shutdown"}],"com.apple.CoreSimulator.SimRuntime.tvOS-27-2":[{"udid":"tv","state":"Booted"}]}}"#;
    let target = admit_target(
        Platform::Ios,
        Path::new("/work"),
        &BTreeMap::new(),
        &BTreeMap::new(),
        |executable, args| {
            assert_eq!(executable, Path::new("xcrun"));
            assert_eq!(args, ["simctl", "list", "devices", "available", "--json"]);
            Ok(inventory.into())
        },
    )
    .unwrap();
    assert_eq!(target, "booted");
}

#[test]
fn rejects_malformed_ios_inventory_even_with_a_booted_simulator() {
    for field in ["udid", "state", "name", "deviceTypeIdentifier"] {
        for malformed_value in [serde_json::json!({}), serde_json::json!([])] {
            let mut off = serde_json::json!({"state": "Shutdown", "udid": "off"});
            off[field] = malformed_value;
            let inventory = serde_json::json!({
                "devices": {
                    "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
                        {"udid": "booted", "state": "Booted"},
                        off
                    ]
                }
            });
            let error = admit_target(
                Platform::Ios,
                Path::new("/work"),
                &BTreeMap::new(),
                &BTreeMap::new(),
                |_, _| Ok(inventory.to_string()),
            )
            .unwrap_err();
            assert!(matches!(error, AdmissionError::Rejected(_)), "{field}");
        }
    }
}

#[test]
fn recording_requires_a_nonblank_string_udid_for_each_booted_simulator() {
    for entry in [
        r#"{"state":"Booted"}"#,
        r#"{"state":"Booted","udid":null}"#,
        r#"{"state":"Booted","udid":true}"#,
        r#"{"state":"Booted","udid":123}"#,
        r#"{"state":"Booted","udid":""}"#,
        r#"{"state":"Booted","udid":"  "}"#,
    ] {
        let inventory = format!(r#"{{"devices":{{"runtime.iOS-27":[{entry}]}}}}"#);
        let error = admit_target_for(
            Platform::Ios,
            Path::new("/work"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            true,
            |_, _| Ok(inventory.clone()),
        )
        .unwrap_err();
        assert!(matches!(error, AdmissionError::Rejected(_)), "{entry}");
    }
}

#[test]
fn preserves_primitive_simulator_identifiers() {
    for identifier in ["123", "true", "null"] {
        let inventory = format!(
            r#"{{"devices":{{"com.apple.CoreSimulator.SimRuntime.iOS-27-2":[{{"udid":{identifier},"state":"Booted"}}]}}}}"#
        );
        let target = admit_target(
            Platform::Ios,
            Path::new("/work"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            |_, _| Ok(inventory.clone()),
        )
        .unwrap();
        assert_eq!(target, identifier);
    }
}
