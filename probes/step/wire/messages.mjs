import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { createServer } from "node:http";
import { once } from "node:events";

const text = { type: "text", text: "" };
const thinking = { type: "thinking", thinking: "", signature: "" };
const redacted = { type: "redacted_thinking", data: "b3BhcXVl" };
const call = (id) => ({
  type: "tool_use",
  id,
  name: "mcp__fleet__lookup",
  input: {},
});

const answer = [[text, "Do", "ne."]];
export const proposal = [
  [thinking, "Test ", "summary", { type: "signature_delta", signature: "c2ln" }],
  [redacted],
  [text, "Looking", "…"],
  [call("toolu_1"), '{"q":', '"plot"}'],
  [call("toolu_2"), '{"q":"log"}'],
];

function delta(type, value) {
  if (typeof value !== "string") return value;
  switch (type) {
    case "text":
      return { type: "text_delta", text: value };
    case "thinking":
      return { type: "thinking_delta", thinking: value };
    case "tool_use":
      return { type: "input_json_delta", partial_json: value };
  }
}

function reply(
  response,
  request,
  { status, error, blocks = answer, stop = blocks === proposal ? "tool_use" : "end_turn", cut },
) {
  if (status) {
    response.writeHead(status, {
      "Content-Type": "application/json",
      "retry-after": "1",
    });
    return response.end(JSON.stringify({ type: "error", error }));
  }
  const message = {
    id: `msg_${randomUUID()}`,
    type: "message",
    role: "assistant",
    model: request.model,
    content: [],
    stop_reason: null,
    usage: {
      input_tokens: 11,
      cache_creation_input_tokens: 13,
      cache_read_input_tokens: 17,
      output_tokens: 1,
    },
  };
  if (!request.stream) {
    response.writeHead(200, { "Content-Type": "application/json" });
    return response.end(
      JSON.stringify({
        ...message,
        content: [{ type: "text", text: "Replacement." }],
        stop_reason: "end_turn",
        usage: { ...message.usage, output_tokens: 23 },
      }),
    );
  }
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  function send(type, data = {}) {
    response.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`);
  }
  send("message_start", { message });
  for (const [index, [content_block, ...parts]] of blocks.entries()) {
    send("content_block_start", { index, content_block });
    for (const part of parts)
      send("content_block_delta", {
        index,
        delta: delta(content_block.type, part),
      });
    if (cut) return response.end();
    send("content_block_stop", { index });
  }
  send("message_delta", {
    delta: { stop_reason: stop, stop_sequence: null },
    usage: { output_tokens: 23 },
  });
  send("message_stop");
  response.end();
}

export async function fake(script) {
  const requests = [];
  const server = createServer(async (req, res) => {
    assert.equal(req.headers["x-api-key"], "dummy");
    assert.equal(req.method, "POST");
    assert.equal(req.url.split("?")[0], "/v1/messages");
    const chunks = [];
    for await (const b of req) chunks.push(b);
    const request = JSON.parse(Buffer.concat(chunks));
    const n = requests.push(request);
    assert(n <= 6, "request loop");
    reply(res, request, script[n - 1] ?? {});
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    requests,
    origin: `http://127.0.0.1:${server.address().port}`,
    close: () => server.close(),
  };
}
