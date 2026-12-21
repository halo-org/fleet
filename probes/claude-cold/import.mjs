import assert from "node:assert/strict";
import {
  call,
  cleanup,
  exchange,
  manual,
  read,
  run,
  text,
  tooLong,
  user,
} from "./fixture.mjs";
const { deleteSession, InMemorySessionStore } =
  await import("@anthropic-ai/claude-agent-sdk");

const first = text("OLD_TASK");
const now = text("NEW_TASK");
const use = call("toolu_one", "one");
const receipt = {
  type: "tool_result",
  tool_use_id: use.id,
  content: "COMMITTED",
};
const old = (content) => ({ ...user(content), shouldQuery: false });
const fork = (resume) => ({ resume, forkSession: true });
const wire = (request) => JSON.stringify(request.messages);
const blocks = (request) => request.messages.flatMap((m) => m.content);
const roles = (request) => request.messages.map((m) => m.role);
const texts = (request) =>
  blocks(request)
    .filter((b) => b.type === "text" && !b.text.startsWith("<system-reminder>"))
    .map((b) => b.text.trimEnd());

async function inspect(
  label,
  inputs,
  options = {},
  replies = [[text("DONE")]],
) {
  const trial = await exchange(label, inputs, options, { replies });
  if (replies.at(-1) !== tooLong) {
    if (trial.failure) throw trial.failure;
    assert.equal(trial.result.subtype, "success");
    assert.equal(trial.result.is_error, false);
  }
  assert.equal(trial.requests.length, replies.length, label);
  assert.deepEqual(trial.calls, []);
  console.log(
    label,
    "requests:",
    replies.length,
    "result:",
    trial.result.result,
  );
  return trial;
}

function paired(request) {
  const uses = blocks(request).filter((b) => b.type === "tool_use");
  const results = blocks(request).filter((b) => b.type === "tool_result");
  assert.equal(uses.length, 1);
  assert.deepEqual(uses[0].input, use.input);
  assert.equal(uses[0].name, use.name);
  assert.equal(uses[0].id, use.id);
  assert.equal(results.length, 1);
  assert.equal(results[0].tool_use_id, use.id);
  assert.equal(
    JSON.stringify(results[0].content).split(receipt.content).length,
    2,
  );
  assert(!results[0].is_error);
  assert.equal(wire(request).split(receipt.content).length, 2);
}

async function importCases() {
  const append = await inspect("append without query", [
    old([first]),
    old([text("MORE")]),
    user([now]),
  ]);
  console.log("Claude Code", append.version, process.version);
  assert.deepEqual(roles(append.requests[0]), ["user"]);
  assert.deepEqual(texts(append.requests[0]), [first.text, "MORE", now.text]);
  assert(append.events.filter((m) => m.type === "result").length > 1);

  const orphan = await inspect("unmatched result", [
    old([first]),
    user([receipt, now]),
  ]);
  assert.deepEqual(texts(orphan.requests[0]), [first.text, now.text]);
  assert.doesNotMatch(wire(orphan.requests[0]), /COMMITTED|tool_result/);

  const resultOnly = text(
    JSON.stringify([
      { client: first.text },
      { assistant: [use] },
      { result: receipt },
    ]),
  );
  const continued = await run(
    "no new client instruction",
    [resultOnly],
    manual,
  );
  assert.deepEqual(roles(continued.requests[0]), ["user"]);
  assert.deepEqual(texts(continued.requests[0]), [resultOnly.text]);

  // Negative control: outside the declared prompt type. Detect the SDK warning as well as the wire effect.
  const warnings = [];
  const capture = (w) => warnings.push(w.code);
  process.on("warning", capture);
  const history = await inspect("deprecated assistant frame", [
    old([first]),
    {
      type: "assistant",
      message: { role: "assistant", content: [text("PLAN"), use] },
      parent_tool_use_id: null,
    },
    user([receipt, now]),
  ]);
  process.off("warning", capture);
  assert(warnings.includes("CLAUDE_SDK_PROMPT_HISTORY_ITEM_DEPRECATED"));
  assert.deepEqual(roles(history.requests[0]), ["user", "assistant", "user"]);
  paired(history.requests[0]);
}

async function mirror() {
  const sessionStore = new InMemorySessionStore();
  const seed = await run(
    "mirror seed",
    [first],
    { sessionStore },
    {
      replies: [[use], [text("OLD_ANSWER")]],
      answers: { one: receipt.content },
    },
  );
  await deleteSession(seed.session, { dir: process.cwd() });
  assert.deepEqual(await read(seed.session), []);
  await run("local copy gone", [now], fork(seed.session), {
    rejected: /No conversation found/,
  });
  const model = "claude-haiku-4-5";
  const replay = await run("from mirror, new model", [now], {
    ...fork(seed.session),
    model,
    sessionStore,
  });
  const [request] = replay.requests;
  assert.equal(request.model, model);
  assert.deepEqual(roles(request), [
    "user",
    "assistant",
    "user",
    "assistant",
    "user",
  ]);
  assert.deepEqual(texts(request), [first.text, "OLD_ANSWER", now.text]);
  paired(request);
}

