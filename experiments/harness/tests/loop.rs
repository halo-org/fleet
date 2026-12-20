//! Real runtime and child processes; simulated Fleet store and deterministic tools.

mod scheduling;
mod workspace;

use core::{assert_matches, convert::Infallible, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, Error as _, EventPayload,
    JsonObject, Message, MessageMode, MessageOrigin, ModelContext, ModelContinuation, ModelInput,
    ModelOutput, ModelResponse, ModelResponseChunk, ModelTool, Models, ModelsErrorKind, Recovery,
    Role, RoleTool, StallReason, Tool, ToolCall, ToolContext, ToolEvent, ToolKey, ToolName,
    ToolOutput, ToolResult, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{CapturedOutput, WorkspaceExit, WorkspaceOutput};
use fleet_simulator::{AgentSnapshot, PartitionId, Scheduler, Simulator};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, stream};
use harness_experiment::{Error, Harness};
use serde_json::json;
use std::{collections::BTreeMap, sync::Mutex};
use tokio::{sync::Notify, time::timeout};
use workspace::Host;

fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

fn message(id: u128, prompt: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text(prompt.into())],
    }
}

fn result(text: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(format!("found {text}"))],
        structured_content: Some(json!({"label": "fleet"})),
        is_error: text == "fail",
    }
}

#[derive(Default)]
struct Lookup {
    calls: Mutex<Vec<String>>,
    scripted: Mutex<BTreeMap<String, Vec<ToolEvent>>>,
    gate: Option<&'static str>,
    release: Notify,
    returned: Notify,
}

impl Lookup {
    fn script(&self, query: &str, events: Vec<ToolEvent>) {
        self.scripted.lock().unwrap().insert(query.into(), events);
    }
}

impl Tools for Lookup {
    type Error = Infallible;

    async fn load(
        &self,
        tools: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        Ok((
            tools
                .iter()
                .map(|name| Tool {
                    name: name.clone(),
                    description: Some("Look it up".into()),
                    is_async: name.as_ref() == "background",
                    input_schema: schema(),
                    output_schema: None,
                    extensions: JsonObject::new(),
                })
                .collect(),
            vec![],
        ))
    }

