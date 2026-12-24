//! Tests for the token usage ledger.

#![cfg(feature = "usage")]

use core::assert_matches;
use fleet_core::{
    Agent, AgentId, ClientStore as _, Compaction, Configured, ContentBlock, JsonObject, Message,
    MessageMode, MessageOrigin, ModelCompaction, ModelInput, ModelOutput, ModelProvenance,
    ModelRefusal, ModelResponse, ModelUsage, RuntimeStore as _,
};
use fleet_kit::{UsageDimension, UsageKind, UsageLedger as _, UsageModel, UsageQuery, UsageTotal};
use fleet_store::{Store, StoreError};

fn model(model_id: &str) -> ModelProvenance {
    ModelProvenance {
        provider_id: "provider".into(),
        model_id: model_id.into(),
    }
}

const fn usage(input: u32) -> ModelUsage {
    ModelUsage {
        input,
        output: 2,
        cache_read: 3,
        cache_write: 1,
        context: input.saturating_add(2),
    }
}

fn response(model_id: &str, input: u32) -> ModelResponse {
    ModelResponse {
        output: vec![ModelOutput::Text("Done".into())],
        usage: usage(input),
        provenance: model(model_id),
        continuation_token: None,
    }
}

fn compaction(last_event: u128, input: Vec<ModelInput>) -> Compaction {
    Compaction {
        last_event: last_event.into(),
        input,
        pending_tool_calls: vec![],
        usage: usage(100),
    }
}

fn compacted(model_id: &str) -> ModelInput {
    ModelInput::Compaction(
        model(model_id),
        ModelCompaction {
            content: Some("Summary".into()),
            redacted_content: None,
            attestation: None,
        },
    )
}

