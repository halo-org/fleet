import assert from "node:assert/strict";
import { setTimeout as sleep } from "node:timers/promises";
import { calls, run } from "./fixture.mjs";

const complete = "COMPLETE toolu_build: tests passed";
const steer = "STEER: check the lock file too";
const queued = "QUEUED: explain the deployment";
const next = { priority: "next" };
const later = { priority: "later" };
const cases = Object.create(null);

function last(requests, n) {
  return requests[n - 1].messages.at(-1).content;
}
function firstSeen(requests, text, n) {
  assert.equal(
    requests.findIndex((r) => JSON.stringify(r.messages).includes(text)) + 1,
    n,
    text,
  );
}
function result(requests, n, id) {
  const matches = last(requests, n).filter(
    (b) => b.tool_use_id === `toolu_${id}`,
  );
  assert.equal(matches.length, 1);
  return matches[0];
}
function checkMixed(requests) {
  for (const id of ["build", "manifest", "lock"]) {
    const block = result(requests, id === "lock" ? 3 : 2, id);
    assert(JSON.stringify(block.content).includes(calls[id][2]));
  }
}
async function generate({ mark, wait }) {
  mark("release sync");
  await wait("content_block_delta 2");
}
async function finish({ mark, commit }) {
  mark("finish stream");
  await commit(2);
}

// Same two injection points: the read callback is blocked, then SSE is open.
for (const [name, fields] of Object.entries({
  default: {},
  later,
  next,
  append: { shouldQuery: false },
})) {
  cases[name] = async (h) => {
    const { begin, send, roundTrip, wait, requests } = h;
    await begin();
    await send(queued, fields);
    await roundTrip();
    await generate(h);
    await send(complete, fields);
    await roundTrip();
    await finish(h);
    await wait("result 1");
    if (name === "later") await wait("result 2");
    checkMixed(requests);
    firstSeen(requests, queued, name === "later" ? 4 : 2);
    firstSeen(requests, complete, name === "later" ? 4 : 3);
    return name === "later" ? 4 : 3;
  };
}
cases.mixed = async (h) => {
  const { begin, send, roundTrip, wait, requests } = h;
  await begin();
  await send(queued, later);
  await send(steer, next);
  await roundTrip();
  await generate(h);
  await send(complete, next);
  await roundTrip();
  await finish(h);
  await wait("result 2");
  checkMixed(requests);
  firstSeen(requests, steer, 2);
  firstSeen(requests, complete, 3);
  firstSeen(requests, queued, 4);
  return 4;
};
cases.requesting = async (h) => {
  const { begin, mark, wait, send, requests } = h;
  await begin();
  mark("release sync");
  await wait("requesting 2");
  await send(steer, next);
  assert.equal(requests.length, 1);
  await wait("content_block_delta 2");
  await finish(h);
  await wait("result 1");
  firstSeen(requests, steer, 3);
  return 3;
};
cases.blocks = async (h) => {
  const { begin, send, roundTrip, wait, requests } = h;
  await begin();
  await generate(h);
  await send([
    { type: "tool_result", tool_use_id: "toolu_build", content: complete },
  ]);
  await roundTrip();
  await finish(h);
  await wait("result 1");
  checkMixed(requests);
  firstSeen(requests, complete, 0);
  return 3;
};

