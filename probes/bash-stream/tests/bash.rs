//! Offline. Only the scripted model, tool adapter and workspace provider are fake.

mod support;

use fleet_core::{ContentBlock, EventPayload, ToolOutput, TurnEnd};
use fleet_kit::WorkspaceExit;
use fleet_store::StoreError;
use std::{fs, time::Duration};
use support::{
    Background, Capture, LIMIT, Loss, Probe,
    exec::{Frame, Input, Workspace},
    text,
};

fn results(events: &[EventPayload]) -> Vec<(&str, &ToolOutput)> {
    events
        .iter()
        .filter_map(|event| match event {
            EventPayload::ToolResult(result) => Some((result.call_id.as_ref(), &result.output)),
            _ => None,
        })
        .collect()
}

fn previews(events: &[EventPayload]) -> Vec<&ToolOutput> {
    events
        .iter()
        .filter_map(|event| match event {
            EventPayload::ToolCallDetached(_, output) => Some(output),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn quick_command_never_detaches() {
    let probe = Probe::new(
        "printf first; printf last >&2; exit 7",
        Background::After(LIMIT),
    );
    let events = probe.run().await;
    assert!(previews(&events).is_empty());
    assert_eq!(
        results(&events),
        [("build", &text("firstlast [Code(7)]", true))]
    );
}

#[tokio::test]
async fn one_preview_then_wait_for_the_bounded_result() {
    let probe = Probe::new(
        "printf READY; while [[ ! -f go ]]; do sleep .01; done; head -c 1048576 /dev/zero; printf done >&2",
        Background::Ready,
    );
    let events = probe.run().await;
    assert_eq!(previews(&events), [&text("compile: READY", false)]);
    let outputs = results(&events);
    assert_eq!(outputs[0].0, "build");
    let ContentBlock::Text(body) = &outputs[0].1.content[0] else {
        unreachable!()
    };
    assert!(body.starts_with("READY") && body.ends_with("done [Code(0)]"));
    assert!(body.contains("[omitted 1048521 bytes]"));
    assert_eq!(outputs[1], ("follow", &text("finished", false)));
}

#[tokio::test]
async fn reply_uses_fresh_model_input_then_closes_the_pipe() {
    let probe = Probe::new(
        r#"
        token=$RANDOM-$RANDOM
        printf 'repeat %s? ' "$token" >&2
        read -r answer && [[ $answer == "$token" ]] || exit 21
        if read -r more; then exit 22; fi
        printf 'accepted at EOF'
    "#,
        Background::Prompt,
    );
    let fixed = Workspace::new();
    let (_, _, exit) = collect(
        fixed
            .exec("build", false, probe.command, Input::Fixed(vec![]), LIMIT)
            .unwrap(),
    )
    .await;
    assert_eq!(exit, WorkspaceExit::Code(21));

    let events = probe.run().await;
    assert_eq!(previews(&events).len(), 1);
    let outputs = results(&events);
    assert_eq!(outputs.len(), 2);
    let (_, bash) = outputs.iter().find(|(id, _)| *id == "build").unwrap();
    assert!(!bash.is_error);
    let ContentBlock::Text(body) = &bash.content[0] else {
        unreachable!()
    };
    assert!(body.ends_with("accepted at EOF [Code(0)]"));
}

#[tokio::test]
async fn background_is_not_an_extension_of_the_deadline() {
    for declared_async in [true, false] {
        let mut probe = Probe::new(
            "printf started; exec sleep 10",
            Background::After(Duration::ZERO),
        );
        probe.declared_async = declared_async;
        probe.timeout = Duration::from_millis(500);
        let events = probe.run().await;
        assert_eq!(previews(&events).len(), usize::from(!declared_async));
        let end = events
            .iter()
            .position(|e| matches!(e, EventPayload::TurnEnd(TurnEnd::Completed)))
            .unwrap();
        assert!(results(&events[..end]).is_empty());
        assert_eq!(
            results(&events),
            [("build", &text("started [TimedOut]", true))]
        );
        assert!(matches!(
            events.last(),
            Some(EventPayload::TurnEnd(TurnEnd::Completed))
        ));
    }
}

#[tokio::test]
async fn task_interrupt_uses_checkpoint_and_waits_for_resolution() {
    let mut probe = Probe::new(
        "echo $$ > pid; printf READY; exec sleep 10",
        Background::Ready,
    );
    probe.cancel = true;
    let events = probe.run().await;
    assert_eq!(
        results(&events),
        [
            ("build", &text("interrupted", true)),
            ("follow", &text("finished", false))
        ]
    );
    let state = probe
        .store
        .tool_access_scope(1.into(), "build".into())
        .state()
        .await;
    assert!(matches!(state, Err(StoreError::ScopeClosed)));
    let pid = fs::read_to_string(probe.workspace.path().join("pid")).unwrap();
    assert!(!std::path::Path::new("/proc").join(pid.trim()).exists());
    assert!(
        probe
            .workspace
            .exec("build", false, "true", Input::Fixed(vec![]), LIMIT)
            .is_err()
    );
    probe.workspace.cancel("build").await;
}

#[tokio::test]
async fn lost_execution_repeats_only_the_detach() {
    for loss in [Loss::BeforeDetach, Loss::AfterDetach] {
        let mut probe = Probe::new(
            "printf x >> effects; printf READY; exec sleep 10",
            Background::Ready,
        );
        probe.loss = loss;
        let events = probe.run().await;
        assert_eq!(previews(&events), [&text("compile: READY", false)]);
        assert_eq!(results(&events), [("build", &text("may have run", true))]);
        assert_eq!(
            fs::read(probe.workspace.path().join("effects")).unwrap(),
            b"x"
        );
        probe.workspace.cancel("build").await;
    }
}

#[tokio::test]
async fn restart_keeps_the_task_record_not_the_stream() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fleet.db");
    let build = || {
        Probe::new(
            "printf started >> log; printf preview; while [[ ! -f go ]]; do sleep .01; done; printf finished >> log",
            Background::After(Duration::from_millis(100)),
        )
    };
    let mut first = build();
    first.store = fleet_store::Store::open(&db).unwrap();
    let log = first.workspace.path().join("log");
    tokio::select! {
        events = first.run() => panic!("build should still be running: {events:?}"),
        _ = async {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if log.exists() && matches!(first.history().await.last(), Some(EventPayload::TurnEnd(_))) {
                    break;
                }
            }
        } => ()
    }
    let mut second = build();
    second.workspace = first.workspace;
    drop(first.store);
    second.store = fleet_store::Store::open(&db).unwrap();
    let handles = second
        .store
        .task_handles(1.into(), ["build".into()].into())
        .await
        .unwrap();
    assert!(handles[&"build".into()].contains("compile"));
    let events = second.run().await;
    assert_eq!(previews(&events).len(), 1);
    assert_eq!(results(&events), [("build", &text("may have run", true))]);
    // Release the original only after the retry has *resolved*.
    fs::write(second.workspace.path().join("go"), []).unwrap();
    tokio::time::timeout(LIMIT, async {
        while !fs::read(&log).unwrap().ends_with(b"finished") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(log).unwrap(), b"startedfinished");
    second.workspace.cancel("build").await;
}

async fn collect(mut run: support::exec::Run) -> (Capture, Capture, WorkspaceExit) {
    let mut out = Capture::default();
    let mut err = Capture::default();
    loop {
        match run.events.recv().await.unwrap().unwrap() {
            Frame::Stdout(data) => out.push(&data),
            Frame::Stderr(data) => err.push(&data),
            Frame::Exit(exit) => {
                assert!(run.events.recv().await.is_none());
                return (out, err, exit);
            }
        }
    }
}

#[tokio::test]
async fn fixed_input_still_needs_concurrent_pumps() {
    let ws = Workspace::new();
    let run = ws
        .exec(
            "build",
            false,
            "head -c 4194304 /dev/zero >&2; cat; printf EOF",
            Input::Fixed(vec![42; 4_194_304]),
            LIMIT,
        )
        .unwrap();
    let (out, err, exit) = collect(run).await;
    assert_eq!(exit, WorkspaceExit::Code(0));
    assert_eq!((out.total, err.total), (4_194_307, 4_194_304));
    assert!(out.render().ends_with("EOF"));
}

#[tokio::test]
async fn a_short_write_can_obscure_the_exit_code() {
    let ws = Workspace::new();
    let mut run = ws
        .exec(
            "build",
            false,
            "exit 3",
            Input::Fixed(vec![42; 4_194_304]),
            LIMIT,
        )
        .unwrap();
    let error = run.events.recv().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert!(run.events.recv().await.is_none());
}

#[tokio::test]
async fn tty_changes_the_transcript() {
    let cmd =
        "test -t 0 && test -t 1 && test -t 2 || exit 42; printf 'one\\n'; printf 'two\\n' >&2";
    let pipe = Workspace::new();
    let (_, _, exit) = collect(
        pipe.exec("build", false, cmd, Input::Interactive, LIMIT)
            .unwrap(),
    )
    .await;
    assert_eq!(exit, WorkspaceExit::Code(42));

    let pty = Workspace::new();
    let wrapped = format!("exec script -qec \"{cmd}\" /dev/null");
    let (out, err, exit) = collect(
        pty.exec("build", false, &wrapped, Input::Fixed(vec![]), LIMIT)
            .unwrap(),
    )
    .await;
    assert_eq!(exit, WorkspaceExit::Code(0));
    assert_eq!(out.render(), "one\r\ntwo\r\n");
    assert_eq!(err.total, 0);
}

#[tokio::test]
async fn losing_the_writer_can_commit_partial_input_before_cancel() {
    use tokio::io::AsyncWriteExt;
    let ws = Workspace::new();
    let mut run = ws
        .exec(
            "build",
            false,
            "cat > part && mv part committed; exec sleep 10",
            Input::Interactive,
            LIMIT,
        )
        .unwrap();
    run.stdin
        .as_mut()
        .unwrap()
        .write_all(b"partial")
        .await
        .unwrap();
    drop(run);
    let path = ws.path().join("committed");
    tokio::time::timeout(LIMIT, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    ws.cancel("build").await;
    assert_eq!(fs::read(path).unwrap(), b"partial");
}

#[tokio::test]
async fn stop_does_not_depend_on_consuming_output() {
    let ws = Workspace::new();
    let run = ws
        .exec(
            "build",
            false,
            "echo $$ > pid; exec yes",
            Input::Fixed(vec![]),
            LIMIT,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while run.events.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ws.cancel("build").await;
    })
    .await
    .unwrap();
    let pid = fs::read_to_string(ws.path().join("pid")).unwrap();
    assert!(!std::path::Path::new("/proc").join(pid.trim()).exists());
    let (_, _, exit) = collect(run).await;
    assert_eq!(exit, WorkspaceExit::Terminated);
    ws.cancel("build").await;
}

#[tokio::test]
async fn stop_before_start_fences_a_late_dispatch() {
    let ws = Workspace::new();
    ws.cancel("build").await;
    assert!(
        ws.exec("build", false, "touch late", Input::Fixed(vec![]), LIMIT)
            .is_err()
    );
    assert!(!ws.path().join("late").exists());
}
