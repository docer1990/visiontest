use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;
use visiontest::read_operations::{
    Platform, ReadOperation, RpcOutcome, ScreenshotError, device_info, save_screenshot,
};

#[test]
fn read_requests_follow_the_shared_native_wire_contract() {
    assert_eq!(
        ReadOperation::DeviceInfo.request(),
        json!({"jsonrpc":"2.0","id":1,"method":"device.getInfo","params":{}})
    );
    assert_eq!(
        ReadOperation::Screenshot.request(),
        json!({"jsonrpc":"2.0","id":1,"method":"ui.screenshot","params":{}})
    );
}

#[test]
fn device_info_retains_the_result_object() {
    for (platform, mut result) in device_info_fixtures() {
        result["extra"] = json!({"future": [null, true]});
        let response = json!({"jsonrpc":"2.0","id":1,"result":result});
        let outcome = device_info(platform, response.to_string().as_bytes()).unwrap();
        assert_eq!(outcome, RpcOutcome::Result(result));
    }
}

fn device_info_fixtures() -> [(Platform, Value); 2] {
    [
        (
            Platform::Android,
            json!({"success":true,"displayWidth":1080,"displayHeight":2400,
            "displayRotation":0,"productName":"Phone","sdkVersion":35}),
        ),
        (
            Platform::Ios,
            json!({"success":false,"displayWidth":0,"displayHeight":0,
            "displayRotation":0,"productName":"","osVersion":"26.5","error":"unavailable"}),
        ),
    ]
}

#[test]
fn device_info_rejects_missing_required_fields_even_on_failure() {
    for (platform, result) in device_info_fixtures() {
        for field in result
            .as_object()
            .unwrap()
            .keys()
            .filter(|field| *field != "error")
        {
            let mut malformed = result.clone();
            malformed.as_object_mut().unwrap().remove(field);
            let response = json!({"result":malformed}).to_string();
            let error = device_info(platform, response.as_bytes()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("Automation result.{field} must be "))
            );
        }
    }
}

#[test]
fn device_info_rejects_incompatible_fields() {
    for (platform, result) in device_info_fixtures() {
        let invalid_version = match platform {
            Platform::Android => ("sdkVersion", json!("35")),
            Platform::Ios => ("osVersion", json!(26.5)),
        };
        for (field, invalid) in [
            ("success", json!("true")),
            ("displayWidth", json!(2147483648_u64)),
            ("displayHeight", json!(-2147483649_i64)),
            ("displayRotation", json!(1.5)),
            ("productName", json!(null)),
            ("error", json!(null)),
            ("error", json!(42)),
            invalid_version,
        ] {
            let mut malformed = result.clone();
            malformed[field] = invalid;
            let response = json!({"result":malformed}).to_string();
            let error = device_info(platform, response.as_bytes()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("Automation result.{field} must be "))
            );
        }
    }
}

#[test]
fn device_info_retains_the_server_error_object() {
    let outcome = device_info(
        Platform::Android,
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"offline","data":{"detail":1}}}"#,
    )
    .unwrap();
    assert_eq!(
        outcome,
        RpcOutcome::Error(json!({"code":-32001,"message":"offline","data":{"detail":1}}))
    );
}

#[test]
fn device_info_rejects_malformed_error_and_result_shapes() {
    for response in [
        r#"{"error":{"code":"-32001","message":"offline"}}"#,
        r#"{"result":{},"error":{"code":-32001,"message":"offline"}}"#,
        r#"{"error":{"code":-32001,"message":4}}"#,
        r#"{"result":"unknown"}"#,
        r#"[]"#,
        r#"{"result":{}}" trailing"#,
    ] {
        assert!(
            device_info(Platform::Android, response.as_bytes()).is_err(),
            "{response}"
        );
    }
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("visiontest-read-{}", Uuid::new_v4())))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn invalid_base64_preserves_existing_screenshot() {
    let directory = TestDirectory::new();
    fs::create_dir(&directory.0).unwrap();
    let target = directory.0.join("capture.png");
    fs::write(&target, b"existing").unwrap();

    let error = save_screenshot(
        Platform::Android,
        br#"{"result":{"success":true,"pngBase64":"!invalid!"}}"#,
        &target,
    )
    .unwrap_err();

    assert!(matches!(error, ScreenshotError::InvalidPayload(_)));
    assert_eq!(fs::read(target).unwrap(), b"existing");
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

#[test]
fn screenshot_creates_parents_and_replaces_the_destination() {
    let directory = TestDirectory::new();
    let parent = directory.0.join("nested");
    let target = parent.join("capture.png");
    for (response, expected) in [
        (
            r#"{"result":{"success":true,"pngBase64":"iVBORw0KGgo="}}"#,
            b"\x89PNG\r\n\x1a\n".as_slice(),
        ),
        (
            r#"{"result":{"success":true,"pngBase64":"YQ"}}"#,
            b"a".as_slice(),
        ),
    ] {
        save_screenshot(Platform::Ios, response.as_bytes(), &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), expected);
        assert_eq!(parent.read_dir().unwrap().count(), 1);
    }
}

#[test]
fn unavailable_screenshot_method_reports_platform_upgrade_guidance() {
    let directory = TestDirectory::new();
    let target = directory.0.join("capture.png");
    for (platform, artifact) in [
        (Platform::Android, "Android automation server APK"),
        (Platform::Ios, "iOS automation server bundle"),
    ] {
        let error = save_screenshot(
            platform,
            br#"{"error":{"code":-32601,"message":"method not found"}}"#,
            &target,
        )
        .unwrap_err();

        assert!(matches!(error, ScreenshotError::Rpc(_)));
        assert!(error.to_string().contains(artifact));
    }
    assert!(!directory.0.exists());
}

#[test]
fn screenshot_rejects_malformed_response_before_creating_directories() {
    let directory = TestDirectory::new();
    let target = directory.0.join("capture.png");
    for response in [
        r#"{"error":"offline"}"#,
        r#"{"result":[]}"#,
        r#"{"result":{"success":"true","pngBase64":"YQ=="}}"#,
        r#"[]"#,
    ] {
        let error = save_screenshot(Platform::Ios, response.as_bytes(), &target).unwrap_err();
        assert!(matches!(error, ScreenshotError::Malformed(_)), "{error}");
    }
    assert!(!directory.0.exists());
}

#[test]
fn screenshot_distinguishes_handled_capture_failure() {
    let directory = TestDirectory::new();
    let target = directory.0.join("capture.png");
    let error = save_screenshot(
        Platform::Android,
        br#"{"result":{"success":false,"error":"no bitmap"}}"#,
        &target,
    )
    .unwrap_err();

    assert!(matches!(error, ScreenshotError::Capture(_)));
    assert_eq!(
        error.to_string(),
        "Screenshot failed on the Android automation server: no bitmap"
    );
    assert!(!directory.0.exists());
}
