use serde_json::{Value, json};

/// Returns the JSON Schema of a provider config.
pub fn config() -> Value {
    json!({
        "type": "object",
        "description": "The config passed to the plugin, in the shape of the plugin's schema from \
                        list_plugins. When a provider is replaced with the same plugin, \
                        write-only properties the config omits keep their stored values, and \
                        null removes one.",
    })
}

/// Returns the JSON Schema of a provider's capabilities with a description.
pub fn capabilities(description: &str) -> Value {
    let boolean = |description: &str| json!({ "type": "boolean", "description": description });
    let strings = |description: &str| {
        json!({
            "type": "array",
            "description": description,
            "items": { "type": "string" },
        })
    };
    let read_or_write = |description: &str| {
        json!({
            "description": description,
            "anyOf": [{ "type": "boolean" }, { "const": "read" }],
        })
    };
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "blobs": boolean("Whether model and tool calls can read images and tool calls can create them."),
            "http": strings(
                "Origins outgoing HTTP requests may use, such as https://api.example.com or \
                 https://*.example.com for its subdomains.",
            ),
            "filesystem": {
                "type": "array",
                "description": "Host directories visible to the provider.",
                "items": {
                    "type": "object",
                    "properties": {
                        "host_path": {
                            "type": "string",
                            "description": "The directory on the host, relative to Fleet's config directory.",
                        },
                        "guest_path": {
                            "type": "string",
                            "description": "The path visible to the provider.",
                        },
                        "read_only": { "type": "boolean" },
                    },
                    "required": ["host_path", "guest_path", "read_only"],
                    "additionalProperties": false,
                },
            },
            "process": {
                "description": "true lets the provider run any program on the host outside its \
                                sandbox. A list allows only those exact commands.",
                "anyOf": [
                    { "type": "boolean" },
                    {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "program": { "type": "string" },
                                "args": { "type": "array", "items": { "type": "string" } },
                                "env": {
                                    "type": "array",
                                    "description": "Environment variables the command may set or remove.",
                                    "items": { "type": "string" },
                                },
                                "inherit_env": { "type": "boolean" },
                                "cwd": { "type": "string" },
                            },
                            "required": ["program"],
                            "additionalProperties": false,
                        },
                    },
                ],
            },
            "workers": boolean("Whether the provider can keep private workers between calls."),
            "credentials": boolean("Whether the provider can read its saved credentials."),
            "workspaces": {
                "anyOf": [
                    strings("Workspace providers its tool calls can use through the role."),
                    backend(),
                ],
            },
            "roles": read_or_write(
                "true lets tool calls read, write and delete roles, and \"read\" only read them.",
            ),
            "skills": read_or_write(
                "true lets tool calls read, write and delete skills, and \"read\" only read them.",
            ),
            "agents": boolean("Whether tool calls can create and message agents."),
            "tool_calls": boolean("Whether tool calls can see and interrupt their agent's other tool calls."),
            "tool_access": boolean("Whether tool calls can list and call the tools of their agent's role."),
            "registry": read_or_write(
                "true lets tool calls manage plugins and providers, and \"read\" only list them \
                 and preview providers.",
            ),
        },
        "additionalProperties": false,
    })
}

fn backend() -> Value {
    json!({
        "type": "object",
        "description": "Give model generation its own persistent workspace. Review both components and the backend account before approval. Deleting this provider destroys all its workspaces.",
        "properties": {
            "provider": { "type": "string" },
            "version": { "type": "string" },
            "sha256": { "type": "string" },
            "consumer_sha256": { "type": "string" },
        },
        "required": ["provider", "version", "sha256", "consumer_sha256"],
        "additionalProperties": false,
    })
}
