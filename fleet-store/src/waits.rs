use fleet_core::ToolCallId;
use fleet_kit::TaskWait;
use futures_channel::oneshot;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

/// Live dependencies of driving calls. A revision change wakes the old graph. Those
/// waits must not count against new ones while their callers are waking up.
#[derive(Clone, Default)]
pub struct Waits(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    next: u128,
    graphs: BTreeMap<(u128, u128), Graph>,
    timers: BTreeMap<u128, (u128, ToolCallId)>,
}

/// Removes just this operation on completion or cancellation.
pub struct Registration {
    waits: Waits,
    id: u128,
    kind: Kind,
}

enum Kind {
    Timer,
    Wait(u128, u128),
}

#[derive(Default)]
struct Graph {
    tasks: BTreeMap<u128, Wait>,
    consumption: BTreeMap<u128, ToolCallId>,
}

struct Wait {
    call: ToolCallId,
    tasks: TaskWait,
    foreground: bool,
    reject: oneshot::Sender<()>,
}

impl Waits {
    pub fn detaching(&self, agent: u128, call: ToolCallId) -> Registration {
        let mut state = self.0.lock().expect("waits are not poisoned");
        let id = state.next_id();
        state.timers.insert(id, (agent, call));
        drop(state);
        Registration {
            waits: self.clone(),
            id,
            kind: Kind::Timer,
        }
    }

    pub fn has_timer(&self, agent: u128, call: &ToolCallId) -> bool {
        self.0
            .lock()
            .expect("waits are not poisoned")
            .timers
            .values()
            .any(|(owner, driver)| *owner == agent && driver == call)
    }

    pub fn tasks(
        &self,
        agent: u128,
        revision: u128,
        call: ToolCallId,
        tasks: TaskWait,
        foreground: bool,
    ) -> (Registration, oneshot::Receiver<()>) {
        let (reject, rejected) = oneshot::channel();
        let registration = self.register(agent, revision, |graph, id| {
            graph.tasks.insert(
                id,
                Wait {
                    call,
                    tasks,
                    foreground,
                    reject,
                },
            );
        });
        (registration, rejected)
    }

    #[cfg(feature = "subagents")]
    pub fn consumption(&self, agent: u128, revision: u128, call: ToolCallId) -> Registration {
        self.register(agent, revision, |graph, id| {
            graph.consumption.insert(id, call);
        })
    }

    fn register(
        &self,
        agent: u128,
        revision: u128,
        insert: impl FnOnce(&mut Graph, u128),
    ) -> Registration {
        let mut state = self.0.lock().expect("waits are not poisoned");
        let id = state.next_id();
        let graph = state.graphs.entry((agent, revision)).or_default();
        insert(graph, id);
        let rejected = graph.reject_cycles(id);
        drop(state);
        for reject in rejected {
            reject.send(()).unwrap_or_default();
        }
        Registration {
            waits: self.clone(),
            id,
            kind: Kind::Wait(agent, revision),
        }
    }
}

impl State {
    const fn next_id(&mut self) -> u128 {
        self.next = self.next.checked_add(1).expect("wait IDs do not overflow");
        self.next
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.waits.0.lock().expect("waits are not poisoned");
        match self.kind {
            Kind::Timer => {
                state.timers.remove(&self.id);
            }
            Kind::Wait(agent, revision) => {
                let key = (agent, revision);
                if let Some(graph) = state.graphs.get_mut(&key) {
                    graph.tasks.remove(&self.id);
                    graph.consumption.remove(&self.id);
                    if graph.tasks.is_empty() && graph.consumption.is_empty() {
                        state.graphs.remove(&key);
                    }
                }
            }
        }
    }
}

impl Graph {
    /// Only the new wait can close a task cycle. For a cycle through consumption, instead
    /// release the foreground waits keeping the agent from consuming the input.
    fn reject_cycles(&mut self, new: u128) -> Vec<oneshot::Sender<()>> {
        let victims = if !self.blocked(false).is_empty() {
            vec![new]
        } else if self.consumption.is_empty() {
            return Vec::new();
        } else {
            let blocked = self.blocked(true);
            self.tasks
                .iter()
                .filter(|(_, wait)| wait.foreground && depends_on(&wait.tasks, &blocked))
                .map(|(id, _)| *id)
                .collect()
        };
        victims
            .into_iter()
            .map(|id| {
                self.tasks
                    .remove(&id)
                    .expect("a cycle contains a wait")
                    .reject
            })
            .collect()
    }

