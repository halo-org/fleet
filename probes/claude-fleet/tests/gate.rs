mod sdk;

use core::{convert::Infallible, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ConfiguredTool, ContentBlock, EventPayload,
    JsonObject, Message, MessageMode, MessageOrigin, ModelOutput, Role, RoleTool, Tool, ToolCall,
    ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_simulator::{AgentSnapshot, Scheduler, Simulator};
use futures_util::{Stream, StreamExt as _, stream};
use serde_json::json;
use tokio::{sync::Notify, time};

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Async,
    Mixed,
    Detach,
    Interrupt,
}

struct Jobs {
    case: Case,
    started: Notify,
    release: Notify,
}

fn output(text: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

impl Tools for Jobs {
    type Error = Infallible;

    async fn load(
        &self,
        tools: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        let tools = tools
            .iter()
            .map(|name| Tool {
                name: name.clone(),
                description: Some(name.to_string()),
                is_async: name.as_ref() == "slow" && matches!(self.case, Case::Async | Case::Mixed),
                input_schema: json!({"type": "object"}).as_object().unwrap().clone(),
                output_schema: None,
                extensions: JsonObject::new(),
            })
            .collect();
        Ok((tools, vec![]))
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        assert!(!is_retry);
        assert!(input.is_empty());
        let ConfiguredTool::Tool(tool) = &context.tool else {
            unreachable!()
        };
        assert_eq!(context.call_id.as_ref(), format!("toolu_{}", tool.name));
        let slow = tool.name.as_ref() == "slow";
        eprintln!("Fleet execute {}", context.call_id);
        if slow {
            self.started.notify_one();
        }
        let detach = (slow && self.case == Case::Detach)
            .then(|| Ok(ToolEvent::Detached(output("detached"))));
        stream::iter(detach).chain(stream::once(async move {
            let value = if slow {
                self.release.notified().await;
                "slow finished"
            } else {
                "fast finished"
            };
            Ok(ToolEvent::Output(output(value)))
        }))
    }

    async fn interrupt(
        &self,
        context: &ToolContext,
        _: &JsonObject,
    ) -> Result<ToolOutput, Infallible> {
        assert_eq!(context.call_id.as_ref(), "toolu_slow");
        Ok(ToolOutput {
            is_error: true,
            ..output("stopped")
        })
    }

    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
}

fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

fn message(id: u128, text: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text(text.into())],
    }
}

fn log(snapshot: &AgentSnapshot) -> Vec<String> {
    snapshot
        .events
        .iter()
        .map(|event| match &event.payload {
            EventPayload::Input(_, MessageOrigin::Client, content) => sdk::text(content).into(),
            EventPayload::ModelResponse(response) => response
                .output
                .iter()
                .map(|block| match block {
                    ModelOutput::ToolCall(call) => {
                        let mode = if call.is_async { "async" } else { "sync" };
                        format!("{mode} {}", call.id)
                    }
                    ModelOutput::Text(text) => text.clone(),
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
                .join(" + "),
            EventPayload::ToolCallDetached(id, output) => {
                format!("{id}: {}", sdk::text(&output.content))
            }
            EventPayload::ToolResult(result) => {
                format!("{} = {}", result.call_id, sdk::text(&result.output.content))
            }
            EventPayload::TurnEnd(TurnEnd::Completed) => "completed".into(),
            EventPayload::TurnEnd(TurnEnd::Interrupted) => "interrupted".into(),
            _ => unreachable!(),
        })
        .collect()
}

async fn run(case: Case, expected: &[&str]) {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut sim = Simulator::new(&scheduler, 0);
    let agent = Agent {
        id: 1.into(),
        role: configured("probe"),
        extensions: JsonObject::new(),
    };
    let mut names = vec!["slow"];
    if case == Case::Mixed {
        names.push("fast");
    }
    sim.roles.insert(Role {
        name: agent.role.name.clone(),
        model: configured("claude-sonnet-4-6"),
        system_prompt: "Test".into(),
        tools: names
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    RoleTool {
                        tool: configured(name),
                        is_hidden: false,
                    },
                )
            })
            .collect(),
        toolkits: Default::default(),
        parameters: Default::default(),
        compaction: None,
        extensions: JsonObject::new(),
    });
    sim.store
        .create_agent("create", &agent, Some(&message(1, "start probe")))
        .await
        .unwrap();
    let jobs = Jobs {
        case,
        started: Notify::new(),
        release: Notify::new(),
    };
    let model = sdk::Claude::start(match case {
        Case::Async => "async",
        Case::Mixed => "mixed",
        Case::Detach => "detach",
        Case::Interrupt => "interrupt",
    });
    let runtime = fleet_core::run(
        &sim.idle_handler,
        &sim.error_handler,
        sim.store.partition(sim.store.add_partition()),
        &sim.roles,
        &model,
        &jobs,
    );
    let snapshot = || sim.store.snapshot().remove(&agent.id).unwrap();
    let client = async {
        jobs.started.notified().await;
        let queued = message(2, "queued question");
        if case == Case::Interrupt {
            sim.store
                .interrupt_agent("stop", agent.id, false, Some(&queued))
                .await
                .unwrap();
            return;
        }
        sim.store
            .send_message("queue", agent.id, &queued)
            .await
            .unwrap();
        loop {
            let state = snapshot();
            assert!(state.stalled.is_none());
            let events = log(&state);
            if events.iter().any(|s| s == "answered queue") {
                assert!(events.ends_with(&["answered queue".into(), "completed".into()]));
                let slow = &state.unresolved_tool_calls[&"toolu_slow".into()];
                assert!(slow.has_been_prepared && slow.is_async);
                assert_eq!(slow.is_detached, case == Case::Detach);
                eprintln!("Fleet committed queued answer; releasing slow");
                jobs.release.notify_one();
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    };
    time::timeout(Duration::from_secs(30), async {
        tokio::join!(runtime, client);
        model.finish().await;
    })
    .await
    .unwrap();
    let state = snapshot();
    eprintln!("Fleet log: {}", log(&state).join(" -> "));
    assert_eq!(log(&state), expected);
    assert!(state.stalled.is_none());
    assert!(state.unresolved_tool_calls.is_empty());
    assert!(state.pending_messages.is_empty());
    assert_eq!(state.parked_at, state.events.last().map(|e| e.cursor));
}

#[tokio::test]
async fn async_only() {
    run(
        Case::Async,
        &[
            "start probe",
            "async toolu_slow",
            "completed",
            "queued question",
            "answered queue",
            "completed",
            "toolu_slow = slow finished",
            "received late result",
            "completed",
        ],
    )
    .await;
}

#[tokio::test]
async fn mixed_batch() {
    run(
        Case::Mixed,
        &[
            "start probe",
            "async toolu_slow + sync toolu_fast",
            "toolu_fast = fast finished",
            "continued",
            "completed",
            "queued question",
            "answered queue",
            "completed",
            "toolu_slow = slow finished",
            "received late result",
            "completed",
        ],
    )
    .await;
}

#[tokio::test]
async fn detached_sync() {
    run(
        Case::Detach,
        &[
            "start probe",
            "sync toolu_slow",
            "toolu_slow: detached",
            "continued",
            "completed",
            "queued question",
            "answered queue",
            "completed",
            "toolu_slow = slow finished",
            "received late result",
            "completed",
        ],
    )
    .await;
}

#[tokio::test]
async fn interrupted_sync() {
    run(
        Case::Interrupt,
        &[
            "start probe",
            "sync toolu_slow",
            "toolu_slow = stopped",
            "interrupted",
            "queued question",
            "answered queue",
            "completed",
        ],
    )
    .await;
}
