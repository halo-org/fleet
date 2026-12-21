//! One private agent, one writer. Reopen the store for each UI or hook operation.

use fleet_core::{
    Agent, ClientStore as _, Configured, ContentBlock, EventPayload, Message, MessageMode,
    MessageOrigin, RuntimeStore as _,
};
use fleet_store::Store;
use futures_util::TryStreamExt as _;
use serde_json::json;

fn message(id: u128, mode: MessageMode, text: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(text.into())],
    }
}

fn main() {
    futures_executor::block_on(run());
}

async fn run() {
    let mut args = std::env::args().skip(1);
    let store = Store::open(args.next().unwrap()).unwrap();
    let op = args.next().unwrap();
    let id = 1.into();
    match op.as_str() {
        "start" => {
            let agent = Agent {
                id,
                role: Configured {
                    name: "native".into(),
                    config: Default::default(),
                },
                extensions: Default::default(),
            };
            let task = message(1, MessageMode::Queue, "START_MARK");
            store
                .create_agent("start", &agent, Some(&task))
                .await
                .unwrap();
        }
        "send" => {
            for input in [
                message(2, MessageMode::Steer, "Adjust course"),
                message(3, MessageMode::Queue, "QUEUE_MARK"),
                message(4, MessageMode::Steer, "Adjust course"),
            ] {
                store
                    .send_message(&input.id.to_string(), id, &input)
                    .await
                    .unwrap();
            }
        }
        "pull" | "next" | "inspect" => {}
        _ => panic!("unexpected operation {op}"),
    }
    let before = store.agent_state(id).await.unwrap().unwrap().latest_event;
    if matches!(op.as_str(), "start" | "pull" | "next") {
        let allow_queued = op != "pull";
        store
            .consume_messages(id, before, allow_queued)
            .await
            .unwrap();
    }
    let state = store.agent_state(id).await.unwrap().unwrap();
    let mut events: Vec<_> = store
        .events(id, state.latest_event.unwrap(), None)
        .try_collect()
        .await
        .unwrap();
    events.reverse();
    let mut history = Vec::new();
    let mut new = Vec::new();
    for event in events {
        let EventPayload::Input(mid, MessageOrigin::Client, content) = event.payload else {
            panic!("expected client input");
        };
        let [ContentBlock::Text(text)] = content.as_slice() else {
            panic!("only single text blocks are supported");
        };
        let input = json!([u128::from(mid), text]);
        if Some(event.cursor) > before {
            new.push(input.clone());
        }
        history.push(input);
    }
    let pending = state.has_pending_messages;
    println!(
        "{}",
        json!({"new": new, "history": history, "pending": pending})
    );
}
