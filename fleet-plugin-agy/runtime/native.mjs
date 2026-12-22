import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { existsSync, mkdirSync, realpathSync, writeFileSync } from 'node:fs';
import { isAbsolute, join, resolve } from 'node:path';
import { PassThrough } from 'node:stream';
import { isDeepStrictEqual as equal } from 'node:util';
import { check, frames, LIMIT, listen, packet } from './io.mjs';

const profile = `---
name: fleet
description: Fleet assistant
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: true
commandExecutionPolicy: "off"
tools: []
hooks: [guard.json]
---
`;

function executable() {
  const dirs = process.env.PATH.split(':').filter(isAbsolute);
  const path = ['agy', 'antigravity'].flatMap(name => dirs.map(dir => join(dir, name))).find(existsSync);
  if (!path) throw new Error('agy not installed on trusted PATH');
  return realpathSync(path);
}

function configure(home, socket, { system, tools }) {
  const agents = join(home, '.gemini/config/agents');
  mkdirSync(agents, { recursive: true });
  mkdirSync(join(home, 'work'), { recursive: true });
  let prompt = profile + system + '\n';
  if (tools.length) {
    prompt += '\nUse call_mcp_tool with ServerName fleet, ToolName and Arguments. Only these tools are available:\n';
    prompt += JSON.stringify(tools.map(tool => tool.mcp)) + '\n';
  }
  writeFileSync(join(agents, 'fleet.md'), prompt);
  const args = [join(import.meta.dirname, 'relay.mjs'), socket];
  const hook = { type: 'command', command: 'fleet-hook' };
  const fleet = { PreInvocation: [hook], PreToolUse: [{ matcher: '*', hooks: [hook] }] };
  writeFileSync(join(agents, 'guard.json'), packet({ fleet }));
  const enabledTools = tools.map(tool => tool.mcp.name);
  const mcpServers = tools.length ? { fleet: { command: process.execPath, args, enabledTools } } : {};
  writeFileSync(join(agents, '../mcp_config.json'), packet({ mcpServers }));
  const config = join(home, '.gemini/antigravity-cli');
  mkdirSync(config, { recursive: true });
  writeFileSync(join(config, 'settings.json'), packet({
    agentMode: '', allowNonWorkspaceAccess: false, historySize: 0,
    permissions: {
      allow: enabledTools.map(name => `mcp(fleet/${name})`),
      deny: ['command(*)', 'read_file(*)', 'write_file(*)', 'read_url(*)', 'execute_url(*)'],
    },
  }));
}

function counters(tokens) {
  const cache_read = tokens.cachedReadTokens ?? 0;
  const cache_write = tokens.cachedWriteTokens ?? 0;
  return {
    input: (tokens.inputTokens ?? 0) + cache_read + cache_write,
    output: tokens.outputTokens ?? 0, cache_read, cache_write,
  };
}

function reply(event, id) {
  check(event.jsonrpc === '2.0' && event.id === id, 'wrong agy ACP reply');
  check(!event.error, `agy ACP request ${id} failed: ${event.error?.code}`);
  return event.result;
}

export class Job {
  socket = resolve(randomBytes(8).toString('hex') + '.sock');
  events = new PassThrough({ objectMode: true, highWaterMark: 32 });
  guards = [];
  steering = [];
  invocations = 0;
  expectedUsers = [];
  announced = [];
  usage = counters({});
  used = 0;

  constructor(home, context) {
    this.home = home;
    this.context = context;
    this.tools = new Map(context.tools.map(tool => [tool.mcp.name, tool]));
  }

  async start(resume) {
    check(!import.meta.dirname.includes(':'), 'invalid agy hook directory');
    configure(this.home, this.socket, this.context);
    this.disconnect = await listen(this.socket, socket => this.peer(socket));
    check(!this.failed, 'agy launch interrupted');
    const args = [
      'acp', '--disable-telemetry', '--include-default-customizations=false', '--agent', 'fleet',
    ];
    const child = spawn(executable(), args, {
      cwd: join(this.home, 'work'), stdio: ['pipe', 'pipe', 'ignore'],
      env: {
        HOME: this.home, PATH: import.meta.dirname, FLEET_AGY_HOOK: this.socket,
        AGY_CLI_DISABLE_AUTO_UPDATE: 'true', AGY_CLI_MODEL_API_MAX_RETRIES: '0',
      },
    });
    await this.initialize(child, resume);
  }

