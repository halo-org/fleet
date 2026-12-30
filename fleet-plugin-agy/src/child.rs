use crate::{
    Config, ModelsError, Writer,
    bindings::{
        fleet::providers::{
            types::{
                ModelContext, ModelContinuation, ModelInput, ModelResponseChunk, ProcessEvent,
                WorkspaceCommand, WorkspaceExit,
            },
            workspace_access,
        },
        wasi::random::random,
    },
    response::Response,
};

pub async fn run(
    context: &ModelContext,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
    writer: &mut Writer,
) -> Result<ModelResponseChunk, ModelsError> {
    let config = Config::load()?;
    let provider = config.generation_provider(&context.model.name)?;
    let request = crate::request::encode(
        context,
        &provider,
        config.native_callbacks,
        continuation,
        input,
    )
    .await?;
    let binding = workspace_access::open()
        .await
        .map_err(|e| crate::error(format!("open private agy workspace: {}", e.message)))?;
    let owner = crate::worker::connect()
        .await
        .map_err(|e| crate::error(format!("connect agy worker: {e}")))?;
    let mut command = command(include_str!("../runtime/relay.mjs"));
    command.env.push(("FLEET_AGY_OWNER".into(), owner));
    let id = command.id.clone();
    let child = workspace_access::spawn(binding.clone(), false, command)
        .await
        .map_err(|e| crate::error(format!("start agy adapter: {}", e.message)))?;
    let send = async {
        for chunk in request.chunks(64 * 1024) {
            if let Err(error) = child.send(Some(chunk.to_vec())).await {
                return Err(crate::error(format!("send agy request: {error}")));
            }
        }
        child
            .send(None)
            .await
            .map_err(|e| crate::error(format!("close agy request: {e}")))
    };
    let mut exited = false;
    let receive = async {
        let mut line = Vec::new();
        let mut response = Response::default();
        loop {
            match child
                .next()
                .await
                .map_err(|e| crate::error(format!("read agy response: {e}")))?
            {
                ProcessEvent::Stdout(bytes) => {
                    for part in bytes.split_inclusive(|byte| *byte == b'\n') {
                        line.extend_from_slice(part);
                        if line.ends_with(b"\n") {
                            let chunks = response.push(
                                &line,
                                &context.tools,
                                &provider,
                                &context.model.name,
                            )?;
                            line.clear();
                            for chunk in chunks {
                                if writer.write_one(Ok(chunk)).await.is_some() {
                                    return Err(crate::error("agy stream closed"));
                                }
                            }
                        }
                    }
                }
                ProcessEvent::Stderr(_) => {}
                ProcessEvent::Omitted(_) => {
                    return Err(crate::error("agy adapter output truncated"));
                }
                ProcessEvent::Exit(status) => {
                    exited = true;
                    return match status {
                        WorkspaceExit::Code(0) if line.is_empty() => response.finish(),
                        WorkspaceExit::Code(0) => Err(crate::error("partial agy adapter frame")),
                        WorkspaceExit::Code(10) => Err(crate::error("agy worker socket missing")),
                        WorkspaceExit::Code(11) => {
                            Err(crate::error("agy worker connection refused"))
                        }
                        WorkspaceExit::Code(12) => Err(crate::error("agy worker connection lost")),
                        WorkspaceExit::Code(code) => {
                            Err(crate::error(format!("agy adapter exited with code {code}")))
                        }
                        WorkspaceExit::TimedOut => Err(crate::error("agy adapter timed out")),
                        WorkspaceExit::Terminated => Err(crate::error("agy adapter terminated")),
                    };
                }
            }
        }
    };
    let result = futures_util::future::try_join(receive, send).await;
    drop(child);
    match result {
        Ok((response, ())) => Ok(response),
        Err(mut error) => {
            if !exited && let Err(cancel) = workspace_access::cancel(binding, id).await {
                error.message =
                    format!("{}; cancel agy adapter: {}", error.message, cancel.message);
            }
            Err(error)
        }
    }
}

pub fn command(script: &str) -> WorkspaceCommand {
    WorkspaceCommand {
        id: format!(
            "{:016x}{:016x}",
            random::get_random_u64(),
            random::get_random_u64()
        ),
        program: "node".into(),
        args: vec!["--input-type=module".into(), "-e".into(), script.into()],
        cwd: None,
        env: Vec::new(),
        pipe_stdin: true,
        timeout_ms: None,
        output_limit: Some(32 * 1024 * 1024),
    }
}
