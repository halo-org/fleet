//! WebAssembly tools for managing plugins and providers.

mod bindings;
mod config;
mod schema;

pub(crate) use self::bindings::{
    exports::fleet::providers::tools::{
        Guest, MaxAge, Recovery, ToolEvent, ToolList, Toolkit, ToolsError, ToolsErrorKind,
    },
    fleet::providers::{
        registry::{self, RegistryError, RegistryErrorKind},
        types::{ContentBlock, Tool, ToolContext, ToolOutput},
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use wit_bindgen::StreamReader;

struct Registry;

enum Error {
    Input(String),
    Tools(ToolsError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "the input is an empty object"
)]
struct ListInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewPluginInput {
    url: String,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewProviderInput {
    plugin: String,
    config: Map<String, Value>,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallInput {
    name: String,
    url: String,
    sha256: String,
    #[serde(default)]
    providers: Map<String, Value>,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    name: String,
    plugin: String,
    config: Map<String, Value>,
    capabilities: Map<String, Value>,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveInput {
    name: String,
    version: String,
}

impl Guest for Registry {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    #[expect(clippy::too_many_lines, reason = "describes every tool in one place")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let list = json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        });
        let tools = vec![
            metadata(
                "list_plugins",
                "List plugins",
                "Lists the bundled and installed plugins with their status, config schema and \
                 imports. Installed plugins have a version.",
                &list,
            ),
            metadata(
                "list_providers",
                "List providers",
                "Lists the providers with their plugin, config, capabilities, status and version. \
                 Configs leave out the write-only properties of their plugin's schema.",
                &list,
            ),
            metadata(
                "preview_plugin",
                "Preview plugin",
                "Downloads the component at a URL and returns its SHA-256, imports and config \
                 schema without installing it. With name, also returns what the config of each \
                 provider of that plugin would require under the component.",
                &json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "An HTTP or HTTPS URL, or an OCI reference such as \
                                            oci://ghcr.io/owner/name@sha256:<digest>.",
                        },
                        "name": {
                            "type": "string",
                            "description": "A plugin whose providers to describe.",
                        },
                    },
                    "required": ["url"],
                    "additionalProperties": false,
                }),
            ),
            metadata(
                "preview_provider",
                "Preview provider",
                "Returns the capabilities a plugin says a config requires, without changing \
                 anything. With the name of a provider of the same plugin, write-only properties \
                 the config omits are taken from that provider.",
                &json!({
                    "type": "object",
                    "properties": {
                        "plugin": {
                            "type": "string",
                            "description": "The plugin name.",
                        },
                        "config": schema::config(),
                        "name": {
                            "type": "string",
                            "description": "A provider of the plugin whose write-only properties to use.",
                        },
                    },
                    "required": ["plugin", "config"],
                    "additionalProperties": false,
                }),
            ),
            metadata(
                "install_plugin",
                "Install plugin",
                "Installs or upgrades a plugin from the component with the SHA-256 that \
                 preview_plugin returned. Omit version to install a plugin. To upgrade one, pass \
                 the version from list_plugins. Every provider of the plugin is loaded from the \
                 new component, and providers replaces the config or capabilities of some of \
                 them. Each replacement needs its provider's version from list_providers. If a \
                 provider changed since it was listed, or any provider fails to load, nothing \
                 changes.",
                &json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "The plugin name.",
                        },
                        "url": {
                            "type": "string",
                            "description": "The URL or OCI reference given to preview_plugin.",
                        },
                        "sha256": {
                            "type": "string",
                            "description": "The SHA-256 from preview_plugin.",
                        },
                        "providers": {
                            "type": "object",
                            "description": "Replacements for providers of the plugin, by name.",
                            "additionalProperties": {
                                "type": "object",
                                "properties": {
                                    "config": {
                                        "type": "object",
                                        "description": "The new config, in the shape of the \
                                                        schema from preview_plugin. Write-only \
                                                        properties it omits keep their stored \
                                                        values, and null removes one. Omit config \
                                                        to keep the provider's config unchanged.",
                                    },
                                    "capabilities": schema::capabilities(
                                        "The access granted to the provider in place of its \
                                         capabilities. Omitted capabilities are not granted. \
                                         Omit capabilities to keep the provider's capabilities \
                                         unchanged.",
                                    ),
                                    "version": {
                                        "type": "string",
                                        "description": "The version from list_providers of the provider being replaced.",
                                    },
                                },
                                "required": ["version"],
                                "additionalProperties": false,
                            },
                        },
                        "version": {
                            "type": "string",
                            "description": "The version from list_plugins of the plugin being upgraded.",
                        },
                    },
                    "required": ["name", "url", "sha256"],
                    "additionalProperties": false,
                }),
            ),
            metadata(
                "remove_plugin",
                "Remove plugin",
                "Removes an installed plugin that no provider uses. Pass the version from \
                 list_plugins, so a plugin changed since it was listed is not removed.",
                &remove("plugin", "list_plugins"),
            ),
            metadata(
                "write_provider",
                "Write provider",
                "Creates or replaces a provider. Omit version to create a provider. To replace \
                 one, pass the version from list_providers. Capabilities grant access, up to \
                 running any program on the host, and a replacement's capabilities replace the \
                 provider's. A provider that fails to load changes nothing. Calls in flight finish \
                 on the old provider.",
                &json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "The provider name.",
                        },
                        "plugin": {
                            "type": "string",
                            "description": "The plugin name.",
                        },
                        "config": schema::config(),
                        "capabilities": schema::capabilities(
                            "The access granted to the provider. Omitted capabilities are not \
                             granted.",
                        ),
                        "version": {
                            "type": "string",
                            "description": "The version from list_providers of the provider being replaced.",
                        },
                    },
                    "required": ["name", "plugin", "config", "capabilities"],
                    "additionalProperties": false,
                }),
            ),
            metadata(
                "remove_provider",
                "Remove provider",
                "Deletes a provider and its saved credentials. Pass the version from \
                 list_providers, so a provider changed since it was listed is not deleted. Roles \
                 using its models or tools stop working until a provider with the same name is \
                 created.",
                &remove("provider", "list_providers"),
            ),
        ];
        Ok(ToolList {
            toolkits: vec![
                toolkit("default", &tools),
                toolkit(
                    "read",
                    tools.iter().filter(|tool| {
                        matches!(
                            tool.name.as_str(),
                            "list_plugins" | "list_providers" | "preview_provider"
                        )
                    }),
                ),
            ],
            tools,
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        is_retry: bool,
        _resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        output_stream(async move {
            let result = match context.tool.name.as_str() {
                "list_plugins" => list_plugins(&input).await,
                "list_providers" => list_providers(&input).await,
                "preview_plugin" => preview_plugin(&input).await,
                "preview_provider" => preview_provider(&input).await,
                "install_plugin" => install_plugin(&input).await,
                "remove_plugin" => remove_plugin(is_retry, &input).await,
                "write_provider" => write_provider(&input).await,
                "remove_provider" => remove_provider(is_retry, &input).await,
                _ => return Ok(error_output("The tool is not available.")),
            };
            match result {
                Ok(output) => Ok(output),
                Err(Error::Input(message)) => Ok(error_output(message)),
                Err(Error::Tools(error)) => Err(error),
            }
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        context: ToolContext,
        _resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        Ok(error_output(match context.tool.name.as_str() {
            "install_plugin" => {
                "The tool call was interrupted. The plugin may already have been installed."
            }
            "remove_plugin" => {
                "The tool call was interrupted. The plugin may already have been removed."
            }
            "write_provider" => {
                "The tool call was interrupted. The provider may already have been written."
            }
            "remove_provider" => {
                "The tool call was interrupted. The provider may already have been deleted."
            }
            _ => "The tool call was interrupted.",
        }))
    }
}

/// Streams the output of an execution that does not detach.
fn output_stream(
    output: impl Future<Output = Result<ToolOutput, ToolsError>> + 'static,
) -> StreamReader<Result<ToolEvent, ToolsError>> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        drop(writer.write_one(output.await.map(ToolEvent::Output)).await);
    }));
    reader
}

