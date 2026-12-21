//! One pre-opened workspace shared by all calls to a worker.

use super::{WasmError, WasmRegistry};
use fleet_core::{Configured, ContentBlock, JsonObject, PromptContext, PromptOutput, Prompts as _};
use fleet_kit::{
    WorkspaceAccess, WorkspaceBinding, WorkspaceCommand, WorkspaceProcess, WorkspaceWrite,
    Workspaces as _,
};
use serde_json::{Value, json};

#[derive(Clone)]
pub(super) struct Fixed {
    pub registry: WasmRegistry,
    pub binding: WorkspaceBinding,
}

impl WorkspaceAccess for Fixed {
    type Error = WasmError;

    fn open(&self) -> impl Future<Output = Result<WorkspaceBinding, Self::Error>> + Send {
        core::future::ready(Ok(self.binding.clone()))
    }
    async fn read(
        &self,
        binding: &WorkspaceBinding,
        path: &str,
        limit: u64,
    ) -> Result<Vec<u8>, Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.read(&self.binding.context, path, limit).await
    }
    async fn write(
        &self,
        binding: &WorkspaceBinding,
        file: &WorkspaceWrite,
    ) -> Result<(), Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.write(&self.binding.context, file).await
    }
    async fn spawn(
        &self,
        binding: &WorkspaceBinding,
        retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry
            .spawn(&self.binding.context, retry, command)
            .await
    }
    async fn cancel(&self, binding: &WorkspaceBinding, id: &str) -> Result<(), Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.cancel(&self.binding.context, id).await
    }
}

pub(super) fn object(value: Value) -> JsonObject {
    let Value::Object(object) = value else {
        panic!("expected an object")
    };
    object
}

pub(super) async fn steps(registry: &WasmRegistry) {
    let context = PromptContext {
        prompt: Configured {
            name: "worker:session".into(),
            config: object(json!({"duplex": true})),
        },
        agent_id: 1.into(),
    };
    for (step, expected) in [(1, "challenge"), (2, "verified")] {
        let response = registry
            .render(&context, &object(json!({"step": step})))
            .await
            .unwrap();
        assert_eq!(
            response.output,
            [PromptOutput::Assistant(vec![ContentBlock::Text(
                expected.into()
            )])]
        );
    }
}
