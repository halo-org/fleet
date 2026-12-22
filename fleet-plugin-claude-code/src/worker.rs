use crate::{
    ClaudeCode,
    bindings::{
        self,
        exports::fleet::providers::worker::Guest,
        fleet::providers::{
            children::Child,
            types::{ProcessEvent, WorkspaceCommand, WorkspaceWrite},
            workers::{Connection, Listener},
            workspace_access::{self, WorkspaceBinding},
        },
        wasi::{clocks::monotonic_clock, random::random},
    },
};
use futures_util::{FutureExt as _, future, select_biased};
use wit_bindgen::{StreamResult, StreamWriter};

const BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/adapter.mjs"));
const DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/adapter.sha256"));

struct Command {
    binding: WorkspaceBinding,
    id: String,
}

struct Adapter(Child);

impl Guest for ClaudeCode {
    async fn run(_: Vec<u8>, incoming: Listener) -> Result<(), String> {
        let mut command = None;
        let result = serve(&incoming, &mut command).await;
        if let Some(Command { binding, id }) = command {
            workspace_access::cancel(binding, id)
                .await
                .map_err(|e| format!("cancel Claude adapter: {}", e.message))?;
        }
        result
    }
}

async fn serve(incoming: &Listener, command: &mut Option<Command>) -> Result<(), String> {
    let mut adapter = None;
    let retire_at = monotonic_clock::now().saturating_add(3_000_000_000_000);
    loop {
        if monotonic_clock::now() >= retire_at && incoming.try_retire() {
            return Ok(());
        }
        let connection = select_biased! {
            next = incoming.accept().fuse() => match next {
                Some(connection) => connection,
                None => return Ok(()),
            },
            () = monotonic_clock::wait_for(30_000_000_000).fuse() => {
                if incoming.try_retire() { return Ok(()); }
                continue;
            }
        };
        let (mut tx, rx) = bindings::wit_stream::new();
        let written = connection.write(rx)?;
        let step = async {
            let adapter = match &adapter {
                Some(adapter) => adapter,
                None => adapter.insert(Adapter::start(command).await?),
            };
            let send = async {
                adapter
                    .send(&connection)
                    .await
                    .map_err(|e| format!("send Claude request: {e}"))
            };
            future::try_join(send, adapter.receive(&mut tx)).await?;
            Ok::<_, String>(())
        };
        let result = select_biased! {
            () = incoming.closed().fuse() => return Ok(()),
            closed = connection.closed().fuse() => return closed,
            () = monotonic_clock::wait_for(540_000_000_000).fuse() => Err("Claude step timed out".into()),
            result = step.fuse() => result,
        };
        if let Err(message) = &result {
            let frame = serde_json::json!({"type": "error", "kind": "other", "message": message});
            drop(tx.write_all(format!("{frame}\n").into_bytes()).await);
        }
        drop(tx);
        written.await?;
        result?;
    }
}

impl Adapter {
    async fn start(cleanup: &mut Option<Command>) -> Result<Self, String> {
        let binding = workspace_access::open()
            .await
            .map_err(|e| format!("open private Claude workspace: {}", e.message))?;
        let path = format!("fleet-claude-code-{DIGEST}.mjs");
        let file = WorkspaceWrite {
            path: path.clone(),
            content: BUNDLE.to_vec(),
            expected: None,
            create_parents: false,
        };
        workspace_access::write(binding.clone(), file)
            .await
            .map_err(|e| format!("stage Claude adapter: {}", e.message))?;
        let id = format!(
            "{:016x}{:016x}",
            random::get_random_u64(),
            random::get_random_u64()
        );
        let command = WorkspaceCommand {
            id: id.clone(),
            program: "node".into(),
            args: vec![path],
            cwd: None,
            env: Vec::new(),
            pipe_stdin: true,
            timeout_ms: 3_600_000,
            output_limit: None,
        };
        *cleanup = Some(Command {
            binding: binding.clone(),
            id,
        });
        workspace_access::spawn(binding, false, command)
            .await
            .map(Self)
            .map_err(|e| format!("start Claude adapter: {}", e.message))
    }

    async fn send(&self, connection: &Connection) -> Result<(), String> {
        let mut input = connection.read()?;
        loop {
            let (status, bytes) = input.data.read(Vec::with_capacity(64 * 1024)).await;
            if !bytes.is_empty() {
                self.0.send(Some(bytes)).await?;
            }
            if matches!(status, StreamResult::Dropped) {
                input.result.await?;
                return self.0.send(Some(vec![b'\n'])).await;
            }
        }
    }

    async fn receive(&self, tx: &mut StreamWriter<u8>) -> Result<(), String> {
        loop {
            match self.0.next().await? {
                ProcessEvent::Stdout(mut bytes) => {
                    let done = bytes.last() == Some(&0);
                    if done {
                        bytes.pop();
                    }
                    if !tx.write_all(bytes).await.is_empty() {
                        return Err("Claude response interrupted".into());
                    }
                    if done {
                        return Ok(());
                    }
                }
                ProcessEvent::Stderr(_) => {}
                ProcessEvent::Omitted(_) => return Err("Claude response truncated".into()),
                ProcessEvent::Exit(_) => return Err("Claude adapter exited".into()),
            }
        }
    }
}
