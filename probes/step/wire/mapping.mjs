// Fleet-shaped values for the restricted, one-main-message path. Not a plugin ABI.
const text = (text) => ({ type: "text", text });

export class ModelError extends Error {
  recovery = "Unknown";
  constructor(kind, message, cause) {
    super(message, { cause });
    this.kind = kind;
  }
}

function requireStep(ok, message) {
  if (!ok) throw new ModelError("Other", message);
}

// The catalog is local. Fleet still needs configured IDs and limits.
export function describe(config, catalog) {
  const row = catalog.find((m) => m.resolvedModel === config.name);
  const extensions = row
    ? {
        adaptive_thinking: row.supportsAdaptiveThinking,
        effort: row.supportedEffortLevels,
      }
    : {};
  return { ...config, extensions };
}

export function continuation({ provenance, continuation_token }, model) {
  if (provenance.provider_id !== "claude-probe" || provenance.model_id !== model) {
    throw new ModelError("InvalidContinuation", "different model");
  }
  return JSON.parse(continuation_token);
}

// Only a complete adjacent batch, then optional user input. No transcript import.
export async function prompt(input, pending, blobs, limit = 1024 * 1024) {
  async function content(blocks) {
    const parts = [];
    for (const block of blocks) {
      if (block.type === "text") {
        parts.push(text(block.text));
        continue;
      }
      requireStep(block.type === "attachment", "unsupported content");
      const { blob_id, media_type, name } = block;
      const uri = `fleet://blob/${blob_id}`;
      const label = `Attachment (${media_type}): ${uri}` + (name ? ` (${name})` : "");
      const image = ["image/png", "image/jpeg", "image/gif", "image/webp"].includes(media_type);
      if (!image && media_type !== "application/pdf") {
        parts.push(text(`${label} [reference only]`));
        continue;
      }
      const info = await blobs.get(blob_id);
      if (!info || info.size > limit) {
        parts.push(text(`${label} [${info ? "over budget" : "unavailable"}]`));
        continue;
      }
      requireStep(info.media_type === media_type && (!image || info.image), "invalid attachment");
      const bytes = await blobs.read(blob_id, limit);
      requireStep(bytes.length === info.size, "attachment size changed");
      limit -= bytes.length;
      parts.push(text(label), {
        type: image ? "image" : "document",
        source: { type: "base64", media_type, data: bytes.toString("base64") },
      });
    }
    return parts;
  }

  const remaining = new Set(pending);
  const parts = [];
  for (const item of input) {
    switch (item.type) {
      case "tool_result":
        requireStep(remaining.delete(item.call_id), "unmatched or late tool result");
        parts.push({
          type: "tool_result",
          tool_use_id: item.call_id,
          is_error: item.output.is_error,
          content: await content(item.output.content),
        });
        break;
      case "user":
        requireStep(!remaining.size, "user input splits a tool batch");
        parts.push(...(await content(item.content)));
        break;
      case "compaction":
        throw new ModelError("InvalidCompaction", "no compatible compaction");
      default:
        throw new ModelError("Other", "need portable history replay");
    }
  }
  requireStep(!remaining.size && parts.length, "missing input");
  return {
    type: "user",
    message: { role: "user", content: parts },
    parent_tool_use_id: null,
    client_composed: true,
  };
}

function start(index, block, offered) {
  switch (block.type) {
    case "text":
      return ["TextStart", index];
    case "thinking":
    case "redacted_thinking":
      return ["ReasoningStart", index];
    case "tool_use": {
      const tool = offered.get(block.name);
      requireStep(tool, "unknown tool");
      return ["ToolCallStart", index, block.id, tool.key];
    }
    default:
      throw new ModelError("Other", "unsupported output");
  }
}

function output(block, offered) {
  switch (block.type) {
    case "text":
      return { type: "text", text: block.text };
    case "thinking":
      return {
        type: "reasoning",
        content: block.thinking || null,
        attestation: block.signature,
      };
    case "redacted_thinking":
      return { type: "reasoning", redacted_content: block.data };
    case "tool_use": {
      const { key, is_async } = offered.get(block.name);
      return {
        type: "tool_call",
        id: block.id,
        tool: key,
        is_async,
        input: block.input,
      };
    }
  }
}

