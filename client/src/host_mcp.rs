mod calls;
mod catalog;
mod queue;
mod stdio;

use calls::PreparedCall;
use serde_json::{Value, json};
pub use stdio::serve;

enum Dispatch {
    Reply(Value),
    ToolCall(Value, PreparedCall),
    Cancel(Value),
}

fn success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id": id, "result": result})
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message, "data":{}}})
}
