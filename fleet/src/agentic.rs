//! Scratch: a deterministic model adapter and one long-lived driving tool.

mod fixture;

use self::fixture::{Mode, Probe, Run, history, message, setup, test, text};
use crate::{PluginToolAccess, PluginToolCalls};
use core::{assert_matches, pin::pin};
use fleet_core::{
    ClientStore as _, EventCursor, EventPayload, JsonObject, MessageMode, MessageOrigin,
    ModelInput, ModelOutput, RuntimeStore as _, ToolCall, ToolCallId, ToolContext, ToolEvent,
    ToolKey, ToolOutput, TurnEnd,
};
use fleet_kit::{
    Agents as _, CallState, EventDirection, EventQuery, RoleStore as _, TaskWait, ToolAccess,
    ToolCalls as _,
};
use fleet_store::{Store, StoreError};
use futures_util::future::{self, Either};
use serde::{Deserialize, Serialize};
use std::sync::Weak;

// === Deterministic model adapter ===

fn wait(driver: &ToolCallId, position: usize) -> ModelOutput {
    ModelOutput::ToolCall(ToolCall {
        id: format!("wait-{position}").into(),
        tool: ToolKey::Tool("wait".into()),
        is_async: false,
        input: JsonObject::from_iter([("driver".into(), driver.to_string().into())]),
    })
}

fn route(input: &[ModelInput], position: usize, mode: Mode) -> Vec<ModelOutput> {
    for item in input.iter().rev() {
        let ModelInput::Assistant(source, output) = item else {
            continue;
        };
        if source.provider_id != "native" || matches!(output.first(), Some(ModelOutput::Text(_))) {
            break;
        }
        if let Some(ModelOutput::ToolCall(driver)) = output.first()
            && driver.tool == ToolKey::Tool("drive".into())
        {
            let result = input.iter().find_map(|item| match item {
                ModelInput::ToolResult(result) if result.call_id == driver.id => Some(result),
                _ => None,
            });
            let Some(result) = result else {
                assert!(driver.is_async);
                return vec![wait(&driver.id, position)];
            };
            if result.output.structured_content.is_none() {
                return vec![ModelOutput::Text(text(&result.output.content))];
            }
            break;
        }
    }

    let mut args = JsonObject::new();
    let mut prompts = Vec::new();
    for item in input.iter().rev() {
        match item {
            ModelInput::User(MessageOrigin::Client, content) => {
                prompts.push(text(content));
            }
            ModelInput::Assistant(_, output) => {
                if let [ModelOutput::Text(answer)] = output.as_slice() {
                    args.insert("previous".into(), answer.clone().into());
                }
                break;
            }
            ModelInput::ToolResult(result) => {
                if let Some(handoff) = &result.output.structured_content {
                    args.insert("sku".into(), handoff.clone());
                }
                break;
            }
            _ => break,
        }
    }
    prompts.reverse();
    args.insert("prompts".into(), prompts.into());
    let id = ToolCallId::from(format!("drive-{position}"));
    let mut output = vec![ModelOutput::ToolCall(ToolCall {
        id: id.clone(),
        tool: ToolKey::Tool("drive".into()),
        is_async: mode == Mode::Live,
        input: args,
    })];
    if mode == Mode::Live {
        output.push(wait(&id, position));
    }
    output
}

// === Mock native loop ===

#[derive(Serialize, Deserialize)]
struct Session {
    sku: Option<String>,
    steering: Vec<String>,
    through: Option<u128>,
}

impl Probe {
    fn tasks(&self, context: &ToolContext) -> PluginToolCalls<Self> {
        PluginToolCalls::new(
            self.store.clone(),
            context.agent_id,
            self.store
                .tool_call_access(context.agent_id, context.call_id.clone()),
            Weak::<Self>::new(),
        )
    }

    async fn wait(
        &self,
        context: &ToolContext,
        input: &JsonObject,
    ) -> Result<ToolEvent, crate::plugin_tool_calls::PluginToolCallsError<core::convert::Infallible>>
    {
        let calls = self.tasks(context);
        let driver = ToolCallId::from(input["driver"].as_str().unwrap());
        loop {
            let state = calls.state(None, &[]).await?;
            if state.messages.steering > 0
                || !state
                    .pending_tool_calls
                    .iter()
                    .any(|call| call.id == driver)
            {
                return Ok(ToolEvent::Output(fixture::output("waited")));
            }
            calls
                .wait(state.revision, TaskWait::All(vec![driver.clone()]))
                .await?;
        }
    }

