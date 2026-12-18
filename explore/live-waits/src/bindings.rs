//! Native imports for the unmodified replay module. No WASM or nested tool execution.
#![allow(dead_code, unused_imports)]
use crate::Host;
use std::sync::{Arc, Mutex};
#[derive(Clone)]
pub struct Run {
    pub host: Host,
    pub can_detach: bool,
    pub checkpoint: Arc<Mutex<Option<Vec<u8>>>>,
}
tokio::task_local! {pub static RUN: Run;}
pub mod exports {
    pub mod fleet {
        pub mod providers {
            pub mod tools {
                pub use crate::bindings::fleet::providers::types::ToolsError;
            }
        }
    }
}
pub mod fleet {
    pub mod providers {
        pub mod types {
            pub use fleet_core::{AgentId, Attachment, ContentBlock};
            #[derive(Clone)]
            pub enum ToolKey {
                Tool(String),
                Toolkit((String, String)),
            }
            #[derive(Debug)]
            pub enum Recovery {
                Never,
                Unknown,
            }
            #[derive(Debug)]
            pub struct ToolsError {
                pub recovery: Recovery,
                pub message: String,
            }
            pub struct ToolOutput {
                pub content: Vec<ContentBlock>,
                pub is_error: bool,
                pub structured_content: Option<String>,
            }
            pub struct Tool {
                pub name: String,
                pub description: Option<String>,
                pub is_async: bool,
                pub input_schema: String,
                pub output_schema: Option<String>,
                pub extensions: String,
            }
            #[derive(PartialEq)]
            pub enum ToolAccessErrorKind {
                BudgetExceeded,
                Conflict,
                ToolNotFound,
                ScopeClosed,
                Other,
            }
            pub struct ToolAccessError {
                pub kind: ToolAccessErrorKind,
                pub message: String,
                pub recovery: Recovery,
            }
        }
        pub mod tool_access {
            use super::types::*;
            pub struct AgentTool {
                pub key: ToolKey,
                pub definition: Tool,
                pub is_hidden: bool,
            }
            pub async fn list() -> Result<Vec<AgentTool>, ToolAccessError> {
                Ok(vec![])
            }
            pub async fn call(
                _: String,
                _: ToolKey,
                _: String,
            ) -> Result<ToolOutput, ToolAccessError> {
                unreachable!()
            }
        }
        pub mod call_state {
            use super::types::*;
            use crate::bindings::RUN;
            pub async fn get() -> Result<Option<Vec<u8>>, ToolAccessError> {
                Ok(RUN.with(|r| r.checkpoint.lock().unwrap().clone()))
            }
            pub async fn checkpoint(bytes: Vec<u8>) -> Result<(), ToolAccessError> {
                RUN.with(|r| *r.checkpoint.lock().unwrap() = Some(bytes));
                Ok(())
            }
        }
        pub mod agents {
            use super::types::*;
            use crate::bindings::RUN;
            use fleet_kit::Agents;
            pub use fleet_kit::AgentsErrorKind;
            use fleet_store::StoreError;
            pub struct AgentsError {
                pub kind: AgentsErrorKind,
                pub message: String,
            }
            impl From<StoreError> for AgentsError {
                fn from(e: StoreError) -> Self {
                    Self {
                        kind: fleet_core::Error::kind(&e),
                        message: e.to_string(),
                    }
                }
            }
            pub struct MessageId {
                pub high: u64,
                pub low: u64,
            }
            impl From<MessageId> for fleet_core::MessageId {
                fn from(id: MessageId) -> Self {
                    ((u128::from(id.high) << 64) | u128::from(id.low)).into()
                }
            }
            pub async fn send(
                key: String,
                agent: AgentId,
                content: Vec<ContentBlock>,
            ) -> Result<MessageId, AgentsError> {
                let id = u128::from(RUN.get().host.access().send(&key, agent, &content).await?);
                Ok(MessageId {
                    high: (id >> 64) as u64,
                    low: id as u64,
                })
            }
            pub async fn withdraw(key: String, id: MessageId) -> Result<(), AgentsError> {
                Ok(RUN.get().host.access().withdraw(&key, id.into()).await?)
            }
            pub async fn edit(
                key: String,
                id: MessageId,
                content: Vec<ContentBlock>,
            ) -> Result<(), AgentsError> {
                Ok(RUN
                    .get()
                    .host
                    .access()
                    .edit(&key, id.into(), &content)
                    .await?)
            }
            pub async fn consumed(id: MessageId) -> Result<bool, AgentsError> {
                let run = RUN.get();
                run.host
                    .consumed(id.into(), run.can_detach)
                    .await?
                    .ok_or_else(|| AgentsError {
                        kind: AgentsErrorKind::AccessDenied,
                        message: "Foreground wait would block the turn. Use a background task."
                            .into(),
                    })
            }
        }
    }
}
pub mod wasi {
    pub mod clocks {
        pub mod monotonic_clock {
            pub async fn wait_for(ns: u64) {
                tokio::time::sleep(std::time::Duration::from_nanos(ns)).await;
            }
        }
        pub mod system_clock {
            pub struct Time {
                pub seconds: i64,
                pub nanoseconds: u32,
            }
            pub fn now() -> Time {
                let d = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
                Time {
                    seconds: d.as_secs().try_into().unwrap(),
                    nanoseconds: d.subsec_nanos(),
                }
            }
        }
    }
}