    /// Start with every waiter blocked and repeatedly remove calls that can make progress.
    /// A call must escape every one of its live waits, including concurrent waits.
    fn blocked(&self, include_consumption: bool) -> BTreeSet<&ToolCallId> {
        let consumers = self.consumption.values().filter(|_| include_consumption);
        let mut blocked = self
            .tasks
            .values()
            .map(|wait| &wait.call)
            .chain(consumers.clone())
            .collect::<BTreeSet<_>>();
        loop {
            let next = self
                .tasks
                .values()
                .filter(|wait| depends_on(&wait.tasks, &blocked))
                .map(|wait| &wait.call)
                .chain(consumers.clone())
                .collect::<BTreeSet<_>>();
            if next.len() == blocked.len() {
                return next;
            }
            blocked = next;
        }
    }
}

fn depends_on(tasks: &TaskWait, blocked: &BTreeSet<&ToolCallId>) -> bool {
    match tasks {
        TaskWait::All(calls) => calls.iter().any(|call| blocked.contains(call)),
        TaskWait::Any(calls) => {
            !calls.is_empty() && calls.iter().all(|call| blocked.contains(call))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(calls: &[&str]) -> TaskWait {
        TaskWait::All(calls.iter().map(|id| (*id).into()).collect())
    }

    #[test]
    fn any_needs_only_one_escape_but_all_needs_every_call() {
        let waits = Waits::default();
        let wait = |call: &str, tasks| waits.tasks(1, 0, call.into(), tasks, false);
        let (_a, mut a) = wait("a", all(&["b"]));
        let (_b, mut b) = wait("b", all(&["c"]));
        let (_c, mut c) = wait("c", TaskWait::Any(vec!["a".into(), "d".into()]));

        assert_eq!(c.try_recv().unwrap(), None);
        let (_d, mut d) = wait("d", all(&["a", "independent"]));
        assert_eq!(d.try_recv().unwrap(), Some(()));
        assert_eq!(a.try_recv().unwrap(), None);
        assert_eq!(b.try_recv().unwrap(), None);
        assert_eq!(c.try_recv().unwrap(), None);
    }

    #[test]
    fn duplicate_waits_drop_independently_and_only_block_their_agent_and_revision() {
        let waits = Waits::default();
        let wait = || waits.tasks(1, 0, "a".into(), all(&["b"]), false);
        let reverse = |agent, revision| {
            let (_guard, mut rejected) =
                waits.tasks(agent, revision, "b".into(), all(&["a"]), false);
            rejected.try_recv().unwrap()
        };
        let first = wait();
        let second = wait();

        drop(first);
        assert_eq!(reverse(1, 0), Some(()));
        assert_eq!(reverse(1, 1), None);
        assert_eq!(reverse(2, 0), None);
        drop(second);
        assert_eq!(reverse(1, 0), None);
    }

    #[cfg(feature = "subagents")]
    #[test]
    fn the_foreground_wait_loses_even_when_the_middle_link_registers_last() {
        let waits = Waits::default();
        let _consumed = waits.consumption(1, 0, "b".into());
        let (_first, mut first) = waits.tasks(1, 0, "wait".into(), all(&["a"]), true);
        let (_any, mut any) = waits.tasks(
            1,
            0,
            "wait".into(),
            TaskWait::Any(vec!["a".into(), "c".into()]),
            true,
        );
        assert_eq!(first.try_recv().unwrap(), None);

        let (_middle, mut middle) = waits.tasks(1, 0, "a".into(), all(&["b"]), false);

        assert_eq!(first.try_recv().unwrap(), Some(()));
        assert_eq!(any.try_recv().unwrap(), None);
        assert_eq!(middle.try_recv().unwrap(), None);
    }
}
