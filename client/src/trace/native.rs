use super::{Metric, Span};
use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const STAGES: [&str; 12] = [
    "request",
    "decode",
    "queue_wait",
    "operation",
    "ui_sync",
    "poll",
    "poll_wait",
    "screenshot_capture",
    "png_encode",
    "base64_encode",
    "response_encode",
    "screenshot_capture_encode",
];

impl Span {
    pub(crate) fn request_header(&self) -> String {
        format!("v1;{};{}", self.0.invocation.id, self.0.id)
    }

    pub(crate) fn native_response(&self, header: Option<&[u8]>) {
        let invocation = &self.0.invocation;
        let result = header
            .ok_or("missing")
            .and_then(|bytes| decode(bytes, &invocation.id, &self.0.id));
        let (status, spans, missing) = match result {
            Ok((spans, missing)) => ("available", spans, missing),
            Err(status) => (status, json!([]), json!([])),
        };
        invocation.session.emit(json!({"type":"native.timing","sessionId":invocation.session.id,
            "invocationId":invocation.id,"invocationSequence":invocation.sequence,"requestSpanId":self.0.id,
            "process":invocation.platform,"platform":invocation.platform,"operation":invocation.operation,
            "clockDomain":"native.request","status":status,"spans":spans,"missingStages":missing}));
    }
}

fn decode(bytes: &[u8], invocation: &str, request: &str) -> Result<(Value, Value), &'static str> {
    if bytes.len() > 8192 {
        return Err("invalid");
    }
    let engine = if bytes.ends_with(b"=") {
        &URL_SAFE
    } else {
        &URL_SAFE_NO_PAD
    };
    let bytes = engine.decode(bytes).map_err(|_| "invalid")?;
    if crate::actions::has_reserved_number_key(&bytes) {
        return Err("invalid");
    }
    let mut body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid")?;
    if number(&body["version"]).ok_or("invalid")? != 1 {
        return Err("unsupported");
    }
    if identifier(&body["invocationId"]).ok_or("invalid")? != invocation
        || identifier(&body["requestSpanId"]).ok_or("invalid")? != request
    {
        return Err("mismatched");
    }
    if body.as_object().is_none_or(|o| o.len() != 5) || validate(&body).is_none() {
        return Err("invalid");
    }
    Ok((body["spans"].take(), body["missingStages"].take()))
}

fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| s.len() == 32 && s.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f')))
}
fn number(value: &Value) -> Option<i64> {
    value.as_i64().filter(|&n| n >= 0)
}

fn validate(body: &Value) -> Option<()> {
    let spans = body["spans"].as_array()?;
    let missing = body["missingStages"].as_array()?;
    if spans.len() > 32 || missing.len() > STAGES.len() {
        return None;
    }
    let mut names = HashSet::new();
    for stage in missing {
        if !STAGES.contains(&stage.as_str()?) || !names.insert(stage.as_str()?) {
            return None;
        }
    }
    let mut intervals = HashMap::new();
    for span in spans {
        let span_id = identifier(&span["spanId"])?;
        let parent = match span.get("parentSpanId")? {
            Value::Null => None,
            id => Some(identifier(id)?),
        };
        if !STAGES.contains(&span["stage"].as_str()?)
            || !matches!(
                span["outcome"].as_str()?,
                "returned" | "thrown" | "timeout" | "cancelled"
            )
        {
            return None;
        }
        let start = number(&span["startOffsetNs"])?;
        let end = start.checked_add(number(&span["durationNs"])?)?;
        if intervals.insert(span_id, (parent, start, end)).is_some() {
            return None;
        }
        let metrics = span.get("metrics");
        if span.as_object()?.len() != 6 + usize::from(metrics.is_some()) {
            return None;
        }
        if let Some(metrics) = metrics {
            for (name, value) in metrics.as_object()? {
                if ![
                    Metric::RequestBytes,
                    Metric::ResponseBytes,
                    Metric::DecodedBytes,
                    Metric::PollCount,
                    Metric::WaitNs,
                ]
                .iter()
                .any(|metric| metric.name() == name)
                {
                    return None;
                }
                number(value)?;
            }
        }
    }
    for &(mut parent, mut start, mut end) in intervals.values() {
        let mut depth = 0;
        while let Some(id) = parent {
            depth += 1;
            let (ancestor, lower, upper) = *intervals.get(id)?;
            if depth >= intervals.len() || lower > start || upper < end {
                return None;
            }
            (parent, start, end) = (ancestor, lower, upper);
        }
    }
    Some(())
}
