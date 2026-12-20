use super::*;
use fleet_core::{RuntimeStore as _, ToolCallId};

fn suspended() -> ToolEvent {
    ToolEvent::Suspended(1.into())
}

fn only_pending(snapshot: &AgentSnapshot) -> ToolCallId {
    assert_eq!(snapshot.unresolved_tool_calls.len(), 1);
    snapshot
        .unresolved_tool_calls
        .keys()
        .next()
        .unwrap()
        .clone()
}

fn ends(snapshot: &AgentSnapshot) -> Vec<TurnEnd> {
    snapshot
        .events
        .iter()
        .filter_map(|event| match &event.payload {
            EventPayload::TurnEnd(end) => Some(*end),
            _ => None,
        })
        .collect()
}

impl Run<'_> {
    async fn send(&self, id: u128, mode: MessageMode, prompt: &str) {
        let msg = Message {
            mode,
            ..message(id, prompt)
        };
        self.sim
            .store
            .send_message(prompt, self.agent.id, &msg)
            .await
            .unwrap();
    }

    async fn during_exchange(
        &self,
        host: &Host,
        action: impl Future<Output = ()>,
    ) -> AgentSnapshot {
        let inject = async {
            host.paused.notified().await;
            action.await;
        };
        let (snapshot, ()) = timeout(Duration::from_secs(25), async {
            tokio::join!(self.drive(host), inject)
        })
        .await
        .unwrap();
        snapshot
    }

    async fn wake(&self, host: &Host) -> AgentSnapshot {
        self.sim.store.wake_tool_calls(1.into());
        self.drive(host).await
    }
}

#[tokio::test]
async fn async_only_parks_with_an_unanswered_callback_then_resumes_on_result() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "async").await;
    let host = Host::new();
    run.lookup.script("async", vec![suspended()]);
    let parked = run.drive(&host).await;
    let id = only_pending(&parked);
    assert!(parked.unresolved_tool_calls[&id].is_async);
    assert_eq!(parked.events.len(), 3);
    assert_eq!(ends(&parked), [TurnEnd::Completed]);
    assert_eq!(parked.parked_at, Some(parked.events[2].cursor));
    assert!(host.callbacks().is_empty());
    assert_eq!(host.requests.lock().unwrap().len(), 1);

    let done = run.wake(&host).await;
    assert_eq!(final_text(&done), "result: found async");
    assert_eq!(&done.events[..3], parked.events);
    assert_matches!(done.events[3].payload, EventPayload::ToolResult(_));
    assert_eq!(ends(&done), [TurnEnd::Completed, TurnEnd::Completed]);
    assert_eq!(host.callbacks()[0]["_meta"]["call"], id.as_ref());
}

#[tokio::test]
async fn queue_overtakes_async_work_and_its_late_result_imports_both_turns() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "async").await;
    let host = Host::new();
    run.lookup.script("async", vec![suspended()]);
    run.send(2, MessageMode::Queue, "queue").await;
    let queued = run.drive(&host).await;
    let id = only_pending(&queued);
    assert_eq!(final_text(&queued), "saw queue");
    assert_eq!(ends(&queued), [TurnEnd::Completed, TurnEnd::Completed]);
    assert_eq!(host.history()[1]["assistant"][0]["async"], true);
    assert!(host.callbacks().is_empty());

    let late = run.wake(&host).await;
    assert_eq!(final_text(&late), "imported: instructions");
    assert_eq!(ends(&late).len(), 3);
    let history = host.history();
    assert_eq!(history[1]["assistant"][0]["call"], id.as_ref());
    assert_eq!(history[3]["assistant"][0]["text"], "saw queue");
    assert_eq!(history[4]["reply"], id.as_ref());
    assert_eq!(history[4]["result"]["content"][0]["text"], "found async");
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn mixed_acknowledges_only_missing_async_and_never_answers_it_twice() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "mixed").await;
    let host = Host::new();
    run.lookup.script("mixed/0", vec![suspended()]);
    let first = run.drive(&host).await;
    let id = only_pending(&first);
    assert_eq!(
        final_text(&first),
        format!("pending: Pending: {} | result: found mixed/1", id.as_ref())
    );
    assert_eq!(ends(&first), [TurnEnd::Completed]);
    let callbacks = host.callbacks();
    assert_eq!(callbacks.len(), 2);
    assert_eq!(
        callbacks[1]["_meta"],
        json!({"state": "pending", "call": id.as_ref()})
    );
    assert_eq!(first.events.len(), 5);
    let done = run.wake(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    assert_eq!(host.callbacks(), callbacks);
    let history = host.history();
    assert_eq!(history[1]["assistant"].as_array().unwrap().len(), 2);
    assert_eq!(history[4]["reply"], id.as_ref());
    assert_eq!(history[4]["result"]["content"][0]["text"], "found mixed/0");
}

