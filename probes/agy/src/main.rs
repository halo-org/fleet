//! Drive the probe through Fleet's runtime, with an in-memory store and a local byte counter.

use fleet_core::*;
use fleet_simulator::{Scheduler, Simulator};
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use std::{collections::BTreeSet, convert::Infallible, io, sync::Mutex};

struct Bridge;

#[derive(Debug)]
struct Rejected;

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("discarded CLI attempt")
    }
}

impl std::error::Error for Rejected {}
impl Error<ModelsErrorKind> for Rejected {
    fn kind(&self) -> ModelsErrorKind {
        ModelsErrorKind::Other
    }
}

fn text(blocks: &[ContentBlock]) -> &str {
    let [ContentBlock::Text(text)] = blocks else {
        panic!("expected one text block")
    };
    text
}

fn project(item: &ModelInput) -> Value {
    match item {
        ModelInput::User(MessageOrigin::Client, blocks) => json!({"user": text(blocks)}),
        ModelInput::Assistant(_, output) => {
            let mut calls = vec![];
            let mut message = "";
            for block in output {
                match block {
                    ModelOutput::ToolCall(c) => {
                        calls.push(json!({"id": c.id.as_ref(), "input": c.input}))
                    }
                    ModelOutput::Text(t) => message = t,
                    _ => unreachable!(),
                }
            }
            json!({"assistant": message, "calls": calls})
        }
        ModelInput::ToolResult(r) | ModelInput::ToolCallDetached(r) => json!({
            "id": r.call_id.as_ref(), "text": text(&r.output.content), "error": r.output.is_error,
            "state": if matches!(item, ModelInput::ToolResult(_)) { "result" } else { "detached" },
        }),
        _ => unreachable!(),
    }
}

impl Models for Bridge {
    type Error = Rejected;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Rejected> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 1_000_000,
            compaction_threshold: 800_000,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Rejected>> + Send {
        stream::once(async move {
            assert!(continuation.is_none());
            let [tool] = context.tools.as_slice() else {
                panic!("expected count only")
            };
            assert_eq!(tool.key, ToolKey::Tool("count".into()));
            println!(
                "{}",
                json!({"generate": input.iter().map(project).collect::<Vec<_>>(), "async": tool.is_async})
            );
            let mut line = String::new();
            io::stdin().read_line(&mut line).unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply.is_null() {
                return Err(Rejected);
            }
            let mut output = vec![];
            let message = reply["assistant"].as_str().unwrap();
            if !message.is_empty() {
                output.push(ModelOutput::Text(message.into()));
            }
            for call in reply["calls"].as_array().unwrap() {
                output.push(ModelOutput::ToolCall(ToolCall {
                    id: call["id"].as_str().unwrap().into(),
                    tool: tool.key.clone(),
                    is_async: tool.is_async,
                    input: call["input"].as_object().unwrap().clone(),
                }));
            }
            let [input, output_tokens]: [u32; 2] =
                serde_json::from_value(reply["tokens"].clone()).unwrap();
            Ok(ModelResponseChunk::ResponseEnd(ModelResponse {
                output,
                continuation_token: None,
                usage: ModelUsage {
                    input,
                    output: output_tokens,
                    cache_read: 0,
                    cache_write: 0,
                    context: input + output_tokens,
                },
                provenance: ModelProvenance {
                    provider_id: "agy-probe".into(),
                    model_id: context.model.name.to_string(),
                },
            }))
        })
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Rejected> {
        unreachable!()
    }
}

struct Counter {
    mode: String,
    seen: Mutex<BTreeSet<ToolCallId>>,
    completed: Mutex<BTreeSet<ToolCallId>>,
}

fn output(message: String, is_error: bool) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(message)],
        structured_content: None,
        is_error,
    }
}

impl Tools for Counter {
    type Error = Infallible;

    async fn load(
        &self,
        _: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        let schema = json!({"type":"object", "properties":{"value":{"type":"string"}}, "required":["value"], "additionalProperties":false});
        Ok((
            vec![Tool {
                name: "count".into(),
                description: None,
                is_async: self.mode == "async",
                input_schema: schema.as_object().unwrap().clone(),
                output_schema: None,
                extensions: JsonObject::new(),
            }],
            vec![],
        ))
    }