function usage({
  input_tokens,
  output_tokens,
  cache_read_input_tokens = 0,
  cache_creation_input_tokens = 0,
}) {
  const input = input_tokens + cache_read_input_tokens + cache_creation_input_tokens;
  return {
    input,
    output: output_tokens,
    cache_read: cache_read_input_tokens,
    cache_write: cache_creation_input_tokens,
    context: input + output_tokens,
  };
}

// As in provider-step the transport can be buffered. Previews are not commits.
export function* decode({ events, failure, batch, resume }, offered) {
  let message, stop, cursor, active, completed, result, apiError;
  let stopped = false;
  const blocks = [];
  for (const m of events) {
    requireStep(
      !m.parent_tool_use_id &&
        !m.aborted &&
        !m.supersedes?.length &&
        !m.abandoned_blocks &&
        m.subtype !== "model_refusal_fallback",
      "not a clean main stream",
    );
    if (m.type === "result") {
      requireStep(!result, "multiple results");
      result = m;
    } else if (m.type === "assistant") {
      if (m.error || m.message.model === "<synthetic>") {
        apiError = m.error ?? "synthetic assistant";
        continue;
      }
      requireStep(
        message?.id === m.message.id && active && !completed && m.message.content.length === 1,
        "unexpected assistant",
      );
      completed = m.message.content[0];
      cursor = m.uuid;
    } else if (m.type === "stream_event") {
      requireStep(!stopped && !result, "additional model stream");
      const { type, index, content_block, delta } = m.event;
      switch (type) {
        case "message_start":
          requireStep(!message, "additional model message");
          message = m.event.message;
          break;
        case "content_block_start":
          requireStep(message && !active && index === blocks.length, "unexpected block");
          active = content_block;
          yield start(index, active, offered);
          break;
        case "content_block_delta":
          requireStep(active && index === blocks.length, "unexpected delta");
          if (active.type === "text" && delta.type === "text_delta")
            yield ["TextDelta", index, delta.text];
          else if (active.type === "thinking" && delta.type === "thinking_delta")
            yield ["ReasoningDelta", index, delta.thinking];
          else if (active.type === "tool_use" && delta.type === "input_json_delta")
            yield ["ToolInputDelta", index, delta.partial_json];
          else
            requireStep(
              active.type === "thinking" && delta.type === "signature_delta",
              "unsupported delta",
            );
          break;
        case "content_block_stop": {
          requireStep(
            active &&
              completed?.type === active.type &&
              index === blocks.length &&
              completed.id === active.id &&
              completed.name === active.name,
            "incomplete block",
          );
          const value = output(completed, offered);
          blocks.push(value);
          yield ["OutputEnd", index, value];
          active = completed = null;
          break;
        }
        case "message_delta":
          stop = delta.stop_reason;
          break;
        case "message_stop":
          stopped = true;
          break;
      }
    }
  }
  if (failure || apiError || result?.is_error || result?.subtype !== "success") {
    if (result?.terminal_reason === "prompt_too_long")
      throw new ModelError("ContextTooLong", "prompt too long", failure);
    if (
      resume &&
      !message &&
      result?.errors?.includes(`No conversation found with session ID: ${resume.session}`)
    ) {
      throw new ModelError("InvalidContinuation", "missing native session", failure);
    }
    throw new ModelError("Other", apiError ?? result?.subtype ?? "incomplete query", failure);
  }
  const calls = blocks.filter((b) => b.type === "tool_call").map((b) => b.id);
  requireStep(
    stopped &&
      !active &&
      cursor &&
      stop === result.stop_reason &&
      new Set(calls).size === calls.length,
    "incomplete message",
  );
  if (calls.length) {
    requireStep(
      stop === "tool_use" &&
        result.terminal_reason === "hook_stopped" &&
        batch?.length === calls.length &&
        calls.every((id, i) => id === batch[i]),
      "tool gate mismatch",
    );
  } else {
    requireStep(
      !batch && stop === "end_turn" && result.terminal_reason === "completed",
      "unexpected stop",
    );
  }
  yield [
    "ResponseEnd",
    {
      output: blocks,
      usage: usage(result.usage),
      provenance: { provider_id: "claude-probe", model_id: message.model },
      continuation_token: JSON.stringify({
        session: result.session_id,
        cursor,
        calls,
      }),
    },
  ];
}
