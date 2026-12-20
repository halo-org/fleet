//! Offline model provider with a private, long-lived stdio worker.

#![cfg(target_arch = "wasm32")]

mod bindings;
mod worker;

use bindings::{
    exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind, Recovery},
    fleet::providers::{
        types::{
            ContentBlock, Model, ModelCompactionResponse, ModelContext, ModelContinuation,
            ModelInput, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk as Chunk,
            ModelUsage,
        },
        workers,
    },
};
use wit_bindgen::{StreamReader, StreamResult, StreamWriter};

struct Duplex;

type Writer = StreamWriter<Result<Chunk, ModelsError>>;

impl Guest for Duplex {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn get(name: String) -> Result<Option<Model>, ModelsError> {
        Ok((name == "echo").then(|| Model {
            name,
            context_window: 1_000_000,
            compaction_threshold: 800_000,
            extensions: "{}".into(),
        }))
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn generate(
        _context: ModelContext,
        _continuation: Option<ModelContinuation>,
        input: Vec<ModelInput>,
    ) -> StreamReader<Result<Chunk, ModelsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            if let Err(message) = generate(&input, &mut writer).await {
                drop(writer.write_one(Err(error(message))).await);
            }
        }));
        reader
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn compact(
        _context: ModelContext,
        _continuation: Option<ModelContinuation>,
        _input: Vec<ModelInput>,
        _instructions: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        Err(error("fixture does not compact".into()))
    }
}

const fn error(message: String) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message,
    }
}

async fn generate(input: &[ModelInput], writer: &mut Writer) -> Result<(), String> {
    let Some(ModelInput::User((_, blocks))) = input.last() else {
        return Err("expected a user message".into());
    };
    let [ContentBlock::Text(prompt)] = blocks.as_slice() else {
        return Err("expected one text block".into());
    };
    if prompt.len() > MAX_FRAME {
        return Err("frame too large".into());
    }
    let connection = workers::connect("echo".into(), Vec::new()).await?;
    let (mut request, reader) = bindings::wit_stream::new();
    let written = connection.write(reader)?;
    let mut response = connection.read()?;
    let sent = send(&mut request, prompt.as_bytes()).await;
    drop(request);
    if let Err(message) = written.await.and(sent) {
        connection.closed().await?;
        return Err(message);
    }

    let mut text = String::new();
    loop {
        let frame = match receive(&mut response.data).await {
            Ok(bytes) => bytes,
            Err(message) => {
                drop(response.data);
                response.result.await?;
                return Err(message);
            }
        };
        if frame.is_empty() {
            break;
        }
        let delta = String::from_utf8(frame).map_err(|error| error.to_string())?;
        if text.is_empty() {
            emit(writer, Chunk::TextStart(0)).await?;
        }
        text.push_str(&delta);
        emit(writer, Chunk::TextDelta((0, delta))).await?;
    }
    if response.data.next().await.is_some() || text.is_empty() {
        return Err("invalid reply".into());
    }
    response.result.await?;
    let output = ModelOutput::Text(text);
    emit(writer, Chunk::OutputEnd((0, output.clone()))).await?;
    let response = ModelResponse {
        output: vec![output],
        usage: ModelUsage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            context: 0,
        },
        provenance: ModelProvenance {
            provider_id: "duplex".into(),
            model_id: "echo".into(),
        },
        continuation_token: None,
    };
    emit(writer, Chunk::ResponseEnd(response)).await
}

async fn emit(writer: &mut Writer, chunk: Chunk) -> Result<(), String> {
    if writer.write_one(Ok(chunk)).await.is_some() {
        return Err("model stream closed".into());
    }
    Ok(())
}

// === Framing ===

const MAX_FRAME: usize = 1024 * 1024;

async fn send(writer: &mut StreamWriter<u8>, bytes: &[u8]) -> Result<(), String> {
    let size = u32::try_from(bytes.len()).map_err(|error| error.to_string())?;
    let mut frame = size.to_be_bytes().to_vec();
    frame.extend_from_slice(bytes);
    if !writer.write_all(frame).await.is_empty() {
        return Err("frame write interrupted".into());
    }
    Ok(())
}

async fn receive(reader: &mut StreamReader<u8>) -> Result<Vec<u8>, String> {
    let header = read(reader, 4).await?.try_into().expect("four-byte header");
    let size = usize::try_from(u32::from_be_bytes(header)).map_err(|error| error.to_string())?;
    if size > MAX_FRAME {
        return Err("frame too large".into());
    }
    read(reader, size).await
}

async fn read(reader: &mut StreamReader<u8>, size: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        let (status, data) = reader.read(bytes).await;
        if matches!(status, StreamResult::Dropped) {
            return Err("truncated frame".into());
        }
        bytes = data;
    }
    Ok(bytes)
}

bindings::export!(Duplex with_types_in bindings);
