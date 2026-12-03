use crate::conventions::{Alias, Description, Name, QualifiedName, Title};
use core::iter;
use fleet_core::{
    Configured, JsonObject, JsonValue, Role, RoleCompaction, RoleParameter, RoleParameterTarget,
    RoleTool, RoleToolkit, ToolName, ToolkitName,
};
use fleet_kit::{Extension as _, RoleWorkspace, WorkspaceId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;

/// The extension key of a display title.
pub const TITLE: &str = "fleet.title";
/// The extension key of a description.
pub const DESCRIPTION: &str = "fleet.description";
/// The extension key that hides a role from selection.
pub const HIDDEN: &str = "fleet.hidden";
/// The extension key of a parameter's JSON Schema.
pub const SCHEMA: &str = "fleet.schema";

/// A role written through the API, without its name.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleRequest {
    title: Option<Title>,
    description: Option<Description>,
    #[serde(default)]
    hidden: bool,
    model: Selection<QualifiedName>,
    #[serde(default)]
    tools: BTreeMap<Alias, ToolSelection<QualifiedName>>,
    #[serde(default)]
    toolkits: BTreeMap<Alias, ToolSelection<QualifiedName>>,
    workspace: Option<WorkspaceRequest>,
    #[serde(default)]
    parameters: BTreeMap<Name, ParameterRequest>,
    compaction: Option<Compaction>,
    #[serde(default)]
    system_prompt: String,
}

