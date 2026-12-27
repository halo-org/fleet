import { isDeepStrictEqual as equal } from 'node:util';
import { check, StepError } from './proposals.mjs';
import { InvalidContinuation } from './history.mjs';

export class ContextTooLong extends Error {}

function start(block, session) {
  switch (block.type) {
    case 'text': return { type: 'text_start' };
    case 'thinking':
    case 'redacted_thinking': return { type: 'reasoning_start' };
    case 'tool_use':
      if (block.name === 'WebSearch' && session.allowedTools.includes(block.name)) {
        return { type: 'search_start', id: block.id };
      }
      return { type: 'tool_start', id: block.id, tool: session.gate.index(block.name) };
    default: throw new StepError('Unsupported Claude output');
  }
}

function delta({ type, name }, update, emit) {
  if (name === 'WebSearch' && type === 'tool_use' && update.type === 'input_json_delta') return;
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

function auxiliaryUsage(session, result) {
  const previous = session.totals;
  const totals = {};
  const extra = {};
  for (const [key, field] of Object.entries({
    input_tokens: 'inputTokens', output_tokens: 'outputTokens',
    cache_read_input_tokens: 'cacheReadInputTokens', cache_creation_input_tokens: 'cacheCreationInputTokens',
  })) {
    totals[key] = Object.values(result.modelUsage).reduce((sum, model) => sum + model[field], 0);
    extra[key] = previous ? Math.max(0, totals[key] - (previous[key] ?? 0) - result.usage[key]) : 0;
  }
  session.totals = totals;
  return extra;
}

function queryError(result, assistant, content) {
  if (result.api_error === 'prompt_too_long' || assistant?.api_error === 'prompt_too_long') {
    return new ContextTooLong();
  }
  const category = assistant?.error ?? result.subtype;
  const known = [
    'authentication_failed', 'oauth_org_not_allowed', 'account_on_hold', 'verification_required',
    'billing_error', 'rate_limit', 'overloaded', 'invalid_request', 'model_not_found', 'server_error',
    'max_output_tokens', 'cloud_credential_error', 'error_during_execution', 'error_max_turns',
    'error_max_budget_usd', 'error_max_structured_output_retries',
  ];
  const details = [];
  const status = result.api_error_status ?? assistant?.api_error_status;
  if (Number.isInteger(status) && status >= 400 && status <= 599) details.push(`HTTP ${status}`);
  if (['blocking_limit', 'image_error', 'model_error', 'api_error', 'max_turns', 'turn_setup_failed']
    .includes(result.terminal_reason)) details.push(result.terminal_reason);
  const code = result.api_error ?? assistant?.api_error;
  if (['image_too_large', 'media_removed'].includes(code)) details.push(code);
  let images = 0;
  let textBytes = 0;
  for (const block of content) {
    if (block.type === 'image') images++;
    if (block.type === 'text') textBytes += Buffer.byteLength(block.text);
  }
  details.push(`prompt blocks=${content.length}`, `images=${images}`, `text bytes=${textBytes}`);
  return new StepError(`Claude Code: ${known.includes(category) ? category : 'unknown'} (${details.join(', ')})`);
}

export async function consume(session, previous, content, emit) {
  const { query, gate } = session;
  let message, active, completed, stop, failedAssistant;
  const blocks = [];
  const usage = [];
  const ids = new Set(previous?.ids);
  const searches = new Set();
  let model;
  let index = 0;
  let stopped = false;
  let searched = false;
  const calls = [];
  while (true) {
    const { value: m, done } = await query.next();
    check(!done, 'Incomplete Claude query');
    const heartbeat = m.type === 'tool_progress' && m.heartbeat === true && m.session_id === session.id &&
      !m.subagent_type && !m.subagent_retry && ((m.tool_name === 'WebSearch' && searches.has(m.parent_tool_use_id)) ||
        [...calls, ...(previous?.calls ?? [])].some(call => call.id === m.parent_tool_use_id && call.name === m.tool_name));
    check((!m.parent_tool_use_id || heartbeat) && !m.aborted && !m.supersedes?.length && !m.abandoned_blocks &&
      !['compact_boundary', 'model_refusal_fallback'].includes(m.subtype), 'Unexpected Claude stream');
    if (m.type === 'system' && m.subtype === 'init') {
      check(!message && m.claude_code_version === CLAUDE_CODE_VERSION &&
        equal(m.tools.toSorted(), session.allowedTools.toSorted()), 'Unexpected Claude version or tools');
      session.initialized = true;
    } else if (m.type === 'result') {
      if (m.terminal_reason === 'prompt_too_long') throw new ContextTooLong();
      if (!message && previous && (m.startup_failure_reason === 'resume_target_not_found' ||
          m.errors?.includes(`No conversation found with session ID: ${previous.session}`))) {
        throw new InvalidContinuation();
      }
      if (failedAssistant || m.subtype !== 'success' || m.is_error) throw queryError(m, failedAssistant, content);
      check(stopped && !calls.length && stop === 'end_turn' && m.stop_reason === stop &&
        m.terminal_reason === 'completed' && m.session_id === session.id, 'Unexpected Claude stop');
      if (session.allowedTools.includes('WebSearch')) usage.unshift(auxiliaryUsage(session, m));
      break;
    } else if (m.type === 'user' && searches.size) {
      check(m.session_id === session.id && !m.tool_use_result?.detachedToolCall &&
        m.message.content.every(block => block.type === 'tool_result' && searches.delete(block.tool_use_id)),
        'Unexpected Claude search result');
      blocks.push({ type: m.type, uuid: m.uuid, content: m.message.content });
    } else if (m.type === 'assistant') {
      if (m.error || m.message.model === '<synthetic>') {
        failedAssistant = m;
        continue;
      }
      check(m.session_id === session.id && m.message.id === message?.id && active &&
        !completed && m.message.content.length === 1, 'Unexpected Claude assistant');
      completed = m.message.content[0];
      blocks.push({ type: m.type, uuid: m.uuid, content: m.message.content });
    } else if (m.type === 'stream_event') {
      const event = m.event;
      if (stopped && searched && !searches.size && event.type === 'message_start') {
        message = stop = null;
        index = 0;
        stopped = searched = false;
      }
      check(session.initialized && !stopped, 'Unexpected Claude inference');
      switch (event.type) {
        case 'message_start':
          check(!message && !searches.size, 'Unexpected Claude message');
          gate.start();
          message = event.message;
          model ??= message.model;
          check(message.model === model, 'Claude model changed during search');
          usage.push({});
          updateUsage(usage.at(-1), message.usage);
          break;
        case 'content_block_start':
          check(message && !active && event.index === index, 'Unexpected Claude block');
          active = event.content_block;
          emit(start(active, session));
          break;
        case 'content_block_delta':
          check(active && event.index === index, 'Unexpected Claude delta');
          delta(active, event.delta, emit);
          break;
        case 'content_block_stop':
          check(active && completed?.type === active.type && event.index === index &&
            completed.id === active.id && completed.name === active.name, 'Incomplete Claude output');
          if (completed.type === 'tool_use') {
            const { id, name, input } = completed;
            check(id, 'Missing Claude tool ID');
            check(!ids.has(id), 'Reused Claude tool ID');
            ids.add(id);
            if (name === 'WebSearch') {
              searched = true;
              searches.add(id);
              emit({ type: 'search', id, input });
            } else {
              calls.push({ id, name, input });
              emit({ type: 'tool_use', id, tool: gate.index(name), input });
            }
          } else {
            emit(completed);
          }
          active = completed = null;
          index++;
          break;
        case 'message_delta':
          updateUsage(usage.at(-1), event.usage);
          stop = event.delta.stop_reason;
          break;
        case 'message_stop':
          check(!failedAssistant && !active && index, 'Incomplete Claude response');
          stopped = true;
          if (calls.length || searched) check(stop === 'tool_use', 'Unexpected Claude tool stop');
          if (calls.length) {
            check(!searches.size, 'Claude proposed Fleet tools with an unfinished WebSearch');
            gate.hold(calls);
          }
          break;
      }
    }
    if (stopped && calls.length) break;
  }
  return { calls, blocks, model, usage };
}
