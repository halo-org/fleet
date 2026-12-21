mod sdk;

use core::{convert::Infallible, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ConfiguredTool, ContentBlock, EventPayload,
    JsonObject, Message, MessageMode, MessageOrigin, ModelOutput, Role, RoleTool, Tool, ToolCall,
    ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_simulator::{AgentSnapshot, Scheduler, Simulator, StoreSimulator};
use futures_util::{Stream, StreamExt as _, stream};
use sdk::{Claude, call, result, say};
use serde_json::{Value, json};
use tokio::{sync::Notify, time};

const A: &str = "toolu_a";
const B: &str = "toolu_b";
const WAIT: &str = "toolu_wait";

struct Jobs<'a> {
    store: &'a StoreSimulator<'a>,
    a: Notify,
    b: Notify,
}

impl Jobs<'_> {
    async fn wait(&self) -> &'static str {
        loop {
            let state = self.store.snapshot().remove(&1.into()).unwrap();
            if !state.unresolved_tool_calls.contains_key(&A.into()) {
                return "Finished: build.";
            }
            if state
                .pending_messages
                .iter()
                .any(|m| m.mode == MessageMode::Steer)
            {
                return "Still running: build.\nA new message arrived.";
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn output(text: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

impl Tools for Jobs<'_> {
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
                is_async: name.as_ref() == "slow",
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
        let ConfiguredTool::Tool(tool) = &context.tool else {
            unreachable!()
        };
        let detach = (context.call_id.as_ref() == A && tool.name.as_ref() == "fast")
            .then(|| Ok(ToolEvent::Detached(output("building in background"))));
        stream::iter(detach).chain(stream::once(async move {
            let text = match context.call_id.as_ref() {
                A => {
                    assert_eq!(input["task"], "build");
                    self.a.notified().await;
                    "built"
                }
                B => {
                    assert_eq!(input["task"], "lint");
                    self.b.notified().await;
                    "linted"
                }
                WAIT => {
                    assert_eq!(tool.name.as_ref(), "wait");
                    assert_eq!(input["tasks"], json!(["build"]));
                    self.wait().await
                }
                _ => panic!("unexpected execution: {context:?}"),
            };
            Ok(ToolEvent::Output(output(text)))
        }))
    }

    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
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

fn log(snapshot: &AgentSnapshot) -> String {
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
        .collect::<Vec<_>>()
        .join(" / ")
}

async fn until(store: &StoreSimulator<'_>, ready: impl Fn(&AgentSnapshot) -> bool) {
    loop {
        let state = store.snapshot().remove(&1.into()).unwrap();
        assert!(state.stalled.is_none());
        if ready(&state) {
            return;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn prepared(store: &StoreSimulator<'_>, id: &str) {
    until(store, |s| {
        s.unresolved_tool_calls
            .get(&id.into())
            .is_some_and(|c| c.has_been_prepared)
    })
    .await;
}

async fn run(
    model: Claude,
    client: impl AsyncFnOnce(&StoreSimulator<'_>, &Jobs<'_>, &Claude),
    expected: &str,
) {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut sim = Simulator::new(&scheduler, 0);
    let agent = Agent {
        id: 1.into(),
        role: configured("probe"),
        extensions: JsonObject::new(),
    };
    sim.roles.insert(Role {
        name: agent.role.name.clone(),
        model: configured("claude-sonnet-4-6"),
        system_prompt: "Test".into(),
        tools: ["slow", "fast", "wait"]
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
        .create_agent("create", &agent, Some(&message(1, "start")))
        .await
        .unwrap();
    let jobs = Jobs {
        store: &sim.store,
        a: Notify::new(),
        b: Notify::new(),
    };
    let runtime = fleet_core::run(
        &sim.idle_handler,
        &sim.error_handler,
        sim.store.partition(sim.store.add_partition()),
        &sim.roles,
        &model,
        &jobs,
    );
    time::timeout(Duration::from_secs(90), async {
        tokio::join!(runtime, client(&sim.store, &jobs, &model));
        model.finish().await;
    })
    .await
    .unwrap();
    let state = sim.store.snapshot().remove(&agent.id).unwrap();
    eprintln!("Fleet: {}", log(&state));
    assert_eq!(log(&state), expected);
    assert!(state.stalled.is_none());
    assert!(state.unresolved_tool_calls.is_empty());
    assert!(state.pending_messages.is_empty());
    assert_eq!(state.parked_at, state.events.last().map(|e| e.cursor));
}

fn build(name: &str) -> Value {
    call(A, name, json!({"task":"build"}))
}

fn lint(name: &str) -> Value {
    call(B, name, json!({"task":"lint"}))
}

fn wait() -> Value {
    call(WAIT, "wait", json!({"tasks":["build"]}))
}

fn pending() -> Value {
    result(A, "Fleet: pending, not a final result", false)
}

fn late() -> Value {
    say(r#"{"content":"built","fleet_late_result":"toolu_a","is_error":false}"#)
}

#[tokio::test]
async fn queue_overtakes_async_then_tool_interrupt_arrives_late() {
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("slow")]),
        (vec![pending(), say("queued")], vec![say("answered")]),
        (
            vec![say(
                r#"{"content":"stopped","fleet_late_result":"toolu_a","is_error":true}"#,
            )],
            vec![say("noted")],
        ),
    ]);
    run(
        model,
        async |store, _, _| {
            prepared(store, A).await;
            store
                .send_message("q", 1.into(), &message(2, "queued"))
                .await
                .unwrap();
            until(store, |s| log(s).ends_with("answered / completed")).await;
            store
                .interrupt_tool_calls("stop", 1.into(), &[A.into()])
                .await
                .unwrap();
        },
        "start / async toolu_a / completed / queued / answered / completed / \
        toolu_a = stopped / noted / completed",
    )
    .await;
}

#[tokio::test]
async fn second_async_finishes_first_then_wait_and_late_output() {
    let model = Claude::new(vec![
        (
            vec![say("start")],
            vec![say("plan"), build("slow"), lint("slow")],
        ),
        (vec![result(B, "linted", false), pending()], vec![wait()]),
        (
            vec![result(WAIT, "Finished: build.", false), late()],
            vec![say("done")],
        ),
    ]);
    run(
        model,
        async |store, jobs, _| {
            prepared(store, A).await;
            jobs.b.notify_one();
            prepared(store, WAIT).await;
            jobs.a.notify_one();
        },
        "start / plan + async toolu_a + async toolu_b / completed / toolu_b = linted / \
        sync toolu_wait / toolu_a = built / toolu_wait = Finished: build. / done / completed",
    )
    .await;
}

#[tokio::test]
async fn mixed_batch_steer_then_queue() {
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("slow"), lint("fast")]),
        (
            vec![result(B, "linted", false), pending(), say("steer")],
            vec![say("continued")],
        ),
        (vec![say("queued")], vec![say("answered")]),
        (vec![late()], vec![say("done")]),
    ]);
    run(
        model,
        async |store, jobs, _| {
            prepared(store, B).await;
            store
                .send_message("q", 1.into(), &message(2, "queued"))
                .await
                .unwrap();
            let steer = Message {
                mode: MessageMode::Steer,
                ..message(3, "steer")
            };
            store.send_message("s", 1.into(), &steer).await.unwrap();
            jobs.b.notify_one();
            until(store, |s| log(s).ends_with("answered / completed")).await;
            jobs.a.notify_one();
        },
        "start / async toolu_a + sync toolu_b / toolu_b = linted / steer / continued / completed / \
        queued / answered / completed / toolu_a = built / done / completed",
    )
    .await;
}

