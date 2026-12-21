//! Bypass the Fleet projection to check tempting but unsafe shortcuts.

use super::*;

fn command(previous: &Value, content: Vec<Value>, reply: Vec<Value>) -> Value {
    let previous = previous.get("session").map(|session| {
        json!({
            "session": session, "cursor": previous["cursor"],
        })
    });
    json!({
        "model":"claude-sonnet-4-6", "system":"Test", "tools":["slow"],
        "previous": previous, "content": content, "reply": reply,
    })
}

async fn once(home: &TempDir, command: Value) -> Value {
    let response = invoke(home, command).await;
    assert!(response["error"].is_null(), "{response:#}");
    assert_eq!(response["requests"].as_array().unwrap().len(), 1);
    response
}

#[tokio::test]
async fn truncation_continues_even_with_one_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut input = command(&Value::Null, vec![say("start")], vec![say("cut off")]);
    input["reason"] = json!("max_tokens");
    let response = invoke(&home, input).await;
    assert_eq!(response["requests"].as_array().unwrap().len(), 2);
    let second = &response["requests"][1];
    assert_eq!(second[1]["content"][0], say("cut off"));
    assert!(
        second[2]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Output token limit")
    );
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("multiple assistant responses")
    );
}

#[tokio::test]
async fn overload_retries_even_with_one_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut input = command(&Value::Null, vec![say("start")], vec![say("unused")]);
    input["fault"] = json!("overloaded");
    let response = invoke(&home, input).await;
    assert_eq!(response["requests"].as_array().unwrap().len(), 2);
    assert_eq!(response["requests"][0], response["requests"][1]);
    assert_eq!(response["blocks"][0], say("extra request"));
}

#[tokio::test]
async fn reject_unknown_tool_and_duplicate_id() {
    let home = tempfile::tempdir().unwrap();
    let a = call("toolu_a", "slow", json!({"task":"build"}));
    let unknown = call("toolu_b", "missing", json!({}));
    for (reply, reason) in [
        (vec![unknown], "invalid proposal"),
        (vec![a.clone(), a], "duplicate tool ID"),
    ] {
        let response = invoke(&home, command(&Value::Null, vec![say("start")], reply)).await;
        assert_eq!(response["requests"].as_array().unwrap().len(), 1);
        assert!(response["error"].as_str().unwrap().contains(reason));
    }
}

#[tokio::test]
async fn fork_is_not_a_retry_key() {
    let home = tempfile::tempdir().unwrap();
    let parent = once(
        &home,
        command(&Value::Null, vec![say("start")], vec![say("ready")]),
    )
    .await;
    let proposal = |id| {
        command(
            &parent,
            vec![say("again")],
            vec![call(id, "slow", json!({"task":"build"}))],
        )
    };
    let first = once(&home, proposal("toolu_first")).await;
    let retry = once(&home, proposal("toolu_retry")).await;
    assert_eq!(first["requests"], retry["requests"]);
    for key in ["session", "cursor", "blocks"] {
        assert_ne!(first[key], retry[key]);
    }
    let mut bad = proposal("toolu_missing");
    bad["previous"]["cursor"] = json!("11111111-1111-4111-8111-111111111111");
    let response = invoke(&home, bad).await;
    assert_eq!(response["requests"], json!([]));
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("No message found")
    );
}

#[tokio::test]
async fn early_receipt_shadows_the_committed_result() {
    let home = tempfile::tempdir().unwrap();
    let a = call("toolu_a", "slow", json!({"task":"build"}));
    let b = call("toolu_b", "slow", json!({"task":"lint"}));
    let mut input = command(&Value::Null, vec![say("start")], vec![a, b]);
    input["eager"] = json!(true);
    let parent = once(&home, input).await;
    let results = vec![
        result("toolu_a", "built", false),
        result("toolu_b", "linted", false),
    ];
    let response = once(&home, command(&parent, results, vec![say("done")])).await;
    let wire = &response["requests"][0][2]["content"];
    assert_eq!(wire[0]["tool_use_id"], "toolu_a");
    assert_eq!(wire[0]["content"][0], say("PRIVATE PROPOSAL ONLY"));
    assert_eq!(wire[1], result("toolu_b", "linted", false));
    assert!(!wire.to_string().contains("built"));
}

#[tokio::test]
async fn guarded_truncation_refuses_to_drop_just_the_receipt() {
    let home = tempfile::tempdir().unwrap();
    let a = call("toolu_a", "slow", json!({"task":"build"}));
    let parent = once(&home, command(&Value::Null, vec![say("start")], vec![a])).await;
    let mut input = command(
        &parent,
        vec![result("toolu_a", "built", false)],
        vec![say("done")],
    );
    input["previous"]["guard"] = parent["promptId"].clone();
    let response = invoke(&home, input).await;
    assert_eq!(response["requests"], json!([]));
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("Resume rejected by --resume-drops-turn")
    );
}

#[tokio::test]
async fn raw_missing_duplicate_and_late_replies() {
    let home = tempfile::tempdir().unwrap();
    let a = call("toolu_a", "slow", json!({"task":"same"}));
    let b = call("toolu_b", "slow", json!({"task":"same"}));
    let start = command(&Value::Null, vec![say("start")], vec![a.clone(), b.clone()]);
    let parent = once(&home, start).await;
    let done = result("toolu_b", "done", false);
    let missing = once(
        &home,
        command(&parent, vec![done.clone()], vec![say("first")]),
    )
    .await;
    assert_eq!(missing["requests"][0][1]["content"], json!([a, b]));
    assert_eq!(
        missing["requests"][0][2]["content"],
        json!([
            result(
                "toolu_a",
                "[Tool result missing due to internal error]",
                true
            ),
            done
        ])
    );
    let detach = result("toolu_a", "detached", false);
    let output = result("toolu_a", "final", false);
    let duplicate = once(
        &home,
        command(
            &parent,
            vec![detach.clone(), output.clone(), done.clone()],
            vec![say("second")],
        ),
    )
    .await;
    assert_ne!(missing["session"], duplicate["session"]);
    assert_eq!(duplicate["requests"][0][1]["content"], json!([a, b]));
    assert_eq!(
        duplicate["requests"][0][2]["content"],
        json!([detach, done])
    );
    let late = once(&home, command(&duplicate, vec![output], vec![say("third")])).await;
    assert_eq!(
        late["requests"][0][4]["content"],
        json!([say("(no content)")])
    );
    assert!(!late["requests"].to_string().contains("final"));
}
