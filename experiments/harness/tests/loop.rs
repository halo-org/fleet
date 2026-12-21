//! Real runtime and child processes; simulated Fleet store and one deterministic tool.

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
use fleet_simulator::{AgentSnapshot, Scheduler, Simulator};
use futures_util::{Stream, TryStreamExt as _, stream};
use harness_experiment::{Error, Mode};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt as _, sync::Mutex, time::Instant};
use tokio::time::timeout;
use workspace::{Fault, Host};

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
struct Lookup(Mutex<Vec<String>>);

impl Tools for Lookup {
    type Error = Infallible;

    async fn load(
        &self,
        tools: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        assert_eq!(tools, [ToolName::from("lookup")]);
        Ok((
            vec![Tool {
                name: "lookup".into(),
                description: Some("Look it up".into()),
                is_async: false,
                input_schema: schema(),
                output_schema: None,
                extensions: JsonObject::new(),
            }],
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
        self.0.lock().unwrap().push(query.into());
        stream::iter([Ok(ToolEvent::Output(result(query)))])
    }

    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        unreachable!()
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
            tools: [(
                "find.it".into(),
                RoleTool {
                    tool: configured("lookup"),
                    is_hidden: false,
                },
            )]
            .into(),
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
            sim,
            lookup: Lookup::default(),
            agent,
        }
    }

    async fn drive(&self, host: &Host) -> AgentSnapshot {
        let partition = self.sim.store.add_partition();
        let run = fleet_core::run(
            &self.sim.idle_handler,
            &self.sim.error_handler,
            self.sim.store.partition(partition),
            &self.sim.roles,
            host.provider(),
            &self.lookup,
        );
        tokio::select! {
            result = timeout(Duration::from_secs(10), run) => result.unwrap(),
            () = host.lost.notified() => {}
        }
        self.sim.store.remove_partition(partition);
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
    assert_eq!(*run.lookup.0.lock().unwrap(), ["fail"]);
}

#[tokio::test]
async fn restart_after_remote_resume_with_or_without_live_session() {
    for loss in ["none", "sleep", "empty"] {
        let scheduler = Scheduler::new(0);
        let run = Run::new(&scheduler, "twice").await;
        let mut host = Host::new();
        host.fault = Fault::LoseSecond;
        let interrupted = run.drive(&host).await;
        assert_matches!(
            interrupted.events.last().unwrap().payload,
            EventPayload::ToolResult(_)
        );
        let lost_reply = host.replies.lock().unwrap()[1].clone();
        assert_eq!(lost_reply["type"], "call");
        match loss {
            "sleep" => {
                host.stop(b"poweroff").unwrap();
                assert!(host.socket().exists());
            }
            "empty" => host = Host::new(),
            _ => {}
        }
        let resumed = run.drive(&host).await;
        assert_eq!(final_text(&resumed), "found found twice: fleet");
        assert_eq!(*run.lookup.0.lock().unwrap(), ["twice", "found twice"]);
        assert_eq!(
            &resumed.events[..interrupted.events.len()],
            interrupted.events
        );
        assert_eq!(resumed.events.len(), 7);
        let replies = host.replies.lock().unwrap();
        if loss == "none" {
            assert_eq!(replies[2], lost_reply);
            assert_eq!(host.children(), 1);
        } else {
            let offset = if loss == "sleep" { 2 } else { 0 };
            assert_eq!(replies[offset]["type"], "expired");
            assert_eq!(replies[offset + 1]["arguments"], lost_reply["arguments"]);
            assert_ne!(replies[offset + 1]["id"], lost_reply["id"]);
            assert_eq!(host.children(), if loss == "sleep" { 2 } else { 1 });
            assert_eq!(host.counts.lock().unwrap().writes, 1);
        }
    }
}

#[tokio::test]
async fn scoped_lazy_install_and_repair() {
    let host = Host::new();
    let provider = host.provider();
    let mut ctx = context();
    provider.get(&ctx.model.name).await.unwrap().unwrap();
    ctx.agent_id = 2.into();
    let error = generate(&host, &ctx, None, &[user("once")])
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "wrong workspace agent");
    assert_eq!(host.counts.lock().unwrap().opens, 0);
    assert!(host.empty());

    generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap();
    assert_eq!(
        host.socket()
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        host.socket().metadata().unwrap().permissions().mode() & 0o077,
        0
    );
    let file = host.package().join("runner.py");
    let original = fs::read(&file).unwrap();
    fs::write(&file, b"raise Exception('incomplete package')").unwrap();
    generate(&host, &context(), None, &[user("once")])
        .await
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), original);
    assert_eq!(host.counts.lock().unwrap().writes, 2);
}

#[tokio::test]
async fn resident_and_one_shot_costs() {
    for mode in [Mode::Resident, Mode::OneShot] {
        let scheduler = Scheduler::new(0);
        let run = Run::new(&scheduler, "twice").await;
        let mut host = Host::new();
        host.mode = mode;
        for turn in 1..=2 {
            if turn == 2 {
                run.sim
                    .store
                    .send_message("next", run.agent.id, &message(2, "twice"))
                    .await
                    .unwrap();
            }
            let start = Instant::now();
            let snapshot = run.drive(&host).await;
            let elapsed = start.elapsed();
            assert_eq!(final_text(&snapshot), "found found twice: fleet");
            assert_eq!(run.lookup.0.lock().unwrap().len(), 2 * turn);
            let counts = core::mem::take(&mut *host.counts.lock().unwrap());
            let children = host.children();
            println!("{mode:?} turn={turn} {elapsed:?} {counts:?} total_children={children}");
            assert_eq!(counts.opens, 3);
            assert_eq!(counts.writes, usize::from(turn == 1));
            assert_eq!(counts.execs, 3 + counts.writes);
            assert_eq!(
                children,
                if mode == Mode::Resident {
                    turn
                } else {
                    3 * turn
                }
            );
            assert_eq!(host.socket().exists(), mode == Mode::Resident);
        }
    }
}

