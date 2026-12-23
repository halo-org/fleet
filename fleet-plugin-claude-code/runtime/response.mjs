import { isDeepStrictEqual as equal } from 'node:util';
import { check, StepError } from './proposals.mjs';
import { InvalidContinuation } from './history.mjs';

export class ContextTooLong extends Error {}

function start(block, gate) {
  switch (block.type) {
    case 'text': return { type: 'text_start' };
    case 'thinking':
    case 'redacted_thinking': return { type: 'reasoning_start' };
    case 'tool_use': return { type: 'tool_start', id: block.id, tool: gate.index(block.name) };
    default: throw new StepError('Unsupported Claude output');
  }
}

function delta(type, update, emit) {
  if ((type === 'text' && update.type === 'text_delta') ||
      (type === 'thinking' && update.type === 'thinking_delta') ||
      (type === 'tool_use' && update.type === 'input_json_delta')) {
    emit(update);
  } else {
    check(type === 'thinking' && update.type === 'signature_delta', 'Unsupported Claude delta');
  }
}

function updateUsage(usage, update) {
  for (const [key, count] of Object.entries(update)) {
    if (count != null) usage[key] = count;
  }
}

export async function consume(session, previous, emit) {
  const { query, gate } = session;
  let message, active, completed, stop, apiError;
  const blocks = [];
  const usage = {};
  let index = 0;
  let stopped = false;
  const calls = [];
  while (true) {
    const { value: m, done } = await query.next();
    check(!done, 'Incomplete Claude query');
    const heartbeat = m.type === 'tool_progress' && m.heartbeat === true && m.session_id === session.id &&
      !m.subagent_type && !m.subagent_retry && [...calls, ...(previous?.calls ?? [])].some(call =>
        call.id === m.parent_tool_use_id && call.name === m.tool_name);
    check((!m.parent_tool_use_id || heartbeat) && !m.aborted && !m.supersedes?.length && !m.abandoned_blocks &&
      !['compact_boundary', 'model_refusal_fallback'].includes(m.subtype), 'Unexpected Claude stream');
    if (m.type === 'system' && m.subtype === 'init') {
      check(!message && m.claude_code_version === CLAUDE_CODE_VERSION &&
        equal(m.tools.toSorted(), gate.options.allowedTools.toSorted()), 'Unexpected Claude version or tools');
      session.initialized = true;
    } else if (m.type === 'result') {
      if (m.terminal_reason === 'prompt_too_long') throw new ContextTooLong();
      if (!message && previous && (m.startup_failure_reason === 'resume_target_not_found' ||
          m.errors?.includes(`No conversation found with session ID: ${previous.session}`))) {
        throw new InvalidContinuation();
      }
      check(!apiError && m.subtype === 'success' && !m.is_error,
        `Claude Code: ${apiError ?? m.subtype}`);
      check(stopped && !calls.length && stop === 'end_turn' && m.stop_reason === stop &&
        m.terminal_reason === 'completed' && m.session_id === session.id, 'Unexpected Claude stop');
      break;
    } else if (m.type === 'assistant') {
      if (m.error || m.message.model === '<synthetic>') {
        apiError = m.error ?? 'synthetic assistant';
        continue;
      }
      check(m.session_id === session.id && m.message.id === message?.id && active &&
        !completed && m.message.content.length === 1, 'Unexpected Claude assistant');
      completed = m.message.content[0];
      blocks.push({ uuid: m.uuid, content: completed });
    } else if (m.type === 'stream_event') {
      check(session.initialized && !stopped, 'Unexpected Claude inference');
      const event = m.event;
      switch (event.type) {
        case 'message_start':
          check(!message, 'Multiple Claude messages');
          gate.start();
          message = event.message;
          updateUsage(usage, message.usage);
          break;
        case 'content_block_start':
          check(message && !active && event.index === index, 'Unexpected Claude block');
          active = event.content_block;
          emit(start(active, gate));
          break;
        case 'content_block_delta':
          check(active && event.index === index, 'Unexpected Claude delta');
          delta(active.type, event.delta, emit);
          break;
        case 'content_block_stop':
          check(active && completed?.type === active.type && event.index === index &&
            completed.id === active.id && completed.name === active.name, 'Incomplete Claude output');
          if (completed.type === 'tool_use') {
            const { id, name, input } = completed;
            check(id, 'Missing Claude tool ID');
            calls.push({ id, name, input });
            emit({ type: 'tool_use', id, tool: gate.index(name), input });
          } else {
            emit(completed);
          }
          active = completed = null;
          index++;
          break;
        case 'message_delta':
          updateUsage(usage, event.usage);
          stop = event.delta.stop_reason;
          break;
        case 'message_stop':
          check(!apiError && !active && blocks.length && blocks.length === index, 'Incomplete Claude response');
          stopped = true;
          if (calls.length) {
            check(stop === 'tool_use', 'Unexpected Claude tool stop');
            gate.hold(calls);
          }
          break;
      }
    }
    if (stopped && calls.length) break;
  }
  return { calls, blocks, model: message.model, usage };
}
