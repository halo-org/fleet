//! Run only via run.sh. Real Fleet scheduling and storage, one synchronous tool.

mod native;
mod provider;

use core::convert::Infallible;
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, Event, EventPayload, JsonObject,
    Message, MessageMode, MessageOrigin, ModelInput, ModelOutput, Role, RoleTool,
    RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolKey, ToolName, ToolOutput,
    Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_simulator::{Scheduler, Simulator};
use fleet_store::Store;
use futures_util::{Stream, TryStreamExt as _, stream};
use provider::{Agy, Host, Request};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixStream,
};
use tokio::sync::mpsc;

fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

fn message(id: u128, mode: MessageMode, text: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(text.into())],
    }
}

struct Inventory {
    store: Store,
    case: String,
}

impl Inventory {
    async fn events(&self) -> Vec<Event> {
        let id = 1.into();
        let state = self.store.agent_state(id).await.unwrap().unwrap();
        let mut events: Vec<_> = self
            .store
            .events(id, state.latest_event.unwrap(), None)
            .try_collect()
            .await
            .unwrap();
        events.reverse();
        events
    }

    fn cold(&self) -> bool {
        matches!(self.case.as_str(), "cold" | "post" | "repeat")
    }

    fn steer_at(&self) -> Option<usize> {
        match self.case.as_str() {
            "steer" | "restart" | "lost" => Some(1),
            _ if self.cold() => Some(2),
            _ => None,
        }
    }
}

impl Tools for Inventory {
    type Error = Infallible;

    async fn load(
        &self,
        tools: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        assert_eq!(tools, [ToolName::from("inventory")]);
        let schema = json!({
            "type": "object", "properties": {"query": {"type": "string"}},
            "required": ["query"], "additionalProperties": false,
        });
        Ok((
            vec![Tool {
                name: "inventory".into(),
                description: Some(
                    if self.cold() {
                        "Part to SKU or reserve one unit by SKU"
                    } else {
                        "Part to SKU or SKU to stock"
                    }
                    .into(),
                ),
                input_schema: schema.as_object().unwrap().clone(),
                is_async: false,
                output_schema: None,
                extensions: JsonObject::new(),
            }],
            vec![],
        ))
    }

