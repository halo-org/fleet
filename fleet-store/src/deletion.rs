//! Deletion of root agents with their descendants, maintained with all feature sets.

use crate::{
    Store, StoreError, Topic,
    records::{self, AgentRecord, Records, Request},
    release_records::{self, Release},
    scope_records::{REQUESTS, SCOPES},
};
use fleet_core::AgentId;
use redb::{ReadableTable, Table, WriteTransaction};
use std::collections::BTreeSet;

const AGENT_RECORDS: [u8; 22] = [
    records::AGENT,
    crate::database_records::CREATED,
    crate::blob_records::DEDUP,
    records::EVENT,
    crate::message_index::BY_POSITION,
    crate::message_index::BY_CURSOR,
    crate::message_index::BY_USER,
    crate::message_index::BY_AGENT,
    records::MESSAGE,
    records::QUEUE,
    records::STASH,
    records::STASH_POSITION,
    records::TOOL_CALL,
    records::PENDING_TOOL,
    records::TURN_END,
    records::READY,
    records::CHANGE,
    records::ACTIVITY,
    records::RESOURCE_CHANGE,
    crate::notification_records::NOTIFICATION,
    crate::tool_access_records::TOOL_ACCESS,
    crate::agents::SUBAGENTS,
];

impl Store {
    /// Deletes a root agent, its descendants and their owned blobs and databases.
    ///
    /// Their history and pending work are removed in one transaction. Client receipts keep only a
    /// fingerprint of their request, and the agents' IDs cannot be reused. Each agent's workspace
    /// release is scheduled with the role it had. Collection updates report the agents as
    /// removed, and wakes stop their execution. Deleting an absent agent succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`AgentDenied`](StoreError::AgentDenied) for a subagent and other errors if the
    /// deletion cannot be committed.
    pub async fn delete_agent(&self, agent: AgentId) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let agents = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let Some(root) = records.get::<AgentRecord>(&records::key(
                        records::AGENT,
                        agent.into(),
                        &[],
                    ))?
                    else {
                        return Ok(());
                    };
                    if crate::metadata::agent_parent(&root.agent.extensions).is_some() {
                        return Err(StoreError::AgentDenied);
                    }
                    let agents = tree(&records, agent.into())?;
                    delete(&transaction, &mut records, &agents)?;
                    agents
                };
                transaction.commit()?;
                #[cfg(feature = "databases")]
                worker.databases.cleanup();
                for &id in &agents {
                    worker.previews.remove(&id);
                    worker.listeners.notify(Topic::Agent(id));
                    worker.listeners.notify(Topic::Preview(id));
                    worker.notify_wake(id, true);
                }
                worker.listeners.notify(Topic::Agents);
                worker.listeners.notify(Topic::Snoozes);
                worker.listeners.notify(Topic::AgentScopes);
                worker.listeners.notify(Topic::WorkspaceReleases);
                worker.listeners.notify(Topic::Notifications);
                Ok(())
            })
            .await
    }
}

fn tree<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    root: u128,
) -> Result<BTreeSet<u128>, StoreError> {
    let mut agents = BTreeSet::from([root]);
    let mut pending = vec![root];
    while let Some(parent) = pending.pop() {
        for child in crate::agents::children(records, parent)? {
            let child = child?;
            if agents.insert(child) {
                pending.push(child);
            }
        }
    }
    Ok(agents)
}

