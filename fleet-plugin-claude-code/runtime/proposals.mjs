import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { CallToolRequestSchema, ListToolsRequestSchema } from '@modelcontextprotocol/sdk/types.js';
import { isDeepStrictEqual as equal } from 'node:util';

export class StepError extends Error {}

export function check(condition, message) {
  if (!condition) throw new StepError(message);
}

const prefix = 'mcp__fleet__';

export function proposals(tools, abort) {
  const allowedTools = tools.map(tool => prefix + tool.name);
  check(new Set(allowedTools).size === tools.length, 'Duplicate Fleet tool');
  const instance = new McpServer({ name: 'fleet', version: '1' });
  instance.server.registerCapabilities({ tools: {} });
  instance.server.setRequestHandler(ListToolsRequestSchema, () => ({
    tools: tools.map(({ name, description, inputSchema }) => ({ name, description, inputSchema })),
  }));
  let gate = Promise.withResolvers();
  let remaining = new Map();
  const waiting = new Set();
  instance.server.setRequestHandler(CallToolRequestSchema, async ({ params }, { signal }) => {
    const id = params._meta?.['claudecode/toolUseId'];
    if (!id || waiting.has(id)) {
      abort();
      throw new StepError('Invalid Claude callback ID');
    }
    waiting.add(id);
    signal.addEventListener('abort', abort, { once: true });
    const results = await gate.promise;
    waiting.delete(id);
    const call = remaining.get(id);
    const result = results?.get(id);
    if (!result || call?.name !== prefix + params.name || !equal(call.input, params.arguments)) {
      abort();
      throw new StepError('Unexpected Claude callback');
    }
    remaining.delete(id);
    if (!remaining.size) gate = Promise.withResolvers();
    signal.removeEventListener('abort', abort);
    return { content: result.content };
  });
  const fleet = { type: 'sdk', name: 'fleet', instance, timeout: 1_200_000 };
  return {
    options: { allowedTools, mcpServers: tools.length ? { fleet } : {} },
    index(name) {
      const i = allowedTools.indexOf(name);
      check(i !== -1, 'Unadvertised Claude tool');
      return i;
    },
    start() {
      check(!remaining.size, 'Missing Claude callback');
    },
    hold(calls) {
      remaining = new Map(calls.map(call => [call.id, call]));
      check(remaining.size === calls.length, 'Duplicate Claude tool ID');
    },
    get held() {
      return waiting.size > 0 && [...waiting].every(id => remaining.has(id));
    },
    resume(results) {
      gate.resolve(new Map(results.map(result => [result.tool_use_id, result])));
    },
    close() {
      gate.resolve(null);
    },
  };
}