  async initialize(child, resume) {
    this.child = child;
    this.exited = new Promise(resolve => {
      child.once('exit', resolve);
      child.on('error', () => {
        if (!child.pid) resolve(null);
        this.fail();
      });
    });
    child.stdin.on('error', () => this.fail());
    const output = frames(child.stdout, 'agy output');
    const setup = async (id, method, params) => {
      this.send(id, method, params);
      for (;;) {
        const { value: event, done } = await output.next();
        if (done) throw new Error('agy exited before initialization');
        if (!('method' in event)) return reply(event, id);
        this.update(event);
      }
    };
    const init = await setup(1, 'initialize', { protocolVersion: 1, clientCapabilities: {} });
    check(init.protocolVersion === 1 && init.agentInfo.version === '1.6.1', 'unsupported agy ACP version');
    this.images = init.agentCapabilities.promptCapabilities?.image === true;
    this.session = resume;
    const params = { cwd: join(this.home, 'work'), mcpServers: [] };
    if (resume) params.sessionId = resume;
    const opened = await setup(2, resume ? 'session/resume' : 'session/new', params);
    const session = opened.sessionId;
    check(/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(session) && (!resume || resume === session),
      'wrong agy session');
    this.session = session;
    await setup(3, 'session/set_model', { sessionId: session, modelId: this.context.model });
    this.read(output);
  }

  send(id, method, params) {
    this.child.stdin.write(packet({ jsonrpc: '2.0', id, method, params }));
  }

  update(event) {
    check(event.jsonrpc === '2.0' && event.method === 'session/update' && !('id' in event),
      'unexpected agy ACP request or notification');
    check(this.session && event.params.sessionId === this.session, 'wrong agy update session');
    const { update } = event.params;
    if (update.sessionUpdate === 'available_commands_update') {
      check(update.availableCommands.every(c => ['plan', 'learn', 'usage'].includes(c.name)),
        'unexpected agy slash command');
    }
    return update;
  }

  async read(output) {
    try {
      for await (const event of output) {
        if (!this.events.write({ event })) await once(this.events, 'drain');
      }
    } catch (error) {
      this.fail(error);
    } finally {
      this.events.end();
    }
  }

  fail(error) {
    if (this.failed) return;
    this.failed = error ?? new Error('agy job stopped');
    this.kill();
  }

  kill() {
    this.child?.stdout.destroy();
    this.child?.kill('SIGKILL');
  }

  async close() {
    clearTimeout(this.timer);
    this.disconnect?.();
    this.events.destroy();
    this.kill();
    await this.exited;
  }

  async peer(socket) {
    try {
      for await (const request of frames(socket, 'agy hook or MCP request')) {
        if ('hookEventName' in request) {
          socket.end(packet(this.hook(request)));
          return;
        }
        const reply = this.mcp(request, socket);
        if (reply && !socket.write(packet(reply))) await once(socket, 'drain');
      }
      check(this.pending?.socket !== socket, 'lost MCP callback');
      socket.end();
    } catch (error) {
      socket.end(packet({ decision: 'deny', reason: 'Invalid Fleet hook or MCP request' }));
      this.fail(error);
    }
  }

  hook(event) {
    check(this.session && event.rootConversationId === this.session && event.conversationId === this.session,
      'wrong agy hook session');
    check(event.modelName === this.context.model, 'unexpected agy model');
    if (event.hookEventName === 'PreInvocation') {
      check(!this.pending && event.invocationNum === this.invocations, 'unexpected agy invocation');
      this.invocations++;
      this.expectedUsers = this.expectedUsers.concat(this.steering);
      return { injectSteps: this.steering.splice(0).map(userMessage => ({ userMessage })) };
    }
    const { name, args } = event.toolCall;
    check(event.hookEventName === 'PreToolUse' && name === 'call_mcp_tool' && args.ServerName === 'fleet' &&
      this.tools.has(args.ToolName), 'Only advertised Fleet tools are available');
    check(this.guards.length < 64, 'too many outstanding agy tool guards');
    this.guards.push([args.ToolName, args.Arguments ?? {}]);
    return {};
  }

