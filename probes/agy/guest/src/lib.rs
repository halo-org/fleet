//! A single structured agy print job per model generation.
mod bindings {
    wit_bindgen::generate!({
        path: ["../../../fleet-wasm/wit", "wit"],
        world: "fleet:agy-probe/plugin@0.0.0",
        generate_all,
    });
}
mod command;

use bindings::{
    exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind},
    fleet::providers::{types::*, workspace_access},
};
use serde_json::{Value, json};
use wit_bindgen::StreamReader;

struct Agy;
bindings::export!(Agy with_types_in bindings);

fn error(message: impl ToString) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: message.to_string(),
    }
}

impl Guest for Agy {
    async fn get(name: String) -> Result<Option<Model>, ModelsError> {
        Ok((name == command::MODEL).then_some(Model {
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
    if continuation.is_some() {
        return Err(ModelsError {
            kind: ModelsErrorKind::InvalidContinuation,
            ..error("fresh print jobs only")
        });
    }
    if input
        .iter()
        .any(|item| matches!(item, ModelInput::Compaction(_)))
    {
        return Err(ModelsError {
            kind: ModelsErrorKind::InvalidCompaction,
            ..error("uncompacted history only")
        });
    }
    let [tool] = context.tools.as_slice() else {
        return Err(error("expected one tool"));
    };
    if !matches!(&tool.key, ToolKey::Tool(name) if name == "square")
        || tool.is_async
        || serde_json::from_str::<Value>(&tool.input_schema).map_err(error)?
            != command::input_schema()
    {
        return Err(error("expected synchronous square"));
    }
    let (job, history) = transcript(input)?;
    let id = match job {
        Job::Proposal => "proposal",
        Job::Answer => "answer",
    };
    let prompt = json!({"system": context.system_prompt, "history": history});
    let request =
        json!({"event": "user", "message": {"role": "user", "content": prompt.to_string()}});
    let bytes = invoke(id, format!("{request}\n").into_bytes()).await?;
    let result = finish(&bytes)?;
    response(tool, job, result)
}

enum Job {
    Proposal,
    Answer,
}

fn transcript(input: &[ModelInput]) -> Result<(Job, Vec<Value>), ModelsError> {
    let [ModelInput::User((MessageOrigin::Client, blocks)), rest @ ..] = input else {
        return Err(error("expected client message"));
    };
    let [ContentBlock::Text(text)] = blocks.as_slice() else {
        return Err(error("expected text"));
    };
    let mut history = vec![json!({"user": text})];
    let job = match rest {
        [] => Job::Proposal,
        [
            ModelInput::Assistant((_, output)),
            ModelInput::ToolResult(result),
        ] => {
            let [ModelOutput::ToolCall(call)] = output.as_slice() else {
                return Err(error("expected one committed proposal"));
            };
            if call.id != result.call_id
                || !matches!(&call.tool, ToolKey::Tool(name) if name == "square")
                || !result.output.content.is_empty()
            {
                return Err(error("unexpected tool history"));
            }
            let arguments: Value = serde_json::from_str(&call.input).map_err(error)?;
            let content = result
                .output
                .structured_content
                .as_deref()
                .ok_or_else(|| error("expected structured output"))?;
            let value: Value = serde_json::from_str(content).map_err(error)?;
            history
                .push(json!({"assistant": {"id": call.id, "name": "square", "input": arguments}}));
            history.push(json!({"tool_result": {
                "id": result.call_id, "content": value, "is_error": result.output.is_error
            }}));
            Job::Answer
        }
        _ => return Err(error("unsupported probe history")),
    };
    Ok((job, history))
}

fn response(tool: &ModelTool, job: Job, result: Value) -> Result<ModelResponse, ModelsError> {
    let structured = &result["structured_output"];
    let output = match job {
        Job::Proposal => {
            let n = serde_json::from_value::<u32>(structured["calls"][0]["input"]["n"].clone())
                .map_err(error)?;
            let input = json!({"n": n});
            if *structured != json!({"text": "", "calls": [{"name": "square", "input": input}]}) {
                return Err(error("expected one square proposal"));
            }
            ModelOutput::ToolCall(ToolCall {
                id: "agy-1".into(),
                tool: tool.key.clone(),
                is_async: tool.is_async,
                input: input.to_string(),
            })
        }
        Job::Answer => {
            let text = structured["text"]
                .as_str()
                .ok_or_else(|| error("missing answer"))?;
            if text.is_empty() || *structured != json!({"text": text, "calls": []}) {
                return Err(error("expected only an answer"));
            }
            ModelOutput::Text(text.into())
        }
    };
    let tokens = |key: &str| serde_json::from_value(result["usage"][key].clone()).map_err(error);
    Ok(ModelResponse {
        output: vec![output],
        usage: ModelUsage {
            input: tokens("input_tokens")?,
            output: tokens("output_tokens")?,
            cache_read: tokens("cache_read_tokens")?,
            cache_write: 0,
            context: tokens("total_tokens")?,
        },
        provenance: ModelProvenance {
            provider_id: "agy-probe".into(),
            model_id: command::MODEL.into(),
        },
        continuation_token: None,
    })
}

fn finish(bytes: &[u8]) -> Result<Value, ModelsError> {
    let mut completed = Vec::new();
    let mut result = None;
    for line in std::str::from_utf8(bytes).map_err(error)?.lines() {
        let event: Value = serde_json::from_str(line).map_err(error)?;
        let step = &event["step_update"];
        match event["event"].as_str() {
            Some("init") if completed.is_empty() && result.is_none() => {}
            Some("step_update") if result.is_none() => {
                let Some(kind @ ("user_input" | "agent_response" | "finish")) =
                    step["step_type"].as_str()
                else {
                    return Err(error(format!("unexpected agy step: {step}")));
                };
                if step["state"] == "DONE" {
                    completed.push(kind.to_owned());
                }
            }
            Some("result") if result.is_none() => result = Some(event["result"].clone()),
            _ => return Err(error(format!("unexpected agy event: {event}"))),
        }
    }
    let result = result.ok_or_else(|| error("missing agy result"))?;
    if completed != ["user_input", "agent_response", "finish"]
        || result["status"] != "SUCCESS"
        || result["num_turns"] != 1
        || !result["structured_output"].is_object()
    {
        return Err(error("expected one successful structured turn"));
    }
    Ok(result)
}

async fn invoke(id: &str, bytes: Vec<u8>) -> Result<Vec<u8>, ModelsError> {
    let binding = workspace_access::open()
        .await
        .map_err(|e| error(e.message))?;
    let command = WorkspaceCommand {
        id: id.into(),
        program: command::PROGRAM.into(),
        args: command::args(),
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
        child.send(Some(bytes)).await?;
        child.send(None).await
    };
    let receive = async {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        loop {
            match child.next().await? {
                ProcessEvent::Stdout(bytes) => stdout.extend(bytes),
                ProcessEvent::Stderr(bytes) => stderr.extend(bytes),
                ProcessEvent::Omitted(_) => return Err("agy output truncated".to_owned()),
                ProcessEvent::Exit(WorkspaceExit::Code(0)) => return Ok(stdout),
                ProcessEvent::Exit(status) => {
                    return Err(format!(
                        "agy {status:?}: {}",
                        String::from_utf8_lossy(&stderr)
                    ));
                }
            }
        }
    };
    let ((), bytes) = futures_util::future::try_join(send, receive)
        .await
        .map_err(error)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unstructured_success_and_extra_tool_steps() {
        let step = |kind: &str| {
            json!({
                "event": "step_update",
                "step_update": {"step_type": kind, "state": "DONE"}
            })
            .to_string()
        };
        let steps = ["user_input", "agent_response", "finish"]
            .map(step)
            .join("\n");
        let mut result = json!({
            "event": "result",
            "result": {"status": "SUCCESS", "num_turns": 1, "response": r#"{"text":"ok","calls":[]}"#}
        });
        finish(format!("{steps}\n{result}").as_bytes()).unwrap_err();

        result["result"]["structured_output"] = json!({"text": "ok", "calls": []});
        finish(format!("{steps}\n{result}").as_bytes()).unwrap();
        let extra = step("manage_task");
        finish(format!("{steps}\n{extra}\n{result}").as_bytes()).unwrap_err();
    }
}
