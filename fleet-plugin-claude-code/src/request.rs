use crate::{
    Config, ModelsError, Writer,
    bindings::{
        self,
        fleet::providers::{
            types::{ModelContext, ModelContinuation, ModelInput, ModelResponse},
            workers,
        },
    },
    response::Response,
};
use wit_bindgen::StreamResult;

pub async fn run(
    context: &ModelContext,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
    instructions: Option<&str>,
    mut writer: Option<&mut Writer>,
) -> Result<ModelResponse, ModelsError> {
    let raw = crate::configuration::get();
    let config = Config::load(&raw)?;
    if !config
        .models
        .iter()
        .any(|model| model.name == context.model.name)
    {
        return Err(crate::error("Claude model not configured"));
    }
    let provider = format!("claude:{}", config.provider_id);
    let request =
        crate::input::request(context, &provider, &raw, continuation, input, instructions).await?;
    if request.len() > 64 * 1024 * 1024 {
        return Err(crate::error("Claude request too large"));
    }
    let id = context.agent_id;
    let key = format!("{:016x}{:016x}", id.high, id.low);
    let connection = workers::connect(key, Vec::new())
        .await
        .map_err(crate::error)?;
    let mut output = connection.read().map_err(crate::error)?;
    let (mut tx, rx) = bindings::wit_stream::new();
    let written = connection.write(rx).map_err(crate::error)?;
    let send = async move {
        let remaining = tx.write_all(request).await;
        drop(tx);
        written.await.map_err(crate::error)?;
        if remaining.is_empty() {
            Ok(())
        } else {
            Err(crate::error("Claude request interrupted"))
        }
    };
    let receive = async {
        let mut line = Vec::new();
        let mut response = Response::default();
        loop {
            let (status, bytes) = output.data.read(Vec::with_capacity(64 * 1024)).await;
            for part in bytes.split_inclusive(|byte| *byte == b'\n') {
                line.extend_from_slice(part);
                if line.ends_with(b"\n") {
                    let chunk = response.push(&line, &context.tools, &provider)?;
                    line.clear();
                    if let (Some(chunk), Some(writer)) = (chunk, writer.as_deref_mut())
                        && writer.write_one(Ok(chunk)).await.is_some()
                    {
                        return Err(crate::error("Claude stream closed"));
                    }
                }
            }
            if matches!(status, StreamResult::Dropped) {
                output.result.await.map_err(crate::error)?;
                if !line.is_empty() {
                    return Err(crate::error("partial Claude adapter frame"));
                }
                return response.finish();
            }
        }
    };
    let (response, delivery) = futures_util::future::join(receive, send).await;
    let response = response?;
    delivery?;
    Ok(response)
}