// Keep queued work outside the process. Compare returning the admitted input
// with submitting it to the prompt stream before answering the same hook.
for (const name of ["batch", "hookSend", "reverse", "readOnly"]) {
  cases[name] = async (h) => {
    const { begin, batch, send, roundTrip, mark, wait, requests } = h;
    const hooks = batch(async (n) => {
      const additionalContext = await wait(`admit ${n}`);
      if (name === "hookSend") return {};
      return {
        hookSpecificOutput: {
          hookEventName: "PostToolBatch",
          additionalContext,
        },
      };
    });
    const readOnly = name === "readOnly";
    const first =
      name === "reverse" || readOnly
        ? ["manifest", "build"]
        : ["build", "manifest"];
    await begin({ hooks, rewrite: true, readOnly }, [first, ["lock"]]);
    if (name === "reverse") {
      await sleep(250);
      assert(!h.events.some((e) => e.label === "MCP build"));
    }
    if (readOnly) await wait("user toolu_build");
    mark("arrived 1", steer);
    mark("release sync");
    for (const n of [1, 2]) {
      const { tool_calls } = await wait(`batch ${n}`);
      const ids = n === 1 ? first : ["lock"];
      assert.deepEqual(
        tool_calls.map((c) => c.tool_use_id),
        ids.map((id) => `toolu_${id}`),
      );
      for (const [i, id] of ids.entries())
        assert.equal(tool_calls[i].tool_response[0].text, calls[id][2]);
      const pending = await wait(`arrived ${n}`);
      if (name === "hookSend") await send(pending, next);
      await roundTrip();
      await sleep(150);
      assert.equal(requests.length, n);
      mark(`admit ${n}`, pending);
      if (n === 1) {
        await wait("content_block_delta 2");
        mark("arrived 2", complete);
        await finish(h);
      }
    }
    await wait("result 1");
    checkMixed(requests);
    firstSeen(requests, steer, 2);
    firstSeen(requests, complete, 3);
    if (readOnly)
      assert.deepEqual(
        last(requests, 2).map((b) => b.tool_use_id),
        ["toolu_build", "toolu_manifest"],
      );
    firstSeen(requests, "placeholder", 0);
    assert(JSON.stringify(result(requests, 3, "lock")).includes(complete));
    await send(queued);
    await wait("result 2");
    firstSeen(requests, queued, 4);
    return 4;
  };
}

// Force a return to the host. First continue on the live query, then try a
// new process with only the public session ID and a fresh user prompt.
for (const name of ["stop", "limit", "empty"]) {
  cases[name] = async (h) => {
    const { begin, batch, send, resume, wait, mark, requests } = h;
    const options =
      name === "stop"
        ? { hooks: batch(async () => ({ continue: false })) }
        : { maxTurns: 1 };
    await begin(options);
    mark("release sync");
    for (const n of [1, 2]) {
      const r = await wait(`result ${n}`);
      assert.equal(
        r.terminal_reason,
        name === "stop" ? "hook_stopped" : "max_turns",
      );
      assert.equal(requests.length, n);
      if (n === 2) await resume(r, options);
      await send(n === 1 ? (name === "empty" ? "" : steer) : complete);
      if (n === 1) {
        await wait("content_block_delta 2");
        await finish(h);
      }
    }
    await wait("result 3");
    checkMixed(requests);
    assert.equal(
      last(requests, 2).at(-1).text,
      name === "empty" ? "(no content)" : steer,
    );
    assert.equal(last(requests, 3).at(-1).text, complete);
    return 3;
  };
}

cases.backlog = async (h) => {
  const { begin, send, roundTrip, wait, requests } = h;
  await begin({ maxTurns: 1 });
  await send(queued, later);
  await roundTrip();
  await generate(h);
  await finish(h);
  await wait("result 2");
  firstSeen(requests, queued, 2);
  return 2;
};

// No synchronous work and no second tool batch. Let a queued turn start
// before the build finishes, or deliver its output during the final answer.
for (const name of ["late", "text", "stopHook"]) {
  cases[name] = async ({ begin, send, wait, mark, requests, roundTrip }) => {
    let stops = 0;
    const hooks =
      name === "stopHook"
        ? {
            Stop: [
              {
                hooks: [
                  async (input) => {
                    mark("Stop", input);
                    return ++stops === 1
                      ? {
                          hookSpecificOutput: {
                            hookEventName: "Stop",
                            additionalContext: complete,
                          },
                        }
                      : {};
                  },
                ],
              },
            ],
          }
        : {};
    await begin({ hooks }, [["build"]]);
    await wait("content_block_delta 2");
    if (name === "stopHook") mark("arrived", complete);
    else {
      await send(
        name === "late" ? queued : complete,
        name === "late" ? later : next,
      );
      await roundTrip();
    }
    mark("finish stream");
    const r = await wait("result 1");
    assert.equal(
      r.result,
      name === "stopHook" ? "Step 3. Done." : "Step 2. Done.",
    );
    if (name !== "stopHook") await wait("result 2");
    if (name === "late") {
      firstSeen(requests, queued, 3);
      await send(complete);
      await wait("result 3");
    }
    firstSeen(requests, complete, name === "late" ? 4 : 3);
    return name === "late" ? 4 : 3;
  };
}

