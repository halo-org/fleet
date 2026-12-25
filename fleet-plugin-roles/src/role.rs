use crate::{Configured, roles};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// A role in the shape models read and write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    name: String,
    model: Selection,
    #[serde(default)]
    tools: BTreeMap<String, ToolSelection>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    toolkits: BTreeMap<String, ToolSelection>,
    #[serde(default)]
    system_prompt: String,
    #[serde(default)]
    parameters: BTreeMap<String, Parameter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction: Option<Compaction>,
    #[serde(default)]
    extensions: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    name: String,
    #[serde(default)]
    config: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolSelection {
    name: String,
    #[serde(default)]
    config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameter {
    target: Target,
    #[serde(default)]
    extensions: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    Model { path: Vec<String> },
    Tool { tool: String, path: Vec<String> },
    Toolkit { toolkit: String, path: Vec<String> },
    Extensions { path: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Compaction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
}

impl Role {
    /// Returns the role name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Returns the JSON Schema of a role.
#[expect(
    clippy::too_many_lines,
    reason = "describes the whole role in one place"
)]
pub fn schema() -> Value {
    let selection = |description: &str| {
        json!({
            "type": "object",
            "description": description,
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The provider namespace and item, such as provider:item.",
                },
                "config": {
                    "type": "object",
                    "description": "Config passed to the provider.",
                },
            },
            "required": ["name"],
            "additionalProperties": false,
        })
    };
    let tool_selection = |description: &str, hidden: &str| {
        let mut schema = selection(description);
        schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .expect("selections have properties")
            .insert(
                "hidden".into(),
                json!({
                    "type": "boolean",
                    "description": hidden,
                }),
            );
        schema
    };
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "The role name. Use only ASCII letters, digits, - and _.",
            },
            "model": selection("The model and its config."),
            "tools": {
                "type": "object",
                "description": "Tools by the name the model sees. Names may not contain __.",
                "additionalProperties": tool_selection(
                    "The tool and its config.",
                    "Whether the role has the tool without offering it to the model. Defaults to false.",
                ),
            },
            "toolkits": {
                "type": "object",
                "description": "Collections of tools by alias. Aliases may not contain __.",
                "additionalProperties": tool_selection(
                    "The toolkit and its config.",
                    "Whether the role has the toolkit without offering its tools to the model. Defaults to false.",
                ),
            },
            "system_prompt": {
                "type": "string",
            },
            "parameters": {
                "type": "object",
                "description": "Values that can be set when an agent is created, by parameter name.",
                "additionalProperties": {
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "object",
                            "description": "The config or extension value the parameter replaces.",
                            "properties": {
                                "type": {
                                    "type": "string",
                                    "enum": ["model", "tool", "toolkit", "extensions"],
                                },
                                "tool": {
                                    "type": "string",
                                    "description": "The tool name in tools. Required for tool targets.",
                                },
                                "toolkit": {
                                    "type": "string",
                                    "description": "The toolkit alias in toolkits. Required for toolkit targets.",
                                },
                                "path": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "The object keys leading to the value.",
                                },
                            },
                            "required": ["type", "path"],
                            "additionalProperties": false,
                        },
                        "extensions": {
                            "type": "object",
                            "description": "Parameter metadata such as fleet.title, fleet.description and fleet.schema.",
                        },
                    },
                    "required": ["target"],
                    "additionalProperties": false,
                },
            },
            "compaction": {
                "type": "object",
                "properties": {
                    "threshold": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Overrides the model's proactive compaction threshold in context tokens, if it has one.",
                    },
                    "instructions": {
                        "type": "string",
                        "description": "Custom summarization instructions.",
                    },
                },
                "additionalProperties": false,
            },
            "extensions": {
                "type": "object",
                "description": "Role metadata such as fleet.title, fleet.description, fleet.hidden and fleet.workspace.",
            },
        },
        "required": ["name", "model"],
        "additionalProperties": false,
    })
}

/// Formats a role version as a decimal string.
pub fn version(version: roles::RoleVersion) -> String {
    ((u128::from(version.high) << 64) | u128::from(version.low)).to_string()
}

/// Parses a role version from a decimal string.
pub fn parse_version(value: &str) -> Option<roles::RoleVersion> {
    let version = value.parse::<u128>().ok()?;
    Some(roles::RoleVersion {
        high: u64::try_from(version >> 64).expect("high bits fit in u64"),
        low: u64::try_from(version & u128::from(u64::MAX)).expect("low bits fit in u64"),
    })
}

impl TryFrom<roles::Role> for Role {
    type Error = serde_json::Error;

