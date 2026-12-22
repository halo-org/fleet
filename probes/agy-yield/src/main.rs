//! Run only via run.sh. Real Fleet scheduling, simulated storage, one synchronous lookup.

mod native;
mod provider;

use core::convert::Infallible;
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, EventPayload, JsonObject, Message,
    MessageMode, MessageOrigin, ModelInput, ModelOutput, Role, RoleTool, Tool, ToolCall,
    ToolContext, ToolEvent, ToolKey, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_simulator::{AgentSnapshot, Scheduler, Simulator, StoreSimulator};
use futures_util::{Stream, stream};
use provider::{Agy, Host, Request};
use serde_json::json;
use std::sync::Mutex;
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

struct Inventory<'s> {
    store: &'s StoreSimulator<'s>,
    case: String,
    queries: Mutex<Vec<String>>,
}

impl Inventory<'_> {
    fn snapshot(&self) -> AgentSnapshot {
        self.store.snapshot().remove(&1.into()).unwrap()
    }

    fn steer(&self) -> bool {
        matches!(self.case.as_str(), "steer" | "restart" | "lost")
    }
}

impl Tools for Inventory<'_> {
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
                description: Some("Part to SKU or SKU to stock".into()),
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
            let log = self.snapshot();
            let EventPayload::ModelResponse(response) = &log.events.last().unwrap().payload else {
                panic!()
            };
            let [ModelOutput::ToolCall(call)] = &response.output[..] else {
                panic!()
            };
            assert_eq!(call.id, context.call_id);
            assert_eq!(call.tool, ToolKey::Tool("stock".into()));
            assert_eq!(&call.input, input);
            assert!(!call.is_async);
            assert_eq!(
                response.continuation_token.as_deref(),
                Some(call.id.as_ref())
            );
            assert!(log.unresolved_tool_calls[&call.id].has_been_prepared);
            let query = input["query"].as_str().unwrap();
            println!(
                "Fleet committed and prepared {} -> execute {query}",
                call.id
            );
            self.queries.lock().unwrap().push(query.into());
            let text = if query == "gasket" {
                let queue = message(2, MessageMode::Queue, "QUEUE_MARK");
                self.store
                    .send_message("queue", context.agent_id, &queue)
                    .await
                    .unwrap();
                if self.steer() {
                    let steer = message(3, MessageMode::Steer, "STEER_MARK");
                    self.store
                        .send_message("steer", context.agent_id, &steer)
                        .await
                        .unwrap();
                }
                println!("Fleet pending: {:?}", self.snapshot().pending_messages);
                if self.case == "error" {
                    "No such part".to_string()
                } else {
                    let mut bytes = [0; 4];
                    getrandom::fill(&mut bytes).unwrap();
                    format!("SKU-{:08x}", u32::from_le_bytes(bytes))
                }
            } else {
                assert!(query.starts_with("SKU-"));
                format!("17 available for {query}")
            };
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

fn check_resume(inventory: &Inventory, request: &Request, log: &AgentSnapshot) {
    let [ModelInput::ToolResult(result), delta @ ..] = &request.input[..] else {
        panic!()
    };
    let cursor = request.continuation.as_ref().unwrap();
    assert_eq!(cursor.token, result.call_id.as_ref());
    assert!(log.unresolved_tool_calls.is_empty());
    assert_eq!(
        log.pending_messages,
        [message(2, MessageMode::Queue, "QUEUE_MARK")]
    );
    let count = inventory.queries.lock().unwrap().len();
    if inventory.steer() && count == 1 {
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
    let index = log.events.len() - 1 - delta.len();
    assert_eq!(
        log.events[index].payload,
        EventPayload::ToolResult(result.clone())
    );
    println!(
        "Fleet persisted result; generate token={} delta={:?}",
        cursor.token, request.input
    );
}

fn check_end(inventory: &Inventory, log: &AgentSnapshot) {
    let [.., answer, end, queue] = &log.events[..] else {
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
    let queries = inventory.queries.lock().unwrap();
    assert_eq!(queries[0], "gasket");
    let expected = if inventory.case == "error" {
        assert_eq!(queries.len(), 1);
        "Lookup failed: No such part".to_string()
    } else {
        assert_eq!(queries.len(), 2);
        let EventPayload::ToolResult(first) = &log.events[2].payload else {
            panic!()
        };
        assert_eq!(
            first.output.content,
            [ContentBlock::Text(queries[1].clone())]
        );
        format!("Answer: 17 available for {}", queries[1])
    };
    assert_eq!(response.output, [ModelOutput::Text(expected)]);
    assert_eq!(
        log.events.len(),
        4 + 2 * queries.len() + usize::from(inventory.steer())
    );
    println!("Fleet committed answer, Completed, then QUEUE_MARK (stopping before next job)");
}

#[derive(PartialEq, Eq)]
enum Stop {
    BeforeResume,
    AfterResume,
    NextTurn,
}

async fn drive(sim: &Simulator<'_>, inventory: &Inventory<'_>, host: &mut Host, stop: Stop) {
    let partition = sim.store.add_partition();
    let (sender, mut receiver) = mpsc::channel(1);
    let runtime = fleet_core::run(
        &sim.idle_handler,
        &sim.error_handler,
        sim.store.partition(partition),
        &sim.roles,
        Agy(sender),
        inventory,
    );
    tokio::pin!(runtime);
    loop {
        let generation = tokio::select! {
            () = &mut runtime => panic!("runtime stopped: {:?}", inventory.snapshot()),
            request = receiver.recv() => request.unwrap(),
        };
        let log = inventory.snapshot();
        if log
            .events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::TurnEnd(_)))
        {
            assert!(stop == Stop::NextTurn);
            check_end(inventory, &log);
            break;
        }
        if generation.request.continuation.is_some() {
            check_resume(inventory, &generation.request, &log);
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
                Stop::NextTurn => {}
            }
        }
        host.serve(generation);
    }
    sim.store.remove_partition(partition);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_suspensions();
    scheduler.disable_faults();
    let mut sim = Simulator::new(&scheduler, 0);
    let agent = Agent {
        id: 1.into(),
        role: configured("role"),
        extensions: JsonObject::new(),
    };
    sim.roles.insert(Role {
        name: agent.role.name.clone(),
        model: configured(provider::MODEL),
        system_prompt: "SYSTEM_MARK: Check gasket availability.".into(),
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
    let start = message(1, MessageMode::Queue, "START_MARK");
    sim.store
        .create_agent("create", &agent, Some(&start))
        .await
        .unwrap();
    let inventory = Inventory {
        store: &sim.store,
        case: std::env::args().nth(1).unwrap(),
        queries: Mutex::default(),
    };
    let mut host = Host::default();
    match inventory.case.as_str() {
        "restart" => drive(&sim, &inventory, &mut host, Stop::BeforeResume).await,
        "lost" => drive(&sim, &inventory, &mut host, Stop::AfterResume).await,
        _ => {}
    }
    drive(&sim, &inventory, &mut host, Stop::NextTurn).await;
}