    async fn drive(&self, context: &ToolContext, input: &JsonObject) -> ToolEvent {
        let agent = context.agent_id;
        let id = context.call_id.clone();
        let access = PluginToolAccess::new(self.store.clone(), agent, id, self.calls.clone());
        let calls = self.tasks(context);
        let mut prompts: Vec<String> = serde_json::from_value(input["prompts"].clone()).unwrap();
        if prompts == ["repeat"] {
            return ToolEvent::Output(fixture::output(input["previous"].as_str().unwrap()));
        }
        let mut session: Session = if let Some(bytes) = access.get().await.unwrap() {
            assert!(self.mode != Mode::Suspend, "suspension ended early");
            serde_json::from_slice(&bytes).unwrap()
        } else {
            let through = match self.mode {
                Mode::Live => Some(self.creation(context).await.into()),
                Mode::Suspend | Mode::Yield => None,
            };
            let session = Session {
                sku: input.get("sku").map(|sku| sku.as_str().unwrap().into()),
                steering: Vec::new(),
                through,
            };
            CallState::checkpoint(&access, &serde_json::to_vec(&session).unwrap())
                .await
                .unwrap();
            session
        };
        if session.sku.is_none() {
            let args = JsonObject::from_iter([("part".into(), prompts[0].clone().into())]);
            let tool = ToolKey::Tool("lookup".into());
            let lookup = access.call("resolve", &tool, &args);
            let output = self
                .listen(context, &access, &calls, &mut session, lookup)
                .await
                .unwrap();
            session.sku = Some(text(&output.content));
            ToolAccess::checkpoint(
                &access,
                &serde_json::to_vec(&session).unwrap(),
                &["resolve".into()],
            )
            .await
            .unwrap();
        }
        let sku = session.sku.clone().unwrap();

        match self.mode {
            Mode::Suspend => return ToolEvent::Suspended(u64::MAX.into()),
            Mode::Yield if !input.contains_key("sku") => {
                let mut after = None;
                loop {
                    let state = calls.state(after, &[]).await.unwrap();
                    if state.messages.steering > 0 {
                        return ToolEvent::Output(ToolOutput {
                            structured_content: Some(sku.into()),
                            ..fixture::output("resolved part")
                        });
                    }
                    if after.is_none() {
                        self.pause("waiting").await;
                    }
                    after = Some(state.revision);
                }
            }
            Mode::Yield | Mode::Live => {}
        }

        let args = JsonObject::from_iter([("sku".into(), sku.into())]);
        let tool = ToolKey::Tool("stock".into());
        let stock = access.call("inventory", &tool, &args);
        let output = self
            .listen(context, &access, &calls, &mut session, stock)
            .await
            .unwrap();
        if self.mode == Mode::Live {
            self.pause("receipted").await;
        }
        prompts.extend(session.steering);
        let mut answer = text(&output.content);
        for prompt in prompts {
            match prompt.as_str() {
                "gasket" => {}
                "east" => answer = answer.split(',').next().unwrap().into(),
                "brief" => answer = answer.strip_prefix("east ").unwrap().into(),
                _ => unreachable!(),
            }
        }
        ToolEvent::Output(fixture::output(&answer))
    }

    async fn listen<T>(
        &self,
        context: &ToolContext,
        access: &PluginToolAccess<Self>,
        calls: &PluginToolCalls<Self>,
        session: &mut Session,
        work: impl Future<Output = T> + Send,
    ) -> T {
        if self.mode != Mode::Live {
            return work.await;
        }
        let mut work = pin!(work);
        let mut state = calls.state(None, &[]).await.unwrap();
        loop {
            if state.messages.steering > u64::try_from(session.steering.len()).unwrap() {
                let applied = self.steer(context, access, session).await;
                state = calls
                    .state((!applied).then_some(state.revision), &[])
                    .await
                    .unwrap();
                continue;
            }
            let changed = calls.state(Some(state.revision), &[]);
            match future::select(work.as_mut(), pin!(changed)).await {
                Either::Left((output, _)) => return output,
                Either::Right((next, _)) => state = next.unwrap(),
            }
        }
    }