    fn execute(
        &self,
        ctx: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        assert!(!retry);
        let id = &ctx.call_id;
        let mut events = vec![];
        if self.seen.lock().unwrap().insert(id.clone())
            && (id.as_ref().ends_with(":0") || self.mode == "async")
        {
            if self.mode == "detach" {
                events.push(Ok(ToolEvent::Detached(output("working".into(), false))));
            }
            events.push(Ok(ToolEvent::Suspended(1000.into())));
        } else {
            assert!(self.completed.lock().unwrap().insert(id.clone()));
            let bytes = input["value"].as_str().unwrap().len();
            events.push(Ok(ToolEvent::Output(output(
                format!("{id} counted {bytes} bytes"),
                false,
            ))));
        }
        stream::iter(events)
    }

    async fn interrupt(&self, ctx: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        Ok(output(format!("{} interrupted", ctx.call_id), true))
    }

    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
}

fn message(id: u128, mode: MessageMode, value: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(value.into())],
    }
}

fn main() {
    let counter = Counter {
        mode: std::env::args().nth(1).unwrap(),
        seen: Mutex::default(),
        completed: Mutex::default(),
    };
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut sim = Simulator::new(&scheduler, 0);
    let part = sim.store.add_partition();
    let id = AgentId::from(0);
    let mut role = sim.roles.role(&sim.roles.role_names()[0]).unwrap().clone();
    role.system_prompt.clear();
    role.tools = [(
        "count".into(),
        RoleTool {
            tool: Configured {
                name: "count".into(),
                config: JsonObject::new(),
            },
            is_hidden: false,
        },
    )]
    .into();
    let agent = Agent {
        id,
        role: Configured {
            name: role.name.clone(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    sim.roles.insert(role);
    let run = || {
        fleet_core::run(
            &sim.idle_handler,
            &sim.error_handler,
            sim.store.partition(part),
            &sim.roles,
            &Bridge,
            &counter,
        )
    };
    scheduler.run(async {
        sim.store
            .create_agent(
                "start",
                &agent,
                Some(&message(0, MessageMode::Queue, "START")),
            )
            .await
            .unwrap();
        run().await;
        let state = sim.store.snapshot().remove(&id).unwrap();
        let pending = state.unresolved_tool_calls.len();
        assert_eq!(pending, if counter.mode == "async" { 2 } else { 1 });
        assert_eq!(
            state
                .events
                .iter()
                .filter(|e| matches!(e.payload, EventPayload::TurnEnd(_)))
                .count(),
            usize::from(matches!(counter.mode.as_str(), "async" | "detach"))
        );
        println!("{}", json!({"pending": pending}));
        match counter.mode.as_str() {
            "interrupt" => {
                sim.store
                    .interrupt_agent("abort", id, true, None)
                    .await
                    .unwrap();
                run().await;
                sim.store
                    .send_message("restart", id, &message(1, MessageMode::Queue, "RESTART"))
                    .await
                    .unwrap();
            }
            "async" => {
                sim.store
                    .send_message("queue", id, &message(1, MessageMode::Queue, "QUEUED"))
                    .await
                    .unwrap();
                run().await;
            }
            "detach" => (),
            _ => sim
                .store
                .send_message("steer", id, &message(1, MessageMode::Steer, "STEER"))
                .await
                .unwrap(),
        }
        sim.store.wake_tool_calls(1000.into());
        run().await;
    });
    let state = sim.store.snapshot().remove(&id).unwrap();
    assert!(state.unresolved_tool_calls.is_empty());
    assert_eq!(counter.seen.lock().unwrap().len(), 2);
    assert_eq!(
        counter.completed.lock().unwrap().len(),
        if counter.mode == "interrupt" { 1 } else { 2 }
    );
    assert!(matches!(
        state.events.last().unwrap().payload,
        EventPayload::TurnEnd(TurnEnd::Completed)
    ));
}
