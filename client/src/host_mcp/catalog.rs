use serde_json::{Value, json};
use visiontest::actions::{Action, DIRECTIONS, DISTANCES, ElementAction, KEY_ACTIONS, SPEEDS};
use visiontest::inspection::InspectionKind;
use visiontest::management::Kind;
use visiontest::read_operations::Platform;

fn action_schema(action: Action) -> Value {
    let mut schema = json!({"properties": {}, "type":"object"});
    if !action.coordinates().is_empty() {
        schema["required"] = json!(action.coordinates());
        for &name in action.coordinates() {
            schema["properties"][name] = json!({"type":"integer"});
        }
    }
    if action.app_scoped() {
        schema["properties"]["bundleId"] = json!({"type": "string"});
    }
    match action {
        Action::Swipe => {
            schema["properties"]["steps"] = json!({"type":"integer","minimum":1,"default":20});
        }
        Action::SwipeDirection => {
            schema["required"] = json!(["direction"]);
            schema["properties"]["direction"] = json!({"type":"string","enum":DIRECTIONS});
            schema["properties"]["distance"] =
                json!({"type":"string","enum":DISTANCES,"default":"medium"});
            schema["properties"]["speed"] =
                json!({"type":"string","enum":SPEEDS,"default":"normal"});
        }
        Action::PressKey => {
            schema["properties"]["action"] = json!({"type":"string", "enum":KEY_ACTIONS});
            schema["properties"]["keyCode"] =
                json!({"type":"integer", "minimum":0, "maximum":i32::MAX});
        }
        Action::HandleAlert => {
            schema["required"] = json!(["action"]);
            schema["properties"]["action"] = json!({"type":"string", "enum":["accept", "dismiss"]});
            schema["properties"]["buttonLabel"] = json!({"type":"string"});
        }
        _ => (),
    }
    schema
}

pub(super) enum ToolOperation {
    Management(Kind),
    DeviceInfo,
    Screenshot,
    Hierarchy,
    Inspection(InspectionKind),
    Action(Action),
}

pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) platform: Platform,
    pub(super) operation: ToolOperation,
    description: &'static str,
}

impl Tool {
    pub(super) fn schema(&self) -> Value {
        let description = if matches!(self.operation, ToolOperation::Screenshot) {
            format!(
                "{}\n\nOPTIONAL PARAMETERS:\n- outputPath: Absolute or relative path where the PNG will be written.\n  Relative paths resolve against the MCP server's working directory (typically the\n  user's current project). If the file already exists it will be overwritten.\n  Missing parent directories are created automatically.\n  If omitted, saves to ./screenshots/{}_<yyyyMMdd_HHmmss>.png relative to\n  the server's working directory (i.e. the current project, not the visiontest install dir).\n\nReturns the absolute path of the saved PNG.",
                self.description, self.name
            )
        } else {
            self.description.to_owned()
        };
        let schema = match self.operation {
            ToolOperation::Management(kind) if kind.id_key(self.platform).is_some() => {
                json!({"type":"object","properties":{},"required":[kind.id_key(self.platform).unwrap()]})
            }
            ToolOperation::Action(Action::Element(kind)) => element_schema(kind, self.platform),
            ToolOperation::Action(action) => action_schema(action),
            ToolOperation::Inspection(InspectionKind::Interactive) => {
                interactive_schema(self.platform)
            }
            ToolOperation::Hierarchy if matches!(self.platform, Platform::Ios) => {
                json!({"type":"object","properties":{"bundleId":{"type":"string"}}})
            }
            _ => json!({"properties": {}, "type":"object"}),
        };
        json!({
            "name": self.name, "description": description,
            "inputSchema": schema
        })
    }
}

