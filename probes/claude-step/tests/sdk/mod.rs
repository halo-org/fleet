//! Test-only Models adapter. Each generation forks a private, immutable checkpoint.

mod controls;

use core::{convert::Infallible, time::Duration};
use fleet_core::{
    ContentBlock, MessageOrigin, Model, ModelCompactionResponse, ModelContext, ModelContinuation,
    ModelInput, ModelName, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk,
    ModelUsage, Models, ToolCall, ToolCallId, ToolKey,
};
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use std::{collections::BTreeSet, process::Stdio};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt as _,
    process::Command,
    sync::{Mutex, Notify},
    time,
};

pub struct Claude {
    home: TempDir,
    state: Mutex<State>,
    pub pause_before_yield: Option<usize>,
    pub paused: Notify,
}

struct State {
    checkpoints: Vec<Checkpoint>,
    script: std::vec::IntoIter<(Vec<Value>, Vec<Value>)>,
}

#[derive(Clone, Default)]
struct Checkpoint {
    parent: String,
    session: String,
    cursor: String,
    history: Vec<ModelInput>,
    seen: BTreeSet<ToolCallId>,
    pending: BTreeSet<ToolCallId>,
    wire: Vec<Value>,
}

impl Claude {
    pub fn new(script: Vec<(Vec<Value>, Vec<Value>)>) -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            pause_before_yield: None,
            paused: Notify::new(),
            state: Mutex::new(State {
                checkpoints: vec![],
                script: script.into_iter(),
            }),
        }
    }

    pub async fn finish(&self) {
        assert_eq!(self.state.lock().await.script.len(), 0);
    }
}

impl Models for Claude {
    type Error = Infallible;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Infallible> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 200_000,
            compaction_threshold: 180_000,
            extensions: Default::default(),
        }))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Infallible>> + Send {
        stream::once(async move {
            let mut state = self.state.lock().await;
            let response = state.step(&self.home, context, continuation, input).await;
            if self.pause_before_yield == Some(state.checkpoints.len()) {
                self.paused.notify_one();
                core::future::pending::<()>().await;
            }
            Ok(ModelResponseChunk::ResponseEnd(response))
        })
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Infallible> {
        unreachable!()
    }
}

