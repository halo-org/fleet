//! Real runtime and simulator store; scripted foreign provider and loopback Claude.

use fleet_core::{
    Agent, ClientStore as _, Configured, ContentBlock, EventPayload, JsonObject, Message,
    MessageMode, MessageOrigin, Model, ModelCompaction, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelOutput, ModelProvenance, ModelProviderToolCall,
    ModelResponse, ModelResponseChunk, ModelUsage, Models, ModelsErrorKind, RoleCompaction,
    TurnEnd,
};
use fleet_simulator::{Scheduler, Simulator};
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use std::{fmt, process::Command, sync::Mutex};

const CLAUDE: &str = "claude-sonnet-4-6";
const USAGE: ModelUsage = ModelUsage {
    input: 40,
    output: 35,
    cache_read: 0,
    cache_write: 0,
    context: 75,
};

#[derive(Debug)]
struct Failure(ModelsErrorKind);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Failure {}

impl fleet_core::Error<ModelsErrorKind> for Failure {
    fn kind(&self) -> ModelsErrorKind {
        self.0
    }
}

fn source(context: &ModelContext) -> ModelProvenance {
    let model = context.model.name.as_ref();
    ModelProvenance {
        provider_id: if model == CLAUDE { "claude" } else { "other" }.into(),
        model_id: model.into(),
    }
}

fn visible(input: &[ModelInput]) -> Result<Value, Failure> {
    input
        .iter()
        .map(|item| {
            Ok(match item {
                ModelInput::User(MessageOrigin::Client, blocks) => {
                    let [ContentBlock::Text(text)] = blocks.as_slice() else {
                        panic!()
                    };
                    json!({"client": text})
                }
                ModelInput::Assistant(_, output) => {
                    let blocks = output
                        .iter()
                        .map(|b| match b {
                            ModelOutput::Text(text) => json!(text),
                            ModelOutput::ProviderToolCall(call) => json!({"search": call.content}),
                            _ => panic!("unexpected output: {b:?}"),
                        })
                        .collect::<Vec<_>>();
                    json!({"assistant": blocks})
                }
                ModelInput::Compaction(_, state) => {
                    let Some(summary) = &state.content else {
                        return Err(Failure(ModelsErrorKind::InvalidCompaction));
                    };
                    json!({"summary": summary})
                }
                _ => panic!("unexpected input: {item:?}"),
            })
        })
        .collect()
}