    async fn creation(&self, context: &ToolContext) -> EventCursor {
        let agents = self
            .store
            .agent_access(context.agent_id)
            .for_call(context.call_id.clone());
        let query = EventQuery {
            direction: EventDirection::Backward,
            ..EventQuery::default()
        };
        for event in agents.events(context.agent_id, query).await.unwrap() {
            if let EventPayload::ModelResponse(response) = event.payload
                && response.output.iter().any(|item| matches!(item, ModelOutput::ToolCall(call) if call.id == context.call_id)) {
                return event.cursor;
            }
        }
        panic!("missing driver in fixture history")
    }

    async fn steer(
        &self,
        context: &ToolContext,
        access: &PluginToolAccess<Self>,
        session: &mut Session,
    ) -> bool {
        let agents = self
            .store
            .agent_access(context.agent_id)
            .for_call(context.call_id.clone());
        let query = EventQuery {
            from: session.through.map(EventCursor::from),
            ..EventQuery::default()
        };
        let mut batch = Vec::new();
        for event in agents.events(context.agent_id, query).await.unwrap() {
            match event.payload {
                EventPayload::Input(_, MessageOrigin::Client, blocks) => batch.push(text(&blocks)),
                EventPayload::ModelResponse(response) if !batch.is_empty() => {
                    let [ModelOutput::ToolCall(wait)] = response.output.as_slice() else {
                        unreachable!()
                    };
                    assert_eq!(wait.input["driver"], context.call_id.as_ref());
                    self.pause("committed").await;
                    session.steering.extend(batch);
                    session.through = Some(event.cursor.into());
                    CallState::checkpoint(access, &serde_json::to_vec(session).unwrap())
                        .await
                        .unwrap();
                    self.pause("applied").await;
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

// === Scheduler probes ===

#[test]
fn suspension_does_not_admit_steering() {
    test(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let mut run = Run::start(&store, Mode::Suspend);
        run.step("lookup").await;
        run.finish().await;
        store
            .send_message("steer", 1.into(), &message(2, MessageMode::Steer, "east"))
            .await
            .unwrap();
        Run::start(&store, Mode::Suspend).finish().await;

        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        assert!(state.suspended_tool_calls.contains(&"drive-1".into()));
        assert!(state.has_pending_messages);
        assert_eq!(history(&store).await, ["gasket", "drive-1"]);
    });
}

#[test]
fn yielding_on_steering_moves_to_a_new_call_in_the_same_turn() {
    test(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let mut run = Run::start(&store, Mode::Yield);
        run.step("lookup").await;
        let waiting = run.hold("waiting").await;
        store
            .send_message("steer", 1.into(), &message(2, MessageMode::Steer, "east"))
            .await
            .unwrap();
        waiting.send(()).unwrap();
        run.step("stock").await;
        run.finish().await;

        assert_eq!(
            history(&store).await,
            [
                "gasket",
                "drive-1",
                "resolved part",
                "east",
                "drive-4",
                "east 17",
                "east 17",
                "completed"
            ]
        );
    });
}

#[test]
fn live_steering_changes_the_answer_before_the_queue_runs() {
    test(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let mut run = Run::start(&store, Mode::Live);
        let lookup = run.hold("lookup").await;
        store
            .send_message("later", 1.into(), &message(2, MessageMode::Queue, "gasket"))
            .await
            .unwrap();
        store
            .send_message("east", 1.into(), &message(3, MessageMode::Steer, "east"))
            .await
            .unwrap();
        run.step("committed").await;
        run.step("applied").await;
        assert_eq!(
            history(&store).await,
            ["gasket", "drive-1+wait-1", "waited", "east", "wait-4"]
        );
        let bytes = store
            .tool_checkpoint(1.into(), &"drive-1".into())
            .await
            .unwrap()
            .unwrap();
        let session: Session = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(session.steering, ["east"]);
        lookup.send(()).unwrap();
        run.step("stock").await;
        run.step("receipted").await;
        run.step("lookup").await;
        run.step("stock").await;
        run.step("receipted").await;
        run.finish().await;

        let all = "east 17, west 9";
        assert_eq!(
            history(&store).await,
            [
                "gasket",
                "drive-1+wait-1",
                "waited",
                "east",
                "wait-4",
                "east 17",
                "waited",
                "east 17",
                "completed",
                "gasket",
                "drive-9+wait-9",
                all,
                "waited",
                all,
                "completed"
            ]
        );
    });
}

#[test]
fn a_foreground_interrupt_leaves_the_driver_running() {
    test(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let mut run = Run::start(&store, Mode::Live);
        run.step("lookup").await;
        let stock = run.hold("stock").await;
        store
            .interrupt_agent("stop", 1.into(), false, None)
            .await
            .unwrap();
        let end = fleet_kit::Queries::wait_for_turn_end(&store, 1.into(), 1.into())
            .await
            .unwrap();
        assert_eq!(end.payload, TurnEnd::Interrupted);
        stock.send(()).unwrap();
        let _still_running = run.hold("receipted").await;
        run.crash().await;
    });
}

#[test]
fn steer_while_blocked_restart_and_switch_models() {
    test(async {
        let database = fixture::Database::new();
        let path = &database.0;
        {
            let store = Store::open(path).unwrap();
            setup(&store).await;
            let mut run = Run::start(&store, Mode::Live);
            run.step("lookup").await;
            let _blocked = run.hold("stock").await;
            store
                .send_message("east", 1.into(), &message(3, MessageMode::Steer, "east"))
                .await
                .unwrap();
            run.step("committed").await;
            run.step("applied").await;
            assert_eq!(
                history(&store).await,
                ["gasket", "drive-1+wait-1", "waited", "east", "wait-4"]
            );
            store
                .send_message("brief", 1.into(), &message(4, MessageMode::Steer, "brief"))
                .await
                .unwrap();
            let _before_checkpoint = run.hold("committed").await;
            run.crash().await;
        }
        {
            let store = Store::open(path).unwrap();
            let mut run = Run::start(&store, Mode::Live);
            run.step("committed").await;
            run.step("applied").await;
            run.step("stock retry").await;
            let _before_output = run.hold("receipted").await;
            assert_eq!(
                history(&store).await,
                [
                    "gasket",
                    "drive-1+wait-1",
                    "waited",
                    "east",
                    "wait-4",
                    "waited",
                    "brief",
                    "wait-7"
                ]
            );
            run.crash().await;
        }
        {
            let store = Store::open(path).unwrap();
            let mut run = Run::start(&store, Mode::Live);
            run.step("receipted").await;
            run.finish().await;
            let answer = "17";
            let completed = [
                "gasket",
                "drive-1+wait-1",
                "waited",
                "east",
                "wait-4",
                "waited",
                "brief",
                "wait-7",
                answer,
                "waited",
                answer,
                "completed",
            ];
            assert_eq!(history(&store).await, completed);
            assert_matches!(
                store
                    .tool_checkpoint(1.into(), &"drive-1".into())
                    .await
                    .unwrap_err(),
                StoreError::ScopeClosed
            );

            switch_models(&store).await;
            let follow_up = [
                "repeat",
                "plain saw 17",
                "completed",
                "repeat",
                "drive-14+wait-14",
                "plain saw 17",
                "waited",
                "plain saw 17",
                "completed",
            ];
            assert_eq!(
                history(&store).await,
                [completed.as_slice(), &follow_up].concat()
            );
        }
    });
}

async fn switch_models(store: &Store) {
    let stored = store.role(&"assistant".into()).await.unwrap().unwrap();
    let mut plain = stored.role.clone();
    plain.model.name = "plain".into();
    plain.tools.clear();
    for (id, role) in [(5, &plain), (6, &stored.role)] {
        let current = store.role(&role.name).await.unwrap().unwrap();
        store
            .put_role(&format!("switch-{id}"), role, Some(current.version))
            .await
            .unwrap();
        store
            .send_message(
                &format!("repeat-{id}"),
                1.into(),
                &message(id, MessageMode::Queue, "repeat"),
            )
            .await
            .unwrap();
        let mut run = Run::start(store, Mode::Live);
        if id == 5 {
            run.step("reject continuation").await;
        }
        run.finish().await;
    }
}