async fn list_plugins(input: &str) -> Result<ToolOutput, Error> {
    let ListInput {} = serde_json::from_str(input)?;
    let plugins = registry::list_plugins()
        .await
        .map_err(|error| failure("failed to list plugins", error))?;
    Ok(success_output(format!("[{}]", plugins.join(","))))
}

async fn list_providers(input: &str) -> Result<ToolOutput, Error> {
    let ListInput {} = serde_json::from_str(input)?;
    let providers = registry::list_providers()
        .await
        .map_err(|error| failure("failed to list providers", error))?;
    Ok(success_output(format!("[{}]", providers.join(","))))
}

async fn preview_plugin(input: &str) -> Result<ToolOutput, Error> {
    let input: PreviewPluginInput = serde_json::from_str(input)?;
    let preview = registry::preview_plugin(input.url, input.name)
        .await
        .map_err(|error| failure("failed to preview plugin", error))?;
    Ok(success_output(preview))
}

async fn preview_provider(input: &str) -> Result<ToolOutput, Error> {
    let input: PreviewProviderInput = serde_json::from_str(input)?;
    let config = Value::Object(input.config).to_string();
    let preview = registry::preview_provider(input.plugin, config, input.name)
        .await
        .map_err(|error| failure("failed to preview provider", error))?;
    Ok(success_output(preview))
}

