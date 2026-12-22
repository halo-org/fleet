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
  return {
    agentMode: '', allowNonWorkspaceAccess: false, historySize: 0,
    permissions: {
      allow: enabledTools.map(name => `mcp(fleet/${name})`),
      deny: ['command(*)', 'read_file(*)', 'write_file(*)', 'read_url(*)', 'execute_url(*)'],
    },
  };
}

export class Job {
  socket = resolve(randomBytes(8).toString('hex') + '.sock');
  events = new PassThrough({ objectMode: true, highWaterMark: 32 });
  guards = [];
  steering = [];
  invocations = 0;
  expectedUsers = 1;

  constructor(home, context) {
    this.home = home;
    this.context = context;
    this.tools = new Map(context.tools.map(tool => [tool.mcp.name, tool]));
  }

  async start(resume) {
    check(!import.meta.dirname.includes(':'), 'invalid agy hook directory');
    const settings = configure(this.home, this.socket, this.context);
    this.disconnect = await listen(this.socket, socket => this.peer(socket));
    check(!this.failed, 'agy launch interrupted');
    const args = [
      '--no-server', '--disable-slash-commands', '--agent', 'fleet', '--model', this.context.model,
      '--settings', JSON.stringify(settings), '--print-timeout', '30m',
      '--input-format', 'stream-json', '--output-format', 'stream-json', '-p', '',
    ];
    if (resume) args.push('--resume', resume);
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
    const { value: init, done } = await output.next();
    if (done) throw new Error('agy exited before initialization');
    check(init.event === 'init', 'agy did not initialize');
    const session = init.conversation_id;
    check(/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(session) && (!resume || resume === session),
      'wrong agy session');
    this.session = session;
    this.read(output);
  }

  async read(output) {
    try {
      for await (const event of output) {
        check(['result', 'step_update'].includes(event.event), 'unknown agy event');
        if (!this.events.write(event)) await once(this.events, 'drain');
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
      this.expectedUsers += this.steering.length;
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
        this.events.write({ event: 'callback', call });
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

  async advance(result, messages, preview) {
    if (!result) {
      const message = { role: 'user', content: messages.join('\n\n') };
      this.child.stdin.write(packet({ event: 'user', message }));
    } else {
      const { socket, reply } = this.pending;
      this.pending = null;
      this.steering = this.steering.concat(messages);
      reply.result = { content: [{ type: 'text', text: result.text }], isError: result.error };
      socket.write(packet(reply));
    }

    const usage = { input: 0, output: 0, cache_read: 0, context: 0 };
    let text = '';
    let size = 0;
    let final;
    for await (const event of this.events.iterator({ destroyOnReturn: false })) {
      if (this.failed) throw this.failed;
      check(!final, 'extra agy output');
      if (event.event === 'callback') {
        check(this.holding(event.call), 'lost MCP callback');
        return { call: event.call, text: text.trim(), usage };
      }
      if (event.event === 'result') {
        final = event.result;
        check(final.conversation_id === this.session && final.status === 'SUCCESS' &&
          !final.denied_actions?.length && final.response.trim() && text.trim(), 'agy did not return a successful answer');
        this.child.stdin.end();
        continue;
      }
      const step = event.step_update;
      check(step.conversation_id === this.session, 'wrong agy step session');
      if (step.step_type === 'agent_response') {
        if (step.text_delta) {
          size += Buffer.byteLength(step.text_delta);
          check(size <= LIMIT, 'agy response too large');
          text += step.text_delta;
          preview(step.text_delta);
        }
        if (step.state === 'DONE' && step.usage) {
          const tokens = step.usage;
          const cache = tokens.cache_read_tokens ?? 0;
          usage.input += tokens.input_tokens + cache;
          usage.output += tokens.output_tokens;
          usage.cache_read += cache;
          usage.context = tokens.total_tokens + cache;
        }
      } else if (step.step_type === 'user_input' && step.state === 'DONE') {
        this.expectedUsers--;
      } else if (step.step_type === 'tool') {
        check(step.tool_name === 'call_mcp_tool', 'unexpected native tool');
      } else {
        check(['system_message', 'checkpoint'].includes(step.step_type), 'unexpected agy step');
      }
    }
    if (this.failed) throw this.failed;
    check(final && await this.exited === 0 && !this.failed && this.invocations && !this.pending &&
      !this.guards.length && !this.steering.length && !this.expectedUsers, 'incomplete agy task');
    return { text: text.trim(), usage };
  }
}
