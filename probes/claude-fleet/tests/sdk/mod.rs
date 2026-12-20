//! One live worker, one agent, one proposal batch. Unexpected input fails the test.

use core::convert::Infallible;
use fleet_core::{
    ContentBlock, Model, ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput,
    ModelName, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk, ModelUsage, Models,
    ToolCall, ToolKey,
};
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt as _, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
};

pub struct Claude(Mutex<Worker>);

struct Worker {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    _home: TempDir,
    history: Vec<ModelInput>,
    waiting: Vec<ToolCall>,
    endpoint: Option<Value>,
    step: u64,
}

impl Claude {
    pub fn start(scenario: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/worker.mjs"))
            .arg(scenario)
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Self(Mutex::new(Worker {
            child,
            stdout,
            _home: home,
            history: vec![],
            waiting: vec![],
            endpoint: None,
            step: 0,
        }))
    }

    pub async fn finish(&self) {
        let mut worker = self.0.lock().await;
        assert!(worker.waiting.is_empty());
        assert!(worker.child.wait().await.unwrap().success());
        assert!(worker.stdout.next_line().await.unwrap().is_none());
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
            let mut worker = self.0.lock().await;
            let response = worker.step(context, continuation, input).await;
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

impl Worker {
    async fn step(
        &mut self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> ModelResponse {
        let provenance = ModelProvenance {
            provider_id: "sdk-probe".into(),
            model_id: context.model.name.to_string(),
        };
        let command = self.command(context, &provenance, continuation, input);
        if self.endpoint.is_none() {
            let line = self.stdout.next_line().await.unwrap().unwrap();
            self.endpoint = Some(serde_json::from_str(&line).unwrap());
        }
        let endpoint = self.endpoint.as_ref().unwrap();
        self.step += 1;
        let step = self.step;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = |body: Value| {
            client
                .post(endpoint["url"].as_str().unwrap())
                .bearer_auth(endpoint["secret"].as_str().unwrap())
                .header("connection", "close")
                .body(body.to_string())
                .send()
        };
        let body = json!({"command":command,"step":step});
        // Lose the first connection after admission. Also drop a delivery of actual MCP results.
        if step <= 2 {
            let mut lost = post(body.clone()).await.unwrap();
            assert!(lost.status().is_success());
            let bytes = lost.chunk().await.unwrap().unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("accepted"));
            drop(lost);
            assert_eq!(
                post(json!({"command":{},"step":step}))
                    .await
                    .unwrap()
                    .status(),
                409
            );
        }
        let response = post(body.clone()).await.unwrap();
        assert!(response.status().is_success());
        let bytes = response.bytes().await.unwrap();
        let frames = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(frames[0]["accepted"], step);
        if step > 1 {
            assert!(frames.iter().any(|f| f.get("preview").is_some()));
        }
        assert_eq!(post(body).await.unwrap().bytes().await.unwrap(), bytes);
        let blocks = serde_json::from_value(frames.last().unwrap()["blocks"].clone()).unwrap();
        let output = self.proposals(context, blocks);
        self.history
            .push(ModelInput::Assistant(provenance.clone(), output.clone()));
        ModelResponse {
            output,
            provenance,
            continuation_token: Some(self.history.len().to_string()),
            usage: ModelUsage {
                input: 40,
                output: 35,
                cache_read: 0,
                cache_write: 0,
                context: 75,
            },
        }
    }

    fn command(
        &mut self,
        context: &ModelContext,
        provenance: &ModelProvenance,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> Value {
        let mut command = json!({});
        let offset = match continuation {
            Some(c) => {
                assert_eq!(&c.provenance, provenance);
                c.token.parse::<usize>().unwrap()
            }
            None => {
                assert!(self.history.is_empty());
                command["model"] = json!(provenance.model_id);
                command["system"] = json!(context.system_prompt);
                command["background"] = json!(
                    context
                        .tools
                        .iter()
                        .filter(|t| t.is_async)
                        .map(|t| {
                            let ToolKey::Tool(name) = &t.key else {
                                unreachable!()
                            };
                            format!("mcp__fleet__{name}")
                        })
                        .collect::<Vec<_>>()
                );
                command["tools"] = json!(
                    context
                        .tools
                        .iter()
                        .map(|tool| {
                            let ToolKey::Tool(name) = &tool.key else {
                                unreachable!()
                            };
                            name.as_ref()
                        })
                        .collect::<Vec<_>>()
                );
                0
            }
        };
        // Core can select an older continuation to keep a detach visible.
        let seen = &self.history[offset..];
        let delta = input.strip_prefix(seen).expect("worker history diverged");
        eprintln!(
            "Fleet offset={offset} already applied={} delta={delta:?}",
            seen.len()
        );
        self.history.extend_from_slice(delta);
        let waiting = std::mem::take(&mut self.waiting);
        for item in delta {
            match item {
                ModelInput::User(_, content) => {
                    assert!(command["user"].is_null());
                    command["user"] = json!(text(content));
                }
                ModelInput::ToolResult(result) | ModelInput::ToolCallDetached(result) => {
                    let id = result.call_id.as_ref();
                    let value = text(&result.output.content);
                    if waiting.iter().any(|call| call.id == result.call_id) {
                        command["replies"][id] =
                            json!({"text": value, "error": result.output.is_error});
                    } else {
                        assert!(matches!(item, ModelInput::ToolResult(_)));
                        assert!(command["user"].is_null());
                        assert!(!result.output.is_error);
                        command["user"] = json!(format!("Fleet result {id}: {value}"));
                    }
                }
                _ => panic!("unexpected input: {item:?}"),
            }
        }
        for call in waiting {
            let id = call.id.as_ref();
            if command["replies"][id].is_null() {
                assert!(call.is_async);
                command["replies"][id] = json!({"text": "pending", "error": false});
            }
        }

        command
    }

    fn proposals(&mut self, context: &ModelContext, blocks: Vec<Value>) -> Vec<ModelOutput> {
        let mut output = vec![];
        for block in blocks {
            match block["type"].as_str().unwrap() {
                "text" => output.push(ModelOutput::Text(block["text"].as_str().unwrap().into())),
                "tool_use" => {
                    let alias = block["name"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("mcp__fleet__")
                        .unwrap();
                    let key = ToolKey::Tool(alias.into());
                    let tool = context.tools.iter().find(|tool| tool.key == key).unwrap();
                    let call = ToolCall {
                        id: block["id"].as_str().unwrap().into(),
                        tool: key,
                        input: block["input"].as_object().unwrap().clone(),
                        is_async: tool.is_async,
                    };
                    self.waiting.push(call.clone());
                    output.push(ModelOutput::ToolCall(call));
                }
                _ => panic!("unexpected block: {block}"),
            }
        }
        if self.waiting.iter().all(|call| call.is_async) {
            self.waiting.clear(); // Native batch stopped with proposal receipts.
        }
        output
    }
}

pub fn text(content: &[ContentBlock]) -> &str {
    let [ContentBlock::Text(text)] = content else {
        panic!("{content:?}")
    };
    text
}
