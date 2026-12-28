//! Tests for the receipts and state of tool access.

#![cfg(test)]
#![cfg(feature = "tool-access")]

use core::assert_matches;
use fleet_core::{
    Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
    MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RuntimeStore as _,
    ToolCall, ToolKey, ToolOutput, ToolResult,
};
use fleet_store::{Store, StoreError, ToolAccessReceipt, ToolAccessScope};

const BUDGET: u64 = 2048;

fn tool() -> ToolKey {
    ToolKey::Tool("read".into())
}

fn input(path: &str) -> JsonObject {
    JsonObject::from_iter([("path".into(), path.into())])
}

fn output(text: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

/// Creates an agent whose response calls `drive`.
async fn agent(store: &Store) {
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    let message = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text("Hello".into())],
    };
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let call = ToolCall {
        id: "drive".into(),
        tool: ToolKey::Tool("drive".into()),
        is_async: true,
        input: JsonObject::new(),
    };
    let response = ModelResponse {
        output: vec![ModelOutput::ToolCall(call)],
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
}

/// Starts and completes a call to `read` with the path as its input and output, and returns the
/// generation it started in.
async fn complete(scope: &ToolAccessScope, key: &str, path: &str) -> u64 {
    let (_, generation) = scope
        .start(key, &tool(), &input(path), BUDGET)
        .await
        .unwrap();
    scope
        .complete(key, generation, &tool(), &input(path), &output(path))
        .await
        .unwrap();
    generation
}

#[test]
fn calls_start_once_and_keep_their_first_output() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store).await;
        let scope = store.tool_access_scope(1.into(), "drive".into());
        let start = async |path| scope.start("a", &tool(), &input(path), BUDGET).await;

        let new = start("one").await.unwrap();
        let started = start("one").await.unwrap();
        let conflict = start("two").await.unwrap_err();
        let other_generation = scope
            .complete("a", 1, &tool(), &input("one"), &output("other"))
            .await
            .unwrap();
        let first = scope
            .complete("a", 0, &tool(), &input("one"), &output("first"))
            .await
            .unwrap();
        let second = scope
            .complete("a", 0, &tool(), &input("one"), &output("second"))
            .await
            .unwrap();
        let stale = scope
            .complete("a", 0, &tool(), &input("two"), &output("stale"))
            .await
            .unwrap();
        let unstarted = scope
            .complete("b", 0, &tool(), &input("one"), &output("unstarted"))
            .await
            .unwrap();

        assert_eq!(new, (ToolAccessReceipt::New, 0));
        assert_eq!(started, (ToolAccessReceipt::Started, 0));
        assert_matches!(conflict, StoreError::IdempotencyConflict);
        assert_eq!(other_generation, output("other"));
        assert_eq!((first, second), (output("first"), output("first")));
        assert_eq!((stale, unstarted), (output("stale"), output("unstarted")));
        assert_eq!(
            start("one").await.unwrap(),
            (ToolAccessReceipt::Completed(output("first")), 0)
        );
        assert_eq!(
            scope.receipt("b", &tool(), &input("one")).await.unwrap(),
            ToolAccessReceipt::New
        );
    });
}

#[test]
fn checkpoints_replace_state_and_forget_calls_with_their_nested_calls() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store).await;
        let scope = store.tool_access_scope(1.into(), "drive".into());
        let nested = scope.clone().nested(vec![(0, "a".into())]);
        let deeper = scope.clone().nested(vec![(0, "a".into()), (0, "x".into())]);
        let other = scope.clone().nested(vec![(0, "ab".into())]);
        complete(&scope, "a", "a").await;
        complete(&scope, "b", "b").await;
        complete(&nested, "x", "x").await;
        complete(&deeper, "y", "y").await;
        complete(&other, "x", "x").await;
        nested.checkpoint(b"nested", &[], BUDGET).await.unwrap();
        scope.checkpoint(b"first", &[], BUDGET).await.unwrap();
        let start = async |key| {
            scope
                .start(key, &tool(), &input(key), BUDGET)
                .await
                .unwrap()
        };
        let started = start("c").await;

        scope
            .checkpoint(b"second", &["a".into(), "missing".into()], BUDGET)
            .await
            .unwrap();

        let receipt = async |scope: &ToolAccessScope, key, path| {
            scope.receipt(key, &tool(), &input(path)).await.unwrap()
        };
        assert_eq!(started, (ToolAccessReceipt::New, 1));
        assert_eq!(scope.state().await.unwrap().unwrap(), b"second");
        assert_eq!(nested.state().await.unwrap(), None);
        assert_eq!(receipt(&nested, "x", "x").await, ToolAccessReceipt::New);
        assert_eq!(receipt(&deeper, "y", "y").await, ToolAccessReceipt::New);
        assert_eq!(
            receipt(&other, "x", "x").await,
            ToolAccessReceipt::Completed(output("x"))
        );
        assert_eq!(start("a").await, (ToolAccessReceipt::New, 2));
        assert_eq!(
            start("b").await,
            (ToolAccessReceipt::Completed(output("b")), 0)
        );
        assert_eq!(start("c").await, (ToolAccessReceipt::Started, 1));
    });
}