#[tokio::test]
async fn parallel_results_map_by_id_even_when_second_finishes_first() {
    for prompt in ["parallel", "mixed"] {
        let scheduler = Scheduler::new(0);
        let run = Run::new(&scheduler, prompt).await;
        let host = Host::new();
        let slow = if prompt == "parallel" { 0 } else { 1 };
        run.lookup
            .script(&format!("{prompt}/{slow}"), vec![suspended()]);
        let waiting = run.drive(&host).await;
        assert!(ends(&waiting).is_empty());
        assert_matches!(waiting.events[2].payload, EventPayload::ToolResult(_));
        assert!(host.callbacks().is_empty());
        let done = run.wake(&host).await;
        assert_eq!(
            final_text(&done),
            format!("result: found {prompt}/0 | result: found {prompt}/1")
        );
        assert_eq!(ends(&done), [TurnEnd::Completed]);
    }
}

#[tokio::test]
async fn detach_allows_same_turn_resume_but_final_output_is_history() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "detach").await;
    let host = Host::new();
    run.lookup.script(
        "detach",
        vec![ToolEvent::Detached(result("ticket")), suspended()],
    );
    let first = run.drive(&host).await;
    let id = only_pending(&first);
    assert!(first.unresolved_tool_calls[&id].is_detached);
    assert_matches!(first.events[2].payload, EventPayload::ToolCallDetached(..));
    assert_eq!(final_text(&first), "found ticket: fleet");
    let callbacks = host.callbacks();
    assert_eq!(callbacks[0]["_meta"]["state"], "detached");
    let done = run.wake(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    let history = host.history();
    assert_eq!(history[2]["detached"], true);
    assert_eq!(history[4]["detached"], false);
    assert_eq!(history[2]["reply"], history[4]["reply"]);
    assert_eq!(host.callbacks(), callbacks);
}

#[tokio::test]
async fn detach_and_output_before_generate_cannot_share_one_callback() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "detach").await;
    let host = Host::new();
    run.lookup.script(
        "detach",
        vec![
            ToolEvent::Detached(result("ticket")),
            ToolEvent::Output(result("done")),
        ],
    );
    let done = run.drive(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    let history = host.history();
    assert_eq!(history[2]["detached"], true);
    assert_eq!(history[3]["result"]["content"][0]["text"], "found done");
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn older_detach_forces_import_instead_of_answering_a_newer_callback() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "detach-next").await;
    let host = Host::new();
    run.lookup.script(
        "detach-next",
        vec![ToolEvent::Detached(result("ticket")), suspended()],
    );
    run.lookup
        .script("found ticket", vec![ToolEvent::Suspended(2.into())]);
    let waiting = run.drive(&host).await;
    assert_eq!(waiting.unresolved_tool_calls.len(), 2);
    let late = run.wake(&host).await;
    assert_eq!(late.unresolved_tool_calls.len(), 1);
    assert_eq!(host.callbacks().len(), 1);
    run.sim.store.wake_tool_calls(2.into());
    let done = run.drive(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    assert_eq!(host.callbacks().len(), 1);
    assert_eq!(host.requests.lock().unwrap().len(), 3);
    let history = host.history();
    assert_eq!(history[2]["reply"], history[4]["reply"]);
    assert_eq!(history[3]["assistant"][0]["call"], history[5]["reply"]);
}