#[tokio::test]
async fn detach_then_late_result_while_another_batch_is_open() {
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("fast")]),
        (
            vec![result(A, "building in background", false)],
            vec![lint("fast")],
        ),
        (vec![result(B, "linted", false), late()], vec![say("done")]),
    ]);
    run(
        model,
        async |store, jobs, _| {
            prepared(store, B).await;
            jobs.a.notify_one();
            until(store, |s| log(s).ends_with("toolu_a = built")).await;
            jobs.b.notify_one();
        },
        "start / sync toolu_a / toolu_a: building in background / sync toolu_b / \
        toolu_a = built / toolu_b = linted / done / completed",
    )
    .await;
}

#[tokio::test]
async fn agent_interrupt_preserves_async_and_structured_error() {
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("slow"), lint("fast")]),
        (
            vec![result(B, "stopped", true), pending(), say("replacement")],
            vec![say("answered")],
        ),
        (vec![late()], vec![say("done")]),
    ]);
    run(
        model,
        async |store, jobs, _| {
            prepared(store, B).await;
            store
                .interrupt_agent("stop", 1.into(), false, Some(&message(2, "replacement")))
                .await
                .unwrap();
            until(store, |s| log(s).ends_with("answered / completed")).await;
            jobs.a.notify_one();
        },
        "start / async toolu_a + sync toolu_b / toolu_b = stopped / interrupted / \
        replacement / answered / completed / toolu_a = built / done / completed",
    )
    .await;
}

#[tokio::test]
async fn steering_breaks_wait_and_full_interrupt_parks() {
    let status = "Still running: build.\nA new message arrived.";
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("slow"), wait()]),
        (
            vec![result(WAIT, status, false), pending(), say("steer")],
            vec![say("answered")],
        ),
    ]);
    run(
        model,
        async |store, _, _| {
            prepared(store, WAIT).await;
            let steer = Message {
                mode: MessageMode::Steer,
                ..message(2, "steer")
            };
            store.send_message("s", 1.into(), &steer).await.unwrap();
            until(store, |s| log(s).ends_with("answered / completed")).await;
            store
                .interrupt_agent("stop", 1.into(), true, None)
                .await
                .unwrap();
        },
        "start / async toolu_a + sync toolu_wait / toolu_wait = Still running: build.\n\
        A new message arrived. / steer / answered / completed / toolu_a = stopped / interrupted",
    )
    .await;
}

#[tokio::test]
async fn interrupt_discards_speculative_fork_before_commit() {
    let mut model = Claude::new(vec![
        (vec![say("start")], vec![build("slow")]),
        (vec![result(A, "built", false)], vec![lint("fast")]),
        (
            vec![result(A, "built", false), say("replacement")],
            vec![say("answered")],
        ),
    ]);
    model.pause_before_yield = Some(2);
    run(
        model,
        async |store, jobs, model| {
            jobs.a.notify_one();
            model.paused.notified().await;
            store
                .interrupt_agent("stop", 1.into(), true, Some(&message(2, "replacement")))
                .await
                .unwrap();
        },
        "start / async toolu_a / completed / toolu_a = built / interrupted / \
        replacement / answered / completed",
    )
    .await;
}

#[tokio::test]
async fn detach_and_final_before_sibling_result() {
    let model = Claude::new(vec![
        (vec![say("start")], vec![build("fast"), lint("fast")]),
        (
            vec![
                result(A, "building in background", false),
                result(B, "linted", false),
                late(),
            ],
            vec![say("done")],
        ),
    ]);
    run(
        model,
        async |store, jobs, _| {
            jobs.a.notify_one();
            until(store, |s| log(s).ends_with("toolu_a = built")).await;
            jobs.b.notify_one();
        },
        "start / sync toolu_a + sync toolu_b / toolu_a: building in background / \
        toolu_a = built / toolu_b = linted / done / completed",
    )
    .await;
}
