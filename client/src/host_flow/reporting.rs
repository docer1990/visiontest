use super::{Failure, Flow};
use serde_json::{Value, json};
use std::io::{self, Write};

impl Flow {
    pub(super) fn report_streams(
        &self,
        report: &Value,
        failure: Option<Failure>,
    ) -> (u8, String, String) {
        let stdout = if self.json {
            format!("{report}\n")
        } else {
            let mut output = Vec::new();
            write_text(&mut output, report, failure.as_ref())
                .expect("writing to a vector succeeds");
            String::from_utf8(output).expect("flow report is UTF-8")
        };
        match failure {
            Some(failure) => {
                let mut diagnostic = failure.message;
                if let Some(message) = report["recording"]["error"]["message"].as_str()
                    && message != diagnostic
                {
                    diagnostic.push('\n');
                    diagnostic.push_str(message);
                }
                (failure.code, stdout, diagnostic)
            }
            None => (0, stdout, String::new()),
        }
    }
}

pub(super) fn bounded_result(result: Value, remaining: &mut usize) -> Value {
    if result.is_null() {
        return result;
    }
    let size = result.to_string().len();
    if size > *remaining {
        json!({"omitted": "flow report size limit"})
    } else {
        *remaining -= size;
        result
    }
}

fn write_text(mut output: impl Write, report: &Value, failure: Option<&Failure>) -> io::Result<()> {
    let steps = report["steps"].as_array().unwrap();
    let completed = steps
        .iter()
        .filter(|step| step["status"] == "succeeded")
        .count();
    let skipped = report["skippedSteps"].as_array().unwrap().len();
    let status = if failure.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    write!(
        output,
        "Flow {status}: {completed} completed, {skipped} skipped"
    )?;
    if let Some(failure) = failure {
        if let Some(id) = report["failedStep"].as_str() {
            write!(output, "; failed step {id}")?;
        }
        write!(output, ". {}", failure.message)?;
        if failure.uncertain {
            write!(
                output,
                ". The action effect is unknown. Inspect the UI before retrying."
            )?;
        }
    }
    for step in steps {
        if let Some(path) = step["result"]["path"].as_str() {
            write!(output, "\n{path}")?;
        }
    }
    for (field, label) in [("observations", "Final"), ("evidence", "Evidence")] {
        for record in report[field].as_array().into_iter().flatten() {
            write!(
                output,
                "\n{label} {}: {record}",
                record["kind"].as_str().unwrap()
            )?;
        }
    }
    if let Some(status) = report["recording"]["status"].as_str() {
        write!(output, "\nRecording {status}")?;
        if let Some(error) = report["recording"]["error"]["message"].as_str() {
            write!(output, ". {error}")?;
        }
        if let Some(path) = report["recording"]["path"].as_str() {
            write!(output, "\n{path}")?;
        }
    }
    writeln!(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_flow::{RunContext, parse, words};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn large_observation_diagnostics_leave_space_for_the_report() {
        let failure = Failure::new(1, "RpcError", "界".repeat(8192));
        assert!(failure.message.len() <= 4096);
        assert!(failure.message.starts_with('界'));
    }

    #[test]
    fn admission_error_is_visible_in_text_without_a_failed_step() {
        let flow = parse(&words(&["flow", "-p", "ios", "--step", "press_home"])).unwrap();
        let deadline = flow.deadline();
        let output = flow.run(
            &AtomicBool::new(false),
            deadline,
            |_| {
                Err(visiontest::host_operations::OperationFailure {
                    received_reply: false,
                    code: 4,
                    message: "No available simulator".into(),
                    stop: None,
                    http_status: None,
                    mcp_failure: None,
                    uncertain: false,
                })
            },
            &|| unreachable!(),
            || unreachable!(),
            RunContext::default(),
        );
        let (code, stdout, stderr) = output.streams;
        assert_eq!(code, 4);
        assert_eq!(
            stdout,
            "Flow failed: 0 completed, 1 skipped. No available simulator\n"
        );
        assert_eq!(stderr, "No available simulator");
    }

    #[test]
    fn report_budget_preserves_space_for_diagnostics() {
        let mut budget = 5;
        assert_eq!(bounded_result(json!("abc"), &mut budget), json!("abc"));
        assert_eq!(budget, 0);
        assert_eq!(bounded_result(Value::Null, &mut budget), Value::Null);
        assert!(bounded_result(json!({"large":true}), &mut budget)["omitted"].is_string());
    }
}