async fn install_plugin(input: &str) -> Result<ToolOutput, Error> {
    let input: InstallInput = serde_json::from_str(input)?;
    let expected = input
        .version
        .as_deref()
        .map(|version| parse_version(version, "list_plugins"))
        .transpose()?;
    let name = input.name;
    let replaced = !input.providers.is_empty();
    let plugin = json!({
        "url": input.url,
        "sha256": input.sha256,
        "providers": input.providers,
    });
    match registry::put_plugin(name.clone(), plugin.to_string(), expected).await {
        Ok(()) if expected.is_some() => Ok(success_output(format!("Plugin {name} was upgraded."))),
        Ok(()) => Ok(success_output(format!("Plugin {name} was installed."))),
        Err(error) => Err(match error.kind {
            RegistryErrorKind::PreconditionFailed if expected.is_some() && replaced => {
                Error::Input(format!(
                    "{}. List plugins and providers again before upgrading plugin {name}.",
                    error.message
                ))
            }
            RegistryErrorKind::PreconditionFailed if expected.is_some() => Error::Input(format!(
                "Plugin {name} changed or was removed since it was listed. List plugins again \
                 before upgrading it."
            )),
            RegistryErrorKind::PreconditionFailed => Error::Input(format!(
                "Plugin {name} is already installed. List plugins to get its version."
            )),
            _ => failure("failed to install plugin", error),
        }),
    }
}

async fn remove_plugin(is_retry: bool, input: &str) -> Result<ToolOutput, Error> {
    let input: RemoveInput = serde_json::from_str(input)?;
    let expected = parse_version(&input.version, "list_plugins")?;
    let name = input.name;
    match registry::delete_plugin(name.clone(), expected).await {
        Ok(()) => Ok(success_output(format!("Plugin {name} was removed."))),
        Err(error)
            if error.kind == RegistryErrorKind::PreconditionFailed
                || is_retry && error.kind == RegistryErrorKind::InvalidRequest =>
        {
            let plugins = registry::list_plugins()
                .await
                .map_err(|error| failure("failed to list plugins", error))?;
            let installed = listed(&plugins, &name)
                .any(|plugin| plugin.get("source").and_then(Value::as_str) == Some("installed"));
            match (installed, error.kind) {
                (false, _) if is_retry => Ok(success_output(format!(
                    "Plugin {name} is not installed. An earlier attempt of this call may already \
                     have removed it."
                ))),
                (false, RegistryErrorKind::PreconditionFailed) => {
                    Err(Error::Input(format!("Plugin {name} is not installed.")))
                }
                (true, RegistryErrorKind::PreconditionFailed) => Err(Error::Input(format!(
                    "Plugin {name} changed since it was listed. List plugins again before \
                     removing it."
                ))),
                _ => Err(failure("failed to remove plugin", error)),
            }
        }
        Err(error) => Err(failure("failed to remove plugin", error)),
    }
}

async fn write_provider(input: &str) -> Result<ToolOutput, Error> {
    let input: WriteInput = serde_json::from_str(input)?;
    let expected = input
        .version
        .as_deref()
        .map(|version| parse_version(version, "list_providers"))
        .transpose()?;
    let name = input.name;
    let provider = json!({
        "plugin": input.plugin,
        "config": input.config,
        "capabilities": input.capabilities,
    });
    match registry::put_provider(name.clone(), provider.to_string(), expected).await {
        Ok(()) if expected.is_some() => {
            Ok(success_output(format!("Provider {name} was replaced.")))
        }
        Ok(()) => Ok(success_output(format!("Provider {name} was created."))),
        Err(error) => Err(match error.kind {
            RegistryErrorKind::PreconditionFailed if expected.is_some() => Error::Input(format!(
                "Provider {name} changed or was deleted since it was listed. List providers \
                 again and reapply the changes."
            )),
            RegistryErrorKind::PreconditionFailed => Error::Input(format!(
                "Provider {name} already exists. List providers to get its version."
            )),
            _ => failure("failed to write provider", error),
        }),
    }
}