    fn execute(
        &self,
        context: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::once(async move {
            assert!(!retry);
            let events = self.events().await;
            let EventPayload::ModelResponse(response) = &events.last().unwrap().payload else {
                panic!()
            };
            let [ModelOutput::ToolCall(call)] = &response.output[..] else {
                panic!()
            };
            assert_eq!(call.id, context.call_id);
            assert_eq!(call.tool, ToolKey::Tool("stock".into()));
            assert_eq!(&call.input, input);
            assert!(!call.is_async);
            let token = response.continuation_token.as_ref().unwrap();
            assert_eq!(token.split_once('/').unwrap().1, call.id.as_ref());
            let query = input["query"].as_str().unwrap();
            println!(
                "Fleet committed and prepared {} -> execute {query}",
                call.id
            );
            let count = events
                .iter()
                .filter(|e| matches!(e.payload, EventPayload::ModelResponse(_)))
                .count();
            if count == 1 {
                assert_eq!(query, "gasket");
                let queue = message(2, MessageMode::Queue, "QUEUE_MARK");
                self.store
                    .send_message("queue", context.agent_id, &queue)
                    .await
                    .unwrap();
            } else {
                assert!(count == 2 || (self.case == "repeat" && count == 3));
                let EventPayload::ToolResult(first) = &events[2].payload else {
                    panic!()
                };
                assert_eq!(first.output.content, [ContentBlock::Text(query.into())]);
            }
            if self.steer_at() == Some(count) {
                let steer = message(3, MessageMode::Steer, "STEER_MARK");
                self.store
                    .send_message("steer", context.agent_id, &steer)
                    .await
                    .unwrap();
            }
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes).unwrap();
            let number = u32::from_le_bytes(bytes);
            let text = if self.case == "error" {
                "No such part".to_string()
            } else if count == 1 {
                format!("SKU-{number:08x}")
            } else if self.cold() {
                format!("Reserved one {query}, receipt {number:08x}")
            } else {
                format!("17 available for {query}")
            };
            let mut journal = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open("journal")
                .unwrap();
            writeln!(journal, "{}", json!([call.id.as_ref(), query, text])).unwrap();
            journal.sync_all().unwrap();
            Ok(ToolEvent::Output(ToolOutput {
                content: vec![ContentBlock::Text(text)],
                structured_content: None,
                is_error: self.case == "error",
            }))
        })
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

fn check_resume(inventory: &Inventory, request: &Request, events: &[Event]) -> usize {
    let [ModelInput::ToolResult(result), delta @ ..] = &request.input[..] else {
        panic!()
    };
    let cursor = request.continuation.as_ref().unwrap();
    let count = events
        .iter()
        .filter(|e| matches!(e.payload, EventPayload::ToolResult(_)))
        .count();
    if inventory.steer_at() == Some(count) {
        assert_eq!(
            events.last().unwrap().payload,
            EventPayload::Input(
                3.into(),
                MessageOrigin::Client,
                vec![ContentBlock::Text("STEER_MARK".into())]
            )
        );
        assert_eq!(
            delta,
            [ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("STEER_MARK".into())]
            )]
        );
    } else {
        assert!(delta.is_empty());
    }
    let index = events.len() - 1 - delta.len();
    let EventPayload::ModelResponse(response) = &events[index - 1].payload else {
        panic!()
    };
    assert_eq!(response.continuation_token.as_ref(), Some(&cursor.token));
    assert_eq!(
        events[index].payload,
        EventPayload::ToolResult(result.clone())
    );
    println!(
        "Fleet persisted result; generate token={} delta={:?}",
        cursor.token, request.input
    );
    count
}

fn check_end(inventory: &Inventory, events: &[Event]) {
    let [.., answer, end, queue] = events else {
        panic!()
    };
    assert_eq!(end.payload, EventPayload::TurnEnd(TurnEnd::Completed));
    assert_eq!(
        queue.payload,
        EventPayload::Input(
            2.into(),
            MessageOrigin::Client,
            vec![ContentBlock::Text("QUEUE_MARK".into())]
        )
    );
    let EventPayload::ModelResponse(response) = &answer.payload else {
        panic!()
    };
    assert_eq!(response.continuation_token, None);
    let count = match inventory.case.as_str() {
        "error" => 1,
        "repeat" => 3,
        _ => 2,
    };
    let journal = fs::read_to_string("journal").unwrap();
    println!("Execution journal:\n{journal}");
    let entries: Vec<[String; 3]> = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), count);
    let results: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), count);
    for (result, [id, _, text]) in results.iter().zip(&entries) {
        assert_eq!(result.call_id.as_ref(), id);
        assert_eq!(result.output.content, [ContentBlock::Text(text.clone())]);
    }
    if inventory.case == "repeat" {
        assert_ne!(entries[1][0], entries[2][0]);
        assert_eq!(entries[1][1], entries[2][1]);
    }
    let expected = if inventory.case == "error" {
        "Lookup failed: No such part".to_string()
    } else {
        format!("Answer: {}", entries.last().unwrap()[2])
    };
    assert_eq!(response.output, [ModelOutput::Text(expected)]);
    assert_eq!(
        events.len(),
        4 + 2 * count + usize::from(inventory.steer_at().is_some())
    );
    println!("Fleet committed answer, Completed, then QUEUE_MARK (stopping before next job)");
}

#[derive(PartialEq, Eq)]
enum Stop {
    BeforeResume,
    AfterResume,
    Crash,
    Unapproved,
    NextTurn,
}

