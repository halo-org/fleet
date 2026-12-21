//! The guest and the fixture's exact command allowlist share this one invocation.
use serde_json::{Value, json};

pub const PROGRAM: &str = "/run/probe/antigravity";
pub const MODEL: &str = "gemini-3.1-pro-preview";

pub fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"n": {"type": "integer", "minimum": 0, "maximum": u32::MAX}},
        "required": ["n"],
        "additionalProperties": false
    })
}

pub fn args() -> Vec<String> {
    let schema = json!({
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "calls": {
                "type": "array",
                "maxItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"enum": ["square"]},
                        "input": input_schema()
                    },
                    "required": ["name", "input"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["text", "calls"],
        "additionalProperties": false
    });
    [
        "--no-server",
        "--disable-slash-commands",
        "--agent",
        "limited",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "-p",
        "",
        "--json-schema",
        &schema.to_string(),
    ]
    .map(String::from)
    .into()
}