fn element_schema(kind: ElementAction, platform: Platform) -> Value {
    let mut schema = json!({"type":"object","properties":{}});
    if kind == ElementAction::Swipe {
        schema["required"] = json!(["direction"]);
        if matches!(platform, Platform::Android) {
            return schema;
        }
        schema["properties"]["direction"] = json!({"type":"string","enum":DIRECTIONS});
        schema["properties"]["speed"] = json!({"type":"string","enum":SPEEDS,"default":"normal"});
    } else {
        schema["properties"]["timeoutMs"] =
            json!({"type":"integer","minimum":1,"maximum":30000,"default":10000});
    }
    let fields = if kind == ElementAction::InputText {
        schema["required"] = json!(["text"]);
        schema["properties"]["text"] = json!({"type":"string"});
        [
            "targetText",
            "targetTextContains",
            "targetResourceId",
            "targetClassName",
            "targetContentDescription",
        ]
    } else {
        [
            "text",
            "textContains",
            "resourceId",
            "className",
            "contentDescription",
        ]
    };
    for key in fields {
        schema["properties"][key] = json!({"type":"string"});
    }
    if matches!(platform, Platform::Ios) {
        schema["properties"]["bundleId"] = json!({"type":"string"});
    }
    if matches!(kind, ElementAction::LongPress | ElementAction::DoubleTap) {
        for key in ["x", "y"] {
            schema["properties"][key] = json!({"type":"integer","minimum":0});
        }
    }
    schema
}

fn interactive_schema(platform: Platform) -> Value {
    let mut properties = json!({
        "compact": {"type":"boolean", "description":"Return compact-v1 JSON (default false)"},
        "type": {"type":"string", "description":"Exact native className; requires compact"},
        "region": {"type":"string", "description":"Center region x,y,width,height in native units; requires compact"},
        "includeBounds": {"type":"boolean", "description":"Retain native bounds and centers; requires compact"},
        "includeDisabled": {"type":"boolean", "description":"Include disabled elements (default false)"}
    });
    if matches!(platform, Platform::Ios) {
        properties["bundleId"] = json!({"type":"string", "description":"App bundle ID (default: foreground app, then SpringBoard)"});
    }
    json!({"type":"object","properties":properties})
}

