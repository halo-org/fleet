//! Scratch host: one Live per agent execution. Only the queue edge needs publishing.
#![cfg(test)]
use fleet_core::{AgentId, MessageId, MessageOrigin, ToolCallId};
use fleet_kit::{Agents, MessageRecord, Queries, TaskStatus, ToolCallsState};
use fleet_store::{Store, StoreError};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Until {
    All,
    Any,
}
#[derive(Debug, PartialEq)]
enum End {
    Finished,
    Steering,
    Unknown,
    NeedsTurn(Vec<String>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Activity {
    Working,
    WaitingForTasks,
    WaitingForInput,
}

#[derive(Default)]
struct Live {
    entries: watch::Sender<BTreeMap<usize, (ToolCallId, Activity)>>,
}
struct Lease<'a>(&'a Live, usize);
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.0.entries.send_modify(|entries| {
            entries.remove(&self.1);
        });
    }
}
impl Live {
    fn enter(&self, id: &ToolCallId, activity: Activity) -> Lease<'_> {
        let mut key = 0;
        self.entries.send_modify(|entries| {
            key = entries.keys().next_back().map_or(0, |k| k + 1);
            entries.insert(key, (id.clone(), activity));
        });
        Lease(self, key)
    }
    fn activity(&self, id: &ToolCallId) -> Activity {
        self.entries
            .borrow()
            .values()
            .filter(|(call, _)| call == id)
            .map(|(_, a)| *a)
            .max()
            .unwrap_or(Activity::Working)
    }
    fn decide(&self, state: &ToolCallsState, names: &[String], until: Until) -> Option<End> {
        let mut blocked = Vec::new();
        let mut finished = 0;
        let entries = self.entries.borrow();
        for name in names {
            match state.task_handles.get(name) {
                Some(TaskStatus::Unknown) => return Some(End::Unknown),
                Some(TaskStatus::Completed(_)) => finished += 1,
                Some(TaskStatus::Pending(id))
                    if entries
                        .values()
                        .any(|(c, a)| c == id && *a == Activity::WaitingForInput) =>
                {
                    blocked.push(name.clone())
                }
                _ => (),
            }
        }
        let (done, cycle) = match until {
            Until::All => (finished == names.len(), !blocked.is_empty()),
            Until::Any => (finished > 0, blocked.len() == names.len()),
        };
        if done {
            Some(End::Finished)
        } else if state.messages.steering > 0 {
            Some(End::Steering)
        } else if cycle {
            Some(End::NeedsTurn(blocked))
        } else {
            None
        }
    }
}

#[derive(Clone)]
struct Host {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
    live: Arc<Live>,
}
impl Host {
    fn access(&self) -> fleet_store::AgentAccess {
        self.store
            .agent_access(self.agent)
            .for_call(self.call.clone())
    }
    async fn wait(&self, names: &[String], until: Until) -> Result<End, StoreError> {
        let access = self.store.tool_call_access(self.agent, self.call.clone());
        let declared = BTreeMap::new(); // fixtures bind before waiting
        let _lease = self.live.enter(&self.call, Activity::WaitingForTasks);
        let mut changes = self.live.entries.subscribe();
        loop {
            changes.borrow_and_update();
            let state = access.state(None, names, &declared).await?;
            if let Some(end) = self.live.decide(&state, names, until) {
                return Ok(end);
            }
            tokio::select! {
                result=access.state(Some(state.revision),names,&declared)=>{result?;},
                changed=changes.changed()=>changed.unwrap(),
            }
        }
    }
    // Only at the delivery frontier. A scheduled detach independently frees the turn.
    async fn consumed(&self, id: MessageId, can_detach: bool) -> Result<Option<bool>, StoreError> {
        let messages = self.store.messages(self.agent, None).await?;
        let origin = MessageOrigin::ToolCall(self.call.clone());
        let pending = messages.value.into_iter().any(|r| {
            matches!(r, MessageRecord::Pending{message,..} if message.id == id && message.origin == origin)
        });
        if pending && !can_detach {
            return Ok(None);
        }
        let _lease = pending.then(|| self.live.enter(&self.call, Activity::WaitingForInput));
        self.access().consumed(id).await.map(Some)
    }
}

mod bindings;
#[path = "../../../fleet-plugin-codemode/src/catalog.rs"]
mod catalog;
#[path = "../../../fleet-plugin-codemode/src/replay.rs"]
mod replay;
mod script {
    include!(concat!(env!("OUT_DIR"), "/script.rs"));
}
mod tests;
