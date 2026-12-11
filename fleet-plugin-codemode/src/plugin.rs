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

const LOOP_DESCRIPTION: &str = "\
Runs JavaScript repeatedly in the background, at times the code chooses, and sends you a \
message when something needs your attention. Use it for schedules, polling and monitors. The \
first iteration starts once the call is in the background, which can be after your current \
response, and nothing runs between iterations. Call it directly: called from `execute`, it fails \
before running anything.

The code is the body of an async function that runs once per iteration, with the same `tools`, \
`search`, `console` and limits as `execute`. It also receives `state`, the state kept from the \
previous iteration, which is the input's `state` or null at first, and `now`, the time of the \
iteration in Unix milliseconds. `Date.now()` and random numbers are not available. It returns an \
object with these properties:

- `next`: when to run the next iteration, in Unix milliseconds, such as `now + 60000`. Required \
unless the loop is done.
- `state`: the state for the next iteration. The current state is kept if it is omitted.
- `message`: text to send you now. An idle agent starts a turn for it.
- `done`: ends the loop with this value as the result of this call.

An uncaught error ends the loop with the log and the error. The loop runs as the named task until \
it is done or cancelled. Messages it sent stay queued when it ends.";

struct CodeMode;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    code: String,
}

impl tools::Guest for CodeMode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let execute = Tool {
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
        let repeat = Tool {
            name: "loop".into(),
            description: Some(LOOP_DESCRIPTION.into()),
            is_async: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "A name for the loop, unique among running tasks. Cancel \
                                        the task to stop the loop.",
                    },
                    "code": {
                        "type": "string",
                        "description": "JavaScript statements to run as the body of an async \
                                        function in each iteration.",
                    },
                    "state": {
                        "description": "The state of the first iteration. Defaults to null.",
                    },
                    "queue": {
                        "type": "string",
                        "enum": ["each", "replace", "append"],
                        "description": "What a message does while the loop's previous message \
                                        is still waiting to be read: `each` sends another \
                                        message, `replace` replaces the waiting message and \
                                        `append` adds to it. Defaults to `each`.",
                    },
                },
                "required": ["task", "code"],
                "additionalProperties": false,
            })
            .to_string(),
            output_schema: None,
            extensions: json!({
                "fleet.title": "Run JavaScript repeatedly",
                "fleet.task_handle": "task",
            })
            .to_string(),
        };
        Ok(ToolList {
            tools: vec![execute, repeat],
            toolkits: Vec::new(),
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        _is_retry: bool,
        resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        if context.tool.name == "loop" {
            return crate::repeat::execute(context, resume, input);
        }
        output_stream(async move {
            match serde_json::from_str::<Input>(&input) {
                Ok(input) => crate::script::execute(&input.code).await,
                Err(error) => Ok(error_output(error.to_string())),
            }
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        context: ToolContext,
        _resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        if context.tool.name == "loop" {
            return Ok(crate::repeat::interrupted_output());
        }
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

pub fn error_output(text: String) -> ToolOutput {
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
            agents: true,
            tool_calls: false,
            tool_access: true,
            registry: RegistryAccess::None,
        })
    }
}

/// The clock `QuickJS` reads, which is fixed so that runs are reproducible.
///
/// Scripts cannot read it. `QuickJS` also seeds its hashing from it.
#[unsafe(no_mangle)]
pub const extern "C" fn __rquickjs_host_now_us() -> f64 {
    0.0
}

bindings::export!(CodeMode with_types_in bindings);