    fn try_from(role: roles::Role) -> Result<Self, Self::Error> {
        Ok(Self {
            name: role.name,
            model: role.model.try_into()?,
            tools: role
                .tools
                .into_iter()
                .map(|tool| Ok((tool.alias, ToolSelection::new(tool.tool, tool.is_hidden)?)))
                .collect::<Result<_, Self::Error>>()?,
            toolkits: role
                .toolkits
                .into_iter()
                .map(|toolkit| {
                    Ok((
                        toolkit.alias,
                        ToolSelection::new(toolkit.toolkit, toolkit.is_hidden)?,
                    ))
                })
                .collect::<Result<_, Self::Error>>()?,
            system_prompt: role.system_prompt,
            parameters: role
                .parameters
                .into_iter()
                .map(|parameter| {
                    Ok((
                        parameter.name,
                        Parameter {
                            target: match parameter.target {
                                roles::RoleParameterTarget::Model(path) => Target::Model { path },
                                roles::RoleParameterTarget::Tool((tool, path)) => {
                                    Target::Tool { tool, path }
                                }
                                roles::RoleParameterTarget::Toolkit((toolkit, path)) => {
                                    Target::Toolkit { toolkit, path }
                                }
                                roles::RoleParameterTarget::Extensions(path) => {
                                    Target::Extensions { path }
                                }
                            },
                            extensions: serde_json::from_str(&parameter.extensions)?,
                        },
                    ))
                })
                .collect::<Result<_, Self::Error>>()?,
            compaction: role.compaction.map(|compaction| Compaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            extensions: serde_json::from_str(&role.extensions)?,
        })
    }
}

impl From<Role> for roles::Role {
    fn from(role: Role) -> Self {
        Self {
            name: role.name,
            parameters: role
                .parameters
                .into_iter()
                .map(|(name, parameter)| roles::RoleParameter {
                    name,
                    target: match parameter.target {
                        Target::Model { path } => roles::RoleParameterTarget::Model(path),
                        Target::Tool { tool, path } => {
                            roles::RoleParameterTarget::Tool((tool, path))
                        }
                        Target::Toolkit { toolkit, path } => {
                            roles::RoleParameterTarget::Toolkit((toolkit, path))
                        }
                        Target::Extensions { path } => roles::RoleParameterTarget::Extensions(path),
                    },
                    extensions: Value::Object(parameter.extensions).to_string(),
                })
                .collect(),
            model: role.model.into(),
            tools: role
                .tools
                .into_iter()
                .map(|(alias, tool)| roles::RoleTool {
                    alias,
                    tool: Selection {
                        name: tool.name,
                        config: tool.config,
                    }
                    .into(),
                    is_hidden: tool.hidden,
                })
                .collect(),
            toolkits: role
                .toolkits
                .into_iter()
                .map(|(alias, toolkit)| roles::RoleToolkit {
                    alias,
                    toolkit: Selection {
                        name: toolkit.name,
                        config: toolkit.config,
                    }
                    .into(),
                    is_hidden: toolkit.hidden,
                })
                .collect(),
            system_prompt: role.system_prompt,
            compaction: role.compaction.map(|compaction| roles::RoleCompaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            extensions: Value::Object(role.extensions).to_string(),
        }
    }
}

impl ToolSelection {
    fn new(configured: Configured, hidden: bool) -> Result<Self, serde_json::Error> {
        let Selection { name, config } = configured.try_into()?;
        Ok(Self {
            name,
            config,
            hidden,
        })
    }
}

impl TryFrom<Configured> for Selection {
    type Error = serde_json::Error;

    fn try_from(configured: Configured) -> Result<Self, Self::Error> {
        Ok(Self {
            name: configured.name,
            config: serde_json::from_str(&configured.config)?,
        })
    }
}

impl From<Selection> for Configured {
    fn from(selection: Selection) -> Self {
        Self {
            name: selection.name,
            config: Value::Object(selection.config).to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_round_trip_through_the_host_representation() {
        let value = json!({
            "name": "reviewer",
            "model": {
                "name": "openai:gpt",
                "config": {
                    "effort": "high",
                },
            },
            "tools": {
                "bash": {
                    "name": "tools:bash",
                    "config": {},
                },
            },
            "toolkits": {
                "linear": {
                    "name": "mcp:linear",
                    "config": {
                        "team": "fleet",
                    },
                    "hidden": true,
                },
            },
            "system_prompt": "Review code.",
            "parameters": {
                "team": {
                    "target": {
                        "type": "toolkit",
                        "toolkit": "linear",
                        "path": ["team"],
                    },
                    "extensions": {},
                },
                "timeout": {
                    "target": {
                        "type": "tool",
                        "tool": "bash",
                        "path": ["timeout_ms"],
                    },
                    "extensions": {
                        "fleet.title": "Timeout",
                    },
                },
            },
            "compaction": {},
            "extensions": {
                "fleet.title": "Reviewer",
                "fleet.hidden": false,
            },
        });

        let role: Role = serde_json::from_value(value.clone()).unwrap();
        let host = roles::Role::from(role);
        let role = Role::try_from(host.clone()).unwrap();

        assert!(!host.tools[0].is_hidden);
        assert!(host.toolkits[0].is_hidden);
        assert_eq!(serde_json::to_value(role).unwrap(), value);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let value = json!({
            "name": "reviewer",
            "model": {
                "name": "openai:gpt",
            },
            "title": "Reviewer",
        });

        let error = serde_json::from_value::<Role>(value).unwrap_err();

        assert!(error.to_string().starts_with("unknown field `title`"));
    }

    #[test]
    fn versions_round_trip_as_decimal_strings() {
        let value = u128::MAX.to_string();

        let parsed = parse_version(&value).unwrap();

        assert_eq!(version(parsed), value);
        assert!(parse_version("-1").is_none());
    }
}