#[tokio::test]
async fn first_of_two_async_results_imports_without_unblocking_either_rpc() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "async-pair").await;
    let host = Host::new();
    run.lookup.script("async-pair/0", vec![suspended()]);
    let first = run.drive(&host).await;
    let pending = only_pending(&first);
    assert_eq!(final_text(&first), format!("pending: {}", pending.as_ref()));
    assert_eq!(ends(&first), [TurnEnd::Completed, TurnEnd::Completed]);
    assert_ne!(host.history()[2]["reply"], pending.as_ref());
    let done = run.wake(&host).await;
    assert_eq!(ends(&done).len(), 3);
    assert_eq!(host.history()[4]["reply"], pending.as_ref());
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn same_wake_is_not_the_same_as_having_both_results_committed() {
    for precommit in [false, true] {
        let scheduler = Scheduler::new(0);
        let run = Run::new(&scheduler, "async-pair").await;
        let host = Host::new();
        run.lookup.script("async-pair/0", vec![suspended()]);
        run.lookup.script("async-pair/1", vec![suspended()]);
        let parked = run.drive(&host).await;
        assert_eq!(parked.unresolved_tool_calls.len(), 2);
        assert!(host.callbacks().is_empty());
        if precommit {
            let EventPayload::ModelResponse(response) = &parked.events[1].payload else {
                panic!()
            };
            let store = run.sim.store.partition(run.partition);
            for block in response.output.iter().rev() {
                let ModelOutput::ToolCall(call) = block else {
                    panic!()
                };
                let output = ToolResult {
                    call_id: call.id.clone(),
                    output: result(call.input["query"].as_str().unwrap()),
                };
                store
                    .append_tool_result(run.agent.id, &output)
                    .await
                    .unwrap();
            }
        }
        let done = run.wake(&host).await;
        if precommit {
            assert_eq!(ends(&done).len(), 2);
            assert_eq!(
                final_text(&done),
                "result: found async-pair/0 | result: found async-pair/1"
            );
            assert_eq!(host.callbacks().len(), 2);
        } else {
            assert_eq!(ends(&done).len(), 3);
            assert_eq!(final_text(&done), "imported: instructions");
            let history = host.history();
            assert_eq!(
                history[3]["assistant"][0]["text"],
                format!("pending: {}", history[4]["reply"].as_str().unwrap())
            );
            assert!(host.callbacks().is_empty());
        }
    }
}

#[tokio::test]
async fn steer_joins_the_open_turn_after_sync_then_queue_runs_while_async_is_pending() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "mixed").await;
    let host = Host::new();
    run.lookup
        .script("mixed/0", vec![ToolEvent::Suspended(2.into())]);
    run.lookup.script("mixed/1", vec![suspended()]);
    run.drive(&host).await;
    run.send(2, MessageMode::Queue, "queue").await;
    run.send(3, MessageMode::Steer, "steer").await;
    let waiting = run.drive(&host).await;
    assert_eq!(waiting.pending_messages.len(), 2);
    assert!(ends(&waiting).is_empty());
    let done = run.wake(&host).await;
    assert_eq!(final_text(&done), "saw queue");
    assert_eq!(ends(&done).len(), 2);
    assert_eq!(done.unresolved_tool_calls.len(), 1);
    let history = host.history();
    assert_eq!(history[2]["result"]["content"][0]["text"], "found mixed/1");
    assert_eq!(history[3]["user"][0]["text"], "steer");
    assert_eq!(history[4]["assistant"][0]["text"], "saw steer");
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn tool_origin_queue_is_consumed_with_its_result_and_invalidates_resume() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "async").await;
    let host = Host::new();
    run.lookup.script("async", vec![suspended()]);
    let id = only_pending(&run.drive(&host).await);
    let notice = Message {
        origin: MessageOrigin::ToolCall(id.clone()),
        ..message(2, "notice")
    };
    run.sim
        .store
        .send_message("notice", run.agent.id, &notice)
        .await
        .unwrap();
    let output = ToolResult {
        call_id: id.clone(),
        output: result("done"),
    };
    run.sim
        .store
        .partition(run.partition)
        .append_tool_result(run.agent.id, &output)
        .await
        .unwrap();
    let done = run.drive(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    let history = host.history();
    assert_eq!(history[2]["sender"], id.as_ref());
    assert_eq!(history[3]["reply"], id.as_ref());
    assert!(host.callbacks().is_empty());
}