pub(super) const TOOLS: [Tool; 52] = [
    Tool {
        name: "android_get_device_info",
        platform: Platform::Android,
        operation: ToolOperation::DeviceInfo,
        description: concat!(
            "Gets device information from the connected Android device via the automation server.\n",
            "The automation server must be running first (use start_automation_server).\n\n",
            "RETURNS:\n- Display size (width x height in pixels)\n",
            "- Display rotation (0, 90, 180, or 270 degrees)\n- SDK version (Android API level)\n\n",
            "USE CASES:\n- Determine screen dimensions for calculating tap/swipe coordinates\n",
            "- Check device orientation before performing gestures\n- Verify SDK version for feature compatibility"
        ),
    },
    Tool {
        name: "android_screenshot",
        platform: Platform::Android,
        operation: ToolOperation::Screenshot,
        description: concat!(
            "Captures a screenshot of the current Android device display and saves it as a PNG file on the host.\n",
            "The automation server must be running first (use start_automation_server)."
        ),
    },
    Tool {
        name: "ios_get_device_info",
        platform: Platform::Ios,
        operation: ToolOperation::DeviceInfo,
        description: concat!(
            "Gets device information from the iOS simulator via the automation server.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n\n",
            "RETURNS:\n- Display size (width x height in pixels)\n- Display rotation\n- iOS version\n- Device model"
        ),
    },
    Tool {
        name: "ios_screenshot",
        platform: Platform::Ios,
        operation: ToolOperation::Screenshot,
        description: concat!(
            "Captures a screenshot of the current iOS simulator display and saves it as a PNG file on the host.\n",
            "The iOS automation server must be running first (use ios_start_automation_server)."
        ),
    },
    Tool {
        name: "get_ui_hierarchy",
        platform: Platform::Android,
        operation: ToolOperation::Hierarchy,
        description: concat!(
            "Gets the COMPLETE UI hierarchy as XML from the current screen.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PREFER 'get_interactive_elements' for most tasks - it returns a cleaner,\n",
            "filtered list of elements you can actually interact with.\n",
            "\n",
            "USE THIS TOOL WHEN YOU NEED:\n",
            "- Full XML structure with parent-child relationships\n",
            "- Debug why an element isn't found by get_interactive_elements\n",
            "- Analyze layout containers and view hierarchy\n",
            "- Find elements with unusual/custom class names\n",
            "- Inspect raw accessibility properties\n",
            "\n",
            "RETURNS: Verbose XML with ALL elements including:\n",
            "- Layout containers (FrameLayout, LinearLayout, etc.)\n",
            "- Invisible or disabled elements\n",
            "- Every node in the accessibility tree\n",
            "\n",
            "TIP: Start with get_interactive_elements. Only use this if you need\n",
            "the full structure or can't find what you're looking for.",
        ),
    },
    Tool {
        name: "ios_get_ui_hierarchy",
        platform: Platform::Ios,
        operation: ToolOperation::Hierarchy,
        description: concat!(
            "Gets the COMPLETE UI hierarchy as XML from the current iOS simulator screen.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PREFER 'ios_get_interactive_elements' for most tasks - it returns a cleaner,\n",
            "filtered list of elements you can actually interact with.\n",
            "\n",
            "USE THIS TOOL WHEN YOU NEED:\n",
            "- Full XML structure with parent-child relationships\n",
            "- Debug why an element isn't found by ios_get_interactive_elements\n",
            "- Analyze layout structure\n",
            "- Inspect raw accessibility properties\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to query (e.g., \"com.apple.Preferences\").\n",
            "  If not provided, queries springboard (which only shows system UI, not app content).\n",
            "  ALWAYS provide bundleId when inspecting an app's UI.",
        ),
    },
    Tool {
        name: "find_element",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Find),
        description: concat!(
            "Finds a UI element on the current screen of the connected Android device.\n",
            "Returns element info including bounds, text, and properties if found.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "Provide at least ONE of these parameters:\n",
            "- text: Exact text match\n",
            "- textContains: Partial text match\n",
            "- resourceId: Resource ID (e.g., \"com.example:id/button\")\n",
            "- className: Class name (e.g., \"android.widget.Button\")\n",
            "- contentDescription: Accessibility content description\n",
            "\n",
            "FLUTTER APP TIP: Flutter apps expose text labels via 'contentDescription' instead of 'text'.\n",
            "If you cannot find an element by 'text', retry using 'contentDescription' with the same value.",
        ),
    },
    Tool {
        name: "get_interactive_elements",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Interactive),
        description: concat!(
            "Inspect native UI candidates. The automation server must be running.\n",
            "Set compact for compact-v1 JSON; type, region and includeBounds require compact.\n",
            "Region uses display pixels and matches centers in a half-open rectangle.\n",
            "Set includeDisabled to include disabled candidates.\n",
            "Selectors describe observed elements; actions resolve targets again.\n",
            "Prefer tap_on_element with a stable selector. Use coordinates only when\n",
            "coordinates are the intended target.",
        ),
    },
    Tool {
        name: "ios_find_element",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Find),
        description: concat!(
            "Finds a UI element on the current iOS simulator screen.\n",
            "Returns element info including bounds, text, and properties if found.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "Provide at least ONE of these parameters:\n",
            "- text: Exact text match\n",
            "- textContains: Partial text match\n",
            "- resourceId: Accessibility identifier\n",
            "- className: Element type name (e.g., \"Button\", \"TextField\")\n",
            "- contentDescription: Accessibility label\n",
            "- bundleId: Bundle ID of the app to search in (e.g., \"com.apple.Preferences\").\n",
            "  If not provided, searches springboard. ALWAYS provide bundleId when searching in an app.",
        ),
    },
    Tool {
        name: "ios_get_interactive_elements",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Interactive),
        description: concat!(
            "Inspect native UI candidates. The automation server must be running.\n",
            "Set compact for compact-v1 JSON; type, region and includeBounds require compact.\n",
            "Region uses screen points and matches centers in a half-open rectangle.\n",
            "Defaults to the foreground app, then SpringBoard. Set bundleId to select an app.\n",
            "Selectors describe observed elements; actions resolve targets again.\n",
            "Prefer ios_tap_on_element with a stable selector. Use coordinates only when\n",
            "coordinates are the intended target.",
        ),
    },
    Tool {
        name: "wait_for_element",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: false }),
        description: concat!(
            "Waits for a UI element to appear on the current screen, polling every\n",
            "500ms until it is found or the timeout elapses.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PREFER THIS over calling 'find_element' in a loop after taps or navigation —\n",
            "one call absorbs the whole wait.\n",
            "\n",
            "Provide at least ONE selector (same as find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "RETURNS: The element info (same shape as find_element) as soon as it appears.\n",
            "Fails with a timeout error naming the selectors if it never appears.",
        ),
    },
    Tool {
        name: "wait_until_gone",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: true }),
        description: concat!(
            "Waits for a UI element to disappear from the current screen, polling every\n",
            "500ms until it is gone or the timeout elapses.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES: loading spinners, dialogs being dismissed, splash screens.\n",
            "\n",
            "Provide at least ONE selector (same as find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "Fails with a timeout error if the element is still present at the deadline.\n",
            "A server failure is reported as an error, never as \"gone\".",
        ),
    },
    Tool {
        name: "ios_wait_for_element",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: false }),
        description: concat!(
            "Waits for a UI element to appear on the current iOS simulator screen, polling every\n",
            "500ms until it is found or the timeout elapses.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PREFER THIS over calling 'ios_find_element' in a loop after taps or navigation —\n",
            "one call absorbs the whole wait.\n",
            "\n",
            "Provide at least ONE selector (same as ios_find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to search in. ALWAYS provide it when waiting in an app.\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "RETURNS: The element info (same shape as ios_find_element) as soon as it appears.\n",
            "Fails with a timeout error naming the selectors if it never appears.",
        ),
    },
    Tool {
        name: "ios_wait_until_gone",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: true }),
        description: concat!(
            "Waits for a UI element to disappear from the current iOS simulator screen, polling every\n",
            "500ms until it is gone or the timeout elapses.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "USE CASES: loading spinners, sheets being dismissed, splash screens.\n",
            "\n",
            "Provide at least ONE selector (same as ios_find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to search in. ALWAYS provide it when waiting in an app.\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "Fails with a timeout error if the element is still present at the deadline.\n",
            "A server failure is reported as an error, never as \"gone\".",
        ),
    },
    Tool {
        name: "android_tap_by_coordinates",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Tap),
        description: concat!(
            "Tap on the Android device screen at the specified (x, y) coordinates.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "WORKFLOW: Prefer calling 'get_interactive_elements' first to locate tappable elements.\n",
            "Each interactive element includes ready-to-use 'centerX' and 'centerY' fields that you can pass\n",
            "directly as the 'x' and 'y' parameters to this tool.\n",
            "If you instead use 'get_ui_hierarchy' or 'find_element', elements expose bounds in the format\n",
            "[left,top][right,bottom] (e.g., [100,200][300,400]). In that case, manually calculate center\n",
            "coordinates: x = (left + right) / 2, y = (top + bottom) / 2.\n",
            "Example (manual calculation): For bounds [100,200][300,400], tap at x=200, y=300.\n",
            "\n",
            "USE CASES:\n",
            "- Tap buttons, links, or interactive elements after locating them\n",
            "- Tap at specific screen positions for gestures or navigation\n",
            "\n",
            "TIP: If you know the element's text or resourceId, use 'find_element' first\n",
            "to get precise bounds rather than guessing coordinates.",
        ),
    },
    Tool {
        name: "android_swipe",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Swipe),
        description: concat!(
            "Swipe on the Android device screen from one point to another.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PARAMETERS:\n",
            "- startX, startY: Starting coordinates of the swipe\n",
            "- endX, endY: Ending coordinates of the swipe\n",
            "- steps (optional, default 20): Number of steps in the swipe gesture.\n",
            "  Controls speed and smoothness: lower = faster (10 for quick), higher = slower (50-100 for scrolling).\n",
            "\n",
            "USE CASES:\n",
            "- Scroll lists: swipe from bottom to top (e.g., startY=1500, endY=500)\n",
            "- Navigate carousels: swipe horizontally\n",
            "- Pull-to-refresh: swipe from top to bottom\n",
            "\n",
            "EXAMPLE: To scroll down on a 1080x1920 screen, swipe from (540, 1400) to (540, 600).",
        ),
    },
    Tool {
        name: "android_press_back",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Back),
        description: concat!(
            "Press the hardware back button on the Android device.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES:\n",
            "- Navigate to the previous screen in an app\n",
            "- Dismiss dialogs, popups, or bottom sheets\n",
            "- Close the on-screen keyboard\n",
            "- Exit full-screen or immersive modes\n",
            "- Cancel ongoing operations (e.g., close a search bar)\n",
            "\n",
            "BEHAVIOR:\n",
            "- Equivalent to pressing the physical/virtual back button\n",
            "- Apps may intercept this action for custom behavior\n",
            "- Multiple presses may be needed to fully exit nested screens\n",
            "\n",
            "TIP: Use 'get_ui_hierarchy' after pressing back to verify the expected\n",
            "screen is now displayed before proceeding with further actions.",
        ),
    },
    Tool {
        name: "android_press_home",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Home),
        description: concat!(
            "Press the hardware home button on the Android device.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES:\n",
            "- Return to the device home screen from any app\n",
            "- Minimize the current app without closing it\n",
            "- Exit immersive or full-screen modes\n",
            "- Reset navigation state to a known starting point\n",
            "- Switch context before launching a different app\n",
            "\n",
            "BEHAVIOR:\n",
            "- Equivalent to pressing the physical/virtual home button\n",
            "- The current app moves to the background (not terminated)\n",
            "- Always navigates to the launcher/home screen\n",
            "- Works regardless of app state or navigation depth\n",
            "\n",
            "TIP: Use 'get_ui_hierarchy' after pressing home to confirm you're on the\n",
            "home screen, then use 'launch_app_android' to start a different app.",
        ),
    },
    Tool {
        name: "ios_tap_by_coordinates",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Tap),
        description: concat!(
            "Tap on the iOS simulator screen at the specified (x, y) coordinates.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "WORKFLOW: First call 'ios_get_interactive_elements' to locate the target element.\n",
            "Use the centerX, centerY values from the returned elements.",
        ),
    },
    Tool {
        name: "ios_swipe",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Swipe),
        description: concat!(
            "Swipe on the iOS simulator screen from one point to another.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PARAMETERS:\n",
            "- startX, startY: Starting coordinates\n",
            "- endX, endY: Ending coordinates\n",
            "- steps (optional, default 20): Controls speed (maps to duration: steps * 0.05 seconds)",
        ),
    },
    Tool {
        name: "ios_press_home",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Home),
        description: concat!(
            "Press the home button on the iOS simulator.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "Returns to the home screen. The current app moves to the background.",
        ),
    },
    Tool {
        name: "android_clear_text",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::ClearText),
        description: "Clears the currently focused editable Android element.",
    },
    Tool {
        name: "android_press_key",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::PressKey),
        description: "Presses one Android key by keyCode or named action: enter, tab, backspace, delete, escape.",
    },
    Tool {
        name: "ios_dismiss_keyboard",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::DismissKeyboard),
        description: "Dismisses a visible iOS software keyboard and verifies that it disappears.",
    },
    Tool {
        name: "ios_handle_alert",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::HandleAlert),
        description: "Accepts or dismisses an app or system alert, optionally by exact button label.",
    },
    Tool {
        name: "android_swipe_direction",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::SwipeDirection),
        description: concat!(
            "Swipe in a direction on the Android device screen.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "SIMPLER than 'android_swipe' - no need to calculate coordinates!\n",
            "Automatically uses screen center and calculates start/end points.\n",
            "\n",
            "PARAMETERS:\n",
            "- direction (required): \"up\", \"down\", \"left\", \"right\"\n",
            "- distance (optional): \"short\" (20%), \"medium\" (40%, default), \"long\" (60%)\n",
            "- speed (optional): \"slow\", \"normal\" (default), \"fast\"\n",
            "\n",
            "DIRECTION BEHAVIOR:\n",
            "- \"up\"    → Finger moves up, content scrolls DOWN (see more below)\n",
            "- \"down\"  → Finger moves down, content scrolls UP (see more above)\n",
            "- \"left\"  → Finger moves left (next item in carousel)\n",
            "- \"right\" → Finger moves right (previous item / go back)\n",
            "\n",
            "EXAMPLES:\n",
            "- Scroll a list down: direction=\"up\"\n",
            "- Scroll a list up: direction=\"down\"\n",
            "- Next carousel item: direction=\"left\"\n",
            "- Pull to refresh: direction=\"down\", distance=\"long\", speed=\"slow\"\n",
            "\n",
            "USE 'android_swipe' instead when you need:\n",
            "- Precise start/end coordinates\n",
            "- Swipe from a specific element\n",
            "- Diagonal swipes",
        ),
    },
    Tool {
        name: "ios_swipe_direction",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::SwipeDirection),
        description: concat!(
            "Swipe in a direction on the iOS simulator screen.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "SIMPLER than 'ios_swipe' - no need to calculate coordinates!\n",
            "\n",
            "PARAMETERS:\n",
            "- direction (required): \"up\", \"down\", \"left\", \"right\"\n",
            "- distance (optional): \"short\" (20%), \"medium\" (40%, default), \"long\" (60%)\n",
            "- speed (optional): \"slow\", \"normal\" (default), \"fast\"\n",
            "\n",
            "DIRECTION BEHAVIOR:\n",
            "- \"up\"    → Finger moves up, content scrolls DOWN\n",
            "- \"down\"  → Finger moves down, content scrolls UP\n",
            "- \"left\"  → Finger moves left (next item)\n",
            "- \"right\" → Finger moves right (previous item)",
        ),
    },
    Tool {
        name: "android_swipe_on_element",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::Swipe)),
        description: r#"Swipe on a specific UI element in a direction.
