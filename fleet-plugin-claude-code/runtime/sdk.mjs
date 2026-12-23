import { readFile } from 'node:fs/promises';
import { check, StepError } from './proposals.mjs';

export let sdk;

export async function loadSdk() {
  const manifest = new URL('./node_modules/@anthropic-ai/claude-agent-sdk/package.json', import.meta.url);
  const expected = `Expected Claude Agent SDK ${CLAUDE_AGENT_SDK_VERSION} for Claude Code ${CLAUDE_CODE_VERSION}`;
  let metadata;
  try {
    metadata = JSON.parse(await readFile(manifest, 'utf8'));
  } catch {
    throw new StepError(`${expected} in the provider workspace`);
  }
  check(metadata?.name === '@anthropic-ai/claude-agent-sdk' && metadata.version === CLAUDE_AGENT_SDK_VERSION &&
    metadata.claudeCodeVersion === CLAUDE_CODE_VERSION, expected);
  try {
    sdk = await import('./node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs');
  } catch {
    throw new StepError(`Could not load Claude Agent SDK ${CLAUDE_AGENT_SDK_VERSION} from the provider workspace`);
  }
}
