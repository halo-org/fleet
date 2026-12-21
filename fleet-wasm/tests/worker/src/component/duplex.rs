use super::{Connection, Listener, bindings, future, read};
use bindings::fleet::providers::{
    children::Child,
    types::{ProcessEvent, WorkspaceCommand, WorkspaceExit},
    workspace_access,
};

const SIZE: usize = 512 * 1024;

async fn answer(connection: Connection, bytes: Vec<u8>) -> Result<(), String> {
    let (mut writer, reader) = bindings::wit_stream::new();
    let written = connection.write(reader)?;
    if !writer.write_all(bytes).await.is_empty() {
        return Err("disconnected".into());
    }
    drop(writer);
    written.await
}

async fn request(incoming: &Listener) -> Result<(Connection, Vec<u8>), String> {
    let connection = incoming.accept().await.ok_or("worker stopped")?;
    let input = connection.read()?;
    let bytes = read(input.data).await;
    input.result.await?;
    Ok((connection, bytes))
}

async fn challenge(child: &Child) -> Result<Vec<u8>, String> {
    let mut nonce = Vec::new();
    let mut count = 0_usize;
    while nonce.len() < 16 || count < SIZE {
        match child.next().await? {
            ProcessEvent::Stderr(bytes) if bytes.iter().all(|byte| *byte == 255) => {
                count = count.saturating_add(bytes.len());
            }
            ProcessEvent::Stdout(bytes) => nonce.extend(bytes),
            other => return Err(format!("unexpected event: {other:?}")),
        }
    }
    if count != SIZE || nonce.len() != 16 {
        return Err("bad length".into());
    }
    Ok(nonce)
}

async fn shell(name: &str, script: String) -> Result<Child, String> {
    let binding = workspace_access::open()
        .await
        .map_err(|error| error.message)?;
    let command = WorkspaceCommand {
        id: name.into(),
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script],
        env: Vec::new(),
        cwd: None,
    };
    workspace_access::spawn(binding, false, command)
        .await
        .map_err(|error| error.message)
}

async fn early_exit() -> Result<(), String> {
    let child = shell("early", "head -c 1 >/dev/null; exit 9".into()).await?;
    let (write, event) = future::join(child.send(Some(vec![1; SIZE])), child.next()).await;
    if write.is_ok() || !matches!(event?, ProcessEvent::Exit(WorkspaceExit::Code(9))) {
        return Err("expected exit 9 during an incomplete write".into());
    }
    Ok(())
}

async fn sleeper(name: &str) -> Result<Child, String> {
    let child = shell(
        name,
        format!("(sleep 2; touch {name}) & printf ready; wait"),
    )
    .await?;
    if !matches!(child.next().await?, ProcessEvent::Stdout(data) if data == b"ready") {
        return Err("child not ready".into());
    }
    Ok(child)
}

async fn abandon_blocked_io() -> Result<(), String> {
    let child = shell(
        "delivered",
        "head -c 1 >/dev/null; (sleep 2; touch delivered) & printf ready; wait".into(),
    )
    .await?;
    let send = Box::pin(child.send(Some(vec![1; SIZE])));
    let future::Either::Right((ready, send)) = future::select(send, Box::pin(child.next())).await
    else {
        return Err("send completed before the child read a prefix".into());
    };
    if !matches!(ready?, ProcessEvent::Stdout(data) if data == b"ready") {
        return Err("child did not acknowledge prefix".into());
    }
    let pending = Box::pin(future::select(send, Box::pin(child.next())));
    let timer = Box::pin(super::monotonic_clock::wait_for(50_000_000));
    match future::select(pending, timer).await {
        future::Either::Left(_) => return Err("I/O completed on a stalled child".into()),
        future::Either::Right(((), io)) => drop(io),
    }
    drop(child);
    Ok(())
}

/// Holds a single live relay across two calls from different prompt instances.
pub async fn run(incoming: Listener) -> Result<(), String> {
    let binding = workspace_access::open()
        .await
        .map_err(|error| error.message)?;
    let command = WorkspaceCommand {
        id: "session".into(),
        program: "/usr/bin/python3".into(),
        args: vec!["-I".into(), "relay.py".into()],
        env: Vec::new(),
        cwd: None,
    };
    let child = workspace_access::spawn(binding, false, command)
        .await
        .map_err(|error| error.message)?;
    let (first, request_one) = request(&incoming).await?;
    child.send(Some(Vec::new())).await?;
    child.send(Some(request_one)).await?;
    let (nonce, ()) = future::try_join(challenge(&child), child.send(Some(vec![0; SIZE]))).await?;
    answer(first, b"challenge".to_vec()).await?;

    let (second, request_two) = request(&incoming).await?;
    child.send(Some(nonce)).await?;
    child.send(Some(request_two)).await?;
    child.send(None).await?;
    if child.send(None).await.is_ok() || child.send(Some(vec![1])).await.is_ok() {
        return Err("stdin reopened".into());
    }
    let mut reply = Vec::new();
    loop {
        match child.next().await? {
            ProcessEvent::Stdout(bytes) => reply.extend(bytes),
            ProcessEvent::Exit(WorkspaceExit::Code(7)) => break,
            other => return Err(format!("unexpected event: {other:?}")),
        }
    }
    drop(child);
    early_exit().await?;
    abandon_blocked_io().await?;
    let live = sleeper("orphan").await?;
    answer(second, reply).await?;
    incoming.closed().await;
    // Simulate a guest that fails to run its destructors before the Store goes away.
    core::mem::forget(live);
    Ok(())
}
