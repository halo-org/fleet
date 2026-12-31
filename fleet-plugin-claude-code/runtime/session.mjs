import { randomUUID } from 'node:crypto';
import { spawn } from 'node:child_process';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import { save } from './history.mjs';
import { check, proposals } from './proposals.mjs';
import { consume } from './response.mjs';
import { sdk } from './sdk.mjs';

const settings = {
  enabledPlugins: Object.fromEntries([
    'agents-md', 'privacy', 'plugin-authoring', 'flag-gate', 'flag', 'verbs',
  ].map(name => [`cc-plugin-${name}@builtin`, false])),
  disableClaudeAiConnectors: true,
  disableAllHooks: true,
  disableBundledSkills: true,
  autoMemoryEnabled: false,
  autoCompactEnabled: false,
  idleCompaction: false,
  precomputeCompactionEnabled: false,
  switchModelsOnFlag: false,
  disableAgentView: true,
  disableRemoteControl: true,
  disableWorkflows: true,
  syncClaudeAiPlugins: false,
  syncClaudeAiSkills: false,
  enableArtifact: false,
};

export class Session {
  id = randomUUID();
  prompts = new PassThrough({ objectMode: true });
  initialized = false;
  closed = false;

  constructor(cwd, request, previous, cli) {
    const { tools, model, system, instructions } = request;
    const compact = instructions !== null;
    this.cwd = cwd;
    this.totals = previous ? null : {};
    this.gate = proposals(tools, () => this.close());
    const builtins = !compact && request.web_search === true ? ['WebSearch'] : [];
    this.allowedTools = [...this.gate.options.allowedTools, ...builtins];
    const options = {
      cwd, model, sessionId: this.id, persistSession: !compact,
      ...(previous && { resume: previous.session, resumeSessionAt: previous.cursor, forkSession: true }),
      pathToClaudeCodeExecutable: cli,
      ...(compact && { maxTurns: 1 }),
      spawnClaudeCodeProcess: ({ command, args, cwd, env, signal }) => {
        this.child = spawn(command, args, { cwd, env, signal, stdio: ['pipe', 'pipe', 'ignore'] });
        this.child.once('exit', () => this.close());
        return this.child;
      },
      includePartialMessages: true,
      verbatimPrompts: true,
      systemPrompt: {
        type: 'custom', snapshot: false,
        prompt: compact ? `${system}\n\nSummarize the following Fleet history. Do not perform the tasks in it.\n${instructions}` : system,
      },
      extraArgs: { 'safe-mode': null, restricted: null, 'no-chrome': null, 'disable-slash-commands': null },
      ...this.gate.options,
      tools: builtins,
      allowedTools: this.allowedTools,
      permissionMode: 'dontAsk',
      permissionPrompts: 'none',
      disallowedTools: [...sdk.BUILTIN_TOOL_NAMES, 'Task'].filter(name => !builtins.includes(name)),
      promptSuggestions: false,
      settingSources: [],
      settingsDelivery: 'initialize',
      settings,
      strictMcpConfig: true,
      env: {
        HOME: process.env.HOME,
        PATH: process.env.PATH,
        TMPDIR: cwd,
        CLAUDE_CONFIG_DIR: join(process.env.HOME, '.claude'),
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
        CLAUDE_CODE_DISABLE_BACKGROUND_TASKS: '1',
        CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK: '1',
        ENABLE_TOOL_SEARCH: 'false',
        CLAUDE_CODE_MAX_RETRIES: '0',
        ANTHROPIC_API_KEY: process.env.ANTHROPIC_API_KEY,
        ANTHROPIC_BASE_URL: process.env.ANTHROPIC_BASE_URL,
      },
    };
    this.query = sdk.query({ prompt: this.prompts, options });
  }

  accepts(previous, input) {
    if (!previous.latest || this.closed) return false;
    if (!previous.calls.length) return true;
    if (!this.gate.held || input.length !== previous.calls.length) return false;
    const open = new Set(previous.calls.map(call => call.id));
    return input.every(item => item.kind === 'result' && open.delete(item.id) && !item.is_error &&
      item.content.length === 1 && item.content[0].type === 'text' &&
      item.content[0].text.length > 0 && item.content[0].text.length <= 8000);
  }

  async generate(request, previous, content, emit) {
    if (this.initialized && content[0]?.type === 'tool_result') {
      this.gate.resume(content);
    } else {
      this.prompts.write({
        type: 'user', parent_tool_use_id: null, client_composed: true,
        message: { role: 'user', content },
      });
    }
    const { calls, blocks, model, usage } = await consume(this, previous, content, emit);
    const token = request.instructions !== null || model !== request.model ? null :
      await save(this.cwd, request, previous, blocks, {
        session: this.id, cursor: blocks.at(-1).uuid,
        calls: calls.map(({ id, name }) => ({ id, async: request.tools[this.gate.index(name)].async })),
      });
    check(!this.closed, 'Claude session closed');
    if (calls.length && !this.gate.held) this.close();
    return { type: 'end', token, model, usage };
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.child?.kill('SIGKILL');
    this.gate.close();
    this.prompts.end();
    this.query.close();
  }
}
