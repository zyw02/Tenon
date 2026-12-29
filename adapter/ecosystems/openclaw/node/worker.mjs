import { existsSync, readFileSync, unlinkSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { dirname, isAbsolute, relative, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function failReleaseOnce() {
  const file = process.env.AIOS_DIRECT_TOOL_TEST_RELEASE_FAIL_ONCE;
  if (file && existsSync(file)) {
    unlinkSync(file);
    throw Object.assign(new Error('injected release failure'), {
      code: 'dependency_unavailable',
      stage: 'transport',
      started: false,
    });
  }
}

function connectionOptions() {
  return {
    worker: process.env.AIOS_INTEROP_WORKER,
    socketPath: process.env.AIOS_INTEROP_CONTROL,
    syncSocketPath: process.env.AIOS_INTEROP_SYNC,
    token: process.env.AIOS_INTEROP_TOKEN,
  };
}

async function loadDefinition(root, source, pluginDirectory, dependencyFallbacks) {
  if (typeof root !== 'string' || typeof source !== 'string') {
    throw invalidRequest('AIOS_OPENCLAW_ROOT and AIOS_OPENCLAW_PLUGIN are required');
  }
  const entryUrl = pathToFileURL(source).href;
  const packageDirectory = pluginDirectory ?? dirname(source);
  const require = createRequire(resolve(root, 'package.json'));
  const packageFile = resolve(packageDirectory, 'package.json');
  const packageText = existsSync(packageFile)
    ? readFileSync(packageFile, 'utf8').replace(/^\uFEFF/, '')
    : '{}';
  const packageJson = JSON.parse(packageText);
  const declaredDependencies = new Set([
    ...Object.keys(packageJson.dependencies ?? {}),
    ...Object.keys(packageJson.optionalDependencies ?? {}),
  ]);
  const explicitDependencyRoot = process.env.AIOS_OPENCLAW_DEPENDENCY_ROOT;
  const allowedUndeclared = new Set(
    (process.env.AIOS_OPENCLAW_ALLOW_UNDECLARED ?? '')
      .split(',').map(name => name.trim()).filter(Boolean),
  );
  const moduleAliases = process.env.AIOS_OPENCLAW_MODULE_ALIASES
    ? JSON.parse(process.env.AIOS_OPENCLAW_MODULE_ALIASES.replace(/^\uFEFF/, ''))
    : {};
  if (moduleAliases === null || typeof moduleAliases !== 'object' || Array.isArray(moduleAliases)) {
    throw invalidRequest('AIOS_OPENCLAW_MODULE_ALIASES must be a JSON object');
  }
  const sdkUrl = pathToFileURL(require.resolve('openclaw/plugin-sdk/plugin-entry')).href;
  const aliasDirectories = Object.values(moduleAliases)
    .filter(target => typeof target === 'string' && isAbsolute(target))
    .map(target => dirname(target));
  const belongsToPlugin = parentUrl => {
    if (typeof parentUrl !== 'string' || !parentUrl.startsWith('file:')) return false;
    const parentPath = fileURLToPath(parentUrl);
    return [packageDirectory, ...aliasDirectories].some(directory => {
      const path = relative(directory, parentPath);
      return path === '' || (!path.startsWith('..') && !isAbsolute(path));
    });
  };
  const hooks = registerHooks({
    resolve(specifier, context, nextResolve) {
      if (Object.hasOwn(moduleAliases, specifier) && belongsToPlugin(context.parentURL)) {
        const target = moduleAliases[specifier];
        if (typeof target !== 'string' || !isAbsolute(target) || !existsSync(target)) {
          throw invalidRequest(`explicit module alias for ${specifier} requires an existing absolute file`);
        }
        if (!dependencyFallbacks.some(entry => entry.specifier === specifier)) {
          dependencyFallbacks.push({ specifier, source: 'explicit-module-alias' });
        }
        return { url: pathToFileURL(target).href, shortCircuit: true };
      }
      if (specifier === 'openclaw/plugin-sdk/plugin-entry' && belongsToPlugin(context.parentURL)) {
        return { url: sdkUrl, shortCircuit: true };
      }
      const sdkAliases = {
        'openclaw/plugin-sdk': 'openclaw/plugin-sdk/core',
        'openclaw/plugin-sdk/channel-lifecycle': 'openclaw/plugin-sdk/channel-outbound',
      };
      if (specifier === 'openclaw/plugin-sdk/agent-harness-runtime'
        && belongsToPlugin(context.parentURL)) {
        const original = pathToFileURL(require.resolve(specifier)).href;
        const runtime = pathToFileURL(require.resolve('openclaw/plugin-sdk/plugin-runtime')).href;
        const source = `export * from ${JSON.stringify(original)};\n`
          + `export { getGlobalHookRunner } from ${JSON.stringify(runtime)};\n`;
        if (!dependencyFallbacks.some(entry => entry.specifier === specifier)) {
          dependencyFallbacks.push({
            specifier,
            source: 'pinned-sdk-compat:agent-harness-runtime+plugin-runtime.getGlobalHookRunner',
          });
        }
        return {
          url: `data:text/javascript,${encodeURIComponent(source)}`,
          shortCircuit: true,
        };
      }
      if (sdkAliases[specifier] && belongsToPlugin(context.parentURL)) {
        const target = sdkAliases[specifier];
        if (!dependencyFallbacks.some(entry => entry.specifier === specifier)) {
          dependencyFallbacks.push({
            specifier,
            source: `pinned-sdk-alias:${target}`,
          });
        }
        return { url: pathToFileURL(require.resolve(target)).href, shortCircuit: true };
      }
      if (specifier.startsWith('openclaw/plugin-sdk/') && belongsToPlugin(context.parentURL)) {
        return {
          url: pathToFileURL(require.resolve(specifier)).href,
          shortCircuit: true,
        };
      }
      try {
        return nextResolve(specifier, context);
      } catch (originalError) {
        if (!belongsToPlugin(context.parentURL)) throw originalError;
        const declared = [...declaredDependencies, ...allowedUndeclared].find(name => specifier === name
          || specifier.startsWith(`${name}/`));
        if (!declared) throw originalError;
        const failures = [originalError];
        const candidates = [
          ...(explicitDependencyRoot ? [{
            root: explicitDependencyRoot,
            source: allowedUndeclared.has(declared) && !declaredDependencies.has(declared)
              ? 'explicit-undeclared-dependency-root'
              : 'explicit-dependency-root',
          }] : []),
          {
            root,
            source: allowedUndeclared.has(declared) && !declaredDependencies.has(declared)
              ? 'explicit-undeclared:pinned-openclaw-release'
              : 'pinned-openclaw-release',
          },
        ];
        for (const candidate of candidates) {
          try {
            // registerHooks is synchronous here. Reuse Node's resolver with an
            // explicit parent so ESM import conditions remain intact.
            const fallback = nextResolve(specifier, {
              ...context,
              parentURL: pathToFileURL(resolve(candidate.root, 'package.json')).href,
            });
            if (typeof fallback?.url !== 'string') {
              throw new TypeError(`resolver returned no URL for ${declared}`);
            }
            if (!dependencyFallbacks.some(entry => entry.specifier === declared)) {
              dependencyFallbacks.push({ specifier: declared, source: candidate.source });
            }
            return { ...fallback, shortCircuit: true };
          } catch (fallbackError) {
            failures.push(fallbackError);
          }
        }
        throw new AggregateError(
          failures,
          `cannot resolve admitted OpenClaw dependency ${declared}`,
        );
      }
    },
  });
  try {
    return (await import(entryUrl)).default;
  } finally {
    hooks.deregister();
  }
}

export async function startWorker(options = {}) {
  let endpoint;
  let codec;
  let definition;
  let cleanup = 'inactive';
  let tools = [];
  let hooks = [];
  let hookSequence = 0;
  let pluginConfig = {};
  let registering = false;
  const dependencyFallbacks = [];
  const source = options.plugin ?? process.env.AIOS_OPENCLAW_PLUGIN;
  const root = options.openclawRoot ?? process.env.AIOS_OPENCLAW_ROOT;
  const pluginDirectory = options.pluginDirectory ?? process.env.AIOS_OPENCLAW_PLUGIN_DIR;

  function describe() {
    return codec.encode({
      pid: process.pid,
      plugin: definition?.id ?? 'openclaw-plugin',
      module: source,
      cleanup,
      nativeDependencies: [],
      dependencyFallbacks: dependencyFallbacks.slice(),
      references: codec.referenceStats(),
      tools: tools.map(({ tool, options }) => ({
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        options: options ?? null,
        execute: tool.execute,
      })),
      hooks: hooks.map(hook => ({
        id: hook.id,
        event: hook.event,
        options: hook.options,
        calls: hook.calls,
        handler: hook.handler,
      })),
    });
  }

  async function mount(payload = {}) {
    if (cleanup === 'active') throw invalidRequest('the OpenClaw plugin is already mounted');
    if (payload === null || typeof payload !== 'object' || Array.isArray(payload)) {
      throw invalidRequest('OpenClaw mount payload must be an object');
    }
    if (payload.pluginConfig !== undefined
      && (payload.pluginConfig === null || typeof payload.pluginConfig !== 'object'
        || Array.isArray(payload.pluginConfig))) {
      throw invalidRequest('OpenClaw pluginConfig must be an object');
    }
    pluginConfig = payload.pluginConfig ?? {};
    definition = await loadDefinition(root, source, pluginDirectory, dependencyFallbacks);
    if (!definition || typeof definition.register !== 'function') {
      throw invalidRequest('the OpenClaw entry has no register function');
    }
    const registered = [];
    const registeredHooks = [];
    const logger = Object.freeze({
      debug: (...args) => console.debug(`[${definition.id}]`, ...args),
      info: (...args) => console.info(`[${definition.id}]`, ...args),
      warn: (...args) => console.warn(`[${definition.id}]`, ...args),
      error: (...args) => console.error(`[${definition.id}]`, ...args),
    });
    const api = new Proxy(Object.create(null), {
      get(_target, property) {
        if (property === 'logger') return logger;
        if (property === 'pluginConfig') return pluginConfig;
        if (property === 'registrationMode') return 'full';
        // Optional runtime probes observe an unavailable capability as
        // undefined. Calling any unimplemented runtime method still fails.
        if (property === 'runtime' || property === 'config') return undefined;
        if (property === 'on') {
          return (event, ...args) => {
            if (!registering) throw invalidRequest('late OpenClaw hook registration is not supported');
            if (typeof event !== 'string' || event.length === 0) {
              throw invalidRequest('OpenClaw api.on requires a non-empty event name');
            }
            let options = null;
            let handler;
            if (args.length === 1) {
              [handler] = args;
            } else if (args.length === 2) {
              // OpenClaw's public signature is on(event, handler, options?).
              [handler] = args;
              if (args[1] !== undefined) {
                if (args[1] === null || typeof args[1] !== 'object' || Array.isArray(args[1])) {
                  throw invalidRequest(`OpenClaw ${event} hook options must be an object`);
                }
                options = { ...args[1] };
              }
            }
            if (typeof handler !== 'function') {
              throw invalidRequest(`OpenClaw ${event} hook requires a function`);
            }
            const hook = {
              id: `hook-${++hookSequence}`,
              event,
              options,
              calls: 0,
              original: handler,
              handler: undefined,
            };
            hook.handler = async (eventPayload, context) => {
              hook.calls += 1;
              return hook.original(eventPayload, context);
            };
            registeredHooks.push(hook);
          };
        }
        if (property === 'registerTool') {
          return (tool, options) => {
            if (!registering) throw invalidRequest('late OpenClaw tool registration is not supported');
            if (!tool || typeof tool.name !== 'string' || tool.name.length === 0
              || typeof tool.execute !== 'function') {
              throw invalidRequest('OpenClaw registerTool requires one concrete executable tool');
            }
            if (options !== undefined) {
              throw invalidRequest('OpenClaw registerTool options are outside the concrete-tool subset');
            }
            if (registered.some(entry => entry.tool.name === tool.name)) {
              throw invalidRequest(`duplicate OpenClaw tool: ${tool.name}`);
            }
            const entry = {
              tool: { ...tool, execute: tool.execute.bind(tool) },
              options: null,
            };
            const description = codec.encode({ tools: [entry.tool] });
            endpoint.requestSync('openclaw.directTool', 'register', { description }, {
              timeoutMs: 30_000,
              parentRequestId: null,
            }, '1');
            registered.push(entry);
          };
        }
        throw invalidRequest(`unsupported OpenClaw API used by the selected plugin: ${String(property)}`);
      },
    });
    registering = true;
    try {
      await definition.register(api);
    } finally {
      registering = false;
    }
    tools = registered;
    hooks = registeredHooks;
    cleanup = 'active';
    return describe();
  }

  async function unmount() {
    if (cleanup === 'inactive' || cleanup === 'disposed') return describe();
    try {
      const references = [
        ...tools.map(({ tool }) => tool.execute),
        ...hooks.map(hook => hook.handler),
      ].map(callback => codec.encode(callback).$aiosRef);
      if (references.length > 0) {
        failReleaseOnce();
        await endpoint.request('interop.reference', 'release', { references }, {
          timeoutMs: 10_000,
        }, '1.0');
      }
      tools = [];
      hooks = [];
      cleanup = 'disposed';
      return describe();
    } catch (error) {
      cleanup = 'failed';
      throw error;
    }
  }

  async function shutdown() {
    await unmount();
    setImmediate(() => { void endpoint.close(); });
    return describe();
  }

  const handlers = {
    'adapter.dsh.worker.mount': mount,
    'adapter.dsh.worker.unmount': unmount,
    'adapter.dsh.worker.describe': describe,
    'adapter.dsh.worker.shutdown': shutdown,
  };
  endpoint = await connectEndpoint({
    ...connectionOptions(),
    ...options.connection,
    handlers,
    onClose(error) {
      options.onClose?.(error);
      if (cleanup === 'active') {
        tools = [];
        hooks = [];
        cleanup = 'disposed';
      }
    },
  });
  codec = createValueCodec(endpoint);
  return { endpoint, mount, unmount, describe, shutdown };
}

const isMain = process.argv[1]
  && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) {
  try {
    await startWorker();
  } catch (error) {
    process.stderr.write(`OpenClaw worker startup failed: ${error.stack ?? error}\n`);
    process.exitCode = 1;
  }
}