The automation server must be running first (use start_automation_server).

PERFECT FOR:
- Carousels and horizontal scrollers
- ViewPagers and tab swiping
- Sliders and seek bars
- Any scrollable element that isn't full-screen

PARAMETERS:
- direction (required): "up", "down", "left", "right"
- At least ONE selector (to find the element):
  - resourceId: e.g., "com.example:id/carousel"
  - text: Exact text match
  - textContains: Partial text match
  - className: e.g., "androidx.recyclerview.widget.RecyclerView"
  - contentDescription: Accessibility label
- speed (optional): "slow", "normal" (default), "fast"

HOW IT WORKS:
1. Finds the element using the provided selector
2. Calculates swipe coordinates within the element's bounds
3. Performs the swipe (70% of element dimension)

EXAMPLES:
- Carousel next: resourceId="carousel", direction="left"
- Carousel previous: resourceId="carousel", direction="right"
- Scroll list in container: className="RecyclerView", direction="up"

USE 'android_swipe_direction' for full-screen scrolling.
USE 'android_swipe' for precise coordinate control."#,
    },
    Tool {
        name: "tap_on_element",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::Tap)),
        description: r#"Waits until a matching Android element is actionable, then taps it. Requires a selector; timeoutMs defaults to 10000ms and has a 30000ms maximum. Does not auto-scroll."#,
    },
    Tool {
        name: "android_long_press",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::LongPress)),
        description: r#"Long-presses exactly one Android target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "android_double_tap",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::DoubleTap)),
        description: r#"Double-taps exactly one Android target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "android_input_text",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::InputText)),
        description: r#"Types text into the focused element or an optional selector target.