fn delete(
    transaction: &WriteTransaction,
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agents: &BTreeSet<u128>,
) -> Result<(), StoreError> {
    let now = crate::agents::now_millis();
    let ended = [release_records::RELEASE, release_records::ENDED];
    let mut releases = Vec::new();
    for entry in records
        .0
        .range(ended.as_slice()..records::prefix_end(&ended).as_slice())?
    {
        let (key, value) = entry?;
        let Release(_, agent, ..) = serde_json::from_slice(value.value())?;
        if agents.contains(&agent) {
            releases.push(key.value().to_vec());
        }
    }
    for key in releases {
        records.remove(&key)?;
    }
    for &id in agents {
        let agent = records.agent(id)?;
        crate::database_records::delete(records, id)?;
        crate::stalls::remove_deadline(records, &agent)?;
        crate::suspensions::remove_all(records, &agent)?;
        release_records::schedule_deleted(records, now, id, agent.revision, agent.agent.role)?;
    }
    crate::agents::delete(records, agents)?;
    crate::blob_records::delete(transaction, records, agents)?;
    let mut receipts = transaction.open_table(REQUESTS)?;
    let mut scopes = transaction.open_table(SCOPES)?;
    for &id in agents {
        for kind in AGENT_RECORDS {
            let prefix = records::key(kind, id, &[]);
            records.0.retain_in(
                prefix.as_slice()..records::prefix_end(&prefix).as_slice(),
                |_, _| false,
            )?;
        }
        let prefix = records::key(records::AGENT_REQUEST, id, &[]);
        let mut requests = Vec::new();
        for entry in records
            .0
            .range(prefix.as_slice()..records::prefix_end(&prefix).as_slice())?
        {
            let key = entry?.0;
            let idempotency_key = key.value().strip_prefix(prefix.as_slice());
            requests.push(idempotency_key.expect("key has the prefix").to_vec());
        }
        for idempotency_key in requests {
            let key = records::key(records::REQUEST, 0, &idempotency_key);
            if let Some(request) = records.get::<Request>(&key)? {
                records.remove(&key)?;
                let key = records::key(records::FINGERPRINT, 0, &idempotency_key);
                records.put(&key, &request.fingerprint()?)?;
            }
            records.remove(&records::key(records::AGENT_REQUEST, id, &idempotency_key))?;
        }
        for (start, end) in crate::scope_records::receipts(id) {
            receipts.retain_in(start.as_str()..end.as_str(), |_, _| false)?;
        }
        scopes.remove(id)?;
    }
    Ok(())
}

#[cfg(test)]
#[cfg(all(feature = "blobs", feature = "subagents", feature = "tool-access"))]
mod tests {
    use super::*;
    use crate::{blob_records, role_records};
    use core::assert_matches;
    use fleet_core::{
        Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
        MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RuntimeStore as _,
        StallReason, ToolCall, ToolKey,
    };
    use fleet_kit::{AgentCollection as _, Agents as _, AgentsQuery, Blobs as _};
    use redb::{ReadableDatabase as _, TableHandle as _};
    use std::collections::BTreeMap;

    const IMAGE: &[u8] = include_bytes!("../tests/fixtures/image.png");

