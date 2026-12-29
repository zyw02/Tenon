import { appendFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

export const name = 'unified-adapter-dsh-mock-llm';
export const inject = ['llm'];

function resolveScript(script) {
  if (!script || typeof script !== 'object' || Array.isArray(script)) {
    throw new Error('mock-llm: config.script must be an object');
  }
  if (script.commands !== undefined && (!Array.isArray(script.commands)
    || script.commands.length === 0
    || script.commands.some(command => typeof command !== 'string' || command.length === 0))) {
    throw new Error('mock-llm: config.script.commands must be a non-empty string array');
  }
  if (script.calls !== undefined && (!Array.isArray(script.calls)
    || script.calls.length === 0
    || script.calls.some(call => !call || typeof call.name !== 'string' || call.name.length === 0
      || !call.arguments || typeof call.arguments !== 'object' || Array.isArray(call.arguments)))) {
    throw new Error('mock-llm: config.script.calls must contain named tool calls with object arguments');
  }
  if (script.calls !== undefined && script.commands !== undefined) {
    throw new Error('mock-llm: calls and commands are mutually exclusive');
  }
  if (script.calls === undefined && script.commands === undefined
    && (typeof script.filePath !== 'string' || script.filePath.length === 0)) {
    throw new Error('mock-llm: config.script.filePath must be a non-empty string');
  }
  if (script.finalText !== undefined && typeof script.finalText !== 'string') {
    throw new Error('mock-llm: config.script.finalText must be a string');
  }
  for (const key of ['offset', 'limit']) {
    if (script[key] !== undefined && (!Number.isInteger(script[key]) || script[key] < 1)) {
      throw new Error(`mock-llm: config.script.${key} must be a positive integer`);
    }
  }
  return {
    ...script.filePath === undefined ? {} : { filePath: script.filePath },
    ...script.commands === undefined ? {} : { commands: script.commands.slice() },
    ...script.calls === undefined ? {} : {
      calls: script.calls.map(call => ({ name: call.name, arguments: structuredClone(call.arguments) })),
    },
    ...script.offset === undefined ? {} : { offset: script.offset },
    ...script.limit === undefined ? {} : { limit: script.limit },
    finalText: script.finalText ?? 'Read tool completed.',
  };
}

function recordRequest(path, options) {
  if (path === undefined) return;
  if (typeof path !== 'string' || path.length === 0) {
    throw new Error('mock-llm: config.requestsFile must be a non-empty path');
  }
  const json = JSON.stringify(options, (_key, value) => {
    if (typeof value === 'bigint') return { $bigint: String(value) };
    if (value instanceof AbortSignal) return { aborted: value.aborted };
    return value;
  });
  appendFileSync(path, `${json}\n`);
}

function toolCallChunks(script, callIndex = 0) {
  const custom = script.calls !== undefined;
  const bash = !custom && script.commands !== undefined;
  const name = custom ? script.calls[callIndex].name : bash ? 'bash' : 'read';
  const id = custom
    ? `unified-adapter-dsh-direct-call-${callIndex}`
    : bash ? `unified-adapter-dsh-bash-call-${callIndex}` : 'unified-adapter-dsh-read-call';
  const args = JSON.stringify(custom
    ? script.calls[callIndex].arguments
    : bash ? { command: script.commands[callIndex] } : {
      file_path: script.filePath,
      ...script.offset === undefined ? {} : { offset: script.offset },
      ...script.limit === undefined ? {} : { limit: script.limit },
    });
  return [
    { type: 'block-start', index: 0, blockType: 'tool-call' },
    {
      type: 'tool-call-delta',
      index: 0,
      id,
      name,
      argumentsDelta: args,
    },
    {
      type: 'block-end',
      index: 0,
      block: {
        type: 'tool-call',
        id,
        name,
        arguments: args,
      },
    },
    { type: 'usage', usage: { inputTokens: 1, outputTokens: 1 } },
    { type: 'finish', reason: { kind: 'tool-calls' } },
  ];
}

function finalTextChunks(text) {
  return [
    { type: 'block-start', index: 0, blockType: 'text' },
    { type: 'text-delta', index: 0, text },
    { type: 'block-end', index: 0, block: { type: 'text', text } },
    { type: 'usage', usage: { inputTokens: 1, outputTokens: 1 } },
    { type: 'finish', reason: { kind: 'stop' } },
  ];
}

async function loadLlmAdapter(dshRoot) {
  if (dshRoot === undefined) {
    return (await import('@deepseek-ai/dsh-llm')).LlmAdapter;
  }
  if (typeof dshRoot !== 'string' || dshRoot.length === 0) {
    throw new Error('mock-llm: config.dshRoot must be a non-empty path');
  }
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const entry = pathToFileURL(require.resolve('@deepseek-ai/dsh-llm')).href;
  return (await import(entry)).LlmAdapter;
}

/** Register a deterministic provider that never opens a network connection. */
export async function apply(ctx, config = {}) {
  const script = resolveScript(config.script);
  const LlmAdapter = await loadLlmAdapter(config.dshRoot);

  class ScriptedReadAdapter extends LlmAdapter {
    async *stream(options) {
      recordRequest(config.requestsFile, options);
      if (options.purpose === 'session-title') {
        yield* finalTextChunks('AIOS Web Session');
        return;
      }
      options.signal?.throwIfAborted();
      const toolResults = options.messages.filter(message => message.role === 'tool').length;
      const callCount = script.calls?.length ?? script.commands?.length;
      const needsTool = callCount === undefined
        ? toolResults === 0
        : toolResults < callCount;
      yield* needsTool
        ? toolCallChunks(script, toolResults)
        : finalTextChunks(script.finalText);
    }
  }

  ctx.llm.registerAdapter(['mock'], new ScriptedReadAdapter());
}