/// A stored role in the shape edited through the API, without its name.
#[derive(Debug, Serialize)]
pub struct RoleDefinition {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    hidden: bool,
    model: Selection<String>,
    tools: BTreeMap<String, ToolSelection<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    toolkits: BTreeMap<String, ToolSelection<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<RoleWorkspace>,
    parameters: BTreeMap<String, Parameter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<Compaction>,
    system_prompt: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection<N> {
    name: N,
    #[serde(default)]
    config: JsonObject,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolSelection<N> {
    name: N,
    #[serde(default)]
    config: JsonObject,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    hidden: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRequest {
    name: QualifiedName,
    #[serde(default)]
    config: JsonObject,
    id: Option<WorkspaceId>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParameterRequest {
    title: Option<Title>,
    description: Option<Description>,
    schema: Option<JsonValue>,
    target: Target<Alias>,
}

#[derive(Debug, Serialize)]
struct Parameter {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<JsonValue>,
    target: Target<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Target<A> {
    Model { path: Vec<String> },
    Tool { tool: A, path: Vec<String> },
    Toolkit { toolkit: A, path: Vec<String> },
    Workspace { path: Vec<String> },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Compaction {
    #[serde(skip_serializing_if = "Option::is_none")]
    threshold: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
}

impl RoleRequest {
    /// Converts the request to a role with the given name.
    pub fn into_role(self, name: Name) -> Result<Role, serde_json::Error> {
        let mut extensions = JsonObject::new();
        insert(&mut extensions, TITLE, self.title.map(String::from));
        insert(
            &mut extensions,
            DESCRIPTION,
            self.description.map(String::from),
        );
        insert(&mut extensions, HIDDEN, self.hidden.then_some(true));
        if let Some(workspace) = self.workspace {
            RoleWorkspace {
                name: workspace.name.into(),
                config: workspace.config,
                id: workspace.id,
            }
            .insert(&mut extensions)?;
        }

        Ok(Role {
            name: name.into(),
            parameters: self
                .parameters
                .into_iter()
                .map(|(name, parameter)| (name.into(), parameter.into()))
                .collect(),
            model: self.model.into(),
            tools: self
                .tools
                .into_iter()
                .map(|(alias, tool)| (alias.into(), tool.into()))
                .collect(),
            toolkits: self
                .toolkits
                .into_iter()
                .map(|(alias, toolkit)| (alias.into(), toolkit.into()))
                .collect(),
            system_prompt: self.system_prompt,
            compaction: self.compaction.map(|compaction| RoleCompaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            extensions,
        })
    }
}

impl TryFrom<Role> for RoleDefinition {
    type Error = serde_json::Error;

    fn try_from(role: Role) -> Result<Self, Self::Error> {
        let mut extensions = role.extensions;
        let definition = Self {
            title: take(&mut extensions, TITLE)?,
            description: take(&mut extensions, DESCRIPTION)?,
            hidden: take(&mut extensions, HIDDEN)?.unwrap_or_default(),
            model: role.model.into(),
            tools: role
                .tools
                .into_iter()
                .map(|(alias, tool)| (alias.into(), tool.into()))
                .collect(),
            toolkits: role
                .toolkits
                .into_iter()
                .map(|(alias, toolkit)| (alias.into(), toolkit.into()))
                .collect(),
            workspace: take(&mut extensions, RoleWorkspace::KEY)?,
            parameters: role
                .parameters
                .into_iter()
                .map(|(name, parameter)| Ok((name.into(), parameter.try_into()?)))
                .collect::<Result<_, Self::Error>>()?,
            compaction: role.compaction.map(|compaction| Compaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            system_prompt: role.system_prompt,
        };
        unsupported(&extensions)?;
        Ok(definition)
    }
}

impl<N, Q: Into<N>> From<Selection<Q>> for Configured<N> {
    fn from(selection: Selection<Q>) -> Self {
        Self {
            name: selection.name.into(),
            config: selection.config,
        }
    }
}

impl<N: Into<String>> From<Configured<N>> for Selection<String> {
    fn from(configured: Configured<N>) -> Self {
        Self {
            name: configured.name.into(),
            config: configured.config,
        }
    }
}

impl<Q: Into<ToolName>> From<ToolSelection<Q>> for RoleTool {
    fn from(selection: ToolSelection<Q>) -> Self {
        Self {
            tool: Configured {
                name: selection.name.into(),
                config: selection.config,
            },
            is_hidden: selection.hidden,
        }
    }
}

impl<Q: Into<ToolkitName>> From<ToolSelection<Q>> for RoleToolkit {
    fn from(selection: ToolSelection<Q>) -> Self {
        Self {
            toolkit: Configured {
                name: selection.name.into(),
                config: selection.config,
            },
            is_hidden: selection.hidden,
        }
    }
}

impl From<RoleTool> for ToolSelection<String> {
    fn from(tool: RoleTool) -> Self {
        Self {
            name: tool.tool.name.into(),
            config: tool.tool.config,
            hidden: tool.is_hidden,
        }
    }
}

impl From<RoleToolkit> for ToolSelection<String> {
    fn from(toolkit: RoleToolkit) -> Self {
        Self {
            name: toolkit.toolkit.name.into(),
            config: toolkit.toolkit.config,
            hidden: toolkit.is_hidden,
        }
    }
}

impl From<ParameterRequest> for RoleParameter {
    fn from(parameter: ParameterRequest) -> Self {
        let mut extensions = JsonObject::new();
        insert(&mut extensions, TITLE, parameter.title.map(String::from));
        insert(
            &mut extensions,
            DESCRIPTION,
            parameter.description.map(String::from),
        );
        insert(&mut extensions, SCHEMA, parameter.schema);
        Self {
            target: match parameter.target {
                Target::Model { path } => RoleParameterTarget::Model(path),
                Target::Tool { tool, path } => RoleParameterTarget::Tool(tool.into(), path),
                Target::Toolkit { toolkit, path } => {
                    RoleParameterTarget::Toolkit(toolkit.into(), path)
                }
                Target::Workspace { path } => RoleParameterTarget::Extensions(
                    iter::once(RoleWorkspace::KEY.into()).chain(path).collect(),
                ),
            },
            extensions,
        }
    }
}

impl TryFrom<RoleParameter> for Parameter {
    type Error = serde_json::Error;

    fn try_from(parameter: RoleParameter) -> Result<Self, Self::Error> {
        let mut extensions = parameter.extensions;
        let target = match parameter.target {
            RoleParameterTarget::Model(path) => Target::Model { path },
            RoleParameterTarget::Tool(tool, path) => Target::Tool {
                tool: tool.into(),
                path,
            },
            RoleParameterTarget::Toolkit(toolkit, path) => Target::Toolkit {
                toolkit: toolkit.into(),
                path,
            },
            RoleParameterTarget::Extensions(path) => match path.split_first() {
                Some((key, path)) if key == RoleWorkspace::KEY => Target::Workspace {
                    path: path.to_vec(),
                },
                _ => {
                    return Err(serde::de::Error::custom(
                        "parameter targets an unsupported extension",
                    ));
                }
            },
        };
        let parameter = Self {
            title: take(&mut extensions, TITLE)?,
            description: take(&mut extensions, DESCRIPTION)?,
            schema: take(&mut extensions, SCHEMA)?,
            target,
        };
        unsupported(&extensions)?;
        Ok(parameter)
    }
}

fn insert(extensions: &mut JsonObject, key: &str, value: Option<impl Into<JsonValue>>) {
    if let Some(value) = value {
        extensions.insert(key.into(), value.into());
    }
}

fn take<T: DeserializeOwned>(
    extensions: &mut JsonObject,
    key: &str,
) -> Result<Option<T>, serde_json::Error> {
    extensions
        .remove(key)
        .map_or(Ok(None), Option::<T>::deserialize)
}

fn unsupported(extensions: &JsonObject) -> Result<(), serde_json::Error> {
    extensions.keys().next().map_or(Ok(()), |key| {
        Err(serde::de::Error::custom(format_args!(
            "unsupported extension {key}"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_types::ApiRole;
    use serde_json::{Value, json};

    fn role(name: &str, definition: Value) -> Role {
        serde_json::from_value::<RoleRequest>(definition)
            .unwrap()
            .into_role(name.parse().unwrap())
            .unwrap()
    }

    #[test]
    fn role_metadata_exposes_parameters_and_configured_defaults() {
        let role = role(
            "reviewer",
            json!({
                "title": "Reviewer",
                "description": "Review changes.",
                "hidden": true,
                "model": {
                    "name": "provider:model",
                    "config": {
                        "effort": "high",
                        "token": "private",
                    },
                },
                "tools": {
                    "search": {
                        "name": "provider:search",
                        "config": {
                            "enabled": false,
                        },
                    },
                },
                "workspace": {
                    "name": "host:default",
                    "config": {
                        "cwd": "/project",
                    },
                },
                "parameters": {
                    "effort": {
                        "title": "Reasoning",
                        "schema": {
                            "type": "string",
                            "enum": ["low", "high"],
                        },
                        "target": {"type": "model", "path": ["effort"]},
                    },
                    "search": {
                        "target": {"type": "tool", "tool": "search", "path": ["enabled"]},
                    },
                    "cwd": {
                        "target": {"type": "workspace", "path": ["config", "cwd"]},
                    },
                    "missing": {
                        "target": {"type": "model", "path": ["missing"]},
                    },
                    "token": {
                        "schema": {
                            "type": "string",
                            "writeOnly": true,
                        },
                        "target": {"type": "model", "path": ["token"]},
                    },
                },
                "system_prompt": "Private instructions.",
            }),
        );
        let role = ApiRole::try_from(role).unwrap();
        let value = serde_json::to_value(role).unwrap();

        assert_eq!(value["title"], "Reviewer");
        assert_eq!(value["description"], "Review changes.");
        assert_eq!(value["hidden"], true);
        assert_eq!(
            value["parameters"]["effort"],
            json!({
                "title": "Reasoning",
                "schema": {
                    "type": "string",
                    "enum": ["low", "high"],
                },
                "default": "high",
            }),
        );
        assert_eq!(value["parameters"]["search"]["default"], false);
        assert_eq!(value["parameters"]["cwd"]["default"], "/project");
        assert!(value["parameters"]["missing"].get("default").is_none());
        assert!(value["parameters"]["token"].get("default").is_none());
        assert!(value.get("system_prompt").is_none());
        assert!(value.get("model").is_none());
    }

    #[test]
    fn definitions_round_trip_through_roles() {
        let definition = json!({
            "title": "Reviewer",
            "hidden": false,
            "model": {
                "name": "provider:model",
                "config": {
                    "effort": "high",
                },
            },
            "tools": {
                "search": {
                    "name": "provider:search",
                    "config": {},
                },
            },
            "workspace": {
                "name": "host:default",
                "config": {
                    "cwd": "/project",
                },
                "id": "7",
            },
            "parameters": {
                "cwd": {
                    "title": "Directory",
                    "target": {
                        "type": "workspace",
                        "path": ["config", "cwd"],
                    },
                },
                "enabled": {
                    "target": {
                        "type": "tool",
                        "tool": "search",
                        "path": ["enabled"],
                    },
                },
            },
            "compaction": {
                "threshold": 1000,
            },
            "system_prompt": "Review changes.\n",
        });

        let role = role("reviewer", definition.clone());
        assert_eq!(
            role.parameters[&"cwd".into()].target,
            RoleParameterTarget::Extensions(vec![
                "fleet.workspace".into(),
                "config".into(),
                "cwd".into(),
            ]),
        );
        let role = RoleDefinition::try_from(role).unwrap();
        assert_eq!(serde_json::to_value(role).unwrap(), definition);
    }

    #[test]
    fn definitions_reject_unknown_fields() {
        for definition in [
            json!({}),
            json!({"model": {"name": "provider:model"}, "name": "assistant"}),
            json!({"model": {"name": "provider:model"}, "extensions": {}}),
        ] {
            serde_json::from_value::<RoleRequest>(definition).unwrap_err();
        }
    }

    #[test]
    fn toolkits_round_trip_through_roles() {
        let definition = json!({
            "hidden": false,
            "model": {
                "name": "provider:model",
                "config": {},
            },
            "tools": {},
            "toolkits": {
                "linear": {
                    "name": "mcp:linear",
                    "config": {
                        "team": "fleet",
                    },
                    "hidden": true,
                },
            },
            "parameters": {
                "team": {
                    "target": {
                        "type": "toolkit",
                        "toolkit": "linear",
                        "path": ["team"],
                    },
                },
            },
            "system_prompt": "",
        });

        let role = role("triage", definition.clone());
        assert_eq!(
            role.toolkits[&"linear".into()].toolkit.name.as_ref(),
            "mcp:linear"
        );
        assert!(role.toolkits[&"linear".into()].is_hidden);
        assert_eq!(
            role.parameters[&"team".into()].target,
            RoleParameterTarget::Toolkit("linear".into(), vec!["team".into()]),
        );
        let metadata = serde_json::to_value(ApiRole::try_from(role.clone()).unwrap()).unwrap();
        assert_eq!(metadata["parameters"]["team"]["default"], "fleet");
        let role = RoleDefinition::try_from(role).unwrap();
        assert_eq!(serde_json::to_value(role).unwrap(), definition);
    }

    #[test]
    fn unrepresentable_roles_are_errors() {
        let mut extended = role("assistant", json!({"model": {"name": "provider:model"}}));
        extended.extensions.insert("other".into(), true.into());
        let mut targeted = role("assistant", json!({"model": {"name": "provider:model"}}));
        targeted.parameters.insert(
            "other".into(),
            RoleParameter {
                target: RoleParameterTarget::Extensions(vec!["other".into()]),
                extensions: JsonObject::new(),
            },
        );

        for role in [extended, targeted] {
            RoleDefinition::try_from(role).unwrap_err();
        }
    }
}