#[tokio::test]
async fn changed_role_invalidates_the_live_batch_even_with_matching_results() {
    for change in ["system", "catalog", "async", "extensions"] {
        let scheduler = Scheduler::new(0);
        let mut run = Run::new(&scheduler, "async").await;
        let host = Host::new();
        run.lookup.script("async", vec![suspended()]);
        let first = run.drive(&host).await;
        let mut role = run.sim.roles.role(&run.agent.role.name).unwrap().clone();
        match change {
            "system" => role.system_prompt = "updated".into(),
            "catalog" => role.tools.get_mut(&"find.it".into()).unwrap().is_hidden = true,
            "async" => role.tools.get_mut(&"later".into()).unwrap().tool = configured("lookup"),
            _ => {
                role.extensions.insert("version".into(), json!(2));
            }
        }
        let expected = format!("imported: {}", role.system_prompt);
        run.sim.roles.insert(role);
        let done = run.wake(&host).await;
        assert_eq!(final_text(&done), expected);
        assert_eq!(&done.events[..3], first.events);
        assert_eq!(host.replies.lock().unwrap()[1]["type"], "expired");
        assert!(host.callbacks().is_empty());
    }
}

#[tokio::test]
async fn interrupting_a_call_generates_but_interrupting_the_agent_parks() {
    for agent in [true, false] {
        let scheduler = Scheduler::new(0);
        let run = Run::new(&scheduler, "async").await;
        let host = Host::new();
        run.lookup.script("async", vec![suspended()]);
        let id = only_pending(&run.drive(&host).await);
        if agent {
            run.sim
                .store
                .interrupt_agent("stop", run.agent.id, true, None)
                .await
                .unwrap();
        } else {
            run.sim
                .store
                .interrupt_tool_calls("stop", run.agent.id, &[id])
                .await
                .unwrap();
        }
        let done = run.drive(&host).await;
        assert!(done.unresolved_tool_calls.is_empty());
        let EventPayload::ToolResult(result) = &done.events[3].payload else {
            panic!()
        };
        assert!(result.output.is_error);
        if agent {
            assert_eq!(ends(&done), [TurnEnd::Completed, TurnEnd::Interrupted]);
            assert!(host.callbacks().is_empty());
            run.send(2, MessageMode::Queue, "fresh").await;
            assert_eq!(final_text(&run.drive(&host).await), "saw fresh");
            assert_eq!(host.history()[2]["result"]["isError"], true);
            assert!(host.callbacks().is_empty());
        } else {
            assert_eq!(final_text(&done), "result: found interrupted");
            assert_eq!(host.callbacks()[0]["isError"], true);
        }
    }
}

#[tokio::test]
async fn interrupt_excluding_async_is_invisible_when_a_survivor_finishes() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "mixed").await;
    let host = Host::new();
    run.lookup.script("mixed/0", vec![suspended()]);
    run.lookup.script("mixed/1", vec![suspended()]);
    run.drive(&host).await;
    run.sim
        .store
        .interrupt_agent("stop", run.agent.id, false, None)
        .await
        .unwrap();
    let stopped = run.drive(&host).await;
    assert_eq!(ends(&stopped), [TurnEnd::Interrupted]);
    assert!(stopped.unresolved_tool_calls[&only_pending(&stopped)].is_async);
    assert!(host.callbacks().is_empty());
    let done = run.wake(&host).await;
    assert_eq!(ends(&done), [TurnEnd::Interrupted, TurnEnd::Completed]);
    assert_eq!(
        final_text(&done),
        "result: found mixed/0 | result: found interrupted"
    );
    assert_eq!(host.callbacks().len(), 2);
}

#[tokio::test]
async fn late_async_result_cannot_answer_an_already_committed_followup() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "mixed-next").await;
    let host = Host::new();
    run.lookup.script("mixed-next/0", vec![suspended()]);
    run.lookup
        .script("followup", vec![ToolEvent::Suspended(2.into())]);
    let waiting = run.drive(&host).await;
    assert_eq!(waiting.unresolved_tool_calls.len(), 2);
    let callbacks = host.callbacks();
    assert_eq!(callbacks.len(), 2);
    let late = run.wake(&host).await;
    let followup = only_pending(&late);
    assert!(!late.unresolved_tool_calls[&followup].is_async);
    run.sim.store.wake_tool_calls(2.into());
    let done = run.drive(&host).await;
    assert_eq!(final_text(&done), "imported: instructions");
    assert_eq!(host.callbacks(), callbacks);
    let history = host.history();
    assert_eq!(history[4]["reply"], callbacks[1]["_meta"]["call"]);
    assert_eq!(history[5]["reply"], followup.as_ref());
}