    fn execute(
        &self,
        _: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        assert!(!is_retry);
        assert_eq!(input["system"], "instructions");
        let query = input["query"].as_str().unwrap();
        self.calls.lock().unwrap().push(query.into());
        if let Some(events) = self.scripted.lock().unwrap().remove(query) {
            return stream::iter(events.into_iter().map(Ok)).left_stream();
        }
        stream::once(async move {
            if self.gate == Some(query) {
                self.release.notified().await;
                self.returned.notify_one();
            }
            Ok(ToolEvent::Output(result(query)))
        })
        .right_stream()
    }

    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        Ok(ToolOutput {
            is_error: true,
            ..result("interrupted")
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

fn schema() -> JsonObject {
    json!({"type": "object"}).as_object().unwrap().clone()
}

struct Run<'s> {
    sim: Simulator<'s>,
    lookup: Lookup,
    agent: Agent,
    partition: PartitionId,
}

impl<'s> Run<'s> {
    async fn new(scheduler: &'s Scheduler, prompt: &str) -> Self {
        scheduler.disable_suspensions();
        scheduler.disable_faults();
        let mut sim = Simulator::new(scheduler, 0);
        let agent = Agent {
            id: 1.into(),
            role: configured("role"),
            extensions: JsonObject::new(),
        };
        sim.roles.insert(Role {
            name: agent.role.name.clone(),
            model: configured("fake-loop"),
            system_prompt: "instructions".into(),
            tools: [("find.it", "lookup"), ("later", "background")]
                .into_iter()
                .map(|(alias, name)| {
                    (
                        alias.into(),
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
            .create_agent("create", &agent, Some(&message(1, prompt)))
            .await
            .unwrap();
        Self {
            partition: sim.store.add_partition(),
            sim,
            lookup: Lookup::default(),
            agent,
        }
    }

    async fn crash(&mut self, host: &Host) -> AgentSnapshot {
        tokio::select! {
            _ = self.drive(host) => panic!("expected a lost reply"),
            () = host.paused.notified() => {}
        }
        self.sim.store.remove_partition(self.partition);
        self.partition = self.sim.store.add_partition();
        self.snapshot()
    }

    async fn drive(&self, host: &Host) -> AgentSnapshot {
        let run = fleet_core::run(
            &self.sim.idle_handler,
            &self.sim.error_handler,
            self.sim.store.partition(self.partition),
            &self.sim.roles,
            Harness(host),
            &self.lookup,
        );
        timeout(Duration::from_secs(20), run).await.unwrap();
        self.snapshot()
    }

    fn snapshot(&self) -> AgentSnapshot {
        self.sim.store.snapshot().remove(&self.agent.id).unwrap()
    }
}

fn final_text(snapshot: &AgentSnapshot) -> &str {
    let [.., response, end] = &snapshot.events[..] else {
        panic!("{snapshot:?}")
    };
    assert_eq!(end.payload, EventPayload::TurnEnd(TurnEnd::Completed));
    let EventPayload::ModelResponse(response) = &response.payload else {
        panic!()
    };
    assert_eq!(response.continuation_token, None);
    let [ModelOutput::Text(text)] = response.output.as_slice() else {
        panic!()
    };
    text
}

#[tokio::test]
async fn error_result_reaches_harness_and_next_turn_sees_history() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "fail").await;
    let host = Host::new();
    let first = run.drive(&host).await;
    assert_eq!(final_text(&first), "tool error: found fail");
    let [_, call, result, _, _] = &first.events[..] else {
        panic!()
    };
    let EventPayload::ModelResponse(response) = &call.payload else {
        panic!()
    };
    let [ModelOutput::ToolCall(call)] = &response.output[..] else {
        panic!()
    };
    assert_eq!(call.tool, ToolKey::Tool("find.it".into()));
    let EventPayload::ToolResult(result) = &result.payload else {
        panic!()
    };
    assert_eq!(result.call_id, call.id);
    assert!(result.output.is_error);

    run.sim
        .store
        .send_message("next", run.agent.id, &message(2, "remember"))
        .await
        .unwrap();
    let second = run.drive(&host).await;
    assert_eq!(final_text(&second), final_text(&first));
    assert_eq!(&second.events[..first.events.len()], first.events);
    assert_eq!(*run.lookup.calls.lock().unwrap(), ["fail"]);
}

#[tokio::test]
async fn restart_after_remote_resume_with_or_without_live_session() {
    for lose_workspace in [false, true] {
        let scheduler = Scheduler::new(0);
        let mut run = Run::new(&scheduler, "twice").await;
        let mut host = Host::new();
        host.pause_at = 2;
        let interrupted = run.crash(&host).await;
        assert_matches!(
            interrupted.events.last().unwrap().payload,
            EventPayload::ToolResult(_)
        );
        let lost_reply = host.replies.lock().unwrap()[1].clone();
        assert_eq!(lost_reply["type"], "batch");
        if lose_workspace {
            host = Host::new();
        }
        let resumed = run.drive(&host).await;
        assert_eq!(final_text(&resumed), "found found twice: fleet");
        assert_eq!(*run.lookup.calls.lock().unwrap(), ["twice", "found twice"]);
        assert_eq!(
            &resumed.events[..interrupted.events.len()],
            interrupted.events
        );
        assert_eq!(resumed.events.len(), 7);
        let replies = host.replies.lock().unwrap();
        if lose_workspace {
            assert_eq!(replies[0]["type"], "expired");
            let regenerated = &replies[1]["calls"][0];
            let lost = &lost_reply["calls"][0];
            assert_eq!(regenerated["arguments"], lost["arguments"]);
            assert_ne!(regenerated["id"], lost["id"]);
            assert_eq!(host.callbacks().len(), 1);
        } else {
            assert_eq!(replies[2], lost_reply);
            assert_eq!(host.callbacks().len(), 2);
        }
    }
}

#[tokio::test]
async fn steering_restarts_the_loop_and_its_budget_not_the_turn() {
    let scheduler = Scheduler::new(0);
    let mut run = Run::new(&scheduler, "twice").await;
    let mut host = Host::new();
    host.pause_at = 2;
    run.crash(&host).await;
    let steer = Message {
        mode: MessageMode::Steer,
        ..message(2, "twice")
    };
    run.sim
        .store
        .send_message("steer", run.agent.id, &steer)
        .await
        .unwrap();
    let snapshot = run.drive(&host).await;
    assert_eq!(final_text(&snapshot), "found found twice: fleet");
    assert_eq!(
        *run.lookup.calls.lock().unwrap(),
        ["twice", "twice", "found twice"]
    );
    let ends = snapshot
        .events
        .iter()
        .filter(|e| matches!(e.payload, EventPayload::TurnEnd(_)))
        .count();
    assert_eq!(ends, 1);
}

#[tokio::test]
async fn broken_pipe_does_not_take_down_the_supervisor() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "broken-pipe").await;
    let host = Host::new();
    let snapshot = run.drive(&host).await;
    assert_matches!(snapshot.stalled, Some(StallReason::ModelError { .. }));
    assert_eq!(
        host.replies.lock().unwrap()[1]["reason"],
        "broken harness protocol"
    );
    let response = generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap();
    assert_matches!(&response.output[..], [ModelOutput::ToolCall(_)]);
}

#[tokio::test]
async fn call_limit_stalls_without_completing_or_executing_excess_work() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "forever").await;
    let snapshot = run.drive(&Host::new()).await;
    assert_matches!(snapshot.stalled, Some(StallReason::ModelError { .. }));
    assert_matches!(
        snapshot.events.last().unwrap().payload,
        EventPayload::ToolResult(_)
    );
    run.sim
        .store
        .resume_agent("retry", run.agent.id)
        .await
        .unwrap();
    let replayed = run.drive(&Host::new()).await;
    assert_eq!(replayed.stalled, snapshot.stalled);
    assert_eq!(replayed.events, snapshot.events);
    assert_eq!(
        *run.lookup.calls.lock().unwrap(),
        ["forever", "found forever"]
    );
}

fn context() -> ModelContext {
    ModelContext {
        model: configured("fake-loop"),
        agent_id: 1.into(),
        system_prompt: "instructions".into(),
        tools: vec![ModelTool {
            key: ToolKey::Toolkit("data".into(), "search".into()),
            description: None,
            is_async: false,
            input_schema: schema(),
        }],
        role_extensions: JsonObject::new(),
    }
}

fn user(text: &str) -> ModelInput {
    ModelInput::User(MessageOrigin::Client, message(1, text).content)
}

async fn generate(
    host: &Host,
    context: &ModelContext,
    token: Option<&ModelContinuation>,
    input: &[ModelInput],
) -> Result<ModelResponse, Error> {
    let chunks: Vec<_> = Harness(host)
        .generate(context, token, input)
        .try_collect()
        .await?;
    let [ModelResponseChunk::ResponseEnd(response)]: [_; 1] = chunks.try_into().unwrap() else {
        panic!()
    };
    Ok(response)
}

#[tokio::test]
async fn incompatible_continuations_allow_history_import_not_live_callbacks() {
    let host = Host::new();
    let mut context = context();
    let first = generate(&host, &context, None, &[user("once")])
        .await
        .unwrap();
    let [ModelOutput::ToolCall(call)] = &first.output[..] else {
        panic!()
    };
    assert_eq!(call.tool, context.tools[0].key);
    let mut continuation = ModelContinuation {
        token: first.continuation_token.unwrap(),
        provenance: first.provenance.clone(),
    };
    let reply = ModelInput::ToolResult(ToolResult {
        call_id: call.id.clone(),
        output: result("once"),
    });
    let delta = core::slice::from_ref(&reply);
    continuation.provenance.model_id = "foreign".into();
    let error = generate(&host, &context, Some(&continuation), delta)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
    assert_eq!(host.replies.lock().unwrap().len(), 1);

    continuation.provenance = first.provenance.clone();
    context.system_prompt = "changed".into();
    let error = generate(&host, &context, Some(&continuation), delta)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
    let mut history = [
        user("once"),
        ModelInput::Assistant(first.provenance, first.output),
        reply,
    ];
    let response = generate(&host, &context, None, &history).await.unwrap();
    assert_eq!(
        response.output,
        [ModelOutput::Text("imported: changed".into())]
    );

    let ModelInput::Assistant(provider, _) = &mut history[1] else {
        unreachable!()
    };
    provider.provider_id = "foreign".into();
    let foreign = generate(&host, &context, None, &history).await.unwrap();
    assert_eq!(foreign.output, response.output);
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn bad_deltas_cannot_partially_release_a_batch_or_reuse_a_consumed_token() {
    let host = Host::new();
    let context = context();
    let first = generate(&host, &context, None, &[user("parallel")])
        .await
        .unwrap();
    let token = ModelContinuation {
        token: first.continuation_token.unwrap(),
        provenance: first.provenance,
    };
    let [ModelOutput::ToolCall(left), ModelOutput::ToolCall(right)] = &first.output[..] else {
        panic!()
    };
    let output = |id: &str, text| {
        ModelInput::ToolResult(ToolResult {
            call_id: id.into(),
            output: result(text),
        })
    };
    let a = output(left.id.as_ref(), "left");
    let b = output(right.id.as_ref(), "right");
    for bad in [
        vec![],
        vec![a.clone()],
        vec![a.clone(), a.clone()],
        vec![a.clone(), output("stale", "wrong")],
    ] {
        let error = generate(&host, &context, Some(&token), &bad)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
        assert!(host.callbacks().is_empty());
    }
    let pair = [a.clone(), b];
    let answer = generate(&host, &context, Some(&token), &pair)
        .await
        .unwrap();
    let retry = generate(&host, &context, Some(&token), &pair)
        .await
        .unwrap();
    assert_eq!(retry, answer);
    let changed = [a, output(right.id.as_ref(), "changed")];
    let error = generate(&host, &context, Some(&token), &changed)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
    assert_eq!(host.callbacks().len(), 2);
}

#[tokio::test]
async fn adapter_rejects_unoffered_calls_and_failed_exchanges() {
    let mut host = Host::new();
    let forged = json!({
        "type": "batch", "token": "forged",
        "calls": [{"name": "hidden", "id": "forged", "arguments": {}}],
    });
    let mut output = WorkspaceOutput {
        exit: WorkspaceExit::Code(0),
        stdout: CapturedOutput {
            head: serde_json::to_vec(&forged).unwrap(),
            ..Default::default()
        },
        stderr: CapturedOutput::default(),
    };
    host.stub = Some(output.clone());
    let error = generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "tool not offered");
    output.stdout.omitted = 1;
    host.stub = Some(output.clone());
    let error = generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "truncated harness reply");
    output.exit = WorkspaceExit::Code(1);
    host.stub = Some(output);
    let error = generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap_err();
    assert_eq!(error.recovery(), Recovery::Unknown);
}

#[tokio::test]
async fn bounded_protocol_and_allowlist() {
    let host = Host::new();
    let mut context = context();
    for (prompt, reason) in [
        ("forbidden", "tool not offered"),
        ("duplicate", "duplicate RPC id"),
        ("oversize", "harness frame too large"),
        ("envelope", "harness reply too large"),
        (&"x".repeat(65536), "harness request exceeds 64 KiB"),
        ("hang", "harness step timed out"),
    ] {
        let error = generate(&host, &context, None, &[user(prompt)])
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), reason);
    }
    context.tools.clear();
    let response = generate(&host, &context, None, &[user("once")])
        .await
        .unwrap();
    assert_eq!(response.output, [ModelOutput::Text("no tools".into())]);
}