    fn role() -> Configured<fleet_core::RoleName> {
        Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        }
    }

    fn agent(id: u128) -> Agent {
        Agent {
            id: id.into(),
            role: role(),
            extensions: JsonObject::new(),
        }
    }

    fn message(images: &[u128]) -> Message {
        Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: images
                .iter()
                .map(|&id| {
                    ContentBlock::Attachment(fleet_core::Attachment {
                        blob_id: id.into(),
                        media_type: "image/*".into(),
                        name: None,
                    })
                })
                .collect(),
        }
    }

    /// Consumes the agent's messages and ends its turn with an async `drive` call.
    async fn drive(store: &Store, id: AgentId) {
        let call = ModelOutput::ToolCall(ToolCall {
            id: "drive".into(),
            tool: ToolKey::Tool("drive".into()),
            is_async: true,
            input: JsonObject::new(),
        });
        let response = ModelResponse {
            output: vec![ModelOutput::Text("Working".into()), call],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "test".into(),
                model_id: "test".into(),
            },
            continuation_token: None,
        };
        store.consume_messages(id, None, true).await.unwrap();
        let state = store.agent_state(id).await.unwrap().unwrap();
        store
            .append_model_response(id, state.latest_event.unwrap(), true, &response)
            .await
            .unwrap();
    }

    /// Reads every row of every table.
    async fn rows(store: &Store) -> BTreeMap<(String, Vec<u8>), Vec<u8>> {
        store
            .worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                let mut rows = BTreeMap::new();
                for table in [records::RECORDS, blob_records::CHUNKS] {
                    for entry in transaction.open_table(table)?.iter()? {
                        let (key, value) = entry?;
                        let key = (table.name().to_owned(), key.value().to_vec());
                        rows.insert(key, value.value().to_vec());
                    }
                }
                for table in [blob_records::BYTES, blob_records::UPLOADS, SCOPES] {
                    for entry in transaction.open_table(table)?.iter()? {
                        let (key, value) = entry?;
                        let key = (table.name().to_owned(), key.value().to_be_bytes().to_vec());
                        rows.insert(key, value.value().to_vec());
                    }
                }
                for table in [role_records::ROLES, REQUESTS] {
                    for entry in transaction.open_table(table)?.iter()? {
                        let (key, value) = entry?;
                        let key = (table.name().to_owned(), key.value().as_bytes().to_vec());
                        rows.insert(key, value.value().to_vec());
                    }
                }
                Ok(rows)
            })
            .await
            .unwrap()
    }

    async fn upload(store: &Store, id: u128) -> u128 {
        store
            .create_upload(id, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        store.append_upload(id, 0, IMAGE).await.unwrap();
        store.complete_upload(id).await.unwrap().into()
    }

    #[test]
    fn deleting_a_tree_removes_its_rows_and_owned_blobs() {
        futures_executor::block_on(async {
            let store = Store::memory().unwrap();
            let shared = upload(&store, 1).await;
            store
                .create_agent("survivor", &agent(9), Some(&message(&[shared])))
                .await
                .unwrap();
            let before = rows(&store).await;
            let owned = upload(&store, 2).await;
            store
                .create_agent("root", &agent(1), Some(&message(&[shared, owned])))
                .await
                .unwrap();
            let stash = crate::StashChange::Save(2.into(), message(&[owned]).content);
            store.change_stash("stash", 1.into(), stash).await.unwrap();
            drive(&store, 1.into()).await;
            let access = store.agent_access(1.into()).for_call("drive".into());
            let child = access
                .create("child", &role(), &JsonObject::new())
                .await
                .unwrap();
            access
                .send("send", child, &message(&[owned]).content)
                .await
                .unwrap();
            drive(&store, child).await;
            let scope = store.tool_access_scope(child, "drive".into());
            scope.checkpoint(b"state", &[], 1024).await.unwrap();
            let grandchild = store
                .agent_access(child)
                .for_call("drive".into())
                .create("grandchild", &role(), &JsonObject::new())
                .await
                .unwrap();
            store
                .agent_blobs(grandchild)
                .put("image/png", IMAGE)
                .await
                .unwrap();
            let state = store.agent_state(grandchild).await.unwrap().unwrap();
            let reason = StallReason::RoleNotFound {
                role: "role".into(),
            };
            store
                .stall(
                    grandchild,
                    state.latest_event,
                    state.stall_token,
                    &reason,
                    None,
                )
                .await
                .unwrap();
            let root = store.agents(AgentsQuery::default()).await.unwrap().agents;
            let version = root
                .iter()
                .find(|agent| agent.id == 1.into())
                .unwrap()
                .version;
            store
                .request(
                    "settle".into(),
                    Request::SetInbox {
                        id: 1,
                        expected: version.0,
                        inbox: crate::agents::SETTLED,
                        until: None,
                    },
                )
                .await
                .unwrap();

            store.delete_agent(1.into()).await.unwrap();

            let (releases, _) = store.workspace_releases(0, None).await.unwrap();
            let releases = releases
                .iter()
                .map(|release| (release.agent(), release.deleted_role().unwrap().clone()))
                .collect::<Vec<_>>();
            let mut tree = [1.into(), child, grandchild];
            tree.sort();
            assert_eq!(releases, tree.map(|agent| (agent, role())));

            let tree = tree.map(u128::from);
            let deleted = |table: &str, key: &[u8]| {
                let counter = key == [13];
                let tombstone = matches!((key.first(), key.len()), (Some(14), 17) | (Some(16), 33))
                    && tree.contains(&u128::from_be_bytes(*key.last_chunk().unwrap()));
                let fingerprint = matches!(
                    key.first(),
                    Some(&records::FINGERPRINT | &blob_records::DELETED)
                );
                let release =
                    key.starts_with(&[release_records::RELEASE, release_records::DELETED]);
                table == "records" && (counter || tombstone || fingerprint || release)
            };
            let mut after = rows(&store).await;
            after.retain(|(table, key), _| !deleted(table, key));
            let mut before = before;
            before.retain(|(table, key), _| !deleted(table, key));
            assert_eq!(after, before);
        });
    }

    #[test]
    fn resolving_a_driving_call_removes_its_tool_access() {
        futures_executor::block_on(async {
            let store = Store::memory().unwrap();
            store
                .create_agent("root", &agent(1), Some(&message(&[])))
                .await
                .unwrap();
            drive(&store, 1.into()).await;
            let scope = store.tool_access_scope(1.into(), "drive".into());
            let input = JsonObject::new();
            let tool = ToolKey::Tool("read".into());
            scope.start("a", &tool, &input, 1024).await.unwrap();
            scope.checkpoint(b"state", &[], 1024).await.unwrap();
            let count = async || {
                let rows = rows(&store).await;
                rows.keys()
                    .filter(|(_, key)| {
                        key.first() == Some(&crate::tool_access_records::TOOL_ACCESS)
                    })
                    .count()
            };
            let before = count().await;

            let result = fleet_core::ToolResult {
                call_id: "drive".into(),
                output: fleet_core::ToolOutput {
                    content: vec![],
                    structured_content: None,
                    is_error: false,
                },
            };
            store.append_tool_result(1.into(), &result).await.unwrap();

            assert_eq!((before, count().await), (3, 0));
        });
    }

    #[test]
    fn upgrading_rotates_shared_ids_and_assigns_one_owner() {
        let path = std::env::temp_dir().join(format!(
            "fleet-deletion-upgrade-{}.redb",
            std::process::id()
        ));
        futures_executor::block_on(async {
            let old = {
                let store = Store::open(&path).unwrap();
                let old = upload(&store, 1).await;
                let orphan = upload(&store, 2).await;
                store
                    .create_agent("survivor", &agent(9), Some(&message(&[old])))
                    .await
                    .unwrap();
                store
                    .create_agent("root", &agent(1), Some(&message(&[old])))
                    .await
                    .unwrap();
                store.consume_messages(1.into(), None, true).await.unwrap();
                store
                    .worker()
                    .call(move |worker| {
                        let transaction = worker.database.begin_write()?;
                        {
                            let mut records = Records(transaction.open_table(records::RECORDS)?);
                            for owner in [1, 9] {
                                records.put(&records::key(14, owner, &old.to_be_bytes()), &true)?;
                            }
                            for kind in [records::AGENT_REQUEST, 32, blob_records::DEDUP, 34] {
                                records.0.retain_in(
                                    [kind].as_slice()..[kind + 1].as_slice(),
                                    |_, _| false,
                                )?;
                            }
                            records.put(&[], &5_u32)?;
                            let mut uploads = transaction.open_table(blob_records::UPLOADS)?;
                            uploads.remove(1)?;
                            uploads.remove(2)?;
                            for id in [old, orphan] {
                                uploads.insert(id, br#"{"complete":true}"#.as_slice())?;
                            }
                        }
                        transaction.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                old
            };
            let store = Store::open(&path).unwrap();
            assert_eq!(store.get(old.into()).await.unwrap(), None);
            let tables = rows(&store).await;
            assert_eq!(
                tables
                    .keys()
                    .filter(|(name, _)| name == "blob_bytes")
                    .count(),
                1
            );
            assert!(!tables.keys().any(|(name, _)| name == "uploads"));
            let (id, _) = store
                .agent_blobs(1.into())
                .put("image/png", IMAGE)
                .await
                .unwrap();
            assert_ne!(id, old.into());
            assert_eq!(store.read(id, 1024).await.unwrap(), IMAGE);
            for agent in [1, 9] {
                use futures_util::TryStreamExt as _;
                if agent == 9 {
                    store
                        .consume_messages(agent.into(), None, true)
                        .await
                        .unwrap();
                }
                let event = core::pin::pin!(store.events(agent.into(), 0.into(), None))
                    .try_next()
                    .await
                    .unwrap()
                    .unwrap();
                let expected = message(&[id.into()]).content;
                assert_matches!(event.payload, fleet_core::EventPayload::Input(_, _, content)
                    if content == expected);
            }
            store.delete_agent(1.into()).await.unwrap();
            assert_eq!(store.get(id).await.unwrap(), None);
            let receipt = records::key(records::REQUEST, 0, b"root");
            assert!(
                !rows(&store)
                    .await
                    .contains_key(&("records".into(), receipt))
            );
        });
        std::fs::remove_file(path).unwrap();
    }
}
