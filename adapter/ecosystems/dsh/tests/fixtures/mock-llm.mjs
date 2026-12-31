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
  const hasBase = script.calls !== undefined || script.commands !== undefined
    || (typeof script.filePath === 'string' && script.filePath.length > 0);
  if (script.rules !== undefined) {
    if (!Array.isArray(script.rules) || script.rules.length === 0 || hasBase) {
      throw new Error('mock-llm: rules must be a non-empty array without calls/commands/filePath');
    }
    for (const rule of script.rules) {
      if (!rule || typeof rule.when !== 'string' || rule.when.length === 0
        || !Array.isArray(rule.calls)
        || !rule.calls.every(call => call && typeof call.name === 'string' && call.name.length > 0
          && call.arguments && typeof call.arguments === 'object' && !Array.isArray(call.arguments))
        || (rule.finalText !== undefined && typeof rule.finalText !== 'string')) {
        throw new Error('mock-llm: invalid rule in script.rules');
      }
    }
  }
  if (script.calls === undefined && script.commands === undefined && script.rules === undefined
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
    ...script.rules === undefined ? {} : {
      rules: script.rules.map(rule => ({
        when: rule.when,
        calls: rule.calls.map(call => ({ name: call.name, arguments: structuredClone(call.arguments) })),
        ...(rule.finalText === undefined ? {} : { finalText: rule.finalText }),
      })),
    },
    ...script.offset === undefined ? {} : { offset: script.offset },
    ...script.limit === undefined ? {} : { limit: script.limit },
    finalText: script.finalText ?? 'Read tool completed.',
  };
}

function resolveModels(models, modelInfoFile) {
  if (models === undefined) {
    if (modelInfoFile !== undefined) {
      throw new Error('mock-llm: config.modelInfoFile requires config.models');
    }
    return undefined;
  }
  if (!models || typeof models !== 'object' || Array.isArray(models)) {
    throw new Error('mock-llm: config.models must be an object');
  }
  if (modelInfoFile !== undefined && (typeof modelInfoFile !== 'string' || modelInfoFile.length === 0)) {
    throw new Error('mock-llm: config.modelInfoFile must be a non-empty path');
  }
  const resolved = {};
  for (const [id, entry] of Object.entries(models)) {
    if (id.length === 0 || !entry || typeof entry !== 'object' || Array.isArray(entry)
      || !Array.isArray(entry.inputModalities) || entry.inputModalities.length === 0
      || !entry.inputModalities.every(item => item === 'text' || item === 'image')
      || new Set(entry.inputModalities).size !== entry.inputModalities.length) {
      throw new Error(`mock-llm: invalid models[${id}] entry`);
    }
    resolved[id] = { inputModalities: entry.inputModalities.slice() };
  }
  return resolved;
}

function recordModelInfo(path, entry) {
  if (path === undefined) return;
  appendFileSync(path, `${JSON.stringify(entry)}\n`);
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

function priorToolResults(messages) {
  return messages.filter(message => message.role === 'tool').map(message => {
    const blocks = Array.isArray(message.content) ? message.content : [];
    const texts = blocks.flatMap(block => typeof block?.text === 'string'
      ? [block.text]
      : Array.isArray(block?.content)
        ? block.content.filter(inner => typeof inner?.text === 'string').map(inner => inner.text)
        : []);
    for (const text of texts) {
      try { return JSON.parse(text); } catch {}
    }
    return undefined;
  });
}

function resolveArgumentTemplates(value, results) {
  if (typeof value === 'string') {
    const match = /^\$(prev|step(\d+))(?:\.([A-Za-z0-9_.-]+))?$/.exec(value);
    if (!match) return value;
    const index = match[1] === 'prev' ? results.length - 1 : Number(match[2]);
    let resolved = results[index];
    for (const segment of (match[3] ?? '').split('.').filter(Boolean)) {
      if (resolved === undefined || resolved === null) break;
      resolved = resolved[segment];
    }
    if (resolved === undefined) {
      const base = results[index];
      throw new Error(`mock-llm: argument template ${value} has no prior tool result value (base ${JSON.stringify(base)?.slice(0, 240)})`);
    }
    return resolved;
  }
  if (Array.isArray(value)) return value.map(item => resolveArgumentTemplates(item, results));
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value)
      .map(([key, item]) => [key, resolveArgumentTemplates(item, results)]));
  }
  return value;
}

function toolCallChunks(script, callIndex = 0, explicitCall, priorMessages = []) {
  const custom = script.calls !== undefined || explicitCall !== undefined;
  const bash = !custom && script.commands !== undefined;
  const name = explicitCall ? explicitCall.name : custom ? script.calls[callIndex].name : bash ? 'bash' : 'read';
  const id = custom
    ? `unified-adapter-dsh-direct-call-${callIndex}`
    : bash ? `unified-adapter-dsh-bash-call-${callIndex}` : 'unified-adapter-dsh-read-call';
  const rawArgs = explicitCall
    ? explicitCall.arguments
    : custom
      ? script.calls[callIndex].arguments
      : undefined;
  const args = JSON.stringify(custom
    ? resolveArgumentTemplates(rawArgs, priorToolResults(priorMessages))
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
  const models = resolveModels(config.models, config.modelInfoFile);
  const LlmAdapter = await loadLlmAdapter(config.dshRoot);

  class ScriptedReadAdapter extends LlmAdapter {
    async resolveModel(provider, model, signal) {
      if (models === undefined) return super.resolveModel(provider, model, signal);
      signal?.throwIfAborted();
      recordModelInfo(config.modelInfoFile, { provider, model });
      const base = await super.resolveModel(provider, model, signal);
      const modalities = models[model]?.inputModalities;
      return {
        ...base,
        provider,
        id: model,
        name: model,
        ...(modalities === undefined ? {} : { inputModalities: [...modalities] }),
      };
    }

    async *stream(options) {
      recordRequest(config.requestsFile, options);
      if (options.purpose === 'session-title') {
        yield* finalTextChunks('AIOS Web Session');
        return;
      }
      options.signal?.throwIfAborted();
      if (script.rules !== undefined) {
        let lastUserIndex = -1;
        for (let index = options.messages.length - 1; index >= 0; index -= 1) {
          const message = options.messages[index];
          if (message.role === 'user' && (message.source === undefined || message.source.kind === 'user')) {
            lastUserIndex = index;
            break;
          }
        }
        const directUser = options.messages[lastUserIndex];
        const text = (directUser?.content ?? [])
          .filter(block => block.type === 'text').map(block => block.text).join('\n');
        const rule = script.rules.find(candidate => text.includes(candidate.when));
        if (!rule) {
          yield* finalTextChunks(script.finalText);
          return;
        }
        const turnMessages = options.messages.slice(lastUserIndex + 1);
        const toolResults = turnMessages.filter(message => message.role === 'tool').length;
        yield* toolResults < rule.calls.length
          ? toolCallChunks(script, toolResults, rule.calls[toolResults], turnMessages)
          : finalTextChunks(rule.finalText ?? script.finalText);
        return;
      }
      const toolResults = options.messages.filter(message => message.role === 'tool').length;
      const callCount = script.calls?.length ?? script.commands?.length;
      const needsTool = callCount === undefined
        ? toolResults === 0
        : toolResults < callCount;
      yield* needsTool
        ? toolCallChunks(script, toolResults, undefined, options.messages)
        : finalTextChunks(script.finalText);
    }
  }

  ctx.llm.registerAdapter(['mock'], new ScriptedReadAdapter());
}
