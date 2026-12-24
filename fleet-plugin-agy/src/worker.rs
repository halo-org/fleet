use crate::{
    Agy, bindings,
    bindings::{
        exports::fleet::providers::worker::Guest,
        fleet::providers::{
            children::Child,
            types::{ProcessEvent, WorkspaceExit},
            workers::{self, Listener},
            workspace_access,
        },
    },
};
use futures_util::future::{self, Either};
use wit_bindgen::StreamResult;

const OWNER_LEN: usize = 32;

pub async fn connect() -> Result<String, String> {
    let connection = workers::connect("agy".into(), Vec::new()).await?;
    let mut output = connection.read()?;
    let mut owner = Vec::new();
    loop {
        let (status, bytes) = output.data.read(Vec::with_capacity(OWNER_LEN)).await;
        owner.extend(bytes);
        if matches!(status, StreamResult::Dropped) {
            break;
        }
    }
    output.result.await?;
    if owner.len() != OWNER_LEN || !owner.iter().all(u8::is_ascii_hexdigit) {
        return Err("missing agy owner".into());
    }
    String::from_utf8(owner).map_err(|e| e.to_string())
}

impl Guest for Agy {
    async fn run(_: Vec<u8>, incoming: Listener) -> Result<(), String> {
        let binding = workspace_access::open().await.map_err(|e| e.message)?;
        let mut command = crate::child::command(include_str!("../runtime/bootstrap.mjs"));
        command.args.push(include_str!("../runtime/lock.py").into());
        command.output_limit = Some(64 * 1024);
        let id = command.id.clone();
        let child = workspace_access::spawn(binding.clone(), false, command)
            .await
            .map_err(|e| e.message)?;
        let result = serve(&child, incoming).await;
        drop(child);
        if let Err(error) = result {
            if let Err(cancel) = workspace_access::cancel(binding, id).await {
                return Err(format!("{error}; cancel agy worker: {}", cancel.message));
            }
            return Err(error);
        }
        Ok(())
    }
}

async fn serve(child: &Child, incoming: Listener) -> Result<(), String> {
    let mut bundle = serde_json::json!({
        "worker.mjs": include_str!("../runtime/worker.mjs"),
        "native.mjs": include_str!("../runtime/native.mjs"),
        "io.mjs": include_str!("../runtime/io.mjs"),
        "relay.mjs": include_str!("../runtime/relay.mjs"),
    })
    .to_string()
    .into_bytes();
    bundle.push(b'\n');
    let ready = async {
        let mut owner = Vec::new();
        while owner.len() < OWNER_LEN {
            match child.next().await? {
                ProcessEvent::Stdout(bytes) => owner.extend(bytes),
                ProcessEvent::Stderr(_) => {}
                ProcessEvent::Exit(WorkspaceExit::Code(2)) => {
                    return Err(
                        "agy workspace already owned; drain the previous process group".into(),
                    );
                }
                ProcessEvent::Exit(WorkspaceExit::Code(3)) => {
                    return Err("unsafe path or modified runtime bundle".into());
                }
                ProcessEvent::Exit(WorkspaceExit::Code(4)) => {
                    return Err(
                        "cannot initialize agy workspace; check Python 3 and filesystem support"
                            .into(),
                    );
                }
                ProcessEvent::Exit(WorkspaceExit::Code(5)) => {
                    return Err(
                        "legacy or unexpected agy.lock; fence the old environment before migration"
                            .into(),
                    );
                }
                ProcessEvent::Exit(WorkspaceExit::Code(6)) => {
                    return Err("agy worker requires a dedicated process group".into());
                }
                ProcessEvent::Exit(status) => {
                    return Err(format!("initialize agy worker: {status:?}; check Node 24+"));
                }
                ProcessEvent::Omitted(_) => return Err("agy worker output truncated".into()),
            }
        }
        Ok(owner)
    };
    let ((), owner) = future::try_join(child.send(Some(bundle)), ready).await?;
    let admit = async {
        while let Some(connection) = incoming.accept().await {
            let owner = owner.clone();
            drop(wit_bindgen::spawn_local(async move {
                let (mut writer, reader) = bindings::wit_stream::new();
                if let Ok(sent) = connection.write(reader) {
                    drop(writer.write_all(owner).await);
                    drop(writer);
                    if sent.await.is_ok() {
                        drop(connection.closed().await);
                    }
                }
            }));
        }
    };
    let exit = async {
        loop {
            match child.next().await? {
                ProcessEvent::Exit(WorkspaceExit::Code(0)) => return Ok(()),
                ProcessEvent::Stderr(_) => {}
                ProcessEvent::Exit(status) => return Err(format!("agy worker exited: {status:?}")),
                _ => return Err("unexpected agy worker output".to_owned()),
            }
        }
    };
    match future::select(core::pin::pin!(admit), core::pin::pin!(exit)).await {
        Either::Left(((), exit)) => {
            child.send(None).await?;
            exit.await
        }
        Either::Right((result, _)) => {
            result?;
            Err("agy worker exited unexpectedly".into())
        }
    }
}