cases.now = async ({ begin, send, wait, mark, requests }) => {
  await begin();
  await send(queued, { priority: "now" });
  await wait("result 1");
  mark("release sync");
  await wait("content_block_delta 2");
  await send(complete, { priority: "now" });
  await wait("disconnect 2");
  mark("finish stream");
  await wait("result 3");
  assert.equal(result(requests, 2, "manifest").is_error, true);
  firstSeen(requests, complete, 3);
  return 3;
};
cases.cancel = async (h) => {
  const { begin, send, roundTrip, interrupt, wait, requests } = h;
  await begin();
  const uuid = await send(queued, later);
  await roundTrip();
  const receipt = await interrupt();
  assert.deepEqual(receipt.still_queued, [uuid]);
  await wait("result 1");
  await generate(h);
  await finish(h);
  await wait("result 2");
  assert.equal(result(requests, 2, "manifest").is_error, true);
  firstSeen(requests, queued, 2);
  firstSeen(requests, calls.manifest[2], 0);
  return 3;
};
cases.restart = async (h) => {
  const { begin, interrupt, wait, mark, resume, send, requests } = h;
  await begin();
  await generate(h);
  await interrupt();
  const r = await wait("result 1");
  assert.equal(r.terminal_reason, "aborted_streaming");
  const delta = await wait("message_delta 2");
  assert.equal(delta.event.delta.stop_reason, null);
  await wait("message_stop 2");
  await wait("disconnect 2");
  mark("finish stream");
  await resume(r);
  await send(complete);
  await wait("result 2");
  firstSeen(requests, "Step 2.", 3);
  firstSeen(requests, complete, 3);
  firstSeen(requests, "toolu_lock", 0);
  return 3;
};

for (const name of [
  "mcpTimeout",
  "guarded",
  "rewriteTimeout",
  "guardedRewrite",
]) {
  cases[name] = async (h) => {
    const { begin, batch, mark, wait, requests } = h;
    const guarded = name.startsWith("guarded");
    const rewrite = name === "rewriteTimeout" || name === "guardedRewrite";
    const hooks = batch(async (_, input) => {
      const read = input.tool_calls.find(
        (c) => c.tool_use_id === "toolu_manifest",
      );
      if (guarded && read?.tool_response?.[0]?.text !== calls.manifest[2])
        return { continue: false };
      return {};
    });
    await begin({ timeout: 1000, hooks, rewrite, rewriteTimeout: 1 });
    const input = await wait("batch 1");
    const response = input.tool_calls[1].tool_response;
    if (rewrite) assert.equal(response[0].text, "placeholder");
    else assert.match(response, /timed out/);
    if (guarded) {
      await wait("result 1");
      mark("release sync");
      return 1;
    }
    await wait("request 2");
    await generate(h);
    await finish(h);
    await wait("result 1");
    assert.match(
      JSON.stringify(result(requests, 2, "manifest").content),
      rewrite ? /placeholder/ : /timed out/,
    );
    return 3;
  };
}
for (const [name, onFailure] of Object.entries({
  failOpen: "continue",
  failClosed: "block",
  hookTimeout: "block",
  hookTimeoutOpen: "continue",
  hookTimeoutDefault: undefined,
})) {
  cases[name] = async (h) => {
    const { begin, batch, wait, mark } = h;
    const hooks = batch(
      async (n) => {
        if (n === 2) return {};
        if (name.startsWith("hookTimeout")) {
          await wait("stale");
          return {};
        }
        throw Error("simulated failure");
      },
      { timeout: 1, onFailure },
    );
    await begin({ hooks });
    mark("release sync");
    if (name === "failOpen") {
      await wait("content_block_delta 2");
      await finish(h);
      await wait("result 1");
      return 3;
    }
    const r = await wait("result 1");
    if (name.startsWith("hookTimeout")) {
      assert.equal(r.subtype, "error_during_execution");
      assert.match(r.errors.join(" "), /session_crash.*AbortError/);
    } else {
      assert.equal(r.terminal_reason, "hook_stopped");
    }
    mark("stale");
    return 1;
  };
}

const names = process.argv.slice(2);
for (const name of names.length ? names : Object.keys(cases)) {
  assert(Object.hasOwn(cases, name), `unknown case: ${name}`);
  await run(name, cases[name]);
}