#[tokio::test]
async fn stale_followup_loses_to_a_committed_async_result_before_append() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "mixed-next").await;
    let mut host = Host::new();
    host.pause_at = 2;
    run.lookup.script("mixed-next/0", vec![suspended()]);
    let done = run
        .during_exchange(&host, async {
            assert_eq!(host.callbacks()[1]["_meta"]["state"], "pending");
            let id = only_pending(&run.snapshot());
            let output = ToolResult {
                call_id: id,
                output: result("won race"),
            };
            run.sim
                .store
                .partition(run.partition)
                .append_tool_result(run.agent.id, &output)
                .await
                .unwrap();
            host.release.notify_one();
        })
        .await;
    assert_eq!(final_text(&done), "imported: instructions");
    assert_eq!(ends(&done), [TurnEnd::Completed]);
    assert_eq!(done.events.len(), 6);
    assert_eq!(
        host.history()[3]["result"]["content"][0]["text"],
        "found won race"
    );
    assert_eq!(host.callbacks().len(), 2);
    assert_eq!(run.lookup.calls.lock().unwrap().len(), 2);
    let replies = host.replies.lock().unwrap();
    assert_eq!(replies[1]["calls"][0]["arguments"]["query"], "followup");
    assert_eq!(replies[2]["type"], "expired");
}

#[tokio::test]
async fn locally_finished_tool_is_buffered_not_committed_during_generate() {
    let scheduler = Scheduler::new(0);
    let mut run = Run::new(&scheduler, "mixed").await;
    let mut host = Host::new();
    host.pause_at = 2;
    run.lookup.gate = Some("mixed/0");
    let done = run
        .during_exchange(&host, async {
            run.lookup.release.notify_one();
            run.lookup.returned.notified().await;
            let before_append = run.snapshot();
            assert_eq!(before_append.unresolved_tool_calls.len(), 1);
            assert_eq!(host.callbacks()[1]["_meta"]["state"], "pending");
            host.release.notify_one();
        })
        .await;
    assert_eq!(final_text(&done), "imported: instructions");
    assert_eq!(ends(&done), [TurnEnd::Completed, TurnEnd::Completed]);
    assert_matches!(
        done.events[4].payload,
        EventPayload::TurnEnd(TurnEnd::Completed)
    );
    assert_matches!(done.events[5].payload, EventPayload::ToolResult(_));
    assert_eq!(host.callbacks().len(), 2);
}

#[tokio::test]
async fn interrupt_after_native_advance_drops_speculative_work_not_the_pipe_write() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "twice").await;
    let mut host = Host::new();
    host.pause_at = 2;
    let done = run
        .during_exchange(&host, async {
            run.sim
                .store
                .interrupt_agent("stop", run.agent.id, true, Some(&message(2, "fresh")))
                .await
                .unwrap();
        })
        .await;
    assert_eq!(ends(&done), [TurnEnd::Interrupted, TurnEnd::Completed]);
    assert_eq!(final_text(&done), "saw fresh");
    assert_eq!(host.callbacks().len(), 1);
    assert_eq!(*run.lookup.calls.lock().unwrap(), ["twice"]);
    assert_eq!(host.history().len(), 4);
}

#[tokio::test]
async fn steer_during_generate_does_not_cancel_the_current_answer() {
    let scheduler = Scheduler::new(0);
    let run = Run::new(&scheduler, "once").await;
    let mut host = Host::new();
    host.pause_at = 2;
    let done = run
        .during_exchange(&host, async {
            run.send(2, MessageMode::Steer, "steer").await;
            host.release.notify_one();
        })
        .await;
    assert_eq!(final_text(&done), "saw steer");
    assert_eq!(ends(&done), [TurnEnd::Completed, TurnEnd::Completed]);
    assert_eq!(
        host.history()[3]["assistant"][0]["text"],
        "found once: fleet"
    );
    assert_eq!(host.callbacks().len(), 1);
}