#[test]
fn calls_start_only_within_the_budget() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store).await;
        let scope = store.tool_access_scope(1.into(), "drive".into());
        let nested = scope.clone().nested(vec![(0, "a".into())]);
        let large = "x".repeat(usize::try_from(BUDGET).unwrap() + 1);
        scope.start("a", &tool(), &input(""), BUDGET).await.unwrap();
        scope.start("b", &tool(), &input(""), BUDGET).await.unwrap();
        scope
            .complete("a", 0, &tool(), &input(""), &output(&large))
            .await
            .unwrap();
        let completed = scope
            .complete("b", 0, &tool(), &input(""), &output("b"))
            .await
            .unwrap();

        let new = scope.start("c", &tool(), &input(""), BUDGET).await;
        let retry = scope.start("b", &tool(), &input(""), BUDGET).await.unwrap();
        let nested_call = nested.start("c", &tool(), &input(""), BUDGET).await;
        let large_state = scope
            .checkpoint(large.as_bytes(), &["a".into()], BUDGET)
            .await;
        let rejected = scope.receipt("a", &tool(), &input("")).await.unwrap();
        scope
            .checkpoint(b"state", &["a".into()], BUDGET)
            .await
            .unwrap();
        let after = scope.start("c", &tool(), &input(""), BUDGET).await.unwrap();
        let long_key = scope
            .start(&large, &tool(), &input(""), BUDGET)
            .await
            .unwrap();
        let keyed = scope.start("d", &tool(), &input(""), BUDGET).await;

        assert_matches!(new, Err(StoreError::BudgetExceeded));
        assert_eq!(completed, output("b"));
        assert_eq!(retry, (ToolAccessReceipt::Completed(output("b")), 0));
        assert_matches!(nested_call, Err(StoreError::BudgetExceeded));
        assert_matches!(large_state, Err(StoreError::BudgetExceeded));
        assert_eq!(rejected, ToolAccessReceipt::Completed(output(&large)));
        assert_eq!(
            (after, long_key),
            ((ToolAccessReceipt::New, 1), (ToolAccessReceipt::New, 1))
        );
        assert_matches!(keyed, Err(StoreError::BudgetExceeded));
    });
}

#[test]
fn forgotten_keys_start_new_calls_within_the_budget() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store).await;
        let scope = store.tool_access_scope(1.into(), "drive".into());
        let path = "x".repeat(100);

        let mut generations = Vec::new();
        for _ in 0..8 {
            let generation = complete(&scope, "a", &path).await;
            let nested = scope.clone().nested(vec![(generation, "a".into())]);
            complete(&nested, "b", &path).await;
            nested
                .checkpoint(path.as_bytes(), &[], BUDGET)
                .await
                .unwrap();
            scope
                .checkpoint(path.as_bytes(), &["a".into()], BUDGET)
                .await
                .unwrap();
            generations.push(generation);
        }

        assert_eq!(generations, [0, 1, 2, 3, 4, 5, 6, 7]);
    });
}

#[test]
fn receipts_survive_restarts_until_the_driving_call_resolves() {
    let path = std::env::temp_dir().join(format!("fleet-tool-access-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            agent(&store).await;
            let scope = store.tool_access_scope(1.into(), "drive".into());
            complete(&scope, "a", "a").await;
            scope
                .start("b", &tool(), &input("b"), BUDGET)
                .await
                .unwrap();
            scope.checkpoint(b"state", &[], BUDGET).await.unwrap();
        }
        let store = Store::open(&path).unwrap();
        let scope = store.tool_access_scope(1.into(), "drive".into());
        let completed = scope.receipt("a", &tool(), &input("a")).await.unwrap();
        let started = scope.receipt("b", &tool(), &input("b")).await.unwrap();
        let state = scope.state().await.unwrap();

        store
            .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
            .await
            .unwrap();
        let interrupted = scope.state().await.unwrap().unwrap();
        let write = scope.checkpoint(b"changed", &[], BUDGET).await.unwrap_err();
        let result = ToolResult {
            call_id: "drive".into(),
            output: output("done"),
        };
        store.append_tool_result(1.into(), &result).await.unwrap();
        let resolved = scope.receipt("a", &tool(), &input("a")).await.unwrap_err();
        let large = vec![0; usize::try_from(BUDGET).unwrap() + 1];
        let large_state = scope.checkpoint(&large, &[], BUDGET).await.unwrap_err();
        drop(store);
        std::fs::remove_file(&path).unwrap();

        assert_eq!(completed, ToolAccessReceipt::Completed(output("a")));
        assert_eq!(started, ToolAccessReceipt::Started);
        assert_eq!(state.unwrap(), b"state");
        assert_eq!(interrupted, b"state");
        assert_matches!(write, StoreError::ScopeClosed);
        assert_matches!(resolved, StoreError::ScopeClosed);
        assert_matches!(large_state, StoreError::ScopeClosed);
    });
}