Selector targets wait until editable and focused.

WORKFLOW: Prefer tap_on_element with a stable selector to focus a text field,
then call this tool to type text into it. Use android_tap_by_coordinates only when
coordinates are the intended target."#,
    },
    Tool {
        name: "ios_swipe_on_element",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::Swipe)),
        description: r#"Swipe within a matching iOS element. Requires at least one selector. bundleId scopes the app and is not a selector; defaults to Springboard. resourceId is the accessibility identifier, className the element type, and contentDescription the accessibility label. The automation server must be running."#,
    },
    Tool {
        name: "ios_tap_on_element",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::Tap)),
        description: r#"Waits until a matching iOS element is actionable, then taps it. Requires a selector; bundleId scopes the app and is not a selector. timeoutMs defaults to 10000ms and has a 30000ms maximum. Does not auto-scroll."#,
    },
    Tool {
        name: "ios_long_press",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::LongPress)),
        description: r#"Long-presses exactly one iOS target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "ios_double_tap",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::DoubleTap)),
        description: r#"Double-taps exactly one iOS target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "ios_input_text",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::InputText)),
        description: r#"Types text into the focused element or an optional selector target.
Selector targets wait until editable and focused.

WORKFLOW: Prefer ios_tap_on_element with a stable selector to focus a text field,
then call this tool to type text into it. Use ios_tap_by_coordinates only when
coordinates are the intended target."#,
    },
    Tool {
        name: "available_device_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Available),
        description: "Returns detailed information about the first available Android device, including model, Android version, SDK version, and device state. Automatically selects the first active device connected via ADB.",
    },
    Tool {
        name: "list_apps_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::List),
        description: "Returns a complete list of all applications installed on the Android device. Returns package names (e.g., com.example.app) for all installed apps.",
    },
    Tool {
        name: "info_app_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Info),
        description: "Returns detailed information about a specific Android application. Requires 'packageName' parameter (e.g., com.example.app). Returns version info, SDK requirements, installation dates, and permissions.",
    },
    Tool {
        name: "launch_app_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Launch),
        description: "Launches an Android application on the connected device. Requires 'packageName' parameter (e.g., com.example.app). Uses monkey command to launch the app's main activity.",
    },
    Tool {
        name: "install_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Install),
        description: "Installs the automation server APKs on the connected Android device. Run this once before using start_automation_server.",
    },
    Tool {
        name: "start_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Start),
        description: "Starts the automation server on the connected Android device. The APKs must be installed first using install_automation_server. Sets up port forwarding and starts the instrumentation server.",
    },
    Tool {
        name: "automation_server_status",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Status),
        description: "Checks if the automation server is running on the connected Android device. Returns server status and connection information.",
    },
    Tool {
        name: "stop_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Stop),
        description: "Stops the automation server on the connected Android device.\nForce-stops the instrumentation and server app processes and removes\nthe ADB port forwarding for tcp:9008.\n\nIdempotent: succeeds with an informational message when the server\nis not running. Use 'start_automation_server' to start it again later.",
    },
    Tool {
        name: "ios_available_device",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Available),
        description: "Returns detailed information about the first available iOS device or simulator. Includes device ID, name, type, state (Booted/Shutdown), iOS version, and model. Prioritizes booted simulators over shutdown ones.",
    },
    Tool {
        name: "ios_list_apps",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::List),
        description: "Returns a complete list of all applications installed on the iOS device or simulator. Returns bundle IDs (e.g., com.apple.mobilesafari) for all installed apps. Device must be booted.",
    },
    Tool {
        name: "ios_info_app",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Info),
        description: "Returns detailed information about a specific iOS application. Requires 'bundleId' parameter (e.g., com.apple.mobilesafari). Returns bundle ID and app container path. Device must be booted.",
    },
    Tool {
        name: "ios_launch_app",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Launch),
        description: "Launches an iOS application on the device or simulator. Requires 'bundleId' parameter (e.g., com.apple.mobilesafari). Device must be booted before launching apps.",
    },
    Tool {
        name: "ios_start_automation_server",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Start),
        description: "Starts the iOS automation server on the booted iOS simulator.\nUses pre-built test bundle if available, otherwise builds from source.\n\nThe server starts on port 9009 and is directly\naccessible at localhost (no port forwarding needed for iOS simulators).",
    },
    Tool {
        name: "ios_automation_server_status",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Status),
        description: "Checks if the iOS automation server is running on the simulator. Returns server status and connection information.",
    },
    Tool {
        name: "ios_stop_automation_server",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Stop),
        description: "Stops the iOS automation server running on the simulator.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_action_schemas_describe_required_inputs_and_options() {
        for action in [Action::Tap, Action::Swipe, Action::SwipeDirection] {
            let schema = action_schema(action);
            for name in schema["required"].as_array().unwrap() {
                let key = name.as_str().unwrap();
                assert_eq!(
                    schema["properties"][key]["type"],
                    if key == "direction" {
                        "string"
                    } else {
                        "integer"
                    }
                );
            }
        }
        assert_eq!(
            action_schema(Action::Swipe)["properties"]["steps"]["type"],
            "integer"
        );
        assert_eq!(
            action_schema(Action::Swipe)["properties"]["steps"]["minimum"],
            1
        );
        let schema = action_schema(Action::SwipeDirection);
        for (key, values) in [
            ("direction", json!(DIRECTIONS)),
            ("distance", json!(DISTANCES)),
            ("speed", json!(SPEEDS)),
        ] {
            assert_eq!(schema["properties"][key]["enum"], values);
        }
    }
}
