use super::*;
use crate::bindings::{RUN, Run};
use fleet_core::{
    Agent, ClientStore, Configured, ContentBlock, Message, MessageMode, ModelOutput,
    ModelProvenance, ModelResponse, ModelUsage, RuntimeStore, ToolCall, ToolKey, ToolOutput,
    ToolResult,
};
use fleet_kit::{QueryUpdate, ToolCallRecord, TurnStatus};
use tokio::time::{Duration, timeout};

const BLOCK: &str = "const id=await agent.send('update'); return await agent.consumed(id)";
fn msg(id: u128, mode: MessageMode) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text("hello".into())],
    }
}
fn output() -> ToolOutput {
    ToolOutput {
        content: vec![],
        structured_content: None,
        is_error: false,
    }
}
async fn setup() -> Host {
    let store = Store::memory().unwrap();
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: "helper".into(),
            config: Default::default(),
        },
        extensions: Default::default(),
    };
    store
        .create_agent("create", &agent, Some(&msg(1, MessageMode::Queue)))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let response = ModelResponse {
        output: ["wait", "a", "b"]
            .into_iter()
            .map(|id| {
                ModelOutput::ToolCall(ToolCall {
                    id: id.into(),
                    tool: ToolKey::Tool(if id == "wait" { "wait" } else { "execute" }.into()),
                    is_async: false,
                    input: Default::default(),
                })
            })
            .collect(),
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: None,
    };
    store
        .append_model_response(agent.id, 0.into(), false, &response)
        .await
        .unwrap();
    for id in ["a", "b"] {
        store
            .tool_call_access(agent.id, id.into())
            .bind(id)
            .await
            .unwrap();
    }
    Host {
        store,
        agent: agent.id,
        call: "wait".into(),
        live: Arc::default(),
    }
}
impl Host {
    fn run(&self, id: &str, can_detach: bool) -> Run {
        Run {
            host: Self {
                call: id.into(),
                ..self.clone()
            },
            can_detach,
            checkpoint: Arc::default(),
        }
    }
    fn ui(&self, id: &str) -> Activity {
        self.live.activity(&id.into())
    }
    async fn finish(&self, id: &str) {
        self.store
            .append_tool_result(
                self.agent,
                &ToolResult {
                    call_id: id.into(),
                    output: output(),
                },
            )
            .await
            .unwrap()
    }
    async fn open(&self, n: usize) {
        assert!(
            matches!(self.store.activity(self.agent,None).await.unwrap().value,QueryUpdate::Changed(a) if a.turn==TurnStatus::Active)
        );
        assert_eq!(
            self.store
                .messages(self.agent, None)
                .await
                .unwrap()
                .value
                .len(),
            n
        );
    }
}
impl Run {
    async fn execute(&self, code: &str, delay: u32) -> String {
        RUN.scope(self.clone(), async {
            let mut replay = replay::Replay::load().await.unwrap();
            let deadline = if self.can_detach { replay.detach_at(delay).await.ok().unwrap() } else { 0 };
            let run = script::run(code, self.host.agent, replay);
            tokio::pin!(run);
            let out = tokio::select! { biased;
                ()=replay::wait(deadline),if self.can_detach=>{
                    self.host.store.detach_tool_call(self.host.agent,&self.host.call,&output()).await.unwrap();
                    run.await
                },
                out=&mut run=>out,
            }
            .unwrap();
            let ContentBlock::Text(text) = &out.content[0] else { panic!() };
            assert!(!out.is_error, "{text}");
            text.clone()
        })
        .await
    }
}
async fn bounded(f: impl Future<Output = ()>) {
    timeout(Duration::from_secs(3), f).await.unwrap()
}
async fn pending<T: std::fmt::Debug>(f: impl Future<Output = T>) {
    timeout(Duration::from_millis(25), f).await.unwrap_err();
}

#[tokio::test]
async fn breaks_only_wait_in_both_orders() {
    bounded(async {
        for task_first in [true, false] {
            let h = setup().await;
            let a = h.run("a", true);
            let names = ["a".into(), "b".into()];
            let mut wait = Box::pin(h.wait(&names, Until::All));
            let mut task = Box::pin(a.execute(BLOCK, 0));
            if task_first {
                pending(&mut task).await;
            } else {
                pending(&mut wait).await;
                assert_eq!(h.ui("wait"), Activity::WaitingForTasks);
            }
            tokio::select! {
                end=&mut wait=>assert_eq!(end.unwrap(),End::NeedsTurn(vec!["a".into()])),
                s=&mut task=>panic!("{s}"),
            }
            assert_eq!(h.ui("a"), Activity::WaitingForInput);
            h.finish("wait").await;
            h.open(1).await;
            let latest = h
                .store
                .agent_state(h.agent)
                .await
                .unwrap()
                .unwrap()
                .latest_event;
            assert!(
                !h.store
                    .consume_messages(h.agent, latest, false)
                    .await
                    .unwrap()
            );
            drop(task);
            assert_eq!(h.ui("a"), Activity::Working);
        }
    })
    .await
}