#[test]
fn scheduling_preserves_the_calls_checkpoint() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store).await;
        let id = fleet_core::ToolCallId::from("drive");
        let scope = store.tool_access_scope(1.into(), id.clone());
        scope.checkpoint(&[0, 255], &[], BUDGET).await.unwrap();

        store
            .detach_tool_call(1.into(), &id, &output("running"))
            .await
            .unwrap();
        store
            .suspend_tool_call(1.into(), &id, Some(1.into()))
            .await
            .unwrap();

        let checkpoint = store.tool_checkpoint(1.into(), &id).await.unwrap().unwrap();
        assert_eq!(checkpoint, [0, 255]);
    });
}

// Simulate the host accepting one plugin's terminal result.
async fn finish(scope: &ToolAccessScope, key: &str, ok: bool, changes: &[(&str, bool)]) {
    let (_, gen_no) = scope
        .start(key, &tool(), &input(key), BUDGET)
        .await
        .unwrap();
    let mut data = output(key);
    data.is_error = !ok;
    let local: Vec<_> = changes
        .iter()
        .map(|(id, active)| ((*id).to_owned(), *active))
        .collect();
    scope
        .complete_with_votes(key, gen_no, &tool(), &input(key), &data, &local)
        .await
        .unwrap();
}

#[test]
fn a_failed_or_unfinished_wrapper_has_no_vote() {
    futures_executor::block_on(async {
        for leaf in [true, false] {
            for wrapper in [true, false] {
                let store = Store::memory().unwrap();
                agent(&store).await;
                let root = store.tool_access_scope(1.into(), "drive".into());
                root.start("a", &tool(), &input("a"), BUDGET).await.unwrap();
                let a = root.clone().nested(vec![(0, "a".into())]);
                finish(&a, "leaf", leaf, &[("t", true)]).await;
                assert_eq!(a.votes().await.unwrap().len(), usize::from(leaf));
                assert!(root.votes().await.unwrap().is_empty());
                a.checkpoint(b"progress", &["leaf".into()], BUDGET)
                    .await
                    .unwrap();
                assert!(a.pending().await.unwrap().is_empty());
                finish(&root, "a", wrapper, &[]).await;
                assert_eq!(
                    root.votes().await.unwrap().len(),
                    usize::from(leaf && wrapper)
                );
                assert!(a.votes().await.unwrap().is_empty());
            }
        }
    });
}

#[test]
fn only_winning_results_propagate_and_withdrawal_wins_in_either_order() {
    futures_executor::block_on(async {
        for revoke_first in [true, false] {
            let store = Store::memory().unwrap();
            agent(&store).await;
            let root = store.tool_access_scope(1.into(), "drive".into());
            for revoke in [revoke_first, !revoke_first] {
                let key = if revoke { "withdraw" } else { "request" };
                finish(&root, key, true, &[("t", !revoke)]).await;
                finish(&root, key, true, &[("duplicate", true)]).await;
                finish(&root, "independent", true, &[("u", true)]).await;
            }
            assert_eq!(root.votes().await.unwrap(), ["u"]);
            root.checkpoint(b"progress", &["request".into(), "withdraw".into()], BUDGET)
                .await
                .unwrap();
            root.complete_with_votes(
                "request",
                0,
                &tool(),
                &input("request"),
                &output("late"),
                &[("late".into(), true)],
            )
            .await
            .unwrap();
            assert_eq!(root.votes().await.unwrap(), ["u"]);
            finish(&root, "request", true, &[("v", true)]).await;
            assert_eq!(root.votes().await.unwrap(), ["u", "v"]);
            store
                .append_tool_result(
                    1.into(),
                    &ToolResult {
                        call_id: "drive".into(),
                        output: output("done"),
                    },
                )
                .await
                .unwrap();
            assert!(root.votes().await.unwrap().is_empty());
        }
    });
}

#[test]
fn pending_branch_survives_reopen_without_replaying_the_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("probe.redb");
    futures_executor::block_on(async {
        {
            let store = Store::open(&file).unwrap();
            agent(&store).await;
            let root = store.tool_access_scope(1.into(), "drive".into());
            root.start("branch", &tool(), &input("branch"), BUDGET)
                .await
                .unwrap();
            let child = root.clone().nested(vec![(0, "branch".into())]);
            finish(
                &child,
                "request",
                true,
                &[("first", true), ("second", true)],
            )
            .await;
            child
                .checkpoint(b"done", &["request".into()], BUDGET)
                .await
                .unwrap();
            assert!(root.votes().await.unwrap().is_empty());
        }
        {
            let store = Store::open(&file).unwrap();
            let root = store.tool_access_scope(1.into(), "drive".into());
            let child = root.clone().nested(vec![(0, "branch".into())]);
            assert_eq!(child.votes().await.unwrap(), ["first", "second"]);
            finish(&child, "withdraw", true, &[("first", false)]).await;
            finish(&root, "branch", true, &[]).await;
        }
        let store = Store::open(&file).unwrap();
        let root = store.tool_access_scope(1.into(), "drive".into());
        assert_eq!(root.votes().await.unwrap(), ["second"]);
        finish(&root, "branch", true, &[("duplicate", true)]).await;
        assert_eq!(root.votes().await.unwrap(), ["second"]);
    });
}