async fn remove_provider(is_retry: bool, input: &str) -> Result<ToolOutput, Error> {
    let input: RemoveInput = serde_json::from_str(input)?;
    let expected = parse_version(&input.version, "list_providers")?;
    let name = input.name;
    match registry::delete_provider(name.clone(), expected).await {
        Ok(()) => Ok(success_output(format!("Provider {name} was deleted."))),
        Err(error) if error.kind == RegistryErrorKind::PreconditionFailed => {
            let providers = registry::list_providers()
                .await
                .map_err(|error| failure("failed to list providers", error))?;
            if listed(&providers, &name).next().is_some() {
                Err(Error::Input(format!(
                    "Provider {name} changed since it was listed. List providers again before \
                     deleting it."
                )))
            } else if is_retry {
                Ok(success_output(format!(
                    "Provider {name} does not exist. An earlier attempt of this call may already \
                     have deleted it."
                )))
            } else {
                Err(Error::Input(format!("Provider {name} does not exist.")))
            }
        }
        Err(error) => Err(failure("failed to delete provider", error)),
    }
}

/// Returns the listed plugins or providers with a name.
fn listed<'a>(listing: &'a [String], name: &'a str) -> impl Iterator<Item = Value> + 'a {
    listing
        .iter()
        .filter_map(|item| serde_json::from_str::<Value>(item).ok())
        .filter(move |item| item.get("name").and_then(Value::as_str) == Some(name))
}

/// Returns the input schema of a tool that removes a plugin or provider.
fn remove(kind: &str, list: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": format!("The {kind} name."),
            },
            "version": {
                "type": "string",
                "description": format!("The version from {list} of the {kind} being removed."),
            },
        },
        "required": ["name", "version"],
        "additionalProperties": false,
    })
}

/// Parses a version from a decimal string.
fn parse_version(value: &str, list: &str) -> Result<registry::Version, Error> {
    let version = value
        .parse::<u128>()
        .map_err(|_| Error::Input(format!("The version must come from {list}.")))?;
    Ok(registry::Version {
        high: u64::try_from(version >> 64).expect("high bits fit in u64"),
        low: u64::try_from(version & u128::from(u64::MAX)).expect("low bits fit in u64"),
    })
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Input(error.to_string())
    }
}

/// Reports a rejected request to the model and fails the call for other errors.
fn failure(context: &str, error: RegistryError) -> Error {
    let recovery = match error.kind {
        RegistryErrorKind::InvalidRequest => return Error::Input(error.message),
        RegistryErrorKind::AccessDenied => Recovery::Never,
        RegistryErrorKind::PreconditionFailed | RegistryErrorKind::Other => Recovery::Unknown,
    };
    Error::Tools(ToolsError {
        kind: ToolsErrorKind::Other,
        recovery,
        message: format!("{context}: {}", error.message),
    })
}

fn success_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

fn error_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..success_output(text)
    }
}

fn metadata(name: &str, title: &str, description: &str, schema: &Value) -> Tool {
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async: false,
        input_schema: schema.to_string(),
        output_schema: None,
        extensions: json!({
            "fleet.title": title,
        })
        .to_string(),
    }
}

/// Returns a toolkit of tools, each aliased by its own name.
fn toolkit<'a>(name: &str, tools: impl IntoIterator<Item = &'a Tool>) -> Toolkit {
    Toolkit {
        name: name.into(),
        tools: tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool.name.clone()))
            .collect(),
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Registry with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;

    #[test]
    fn versions_are_decimal_strings() {
        for (value, expected) in [
            (u128::MAX.to_string(), (u64::MAX, u64::MAX)),
            ("18446744073709551617".into(), (1, 1)),
        ] {
            let Ok(version) = parse_version(&value, "list_plugins") else {
                panic!("{value} is a version");
            };
            assert_eq!((version.high, version.low), expected);
        }

        for value in ["-1", "v1", ""] {
            let Err(Error::Input(message)) = parse_version(value, "list_providers") else {
                panic!("{value} is not a version");
            };
            assert_eq!(message, "The version must come from list_providers.");
        }
    }

    #[test]
    fn configs_keep_their_numbers() {
        let input = r#"{"ratio":0.13889468037959327}"#;
        let config: Map<String, Value> = serde_json::from_str(input).unwrap();
        assert_eq!(Value::Object(config).to_string(), input);
    }

    #[test]
    fn rejected_requests_are_reported_to_the_model() {
        let error = |kind| RegistryError {
            kind,
            message: "message".into(),
        };

        let Error::Input(message) = failure("context", error(RegistryErrorKind::InvalidRequest))
        else {
            panic!("invalid requests are reported to the model");
        };
        assert_eq!(message, "message");
        let Error::Tools(denied) = failure("context", error(RegistryErrorKind::AccessDenied))
        else {
            panic!("denied requests fail the call");
        };
        assert_matches!(denied.recovery, Recovery::Never);
        assert_eq!(denied.message, "context: message");
        let Error::Tools(other) = failure("context", error(RegistryErrorKind::Other)) else {
            panic!("other errors fail the call");
        };
        assert_matches!(other.recovery, Recovery::Unknown);
    }
}