async fn start(store: &Store, id: u128, role: &str) -> AgentId {
    let agent = Agent {
        id: id.into(),
        role: Configured {
            name: role.into(),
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
        .create_agent(&id.to_string(), &agent, Some(&message))
        .await
        .expect("agent can be created");
    store
        .consume_messages(agent.id, None, true)
        .await
        .expect("message can be consumed");
    agent.id
}

async fn totals(store: &Store, group_by: &[UsageDimension]) -> Vec<UsageTotal> {
    store
        .usage(&UsageQuery {
            from: 0.into(),
            until: u64::MAX.into(),
            group_by: group_by.iter().copied().collect(),
            interval: None,
        })
        .await
        .expect("usage can be read")
}

async fn requests(
    store: &Store,
    group_by: &[UsageDimension],
) -> Vec<(
    Option<UsageModel>,
    Option<String>,
    Option<UsageKind>,
    u64,
    u64,
)> {
    totals(store, group_by)
        .await
        .into_iter()
        .map(|total| {
            let role = total.role.map(String::from);
            (total.model, role, total.kind, total.input, total.requests)
        })
        .collect()
}

#[test]
fn a_refusal_records_reported_usage_once() {
    let store = Store::memory().unwrap();
    let refusal = ModelRefusal {
        message: "Request declined.".into(),
        provenance: model("large"),
        usage: Some(usage(10)),
    };
    futures_executor::block_on(async {
        let id = start(&store, 1, "coder").await;
        store
            .append_model_refusal(id, 0.into(), &refusal)
            .await
            .unwrap();
        let error = store
            .append_model_refusal(id, 0.into(), &refusal)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let totals = requests(&store, &[UsageDimension::Model]).await;
        assert_eq!(
            totals,
            [(Some(UsageModel::Known(model("large"))), None, None, 10, 1)]
        );
    });
}

#[test]
fn responses_are_totalled_by_model_and_role() {
    let store = Store::memory().unwrap();
    let known = |model_id| Some(UsageModel::Known(model(model_id)));

    futures_executor::block_on(async {
        let coder = start(&store, 1, "coder").await;
        let reviewer = start(&store, 2, "reviewer").await;
        store
            .append_model_response(coder, 0.into(), false, &response("large", 10))
            .await
            .unwrap();
        store
            .append_model_response(coder, 1.into(), true, &response("small", 20))
            .await
            .unwrap();
        store
            .append_model_response(reviewer, 0.into(), true, &response("large", 40))
            .await
            .unwrap();

        assert_eq!(
            totals(&store, &[]).await,
            [UsageTotal {
                start: None,
                model: None,
                role: None,
                kind: None,
                input: 70,
                output: 6,
                cache_read: 9,
                cache_write: 3,
                requests: 3,
            }]
        );
        assert_eq!(
            requests(&store, &[UsageDimension::Model]).await,
            [
                (known("large"), None, None, 50, 2),
                (known("small"), None, None, 20, 1)
            ]
        );
        assert_eq!(
            requests(&store, &[UsageDimension::Role]).await,
            [
                (None, Some("coder".into()), None, 30, 2),
                (None, Some("reviewer".into()), None, 40, 1),
            ]
        );
        assert_eq!(
            requests(&store, &[UsageDimension::Model, UsageDimension::Role]).await,
            [
                (known("large"), Some("coder".into()), None, 10, 1),
                (known("large"), Some("reviewer".into()), None, 40, 1),
                (known("small"), Some("coder".into()), None, 20, 1),
            ]
        );
    });
}

#[test]
fn compactions_are_totalled_under_their_compacted_model() {
    let store = Store::memory().unwrap();
    let group_by = [UsageDimension::Model, UsageDimension::Kind];

    futures_executor::block_on(async {
        let agent = start(&store, 1, "coder").await;
        store
            .append_model_response(agent, 0.into(), true, &response("large", 10))
            .await
            .unwrap();
        store
            .append_compaction(agent, 2.into(), &compaction(2, vec![compacted("small")]))
            .await
            .unwrap();
        let summary = ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("Summary".into())],
        );
        store
            .append_compaction(agent, 3.into(), &compaction(3, vec![summary]))
            .await
            .unwrap();
        let input = vec![compacted("large"), compacted("small")];
        store
            .append_compaction(agent, 4.into(), &compaction(4, input))
            .await
            .unwrap();

        assert_eq!(
            requests(&store, &group_by).await,
            [
                (
                    Some(UsageModel::Unknown),
                    None,
                    Some(UsageKind::Compaction),
                    200,
                    2,
                ),
                (
                    Some(UsageModel::Known(model("large"))),
                    None,
                    Some(UsageKind::ModelResponse),
                    10,
                    1,
                ),
                (
                    Some(UsageModel::Known(model("small"))),
                    None,
                    Some(UsageKind::Compaction),
                    100,
                    1,
                ),
            ]
        );
    });
}

#[test]
fn usage_outlives_its_agent() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        let agent = start(&store, 1, "coder").await;
        store
            .append_model_response(agent, 0.into(), true, &response("large", 10))
            .await
            .unwrap();
        let before = totals(&store, &[UsageDimension::Role]).await;
        store.delete_agent(agent).await.unwrap();

        assert_eq!(totals(&store, &[UsageDimension::Role]).await, before);
        assert_eq!(before.len(), 1);
    });
}

#[test]
fn rejected_appends_record_no_usage() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        let agent = start(&store, 1, "coder").await;
        store
            .append_model_response(agent, 0.into(), false, &response("large", 10))
            .await
            .unwrap();
        let retried = store
            .append_model_response(agent, 0.into(), false, &response("large", 10))
            .await
            .unwrap_err();
        let image = ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: 1.into(),
                media_type: "image/png".into(),
                name: None,
            })],
        );
        let missing = store
            .append_compaction(
                agent,
                1.into(),
                &compaction(1, vec![compacted("large"), image]),
            )
            .await
            .unwrap_err();

        assert_matches!(retried, StoreError::Conflict(_));
        assert_matches!(missing, StoreError::BlobNotFound);
        assert_eq!(
            requests(&store, &[UsageDimension::Kind]).await,
            [(None, None, Some(UsageKind::ModelResponse), 10, 1)]
        );
    });
}