async function portableToNative() {
  const image = {
    type: "image",
    source: {
      type: "base64",
      media_type: "image/png",
      data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    },
  };
  const history = text(
    JSON.stringify([
      { client: first.text },
      { assistant: "OLD_ANSWER", providerTool: "SEARCH_HIT" },
      { detached: "job", output: "ACK" },
      { fromCall: "job", message: "@canary.txt" },
      { result: "job", isError: true, data: { reason: "FAILED" } },
    ]),
  );
  const sessionStore = new InMemorySessionStore();
  const stop = async () => ({
    continue: false,
    stopReason: "Fleet will supply the next input",
  });
  const seed = await run(
    "portable to proposal",
    [history, image, now],
    {
      ...manual,
      sessionStore,
      hooks: { PostToolBatch: [{ hooks: [stop], onFailure: "block" }] },
    },
    { replies: [[use]], answers: { one: "PRIVATE_ACK" } },
  );
  const cursor = seed.events.findLast((m) => m.type === "assistant").uuid;
  await deleteSession(seed.session, { dir: process.cwd() });
  assert.deepEqual(await read(seed.session), []);
  const next = await run(
    "back to structured results",
    [receipt, text("STEER")],
    {
      ...manual,
      ...fork(seed.session),
      sessionStore,
      resumeSessionAt: cursor,
    },
  );
  for (const request of [seed.requests[0], next.requests[0]]) {
    assert.deepEqual(texts(request).slice(0, 2), [history.text, now.text]);
    assert.deepEqual(
      blocks(request)
        .filter((b) => b.type === "image")
        .map((b) => b.source),
      [image.source],
    );
    assert.doesNotMatch(wire(request), /PRIVATE_ACK|No response requested/);
  }
  paired(next.requests[0]);
  assert.equal(texts(next.requests[0]).at(-1), "STEER");
}

async function compaction() {
  const seed = await run(
    "compact seed",
    [first],
    {},
    { replies: [[text("OLD_ANSWER")]] },
  );
  const command = text("/compact RETAIN_ID");
  const slash = user([command]);
  delete slash.client_composed;
  const summary = "<summary>HANDOFF</summary>";
  const summaries = [];
  const post = async (event) => {
    summaries.push([event.trigger, event.compact_summary]);
    return {};
  };
  const hooks = { PostCompact: [{ hooks: [post] }] };
  const options = { ...fork(seed.session), hooks };
  const literal = await inspect("literal slash", [user([command])], options);
  assert.equal(texts(literal.requests[0]).at(-1), command.text);
  const cold = await inspect(
    "slash after user appends",
    [old([first]), old([text("MORE")]), slash],
    { hooks },
    [],
  );
  assert.match(cold.result.result, /Not enough messages to compact/);
  assert.deepEqual(summaries, []);

  const native = await inspect(
    "manual compact",
    [slash],
    { ...options, ...manual },
    [[text(summary)]],
  );
  assert.match(wire(native.requests[0]), /RETAIN_ID/);
  assert.equal(
    native.events.find((m) => m.subtype === "compact_boundary").compact_metadata
      .trigger,
    "manual",
  );
  assert.deepEqual(summaries, [["manual", summary]]);
  assert.equal(native.result.result, "");
  const after = await run("after manual compact", [now], {
    resume: native.session,
  });
  assert.match(wire(after.requests[0]), /HANDOFF/);
  assert.doesNotMatch(wire(after.requests[0]), /OLD_TASK|OLD_ANSWER/);

  const overflow = await inspect("automatic on 400", [user([now])], options, [
    tooLong,
    [text(summary)],
    [text("DONE")],
  ]);
  const [before, during, retry] = overflow.requests;
  assert.deepEqual(texts(before), [first.text, "OLD_ANSWER", now.text]);
  assert.doesNotMatch(wire(during), /OLD_TASK|NEW_TASK/);
  assert.match(wire(during), /OLD_ANSWER/);
  assert.match(wire(retry), /HANDOFF/);
  assert.equal(texts(retry).at(-1), now.text);
  const boundary = overflow.events.find(
    (m) => m.subtype === "compact_boundary",
  );
  assert.equal(boundary.compact_metadata.preserved_messages.uuids.length, 1);
  assert.deepEqual(summaries.at(-1), ["auto", summary]);

  const disabled = await inspect(
    "Fleet owns overflow",
    [user([now])],
    {
      ...options,
      settingsDelivery: "initialize",
      settings: { autoCompactEnabled: false },
    },
    [tooLong],
  );
  assert.equal(summaries.length, 2);
  assert.equal(disabled.result.subtype, "success");
  assert.equal(disabled.result.api_error_status, 400);
  assert(disabled.result.is_error);
  assert.match(disabled.failure.message, /Prompt is too long/);
}

try {
  await importCases();
  await mirror();
  await portableToNative();
  await compaction();
} finally {
  cleanup();
}
