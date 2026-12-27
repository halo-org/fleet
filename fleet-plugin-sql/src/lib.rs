//! Shared database tools.

mod bindings;

use self::bindings::{
    exports::fleet::providers::{
        setup::{self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess},
        tools::{Guest, MaxAge, ToolEvent, ToolList, Toolkit, ToolsError},
    },
    fleet::providers::{
        databases::{self, Operation},
        discovery,
        types::{ContentBlock, Tool, ToolContext, ToolOutput},
    },
};
use serde_json::json;
use wit_bindgen::StreamReader;

struct Sql;

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl Guest for Sql {
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let mut tools = vec![
            Tool {
                name: "create_database".into(),
                description: Some(
                    "Create a private SQLite database. Returns a fleet://db/ URI. Anyone with \
                     the URI and SQL tool has full access. Keep it secret."
                        .into(),
                ),
                is_async: false,
                input_schema: json!({
                    "type": "object", "properties": {}, "additionalProperties": false
                }).to_string(),
                output_schema: None,
                extensions: json!({"fleet.title":"Create database"}).to_string(),
            },
            Tool {
                name: "sql".into(),
                description: Some(
                    "Run atomic SQLite statements. Returns columns and rows (arrays) of the last \
                     statement. Use ? parameters in order. With wait, give one SELECT or DML \
                     RETURNING: zero rows rolls back and waits for a database change, not a timer. \
                     No transaction commands, PRAGMAs or external access."
                        .into(),
                ),
                is_async: false,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "database": {"type":"string", "description":"Bearer URI from create_database."},
                        "sql": {"type":"string"},
                        "params": {"type":"array", "items":{"type":["string","number","boolean","null"]}},
                        "wait": {"type":"boolean"}
                    },
                    "required": ["database","sql"],
                    "additionalProperties": false
                }).to_string(),
                output_schema: None,
                extensions: json!({"fleet.title":"Run SQL"}).to_string(),
            },
        ];
        let default = Toolkit {
            name: "default".into(),
            tools: tools
                .iter()
                .map(|tool| (tool.name.clone(), tool.name.clone()))
                .collect(),
        };
        tools.push(Tool {
            name: "list_databases".into(),
            description: Some(
                "List ready databases you created as a JSON array of fleet://db/ URIs. \
                 Keep them secret. Anyone with a URI and SQL tool has full access."
                    .into(),
            ),
            is_async: false,
            input_schema: json!({
                "type": "object", "properties": {}, "additionalProperties": false
            })
            .to_string(),
            output_schema: None,
            extensions: json!({"fleet.title": "List databases"}).to_string(),
        });
        Ok(ToolList {
            toolkits: vec![default],
            tools,
            max_age: MaxAge::UntilReplaced,
        })
    }

    async fn execute(
        context: ToolContext,
        _is_retry: bool,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        let result = match context.tool.name.as_str() {
            "create_database" if input == "{}" => databases::delegate(&Operation::Create),
            "list_databases" if input == "{}" => discovery::delegate(),
            "sql" => databases::delegate(&Operation::Sql(input)),
            _ => Err("Unknown tool or invalid arguments.".into()),
        };
        if let Err(message) = result {
            drop(wit_bindgen::spawn_local(async move {
                drop(
                    writer
                        .write_one(Ok(ToolEvent::Output(error(message))))
                        .await,
                );
            }));
        }
        reader
    }

    async fn interrupt(context: ToolContext, _input: String) -> Result<ToolOutput, ToolsError> {
        if context.tool.name == "list_databases" {
            return Ok(error("Listing databases was interrupted.".into()));
        }
        Ok(error(
            "Interrupted. An operation already in progress may have committed.".into(),
        ))
    }
}

fn error(message: String) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(message)],
        structured_content: None,
        is_error: true,
    }
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl setup::Guest for Sql {
    async fn schema() -> String {
        json!({"type":"object", "properties":{}, "additionalProperties":false}).to_string()
    }

    async fn requirements() -> Result<RequiredAccess, String> {
        Ok(RequiredAccess {
            databases: true,
            blobs: false,
            http: Vec::new(),
            websockets: Vec::new(),
            filesystem: Vec::new(),
            process: ProcessAccess::None,
            workers: false,
            credentials: false,
            workspace: false,
            workspaces: false,
            roles: RoleAccess::None,
            skills: SkillAccess::None,
            agents: false,
            agent_tasks: false,
            tool_calls: false,
            tool_access: false,
            registry: RegistryAccess::None,
        })
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Sql with_types_in bindings);
