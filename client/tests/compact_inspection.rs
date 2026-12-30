use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use visiontest::host_cli::parse_command;

#[test]
fn compact_projection_preserves_targets_and_acquisition_failures() -> Result<()> {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../benchmarks/compact-inspection/v1");
    let mut records = Vec::new();
    for platform in ["android", "ios"] {
        for case in ["ambiguous", "failure", "form", "navigation"] {
            let id = format!("{platform}-{case}");
            let path = fixtures.join(format!("{id}.json"));
            let fixture: Value =
                serde_json::from_slice(&fs::read(&path).with_context(|| id.clone())?)?;
            assert_eq!(fixture["id"], id);
            assert_eq!(fixture["platform"], platform, "{id}");
            let full = &fixture["full"];
            let command = parse_command(
                &["get_interactive_elements", "-p", platform, "--compact"].map(String::from),
            )?;
            let response = serde_json::to_vec(&json!({"result": full}))?;
            let compact = command.render(&response, Path::new("."))?;
            let result: Value = serde_json::from_str(&compact)?;
            if case == "failure" {
                assert_eq!(full["success"], false, "{id}");
                assert_eq!(&result, full, "{id}");
            } else {
                let expected = fixture["expected"]
                    .as_array()
                    .context("missing target list")?;
                let elements = result["elements"].as_array().context("missing elements")?;
                assert_eq!(result["success"], true, "{id}");
                assert_eq!(result["count"], expected.len(), "{id}");
                assert_eq!(result["observedCount"], expected.len(), "{id}");
                assert_eq!(elements.len(), expected.len(), "{id}");
                for (target, element) in expected.iter().zip(elements) {
                    for (field, value) in target.as_object().context("invalid target")? {
                        assert_eq!(element.get(field), Some(value), "{id} {target} {field}");
                    }
                }
            }
            records.push(json!({"id": id, "full": full.to_string(), "compact": compact}));
        }
    }
    if let Some(output) = std::env::var_os("VISIONTEST_COMPACT_PAYLOADS") {
        fs::write(output, serde_json::to_vec(&records)?)?;
    }
    Ok(())
}