#[tokio::test]
async fn any_requires_every_alternative_and_prefers_real_progress() {
    bounded(async {
        for both in [true, false] {
            let h = setup().await;
            let a = h.run("a", true);
            let b = h.run("b", true);
            let names = ["a".into(), "b".into()];
            let mut task = Box::pin(a.execute(BLOCK, 0));
            pending(&mut task).await;
            let mut wait = Box::pin(h.wait(&names, Until::Any));
            pending(&mut wait).await;
            if both {
                tokio::select! {end=&mut wait=>assert_eq!(end.unwrap(),End::NeedsTurn(names.to_vec())),s=b.execute(BLOCK,0)=>panic!("{s}")}
            } else {
                h.finish("b").await;
                assert_eq!(wait.await.unwrap(), End::Finished);
            }
        }
    })
    .await
}

#[tokio::test]
async fn queue_is_not_steering() {
    bounded(async {
        let h = setup().await;
        let names = ["a".into()];
        let mut wait = Box::pin(h.wait(&names, Until::All));
        h.store
            .send_message("queue", h.agent, &msg(2, MessageMode::Queue))
            .await
            .unwrap();
        pending(&mut wait).await;
        h.store
            .send_message("steer", h.agent, &msg(3, MessageMode::Steer))
            .await
            .unwrap();
        assert_eq!(wait.await.unwrap(), End::Steering);
    })
    .await
}

#[tokio::test]
async fn live_change_alone_wakes_wait_and_drops_cleanly() {
    bounded(async {
        let h = setup().await;
        let a = h.run("a", true);
        let id = a
            .host
            .access()
            .send("own", h.agent, &[ContentBlock::Text("queued".into())])
            .await
            .unwrap();
        let before = h.store.messages(h.agent, None).await.unwrap();
        let names = ["a".into()];
        let mut wait = Box::pin(h.wait(&names, Until::All));
        pending(&mut wait).await;
        assert!(matches!(
            h.consumed(id, false).await,
            Err(StoreError::MessageDenied)
        ));
        tokio::select! {
            end = &mut wait => assert_eq!(end.unwrap(), End::NeedsTurn(names.to_vec())),
            result = a.host.consumed(id,true) => panic!("{result:?}"),
        }
        assert_eq!(before, h.store.messages(h.agent, None).await.unwrap());
        assert!(h.live.entries.borrow().is_empty());
        h.finish("a").await;
        h.store
            .send_message("steer", h.agent, &msg(3, MessageMode::Steer))
            .await
            .unwrap();
        assert_eq!(h.wait(&names, Until::All).await.unwrap(), End::Finished);
    })
    .await
}

#[tokio::test]
async fn foreground_catch_and_concurrent_withdraw() {
    bounded(async {
        let h = setup().await;
        let a = h.run("a", false);
        let text = a.execute("const id=await agent.send('a');return await agent.consumed(id).catch(e=>e.message)", 0).await;
        assert!(text.contains("Foreground"));
        h.open(1).await;
        let b = h.run("b", false);
        assert_eq!(b.execute("const id=await agent.send('b'); return await Promise.all([agent.consumed(id),agent.withdraw(id)])", 0).await, "[false,true]");
        h.open(1).await;
    })
    .await
}

#[tokio::test]
async fn speculative_consumption_is_not_a_dependency() {
    bounded(async {
        let h = setup().await;
        let a = h.run("a", true);
        let mut run = Box::pin(a.execute("const id=await agent.send('later');const first=sleep(100);agent.consumed(id);await first;return 'ok'", 0));
        pending(&mut run).await;
        h.open(1).await;
        assert_eq!(h.ui("a"), Activity::Working);
        let names = ["a".into()];
        pending(h.wait(&names, Until::All)).await;
        assert_eq!(run.await, "ok");
    })
    .await
}

#[tokio::test]
async fn timed_detach_drop_and_replay_rebuild_live_state() {
    bounded(async {
        let h = setup().await;
        let mut a = h.run("a", true);
        let mut run = Box::pin(a.execute(BLOCK, 60));
        pending(&mut run).await;
        assert_eq!(h.ui("a"), Activity::WaitingForInput);
        pending(&mut run).await;
        pending(&mut run).await;
        assert!(
            h.store
                .tool_calls(h.agent, None)
                .await
                .unwrap()
                .value
                .iter()
                .any(|t| matches!(t,ToolCallRecord::Pending{id,is_async:true,..} if id.as_ref()=="a"))
        );
        drop(run);
        assert!(h.live.entries.borrow().is_empty());
        let restarted = Host { live: Arc::default(), ..h };
        a.host.live = restarted.live.clone();
        let names = ["a".into()];
        let mut wait = Box::pin(restarted.wait(&names, Until::All));
        pending(&mut wait).await;
        tokio::select! {end=&mut wait=>assert_eq!(end.unwrap(),End::NeedsTurn(names.to_vec())),s=a.execute(BLOCK,60)=>panic!("{s}")}
        restarted.open(1).await;
    })
    .await
}