async fn drive(sim: &Simulator<'_>, inventory: &Inventory, host: &mut Host, stop: Stop) {
    let (sender, mut receiver) = mpsc::channel(1);
    let runtime = fleet_core::run(
        &sim.idle_handler,
        &sim.error_handler,
        &inventory.store,
        &sim.roles,
        Agy(sender),
        inventory,
    );
    tokio::pin!(runtime);
    loop {
        let generation = tokio::select! {
            () = &mut runtime => panic!("runtime stopped"),
            request = receiver.recv() => request.unwrap(),
        };
        let log = inventory.events().await;
        if log
            .iter()
            .any(|e| matches!(e.payload, EventPayload::TurnEnd(_)))
        {
            assert!(stop == Stop::NextTurn);
            check_end(inventory, &log);
            break;
        }
        if let Some(cursor) = &generation.request.continuation {
            let count = check_resume(inventory, &generation.request, &log);
            match stop {
                Stop::BeforeResume => {
                    println!("Drop runtime and Models client before answering MCP");
                    break;
                }
                Stop::AfterResume => {
                    host.serve(generation);
                    println!("Drop runtime and unread reply before Fleet commits next call");
                    break;
                }
                Stop::Unapproved => {
                    assert_eq!(count, 2);
                    host.serve(generation);
                    runtime.await;
                    let state = inventory
                        .store
                        .agent_state(1.into())
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(state.is_stalled && state.has_pending_messages);
                    assert_eq!(inventory.events().await, log);
                    println!("Fleet stalled without approval; event log unchanged");
                    break;
                }
                Stop::Crash if count == 2 => {
                    let mut gate = UnixStream::connect("crash.sock").unwrap();
                    writeln!(gate, "{}", json!([host.held_pid(), cursor.token])).unwrap();
                    let mut ack = [0];
                    gate.read_exact(&mut ack).unwrap();
                    assert_eq!(ack, *b"+");
                }
                _ => {}
            }
        }
        host.serve(generation);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_suspensions();
    scheduler.disable_faults();
    let mut sim = Simulator::new(&scheduler, 0);
    let mut args = std::env::args().skip(1);
    let inventory = Inventory {
        store: Store::open("fleet.redb").unwrap(),
        case: args.next().unwrap(),
    };
    let agent = Agent {
        id: 1.into(),
        role: configured("role"),
        extensions: JsonObject::new(),
    };
    sim.roles.insert(Role {
        name: agent.role.name.clone(),
        model: configured(provider::MODEL),
        system_prompt: if inventory.cold() {
            "SYSTEM_MARK: Look up gasket and reserve one unit."
        } else {
            "SYSTEM_MARK: Check gasket availability."
        }
        .into(),
        tools: [(
            "stock".into(),
            RoleTool {
                tool: configured("inventory"),
                is_hidden: false,
            },
        )]
        .into(),
        toolkits: Default::default(),
        parameters: Default::default(),
        compaction: None,
        extensions: JsonObject::new(),
    });
    if let Some(option) = args.next() {
        if option == "--restart" {
            return drive(&sim, &inventory, &mut Host::default(), Stop::Unapproved).await;
        }
        assert_eq!(option, "--resume");
        let mut host = Host::recover(args.next().unwrap().into());
        inventory
            .store
            .resume_agent("resume", agent.id)
            .await
            .unwrap();
        drive(&sim, &inventory, &mut host, Stop::NextTurn).await;
        return;
    }
    let start = message(1, MessageMode::Queue, "START_MARK");
    inventory
        .store
        .create_agent("create", &agent, Some(&start))
        .await
        .unwrap();
    let mut host = Host::default();
    match inventory.case.as_str() {
        _ if inventory.cold() => return drive(&sim, &inventory, &mut host, Stop::Crash).await,
        "restart" => drive(&sim, &inventory, &mut host, Stop::BeforeResume).await,
        "lost" => drive(&sim, &inventory, &mut host, Stop::AfterResume).await,
        _ => {}
    }
    drive(&sim, &inventory, &mut host, Stop::NextTurn).await;
}