#[tokio::test]
async fn previews_arrive_before_final_and_reconnect_at_the_same_cursor() {
    let host = Host::new();
    let ctx = context();
    let first = generate(&host, &ctx, None, &[user("preview")])
        .await
        .unwrap();
    let token = ModelContinuation {
        token: first.continuation_token.unwrap(),
        provenance: first.provenance,
    };
    let input = [ModelInput::ToolResult(ToolResult {
        call_id: token.token.clone().into(),
        output: result("preview"),
    })];
    {
        let provider = host.provider();
        let mut stream = core::pin::pin!(provider.generate(&ctx, Some(&token), &input));
        assert_eq!(
            stream.try_next().await.unwrap(),
            Some(ModelResponseChunk::TextStart(0))
        );
        assert_eq!(
            stream.try_next().await.unwrap(),
            Some(ModelResponseChunk::TextDelta(0, "found preview".into()))
        );
        assert_eq!(host.replies.lock().unwrap().len(), 2);
    }
    let chunks: Vec<_> = host
        .provider()
        .generate(&ctx, Some(&token), &input)
        .try_collect()
        .await
        .unwrap();
    let [
        ModelResponseChunk::TextStart(0),
        ModelResponseChunk::TextDelta(0, a),
        ModelResponseChunk::TextDelta(0, b),
        ModelResponseChunk::OutputEnd(0, output),
        ModelResponseChunk::ResponseEnd(response),
    ] = &chunks[..]
    else {
        panic!("{chunks:?}")
    };
    assert_eq!(format!("{a}{b}"), "found preview: fleet");
    assert_eq!(output, &ModelOutput::Text("found preview: fleet".into()));
    assert_eq!(response.output.as_slice(), core::slice::from_ref(output));
    let replies = host.replies.lock().unwrap();
    assert_eq!(replies[1], replies[2]);
    assert_eq!(host.children(), 1);
    let counts = host.counts.lock().unwrap();
    assert_eq!((counts.opens, counts.execs, counts.writes), (3, 6, 1));
}

#[tokio::test]
async fn one_shot_drains_previews_without_more_execs() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "preview").await;
    let mut host = Host::new();
    host.mode = Mode::OneShot;
    let snapshot = run.drive(&host).await;
    assert_eq!(final_text(&snapshot), "found preview: fleet");
    assert_eq!(host.counts.lock().unwrap().execs, 3);
    assert_eq!(host.replies.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn sleep_between_previews_rebuilds_from_committed_results() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "preview").await;
    let mut host = Host::new();
    host.fault = Fault::SleepAfterPreview;
    let snapshot = run.drive(&host).await;
    assert_eq!(final_text(&snapshot), "found preview: fleet");
    assert_eq!(*run.lookup.0.lock().unwrap(), ["preview"]);
    assert_eq!(snapshot.events.len(), 5);
    assert_eq!(host.children(), 2);
    let replies = host.replies.lock().unwrap();
    let kinds: Vec<_> = replies
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["call", "preview", "expired", "preview", "preview", "final"]
    );
}

#[tokio::test]
async fn steering_restarts_the_loop_and_its_budget_not_the_turn() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "twice").await;
    let mut host = Host::new();
    host.fault = Fault::LoseSecond;
    run.drive(&host).await;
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
        *run.lookup.0.lock().unwrap(),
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
    assert_eq!(*run.lookup.0.lock().unwrap(), ["forever", "found forever"]);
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
    let chunks: Vec<_> = host
        .provider()
        .generate(context, token, input)
        .try_collect()
        .await?;
    let [ModelResponseChunk::ResponseEnd(response)]: [_; 1] = chunks.try_into().unwrap() else {
        panic!()
    };
    Ok(response)
}

#[tokio::test]
async fn incompatible_continuations_and_divergent_replay_fail_closed() {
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
    let wrong = ModelInput::ToolResult(ToolResult {
        call_id: "unrelated".into(),
        output: result("once"),
    });
    for input in [wrong, user("new turn")] {
        let error = generate(&host, &context, Some(&continuation), &[input])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
    }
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
    let error = generate(&host, &context, None, &history).await.unwrap_err();
    assert_eq!(error.to_string(), "replay diverged");
    assert_eq!(error.recovery(), Recovery::Never);

    let ModelInput::Assistant(provider, _) = &mut history[1] else {
        unreachable!()
    };
    provider.provider_id = "foreign".into();
    let error = generate(&host, &context, None, &history).await.unwrap_err();
    assert_eq!(error.to_string(), "unsupported replay prefix");
}

#[tokio::test]
async fn adapter_rejects_unoffered_calls_and_failed_exchanges() {
    let mut host = Host::new();
    let forged = json!({
        "type": "call", "name": "hidden", "id": "forged", "arguments": {},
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
async fn bounded_protocol_and_synchronous_allowlist() {
    let host = Host::new();
    let mut context = context();
    for (prompt, reason) in [
        ("forbidden", "tool not offered"),
        ("preface", "text before a tool call is unsupported"),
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
    context.tools[0].is_async = true;
    let response = generate(&host, &context, None, &[user("once")])
        .await
        .unwrap();
    assert_eq!(response.output, [ModelOutput::Text("no tools".into())]);
}