impl State {
    async fn step(
        &mut self,
        home: &TempDir,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> ModelResponse {
        let provenance = ModelProvenance {
            provider_id: "sdk-probe".into(),
            model_id: context.model.name.to_string(),
        };
        let mut fork = Checkpoint::default();
        if let Some(c) = continuation {
            assert_eq!(c.provenance, provenance);
            fork = self
                .checkpoints
                .iter()
                .find(|p| p.session == c.token)
                .unwrap()
                .clone();
        }
        let offset = fork.history.len();
        let mut history = fork.history.clone();
        history.extend_from_slice(input);
        while history[fork.history.len()..]
            .iter()
            .any(|i| matches!(i, ModelInput::Assistant(..)))
        {
            let mut children = self
                .checkpoints
                .iter()
                .filter(|p| p.parent == fork.session && history.starts_with(&p.history));
            let child = children.next().expect("missing replay checkpoint");
            assert!(children.next().is_none(), "ambiguous replay checkpoint");
            fork = child.clone();
        }
        let delta = &history[fork.history.len()..];
        let content = fork.project(delta);
        let tools = context
            .tools
            .iter()
            .map(|t| match &t.key {
                ToolKey::Tool(name) => name.as_ref(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        let (expected, reply) = self.script.next().expect("unexpected generation");
        assert_eq!(content, expected);
        let previous = (!fork.session.is_empty())
            .then(|| json!({"session": fork.session, "cursor": fork.cursor}));
        let command = json!({
            "previous": previous, "content": content, "tools": tools,
            "model": provenance.model_id, "system": context.system_prompt, "reply": reply,
        });
        let result = invoke(home, command).await;
        assert!(result["error"].is_null(), "{result:#}");
        fork.wire.push(json!({"role":"user", "content":expected}));
        assert_eq!(result["requests"], json!([fork.wire]));
        assert_eq!(result["blocks"], json!(reply));
        fork.wire.push(json!({"role":"assistant", "content":reply}));
        fork.parent = fork.session;
        fork.session = result["session"].as_str().unwrap().into();
        fork.cursor = result["cursor"].as_str().unwrap().into();
        assert!(
            self.checkpoints
                .iter()
                .all(|p| p.session != fork.session && p.cursor != fork.cursor)
        );
        eprintln!(
            "offset={offset} fork={} one request: {}",
            fork.history.len(),
            json!(content)
        );
        let output = proposals(context, &result["blocks"]);
        for block in &output {
            if let ModelOutput::ToolCall(call) = block {
                assert!(fork.seen.insert(call.id.clone()), "reused ID {}", call.id);
            }
        }
        history.push(ModelInput::Assistant(provenance.clone(), output.clone()));
        fork.history = history;
        let continuation_token = Some(fork.session.clone());
        self.checkpoints.push(fork);
        ModelResponse {
            output,
            provenance,
            continuation_token,
            usage: ModelUsage {
                input: 40,
                output: 35,
                cache_read: 0,
                cache_write: 0,
                context: 75,
            },
        }
    }
}

impl Checkpoint {
    fn project(&mut self, delta: &[ModelInput]) -> Vec<Value> {
        let mut open: Vec<_> = match self.history.last() {
            Some(ModelInput::Assistant(_, blocks)) => blocks
                .iter()
                .filter_map(|b| match b {
                    ModelOutput::ToolCall(call) => Some(call),
                    _ => None,
                })
                .collect(),
            None => vec![],
            _ => unreachable!(),
        };
        let mut results = vec![];
        let mut messages = vec![];
        for item in delta {
            match item {
                ModelInput::User(MessageOrigin::Client, content) => {
                    messages.push(say(text(content)))
                }
                ModelInput::ToolCallDetached(r) | ModelInput::ToolResult(r) => {
                    let id = &r.call_id;
                    let value = text(&r.output.content);
                    if let Some(index) = open.iter().position(|c| c.id == *id) {
                        open.remove(index);
                        if matches!(item, ModelInput::ToolCallDetached(_)) {
                            assert!(self.pending.insert(id.clone()));
                        }
                        results.push(result(id.as_ref(), value, r.output.is_error));
                    } else {
                        assert!(
                            matches!(item, ModelInput::ToolResult(_)) && self.pending.remove(id)
                        );
                        messages.push(say(&json!({
                            "fleet_late_result": id.as_ref(), "content": value, "is_error": r.output.is_error,
                        }).to_string()));
                    }
                }
                _ => panic!("unmatched history: {item:?}"),
            }
        }
        for call in open {
            assert!(call.is_async && self.pending.insert(call.id.clone()));
            results.push(result(
                call.id.as_ref(),
                "Fleet: pending, not a final result",
                false,
            ));
        }
        results.extend(messages);
        results
    }
}

fn proposals(context: &ModelContext, blocks: &Value) -> Vec<ModelOutput> {
    blocks
        .as_array()
        .unwrap()
        .iter()
        .map(|block| match block["type"].as_str().unwrap() {
            "text" => ModelOutput::Text(block["text"].as_str().unwrap().into()),
            "tool_use" => {
                let alias = block["name"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("mcp__fleet__")
                    .unwrap();
                let key = ToolKey::Tool(alias.into());
                let tool = context.tools.iter().find(|tool| tool.key == key).unwrap();
                ModelOutput::ToolCall(ToolCall {
                    id: block["id"].as_str().unwrap().into(),
                    tool: key,
                    input: block["input"].as_object().unwrap().clone(),
                    is_async: tool.is_async,
                })
            }
            _ => panic!("unexpected block: {block}"),
        })
        .collect()
}

async fn invoke(home: &TempDir, command: Value) -> Value {
    assert_eq!(
        std::env::var("FLEET_DISPOSABLE").as_deref(),
        Ok("1"),
        "use isolate.sh"
    );
    let mut child = Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/messages.mjs"))
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("FLEET_DISPOSABLE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(command.to_string().as_bytes())
        .await
        .unwrap();
    let output = time::timeout(Duration::from_secs(40), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

pub fn text(content: &[ContentBlock]) -> &str {
    let [ContentBlock::Text(text)] = content else {
        panic!("{content:?}")
    };
    text
}

pub fn say(text: &str) -> Value {
    json!({"type":"text", "text":text})
}

pub fn result(id: &str, content: &str, error: bool) -> Value {
    json!({"type":"tool_result", "tool_use_id":id, "content":content, "is_error":error})
}

pub fn call(id: &str, name: &str, input: Value) -> Value {
    json!({"type":"tool_use", "id":id, "name":format!("mcp__fleet__{name}"), "input":input})
}
