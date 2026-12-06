use crate::bindings::{
    self,
    exports::fleet::providers::{
        setup::{self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess},
        tools::{self, MaxAge, ToolEvent, ToolList, ToolsError},
    },
    fleet::providers::types::{ContentBlock, Tool, ToolContext, ToolOutput},
};
use serde::Deserialize;
use serde_json::json;
use wit_bindgen::StreamReader;

const DESCRIPTION: &str = "\
Runs JavaScript that calls tools and processes their results. The code is the body of an async \
function, so it can use `await` and `return`. It is plain JavaScript, not TypeScript, with no \
imports, network or filesystem.

`search(query, limit)` finds tools by keywords and returns up to `limit` (default 10) matches as \
`{ path, description, input_schema, output_schema }`. An empty query matches every tool. Call a \
tool through its `path` with one object and await it, as in \
`const issue = await tools.linear.create_issue({ title: \"Crash\" })`. A call returns the tool's \
structured content if it has any, otherwise its text, or null. A failed call throws an `Error` \
with the tool's message. Start independent calls together and await them with `Promise.all`.

The value the code returns comes back after the lines logged with `console.log`, as JSON \
unless it is a string. Return only the data the answer needs. The current time and random \
numbers are not available.";

struct CodeMode;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    code: String,
}

impl tools::Guest for CodeMode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tool = Tool {
            name: "execute".into(),
            description: Some(DESCRIPTION.into()),
            is_async: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "JavaScript statements to run as the body of an async \
                                        function.",
                    },
                },
                "required": ["code"],
                "additionalProperties": false,
            })
            .to_string(),
            output_schema: None,
            extensions: json!({ "fleet.title": "Run JavaScript" }).to_string(),
        };
        Ok(ToolList {
            tools: vec![tool],
            toolkits: Vec::new(),
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        _context: ToolContext,
        _is_retry: bool,
        _resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        output_stream(async move {
            match serde_json::from_str::<Input>(&input) {
                Ok(input) => crate::script::run(&input.code).await,
                Err(error) => Ok(error_output(error.to_string())),
            }
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        _context: ToolContext,
        _resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        Ok(error_output("The script was interrupted.".into()))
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

fn error_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text)],
        structured_content: None,
        is_error: true,
    }
}

impl setup::Guest for CodeMode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        json!({ "type": "object", "properties": {} }).to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        Ok(RequiredAccess {
            blobs: true,
            http: Vec::new(),
            filesystem: Vec::new(),
            process: ProcessAccess::None,
            workers: false,
            credentials: false,
            workspaces: false,
            roles: RoleAccess::None,
            skills: SkillAccess::None,
            agents: false,
            tool_calls: false,
            tool_access: true,
            registry: RegistryAccess::None,
        })
    }
}

/// The clock `QuickJS` reads, which is fixed so that runs are reproducible.
///
/// Scripts cannot read it. `QuickJS` also seeds its hashing from it. Defining it here keeps the
/// component from importing a clock.
#[unsafe(no_mangle)]
pub const extern "C" fn __rquickjs_host_now_us() -> f64 {
    0.0
}

bindings::export!(CodeMode with_types_in bindings);
