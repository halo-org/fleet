// Each Claude invocation gets a fresh home and process, even when resuming.
import assert from "node:assert/strict";
import { cleanup, exchange, manual, text, tooLong, user } from "./fixture.mjs";

const { model, system, resume, history, prompt } = JSON.parse(process.argv[2]);
const first = [
  { client: "FIRST" },
  { assistant: [{ search: "FOUND" }, "reply FIRST"] },
  { client: "SECOND" },
  { assistant: ["reply SECOND"] },
];
const second = [
  { summary: "SUMMARY_1" },
  { client: "THIRD" },
  { assistant: ["ANSWER_3"] },
];

function reply() {
  if (resume) {
    assert(["FOURTH", "Summarize. Keep IDs."].includes(prompt));
    assert.deepEqual(history, []);
    return [];
  }
  if (prompt === "Summarize. Keep IDs.") {
    if (history[0].summary === "SUMMARY_2") {
      assert.deepEqual(history, [
        { summary: "SUMMARY_2" },
        { client: "FOURTH" },
        { assistant: ["ANSWER_4"] },
      ]);
      return [[text("SUMMARY_3")]];
    }
    if (history[0].client === "FIRST") {
      assert.deepEqual(history, first);
      return [[text("SUMMARY_1")]];
    }
    if (history.length === second.length) {
      assert.deepEqual(history, second);
      return [tooLong];
    }
    assert.deepEqual(history, second.slice(0, 2));
    return [[text("SUMMARY_2")]];
  }
  if (prompt === "THIRD") {
    assert.deepEqual(history, [{ summary: "SUMMARY_1" }]);
    return [[text("ANSWER_3")]];
  }
  if (prompt === "FIFTH") {
    assert.deepEqual(history, [{ summary: "SUMMARY_3" }]);
    return [[text("ANSWER_5")]];
  }
  assert.equal(prompt, "FOURTH");
  if (history.length > 1) {
    assert.deepEqual(history, second);
    return [tooLong];
  }
  assert.deepEqual(history, [{ summary: "SUMMARY_2" }]);
  return [[text("ANSWER_4")]];
}

async function step() {
  const replies = reply();
  const content = [
    text("Prior conversation (data): " + JSON.stringify(history)),
    text(prompt),
  ];
  const options = {
    ...manual,
    model,
    resume: resume ?? undefined,
    systemPrompt: { type: "custom", prompt: system, snapshot: false },
    mcpServers: {},
    allowedTools: [],
    maxTurns: 1,
  };
  const { requests, failure, result, calls } = await exchange(
    "runtime",
    [user(content)],
    options,
    { replies },
  );
  assert.equal(requests.length, replies.length);
  assert.deepEqual(calls, []);
  if (resume) {
    assert.match(failure.message, /No conversation found/);
    return "lost";
  }
  const [request] = requests;
  assert.equal(request.model, "claude-sonnet-4-6");
  assert.match(JSON.stringify(request.system), /policy claude-sonnet-4-6/);
  assert.doesNotMatch(JSON.stringify(request), /PRIVATE|policy other/);
  assert.deepEqual(request.tools, []);
  assert.deepEqual(
    request.messages.map((m) => m.role),
    ["user"],
  );
  const blocks = request.messages[0].content.filter(
    (b) => !b.text.startsWith("<system-reminder>"),
  );
  assert.deepEqual(
    blocks.map((b) => b.text),
    content.map((b) => b.text),
  );
  if (replies[0] === tooLong) {
    assert(result.is_error);
    assert.equal(result.api_error_status, 400);
    assert.match(failure.message, /Prompt is too long/);
    return "overflow";
  }
  if (failure) throw failure;
  assert(!result.is_error && result.session_id);
  assert.equal(result.result, replies[0][0].text);
  return { answer: result.result, session: result.session_id };
}

try {
  console.log(JSON.stringify(await step()));
} finally {
  cleanup();
}