  mcp({ id, method, params }, socket) {
    check(method !== 'notifications/cancelled', 'agy canceled the callback');
    if (id === undefined) return;
    const reply = { jsonrpc: '2.0', id };
    switch (method) {
      case 'initialize':
        reply.result = {
          protocolVersion: params.protocolVersion, capabilities: { tools: {} },
          serverInfo: { name: 'fleet', version: '1' },
        };
        break;
      case 'tools/list':
        reply.result = { tools: this.context.tools.map(tool => tool.mcp) };
        break;
      case 'tools/call': {
        const { _meta, name, arguments: input = {} } = params;
        check(this.session && _meta['antigravity.google/conversation_id'] === this.session &&
          _meta['antigravity.google/root_conversation_id'] === this.session, 'wrong MCP session');
        const guard = this.guards.findIndex(args => equal(args, [name, input]));
        check(this.invocations && !this.pending && input && typeof input === 'object' && !Array.isArray(input) &&
          this.tools.has(name) && guard >= 0 && !this.events.writableEnded, 'unexpected MCP request');
        this.guards.splice(guard, 1);
        const call = { id: randomBytes(16).toString('hex'), index: this.tools.get(name).index, input };
        this.pending = { call, socket, reply };
        this.events.write({ call, name });
        return;
      }
      case 'ping':
        reply.result = {};
        break;
      default:
        reply.error = { code: -32601, message: 'Method not found' };
    }
    return reply;
  }

  holding(call) {
    return !this.failed && this.child.exitCode === null && this.child.signalCode === null &&
      this.pending?.socket.writable && !this.pending.socket.readableEnded && equal(call, this.pending.call);
  }

  observe(update) {
    switch (update.sessionUpdate) {
      case 'agent_message_chunk':
        check(update.content.type === 'text', 'unexpected agy response content');
        return update.content.text;
      case 'user_message_chunk':
        check(update.content.type === 'text' && this.expectedUsers.shift() === update.content.text,
          'unexpected agy steering echo');
        break;
      case 'usage_update': {
        const tokens = update._meta?.antigravity?.turnUsage;
        if (tokens) {
          this.usage = counters(tokens);
          this.used = update.used;
        }
        break;
      }
      case 'tool_call':
      case 'tool_call_update': {
        check(update.name === 'call_mcp_tool', 'unexpected native tool');
        if (update.sessionUpdate === 'tool_call') {
          const args = update.args;
          check(args.ServerName === 'fleet' && this.tools.has(args.ToolName), 'unexpected agy MCP tool');
          check(this.announced.length < 64, 'too many outstanding agy tool announcements');
          this.announced.push([args.ToolName, args.Arguments ?? {}]);
        }
        break;
      }
      default:
        check(['agent_thought_chunk', 'available_commands_update', 'session_info_update', 'config_option_update']
          .includes(update.sessionUpdate), 'unexpected agy update');
    }
  }

  async advance(result, messages, preview) {
    if (!result) {
      const text = messages.map(message => message.text).join('\n\n');
      const prompt = [{ type: 'text', text }, ...messages.flatMap(message => message.images)];
      this.send(4, 'session/prompt', { sessionId: this.session, prompt });
    } else {
      const { socket, reply } = this.pending;
      this.pending = null;
      reply.result = { content: [{ type: 'text', text: result.text }, ...result.images], isError: result.error };
      socket.write(packet(reply));
    }

    const before = this.usage;
    let text = '';
    let size = 0;
    let final = false;
    let callback;
    let call;
    for await (const item of this.events.iterator({ destroyOnReturn: false })) {
      if (this.failed) throw this.failed;
      const { event } = item;
      if (final) {
        check(event && this.update(event).sessionUpdate === 'session_info_update', 'extra agy output');
      } else if (item.call) {
        callback = item;
      } else if (!('method' in event)) {
        const answer = reply(event, 4);
        check(answer.stopReason === 'end_turn' && text.trim(), 'agy did not return a successful answer');
        check(answer.usage && answer.usage.outputTokens > before.output, 'unmetered or ambiguous agy answer');
        this.usage = counters(answer.usage);
        final = true;
        this.child.stdin.end();
      } else {
        const delta = this.observe(this.update(event));
        if (delta) {
          size += Buffer.byteLength(delta);
          check(size <= LIMIT, 'agy response too large');
          text += delta;
          preview(delta);
        }
      }
      if (callback && this.announced.length) {
        call = callback.call;
        check(!final && this.holding(call), 'lost MCP callback');
        check(equal(this.announced.shift(), [callback.name, callback.call.input]), 'mismatched agy tool announcement');
        break;
      }
    }
    if (this.failed) throw this.failed;
    if (!call) {
      check(final && await this.exited === 0 && !this.failed && this.invocations && !this.pending &&
        !this.guards.length && !this.steering.length && !this.expectedUsers.length && !this.announced.length,
        'incomplete agy task');
    }
    const usage = { context: this.used };
    for (const [key, value] of Object.entries(this.usage)) {
      check(value >= before[key], 'agy turn usage regressed');
      usage[key] = value - before[key];
    }
    return { call, text: text.trim(), usage };
  }
}
