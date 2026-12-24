use super::{
    Component,
    bindings::{
        self,
        exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind},
        fleet::providers::{
            types::{
                Model, ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput,
                ModelProvenance, ModelResponse, ModelResponseChunk, ModelUsage, Recovery,
            },
            workers, workspace_access,
        },
    },
};
use wit_bindgen::StreamReader;

pub(super) async fn probe() -> Result<String, String> {
    let binding = workspace_access::open()
        .await
        .map_err(|error| error.message)?;
    let id = binding.context.id;
    for part in 0..5 {
        let mut forged = binding.clone();
        match part {
            0 => forged.context.workspace.name = "other:default".into(),
            1 => forged.context.workspace.config = r#"{"tampered":true}"#.into(),
            2 => forged.context.id.low ^= 1,
            3 => forged.context.agent_id.low ^= 1,
            _ => forged.directory = Some("elsewhere".into()),
        }
        let error = workspace_access::cancel(forged, "absent".into())
            .await
            .expect_err("forged binding was accepted");
        assert!(error.message.contains("binding does not match"));
    }
    workspace_access::cancel(binding, "absent".into())
        .await
        .map_err(|error| error.message)?;
    Ok(format!("{:016x}{:016x}", id.high, id.low))
}

const fn error(message: String) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message,
    }
}

const fn usage() -> ModelUsage {
    ModelUsage {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        context: 0,
    }
}

impl Guest for Component {
    async fn get(_: String) -> Result<Option<Model>, ModelsError> {
        assert!(workspace_access::open().await.is_err());
        Ok(None)
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn generate(
        context: ModelContext,
        _: Option<ModelContinuation>,
        _: Vec<ModelInput>,
    ) -> StreamReader<Result<ModelResponseChunk, ModelsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = async {
                let id = probe().await.map_err(error)?;
                super::count("workspace", format!("workspace:{id}").into_bytes())
                    .await
                    .map_err(error)?;
                Ok(ModelResponseChunk::ResponseEnd(ModelResponse {
                    output: Vec::new(),
                    usage: usage(),
                    provenance: ModelProvenance {
                        provider_id: "fixture".into(),
                        model_id: context.model.name,
                    },
                    continuation_token: Some(id),
                }))
            }
            .await;
            drop(writer.write_one(result).await);
        }));
        reader
    }

    async fn compact(
        _: ModelContext,
        _: Option<ModelContinuation>,
        input: Vec<ModelInput>,
        _: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        let id = probe().await.map_err(error)?;
        drop(
            workers::connect("workspace".into(), format!("workspace:{id}").into_bytes())
                .await
                .map_err(error)?,
        );
        Ok(ModelCompactionResponse {
            input,
            usage: usage(),
        })
    }
}
