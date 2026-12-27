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
            "databases": boolean("Whether tools can create databases and execute SQL with a database URI."),
            "list_databases": boolean("Allow list_databases to return secret URIs of databases the calling agent created."),
            "list_tasks": boolean("Allow list_tasks to return bound unfinished task names in the caller's context."),
            "blobs": boolean("Whether model and tool calls can read images and tool calls can create them."),
            "http": strings(
                "Origins outgoing HTTP requests may use, such as https://api.example.com or \
                 https://*.example.com for its subdomains.",
            ),
            "websockets": strings(
                "Origins outgoing WebSockets may use, such as wss://api.example.com. Independent of HTTP.",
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
            "workspace": workspace(),
            "workspaces": strings("Workspace providers its tool calls can use."),
            "roles": read_or_write(
                "true lets tool calls read, write and delete roles, and \"read\" only read them.",
            ),
            "skills": read_or_write(
                "true lets tool calls read, write and delete skills, and \"read\" only read them.",
            ),
            "agents": boolean("Whether tool calls can create and message agents."),
            "agent_tasks": boolean("Whether tools can publish and message named children. Requires agents."),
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

fn workspace() -> Value {
    json!({
        "type": "object",
        "description": "A concrete workspace for models and workers. Allows running commands and accessing files and credentials there. Fixed until deletion.",
        "properties": {
            "name": { "type": "string", "description": "A provider:workspace name, not a resolver." },
            "config": { "type": "object" },
        },
        "required": ["name"],
        "additionalProperties": false,
    })
}