fn query(
    context: &ModelContext,
    token: Option<&str>,
    history: Value,
    prompt: &str,
) -> Result<Value, Failure> {
    let request = json!({
        "model": context.model.name.as_ref(),
        "system": context.system_prompt,
        "resume": token,
        "history": history,
        "prompt": prompt,
    });
    let output = Command::new("sh")
        .args(["isolated.sh", "worker.mjs"])
        .arg(request.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    match response.as_str() {
        Some("lost") => Err(Failure(ModelsErrorKind::InvalidContinuation)),
        Some("overflow") => Err(Failure(ModelsErrorKind::ContextTooLong)),
        _ => Ok(response),
    }
}

fn generate(
    context: &ModelContext,
    continuation: Option<&ModelContinuation>,
    input: &[ModelInput],
) -> Result<ModelResponseChunk, Failure> {
    let provenance = source(context);
    if continuation.is_some_and(|token| token.provenance != provenance) {
        assert_eq!(input.len(), 1);
        return Err(Failure(ModelsErrorKind::InvalidContinuation));
    }
    let (last, history) = input.split_last().unwrap();
    let ModelInput::User(MessageOrigin::Client, content) = last else {
        panic!()
    };
    let [ContentBlock::Text(prompt)] = content.as_slice() else {
        panic!()
    };
    let prompt = prompt.as_str();
    let mut usage = USAGE;
    let mut output = Vec::new();
    let token = if provenance.model_id == CLAUDE {
        let token = continuation.map(|c| c.token.as_str());
        let result = query(context, token, visible(history)?, prompt)?;
        if prompt == "FOURTH" {
            usage.context = 500;
        }
        output.push(ModelOutput::Text(result["answer"].as_str().unwrap().into()));
        result["session"].as_str().unwrap().into()
    } else {
        assert!(continuation.is_none());
        match prompt {
            "FIRST" => {
                assert!(history.is_empty());
                output.push(ModelOutput::ProviderToolCall(ModelProviderToolCall {
                    call_id: "s1".into(),
                    name: "search".into(),
                    content: Some("FOUND".into()),
                    payload: "PRIVATE".into(),
                }));
                usage.context = 500;
            }
            "SECOND" => assert!(
                matches!(history, [ModelInput::Compaction(_, state)] if state.content.is_none())
            ),
            "SIXTH" => assert_eq!(
                visible(history)?,
                json!([
                    {"summary": "SUMMARY_3"},
                    {"client": "FIFTH"},
                    {"assistant": ["ANSWER_5"]}
                ])
            ),
            _ => panic!("unexpected prompt: {prompt}"),
        }
        output.push(ModelOutput::Text(format!("reply {prompt}")));
        "PRIVATE_TOKEN".into()
    };
    Ok(ModelResponseChunk::ResponseEnd(ModelResponse {
        output,
        usage,
        provenance,
        continuation_token: Some(token),
    }))
}

#[derive(Default)]
struct Providers {
    errors: Mutex<Vec<ModelsErrorKind>>,
}

impl Models for Providers {
    type Error = Failure;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Failure> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 200_000,
            compaction_threshold: 150_000,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Failure>> + Send {
        let response = generate(context, continuation, input);
        if let Err(error) = &response {
            self.errors.lock().unwrap().push(error.0);
        }
        stream::iter([response])
    }

    async fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, Failure> {
        let provenance = source(context);
        let mut state = ModelCompaction {
            content: None,
            redacted_content: None,
            attestation: None,
        };
        let mut replacement = Vec::new();
        if provenance.model_id == CLAUDE {
            let prefix = match input.split_last() {
                Some((latest @ ModelInput::User(MessageOrigin::Client, _), prefix)) => {
                    replacement.push(latest.clone());
                    prefix
                }
                _ => input,
            };
            let token = continuation.map(|c| c.token.as_str());
            let result = query(context, token, visible(prefix)?, instructions.unwrap())
                .inspect_err(|error| self.errors.lock().unwrap().push(error.0))?;
            state.content = Some(result["answer"].as_str().unwrap().into());
        } else {
            assert_eq!(continuation.unwrap().token, "PRIVATE_TOKEN");
            assert!(input.is_empty());
            state.redacted_content = Some("PRIVATE_STATE".into());
        }
        replacement.insert(0, ModelInput::Compaction(provenance, state));
        Ok(ModelCompactionResponse {
            input: replacement,
            usage: USAGE,
        })
    }
}

#[test]
fn switch_after_an_opaque_checkpoint_then_lose_the_claude_session() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut sim = Simulator::new(&scheduler, 0);
    let partition = sim.store.add_partition();
    let providers = Providers::default();
    let mut role = sim.roles.role(&sim.roles.role_names()[0]).unwrap().clone();
    role.tools.clear();
    role.compaction = Some(RoleCompaction {
        threshold: Some(500),
        instructions: Some("Summarize. Keep IDs.".into()),
    });
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: role.name.clone(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    for (id, model, prompt) in [
        (1, "other", "FIRST"),
        (2, "other", "SECOND"),
        (3, CLAUDE, "THIRD"),
        (4, CLAUDE, "FOURTH"),
        (5, CLAUDE, "FIFTH"),
        (6, "other", "SIXTH"),
    ] {
        role.model.name = model.into();
        role.system_prompt = format!("policy {model}");
        sim.roles.insert(role.clone());
        let message = Message {
            id: id.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![ContentBlock::Text(prompt.into())],
        };
        scheduler.run(async {
            if id == 1 {
                sim.store
                    .create_agent("create", &agent, Some(&message))
                    .await
                    .unwrap();
            } else {
                sim.store
                    .send_message(prompt, agent.id, &message)
                    .await
                    .unwrap();
            }
            fleet_core::run(
                &sim.idle_handler,
                &sim.error_handler,
                sim.store.partition(partition),
                &sim.roles,
                &providers,
                &sim.tools,
            )
            .await;
        });
    }
    assert_eq!(
        providers.errors.into_inner().unwrap(),
        [
            ModelsErrorKind::InvalidContinuation,
            ModelsErrorKind::InvalidCompaction,
            ModelsErrorKind::InvalidContinuation,
            ModelsErrorKind::ContextTooLong,
            ModelsErrorKind::ContextTooLong,
            ModelsErrorKind::InvalidContinuation,
            ModelsErrorKind::InvalidContinuation,
        ]
    );
    let events = sim.store.snapshot().remove(&agent.id).unwrap().events;
    let trace = events
        .iter()
        .map(|event| match &event.payload {
            EventPayload::Input(..) => "input",
            EventPayload::ModelResponse(_) => "answer",
            EventPayload::TurnEnd(TurnEnd::Completed) => "end",
            EventPayload::Compaction(c) => {
                let ModelInput::Compaction(_, state) = &c.input[0] else {
                    panic!()
                };
                state.content.as_deref().unwrap_or("opaque")
            }
            _ => panic!("unexpected event: {event:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        trace,
        [
            "input",
            "answer",
            "end",
            "opaque",
            "input",
            "answer",
            "end",
            "input",
            "SUMMARY_1",
            "answer",
            "end",
            "input",
            "SUMMARY_2",
            "answer",
            "end",
            "SUMMARY_3",
            "input",
            "answer",
            "end",
            "input",
            "answer",
            "end",
        ]
    );
}
