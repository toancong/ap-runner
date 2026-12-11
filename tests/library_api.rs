use ap_runner::{execution::Job, ToolDefinition};
use serde_json::json;

#[test]
fn reusable_library_accepts_the_sdk_tool_schema() {
    let tool = ToolDefinition {
        name: "lookup".into(),
        description: "Read a value".into(),
        schema: json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
    };
    let job: Job = serde_json::from_value(json!({
        "provider":"local", "model":"example", "instructions":"Be concise",
        "input":"Hello", "tools":[tool]
    })).unwrap();
    assert!(job.validate().is_ok());
    let _app = ap_runner::application();
}
