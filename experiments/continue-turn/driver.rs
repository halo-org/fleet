// Control for ced85f0. Load as a child module of its runtime tests (see README).
use super::*;
use futures_util::FutureExt as _;

struct Probe<'a> {
    calls: Vec<ModelOutput>,
    got_session: &'a Mutex<Vec<bool>>,
}

impl TurnDriver for Probe<'_> {
    type Session = ();
    type Error = core::convert::Infallible;

    fn handles(&self, _: &Configured<ModelName>) -> bool {
        true
    }

    fn step(
        &self,
        _: &ModelContext,
        history: &[Event],
        session: Option<()>,
    ) -> impl Future<Output = Result<TurnStep<()>, Self::Error>> + Send {
        self.got_session.lock().unwrap().push(session.is_some());
        let step = if history.len() == 1 {
            TurnStep::Yield(response(self.calls.clone()), ())
        } else {
            TurnStep::Complete(response([ModelOutput::Text("done".into())]))
        };
        future::ready(Ok(step))
    }
}

#[test]
fn session_lifetime_depends_on_other_work() {
    let sync = tool_call("s", "sync", false);
    let background = tool_call("a", "async", true);
    for (calls, expected) in [
        (vec![background.clone()], true),
        (vec![sync.clone()], false),
        (vec![sync, background], true),
    ] {
        let scheduler = Scheduler::new(0);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut sim = Simulator::new(&scheduler, 5);
        let partition = sim.store.add_partition();
        let agent = agent(sim.roles.role_names()[0].clone());
        let tools = sim.tools.tool_names();
        add_tools(
            &mut sim,
            &agent,
            [("sync", &tools[0]), ("async", &tools[4])],
        );
        scheduler
            .run(
                sim.store
                    .create_agent("create", &agent, Some(&message(0, MessageMode::Queue))),
            )
            .unwrap();
        let hooks = Hooks::new(&sim, |hold, _| match hold {
            Hold::Idle => !is_parked(&sim, &agent),
            Hold::ToolCall(id) => *id == "a".into() && !is_parked(&sim, &agent),
            _ => false,
        })
        .suspending("s", [100]);
        let suspends = calls.contains(&tool_call("s", "sync", false));
        let got_session = Mutex::new(Vec::new());
        let mut runtime = pin!(fleet_core::run_with_driver(
            &hooks,
            &hooks,
            sim.store.partition(partition),
            &sim.roles,
            &sim.models,
            &hooks,
            Probe {
                calls,
                got_session: &got_session
            },
        ));
        if suspends {
            assert!(runtime.as_mut().now_or_never().is_none());
            assert_eq!(*got_session.lock().unwrap(), [false]);
            assert_eq!(snapshot_suspension(&sim, &agent), Some(100.into()));
            sim.store.wake_tool_calls(100.into());
        }
        scheduler.run(runtime);
        assert_eq!(got_session.lock().unwrap()[1], expected);
    }
}

fn snapshot_suspension(sim: &Simulator<'_>, agent: &Agent) -> Option<Timestamp> {
    sim.store.snapshot()[&agent.id].unresolved_tool_calls[&"s".into()].suspended_until
}
