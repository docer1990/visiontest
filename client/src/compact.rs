use crate::inspection::Arguments;
use crate::read_operations::Platform;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Debug)]
pub(crate) struct Compact {
    class: Option<String>,
    region: Option<Region>,
    bounds: bool,
}

#[derive(Debug)]
struct Region {
    x: Range<i32>,
    y: Range<i32>,
}

impl Region {
    fn parse(value: &str) -> Result<Self, String> {
        let invalid = "region must contain four integers: x,y,width,height";
        let mut parts = value.split(',').map(|part| part.trim().parse::<i32>().ok());
        let [x, y, width, height] = std::array::from_fn(|_| parts.next().flatten());
        let (Some(x), Some(y), Some(width), Some(height), None) =
            (x, y, width, height, parts.next())
        else {
            return Err(invalid.into());
        };
        if x < 0 || y < 0 || width <= 0 || height <= 0 {
            return Err("region x/y must be nonnegative and width/height positive".into());
        }
        let overflow = "region edges must not exceed Int.MAX_VALUE";
        Ok(Self {
            x: x..x.checked_add(width).ok_or(overflow)?,
            y: y..y.checked_add(height).ok_or(overflow)?,
        })
    }

    fn contains(&self, element: &Value) -> Result<bool> {
        let x = element["centerX"]
            .as_i64()
            .context("Automation result.centerX must be integer")?;
        let y = element["centerY"]
            .as_i64()
            .context("Automation result.centerY must be integer")?;
        Ok(self.x.contains(&i32::try_from(x)?) && self.y.contains(&i32::try_from(y)?))
    }
}

impl Compact {
    pub(crate) fn parse(args: &Arguments<'_>) -> Result<Option<Self>, String> {
        let compact = args.flag("compact")?;
        let class = args.string("type")?;
        let region = args.string("region")?;
        let bounds = args.flag("includeBounds")?;
        if !compact {
            if class.is_some() || region.is_some() || bounds {
                return Err("type, region and includeBounds require compact".into());
            }
            return Ok(None);
        }
        if class.is_some_and(|s| s.trim().is_empty()) {
            return Err("type must not be blank".into());
        }
        Ok(Some(Self {
            class: class.map(str::to_owned),
            region: region.map(Region::parse).transpose()?,
            bounds,
        }))
    }

    pub(crate) fn project(&self, platform: Platform, elements: &[Value]) -> Result<Value> {
        let ios = matches!(platform, Platform::Ios);
        let counts = selector_counts(elements, ios);
        let mut selected = Vec::new();
        for element in elements {
            if let Some(region) = &self.region
                && !region.contains(element)?
            {
                continue;
            }
            if self
                .class
                .as_deref()
                .is_some_and(|class| element["className"] != class)
            {
                continue;
            }
            selected.push(compact_element(element, ios, self.bounds, &counts));
        }
        Ok(json!({
            "success":true, "format":"compact-v1", "count":selected.len(),
            "observedCount":elements.len(), "elements":selected,
        }))
    }
}

const SELECTORS: [&str; 3] = ["resourceId", "contentDescription", "text"];
type Counts<'a> = HashMap<(&'static str, &'a str), usize>;

fn presentation<'a>(element: &'a Value, key: &str) -> Option<&'a str> {
    element[key].as_str().filter(|s| !s.is_empty())
}

fn selector_counts(elements: &[Value], ios: bool) -> Counts<'_> {
    let mut counts = HashMap::new();
    let mut keys = HashSet::new();
    for element in elements {
        for key in SELECTORS {
            if let Some(value) = presentation(element, key) {
                keys.insert((key, value));
            }
        }
        if ios {
            for field in ["text", "contentDescription", "value"] {
                if let Some(value) = presentation(element, field) {
                    keys.insert(("text", value));
                    keys.insert(("resourceId", value));
                }
            }
        }
        for key in keys.drain() {
            *counts.entry(key).or_default() += 1;
        }
    }
    counts
}

fn compact_element(element: &Value, ios: bool, bounds: bool, counts: &Counts<'_>) -> Value {
    let mut result = json!({"selector":null});
    for key in SELECTORS {
        if let Some(value) = presentation(element, key).filter(|s| !s.trim().is_empty()) {
            result["selector"] = json!({key:value});
            if let Some(count) = counts.get(&(key, value)).filter(|&&n| n > 1) {
                result["selectorMatches"] = json!(count);
            }
            break;
        }
    }
    let description = presentation(element, "contentDescription");
    let label = presentation(element, "text").or(description);
    let value = presentation(element, "value");
    for (field, text) in [
        ("type", presentation(element, "className")),
        ("label", label),
        (
            "contentDescription",
            description.filter(|_| description != label),
        ),
        (
            "value",
            value.filter(|_| ios && value != label && value != description),
        ),
    ] {
        if let Some(text) = text {
            result[field] = json!(text);
        }
    }
    if let Some(enabled) = element.get("isEnabled") {
        result["enabled"] = enabled.clone();
    }
    if !ios {
        for (native, key) in [
            ("isClickable", "clickable"),
            ("isCheckable", "checkable"),
            ("isScrollable", "scrollable"),
            ("isLongClickable", "longClickable"),
        ] {
            if let Some(state) = element.get(native) {
                result[key] = state.clone();
            }
        }
    }
    if bounds {
        for key in ["bounds", "centerX", "centerY"] {
            if let Some(value) = element.get(key).filter(|value| *value != "") {
                result[key] = value.clone();
            }
        }
    }
    result
}
