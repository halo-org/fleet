//! Two-step Claude fixture. The component has no process, filesystem or HTTP imports.
mod bindings {
    wit_bindgen::generate!({
        path: ["../../../fleet-wasm/wit", "wit"],
        world: "fleet:claude-probe/plugin@0.0.0",
        generate_all,
    });
}

use bindings::{
    exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind},
    fleet::providers::{types::*, workspace_access},
};
use serde_json::{Value, json};
use wit_bindgen::StreamReader;

struct Claude;
bindings::export!(Claude with_types_in bindings);

const MODEL: &str = "claude-sonnet-4-6";

fn error(message: impl ToString) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: message.to_string(),
    }
}

impl Guest for Claude {
    async fn get(name: String) -> Result<Option<Model>, ModelsError> {
        Ok((name == MODEL).then_some(Model {
            name,
            context_window: 200_000,
            compaction_threshold: 150_000,
            extensions: "{}".into(),
        }))
    }

    async fn generate(
        context: ModelContext,
        continuation: Option<ModelContinuation>,
        input: Vec<ModelInput>,
    ) -> StreamReader<Result<ModelResponseChunk, ModelsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = step(context, continuation, &input)
                .await
                .map(ModelResponseChunk::ResponseEnd);
            drop(writer.write_one(result).await);
        }));
        reader
    }

    async fn compact(
        _: ModelContext,
        _: Option<ModelContinuation>,
        _: Vec<ModelInput>,
        _: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        Err(error("compaction not supported by probe"))
    }
}

async fn step(
    context: ModelContext,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
) -> Result<ModelResponse, ModelsError> {
    let [tool] = context.tools.as_slice() else {
        return Err(error("expected one tool"));
    };
    if !matches!(&tool.key, ToolKey::Tool(name) if name == "square") || tool.is_async {
        return Err(error("expected synchronous square"));
    }
    let id = context.agent_id;
    let agent = format!("{:016x}{:016x}", id.high, id.low);
    let provenance = ModelProvenance {
        provider_id: "claude-probe".into(),
        model_id: MODEL.into(),
    };
    let (previous, block) = match (continuation, input) {
        (None, [ModelInput::User((_, blocks))]) => {
            let [ContentBlock::Text(text)] = blocks.as_slice() else {
                return Err(error("expected text"));
            };
            (Value::Null, json!({"type":"text", "text":text}))
        }
        (Some(c), [ModelInput::ToolResult(result)]) => {
            let prev: Value = serde_json::from_str(&c.token).map_err(error)?;
            if c.provenance.provider_id != provenance.provider_id
                || c.provenance.model_id != MODEL
                || prev["agent"] != agent
                || prev["call"] != result.call_id
            {
                return Err(ModelsError {
                    kind: ModelsErrorKind::InvalidContinuation,
                    ..error("foreign checkpoint")
                });
            }
            let content = result
                .output
                .structured_content
                .as_ref()
                .ok_or_else(|| error("expected structured output"))?;
            (
                prev,
                json!({"type":"tool_result", "tool_use_id":result.call_id,
                "content":content, "is_error":result.output.is_error}),
            )
        }
        _ => return Err(error("unsupported probe input")),
    };
    let request = json!({"agent":agent, "previous":previous, "content":[block], "system":context.system_prompt});
    let reply = invoke(format!("{agent}-{}", previous.is_null()), request).await?;
    let calls = reply["calls"]
        .as_array()
        .ok_or_else(|| error("missing calls"))?;
    let (output, continuation_token) = match calls.as_slice() {
        [call] if previous.is_null() => {
            let id = call["id"]
                .as_str()
                .ok_or_else(|| error("missing call ID"))?;
            let token = json!({"agent":agent,"call":id,"session":reply["session"],"cursor":reply["cursor"]});
            (
                ModelOutput::ToolCall(ToolCall {
                    id: id.into(),
                    tool: tool.key.clone(),
                    is_async: false,
                    input: call["input"].to_string(),
                }),
                Some(token.to_string()),
            )
        }
        [] if !previous.is_null() => {
            let answer = reply["answer"]
                .as_str()
                .ok_or_else(|| error("missing answer"))?;
            (ModelOutput::Text(answer.into()), None)
        }
        _ => return Err(error("unexpected probe response")),
    };
    let tokens = |name: &str| reply["usage"][name].as_u64().unwrap_or_default() as u32;
    let cache_read = tokens("cache_read_input_tokens");
    let cache_write = tokens("cache_creation_input_tokens");
    let input = tokens("input_tokens") + cache_read + cache_write;
    let generated = tokens("output_tokens");
    Ok(ModelResponse {
        output: vec![output],
        usage: ModelUsage {
            input,
            output: generated,
            cache_read,
            cache_write,
            context: input + generated,
        },
        provenance,
        continuation_token,
    })
}

async fn invoke(id: String, request: Value) -> Result<Value, ModelsError> {
    let binding = workspace_access::open()
        .await
        .map_err(|e| error(e.message))?;
    let command = WorkspaceCommand {
        id,
        program: "node".into(),
        args: vec!["step.mjs".into()],
        cwd: None,
        env: vec![],
        pipe_stdin: true,
        timeout_ms: 30_000,
        output_limit: Some(128 * 1024),
    };
    let child = workspace_access::spawn(binding, false, command)
        .await
        .map_err(|e| error(e.message))?;
    let send = async {
        child.send(Some(request.to_string().into_bytes())).await?;
        child.send(None).await
    };
    let receive = async {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        loop {
            match child.next().await? {
                ProcessEvent::Stdout(bytes) => stdout.extend(bytes),
                ProcessEvent::Stderr(bytes) => stderr.extend(bytes),
                ProcessEvent::Omitted(_) => return Err("adapter output truncated".to_owned()),
                ProcessEvent::Exit(WorkspaceExit::Code(0)) => return Ok(stdout),
                ProcessEvent::Exit(status) => {
                    return Err(format!(
                        "adapter {status:?}: {}",
                        String::from_utf8_lossy(&stderr)
                    ));
                }
            }
        }
    };
    let ((), bytes) = futures_util::future::try_join(send, receive)
        .await
        .map_err(error)?;
    serde_json::from_slice(&bytes).map_err(error)
}
