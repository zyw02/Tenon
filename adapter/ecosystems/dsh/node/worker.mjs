import { existsSync, unlinkSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createServiceMirror } from './service-mirror.mjs';

const COMPONENT_MODULES = Object.freeze({
  'tool-fs': '@deepseek-ai/dsh-tool-fs',
  'persistent-bash': '@deepseek-ai/dsh-tool-bash-persistent',
  filesystem: '@deepseek-ai/dsh-fs-local',
  'tool-registry-native': '@deepseek-ai/dsh-tool-registry-native',
  'tool-schedule': '@deepseek-ai/dsh-tool-schedule',
  'web-fetch-http': '@deepseek-ai/dsh-web-fetch-http',
  'tool-todo': '@deepseek-ai/dsh-tool-todo',
  'skill-filesystem': '@deepseek-ai/dsh-skill-filesystem',
  'tool-skill': '@deepseek-ai/dsh-tool-skill',
  present: '@deepseek-ai/dsh-tool-present',
  'tool-ask-user': '@deepseek-ai/dsh-tool-ask-user',
});
const COMPONENT_SERVICES = Object.freeze({
  'tool-fs': ['dsh.fs', 'dsh.fs.mutations', 'dsh.tools', 'dsh.systemPrompt', 'dsh.workingDirectory', 'dsh.fs.events', 'dsh.fs.stream', 'dsh.fs.bytes', 'dsh.attachments', 'dsh.llm'],
  'persistent-bash': ['dsh.tools', 'dsh.terminals', 'dsh.workingDirectory'],
  filesystem: [],
  'tool-registry-native': ['dsh.tools.root'],
  'tool-schedule': ['dsh.tools', 'dsh.systemPrompt', 'dsh.schedule'],
  'web-fetch-http': ['dsh.web'],
  'tool-todo': ['dsh.tools', 'dsh.tools.lookup', 'dsh.sessionProjections', 'dsh.agent.preStep'],
  'skill-filesystem': ['dsh.fs', 'dsh.skills.provider', 'dsh.fs.events'],
  'tool-skill': [
    'dsh.agents', 'dsh.tools', 'dsh.skills', 'dsh.workingDirectory', 'dsh.agent.preStep',
  ],
  present: ['dsh.tools', 'dsh.tools.result', 'dsh.fs', 'dsh.agents', 'dsh.workingDirectory'],
  'tool-ask-user': ['dsh.tools', 'dsh.userQuestions'],
});
const COMPONENT_EXPORTS = Object.freeze({
  filesystem: [{
    service: 'dsh.fs',
    version: 1,
    methods: [
      { name: 'resolve', sync: false },
      { name: 'stat', sync: false },
      { name: 'readText', sync: false },
      { name: 'processPath', sync: true },
      { name: 'listDir', sync: false },
      { name: 'lstat', sync: false },
    ],
  }],
});
const TOOL_FS_DEFAULT_CONFIG = Object.freeze({
  read: true,
  readImage: false,
  write: true,
  edit: true,
  applyPatch: true,
});

const SKILL_FILESYSTEM_DEFAULTS = Object.freeze({
  providerName: 'filesystem',
  includeDefaultRoots: true,
  customSkillDirs: Object.freeze([]),
  watch: true,
  watchUsePolling: false,
  watchStabilityThresholdMs: 200,
  watchPollIntervalMs: 100,
  watchMaxProjects: 128,
  watchFollowSymlinks: true,
});

function skillFilesystemConfig(supplied) {
  if (!isPlainObject(supplied)) {
    throw invalidRequest('skill-filesystem requires an explicit plain-object config');
  }
  const defaults = SKILL_FILESYSTEM_DEFAULTS;
  const booleanFields = [
    'includeDefaultRoots', 'watch', 'watchUsePolling', 'watchFollowSymlinks',
  ];
  const stringFields = ['dshHome', 'agentsHome', 'bundledSkillDir'];
  const positiveIntegerFields = [
    'watchStabilityThresholdMs', 'watchPollIntervalMs', 'watchMaxProjects',
  ];
  const allowed = new Set([
    'providerName', ...booleanFields, ...stringFields, 'customSkillDirs', ...positiveIntegerFields,
  ]);
  for (const key of Object.keys(supplied)) {
    if (!allowed.has(key)) throw invalidRequest(`unsupported skill-filesystem config field: ${key}`);
  }
  const pick = field => supplied[field] === undefined ? defaults[field] : supplied[field];
  const result = {
    providerName: pick('providerName'),
    includeDefaultRoots: pick('includeDefaultRoots'),
    customSkillDirs: supplied.customSkillDirs === undefined
      ? [...defaults.customSkillDirs] : supplied.customSkillDirs,
    watch: pick('watch'),
    watchUsePolling: pick('watchUsePolling'),
    watchStabilityThresholdMs: pick('watchStabilityThresholdMs'),
    watchPollIntervalMs: pick('watchPollIntervalMs'),
    watchMaxProjects: pick('watchMaxProjects'),
    watchFollowSymlinks: pick('watchFollowSymlinks'),
  };
  for (const field of stringFields) {
    if (Object.hasOwn(supplied, field)) result[field] = supplied[field];
  }
  if (typeof result.providerName !== 'string' || result.providerName.length === 0) {
    throw invalidRequest('skill-filesystem providerName must be a nonempty string');
  }
  for (const field of booleanFields) {
    if (typeof result[field] !== 'boolean') {
      throw invalidRequest(`skill-filesystem ${field} must be a boolean`);
    }
  }
  for (const field of stringFields) {
    if (Object.hasOwn(result, field) && typeof result[field] !== 'string') {
      throw invalidRequest(`skill-filesystem ${field} must be a string`);
    }
  }
  if (!Array.isArray(result.customSkillDirs)
    || !result.customSkillDirs.every(item => typeof item === 'string')) {
    throw invalidRequest('skill-filesystem customSkillDirs must be an array of strings');
  }
  result.customSkillDirs = result.customSkillDirs.slice();
  for (const field of positiveIntegerFields) {
    if (!Number.isInteger(result[field]) || result[field] < 1) {
      throw invalidRequest(`skill-filesystem ${field} must be a positive integer`);
    }
  }
  return result;
}

const TOOL_SKILL_CONFIG = Object.freeze({ catalogDescriptionMaxLength: 500, excludedSkills: [] });
const SKILL_NAME = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;

function toolSkillConfig(supplied) {
  if (supplied === undefined) {
    return { catalogDescriptionMaxLength: TOOL_SKILL_CONFIG.catalogDescriptionMaxLength, excludedSkills: [] };
  }
  if (!isPlainObject(supplied)) throw invalidRequest('tool-skill config must be a plain object');
  for (const key of Object.keys(supplied)) {
    if (key !== 'catalogDescriptionMaxLength' && key !== 'excludedSkills') {
      throw invalidRequest(`unsupported tool-skill config field: ${key}`);
    }
  }
  const maxLength = supplied.catalogDescriptionMaxLength === undefined
    ? TOOL_SKILL_CONFIG.catalogDescriptionMaxLength : supplied.catalogDescriptionMaxLength;
  const excluded = supplied.excludedSkills === undefined
    ? TOOL_SKILL_CONFIG.excludedSkills : supplied.excludedSkills;
  if (!Number.isSafeInteger(maxLength) || maxLength < 3) {
    throw invalidRequest('tool-skill catalogDescriptionMaxLength must be a safe integer >= 3');
  }
  if (!Array.isArray(excluded) || !excluded.every(name => typeof name === 'string' && SKILL_NAME.test(name))) {
    throw invalidRequest('tool-skill excludedSkills must be an array of skill names');
  }
  return { catalogDescriptionMaxLength: maxLength, excludedSkills: excluded.slice() };
}

const TOOL_PRESENT_CONFIG = Object.freeze({ maxFiles: 8 });

function toolPresentConfig(supplied) {
  if (supplied === undefined) return { ...TOOL_PRESENT_CONFIG };
  if (!isPlainObject(supplied)) throw invalidRequest('present config must be a plain object');
  for (const key of Object.keys(supplied)) {
    if (key !== 'maxFiles') throw invalidRequest(`unsupported present config field: ${key}`);
  }
  const maxFiles = supplied.maxFiles === undefined ? TOOL_PRESENT_CONFIG.maxFiles : supplied.maxFiles;
  if (!Number.isSafeInteger(maxFiles) || maxFiles < 1) {
    throw invalidRequest('present maxFiles must be a positive safe integer');
  }
  return { maxFiles };
}

const TOOL_ASK_USER_CONFIG = Object.freeze({ mode: 'legacy', timeout: 120 });

function toolAskUserConfig(supplied) {
  if (supplied === undefined) return { ...TOOL_ASK_USER_CONFIG };
  if (!isPlainObject(supplied)) throw invalidRequest('tool-ask-user config must be a plain object');
  for (const key of Object.keys(supplied)) {
    if (key !== 'mode' && key !== 'timeout') {
      throw invalidRequest(`unsupported tool-ask-user config field: ${key}`);
    }
  }
  const mode = supplied.mode === undefined ? TOOL_ASK_USER_CONFIG.mode : supplied.mode;
  const timeout = supplied.timeout === undefined ? TOOL_ASK_USER_CONFIG.timeout : supplied.timeout;
  if (mode !== 'legacy' && mode !== 'timed') {
    throw invalidRequest('tool-ask-user mode must be legacy or timed');
  }
  if (timeout !== -1 && (!Number.isInteger(timeout) || timeout < 1 || timeout > 2147483)) {
    throw invalidRequest('tool-ask-user timeout must be -1 or a positive integer up to 2147483');
  }
  return { mode, timeout };
}

export function toolFsConfig(supplied) {
  if (supplied === undefined) return { ...TOOL_FS_DEFAULT_CONFIG };
  if (!isPlainObject(supplied)) throw invalidRequest('tool-fs config must be a plain object');
  const booleanFields = ['read', 'readImage', 'write', 'edit', 'applyPatch'];
  const integerFields = ['readLimit', 'readMaxLineLength', 'readMaxBytes', 'readStreamMinSize'];
  const allowed = new Set([...booleanFields, ...integerFields]);
  for (const key of Object.keys(supplied)) {
    if (!allowed.has(key)) throw invalidRequest(`unsupported tool-fs config field: ${key}`);
  }
  const result = {
    read: supplied.read === undefined ? TOOL_FS_DEFAULT_CONFIG.read : supplied.read,
    readImage: supplied.readImage === undefined ? TOOL_FS_DEFAULT_CONFIG.readImage : supplied.readImage,
    write: supplied.write === undefined ? TOOL_FS_DEFAULT_CONFIG.write : supplied.write,
    edit: supplied.edit === undefined ? TOOL_FS_DEFAULT_CONFIG.edit : supplied.edit,
    applyPatch: supplied.applyPatch === undefined ? undefined : supplied.applyPatch,
  };
  for (const field of booleanFields) {
    if (result[field] !== undefined && typeof result[field] !== 'boolean') {
      throw invalidRequest(`tool-fs ${field} must be a boolean`);
    }
  }
  if (result.applyPatch === undefined) result.applyPatch = result.edit;
  for (const field of integerFields) {
    if (supplied[field] === undefined) continue;
    if (!Number.isSafeInteger(supplied[field]) || supplied[field] < 1) {
      throw invalidRequest(`tool-fs ${field} must be a positive safe integer`);
    }
    result[field] = supplied[field];
  }
  return result;
}
const PERSISTENT_BASH_CONFIG = Object.freeze({
  backendType: 'shell',
  timeoutMs: 300_000,
  maxOutputChars: 16_000,
  description: 'Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.',
});

function persistentBashConfig(supplied) {
  if (supplied === undefined) return { ...PERSISTENT_BASH_CONFIG };
  if (!isPlainObject(supplied)) throw invalidRequest('persistent-bash config must be a plain object');
  const allowed = new Set(['backendType', 'timeoutMs', 'maxOutputChars', 'description']);
  for (const key of Object.keys(supplied)) {
    if (!allowed.has(key)) throw invalidRequest(`unsupported persistent-bash config field: ${key}`);
  }
  const pick = field => supplied[field] === undefined ? PERSISTENT_BASH_CONFIG[field] : supplied[field];
  const result = {
    backendType: pick('backendType'),
    timeoutMs: pick('timeoutMs'),
    maxOutputChars: pick('maxOutputChars'),
    description: pick('description'),
  };
  if (typeof result.backendType !== 'string' || result.backendType.trim().length === 0) {
    throw invalidRequest('persistent-bash backendType must be a nonempty string');
  }
  if (!Number.isSafeInteger(result.timeoutMs) || result.timeoutMs <= 0) {
    throw invalidRequest('persistent-bash timeoutMs must be a positive safe integer');
  }
  if (!Number.isSafeInteger(result.maxOutputChars) || result.maxOutputChars <= 0) {
    throw invalidRequest('persistent-bash maxOutputChars must be a positive safe integer');
  }
  if (typeof result.description !== 'string' || result.description.trim().length === 0) {
    throw invalidRequest('persistent-bash description must be a nonempty string');
  }
  return result;
}
const TOOL_REGISTRY_CONFIG = Object.freeze({ allow: ['read'] });
const TOOL_SCHEDULE_CONFIG = Object.freeze({});
const WEB_FETCH_HTTP_DEFAULT_CONFIG = Object.freeze({
  maxResponseBytes: 5_000_000,
  maxBodyChars: 100_000,
  timeoutMs: 30_000,
  maxRedirects: 5,
  userAgent: 'deepseek-harness/0.0.1 (+https://github.com/deepseek-ai)',
});
// service-mirror bounds dsh.web.registerFetchProvider callbacks at 65_000ms. Keep
// a 5s margin so the bridge callback timer can never cut a provider timeout.
const WEB_FETCH_HTTP_MAX_TIMEOUT_MS = 60_000;
const TOOL_TODO_MIN_REMINDER_CHARS = 702;
const TOOL_TODO_DEFAULT_REMINDER = Object.freeze({
  enabled: false,
  intervalSteps: 64,
  maxReminderChars: 16 * 1024,
});

function toolTodoConfig(supplied) {
  if (supplied === undefined) {
    return { allowParallelInProgress: true, reminder: { ...TOOL_TODO_DEFAULT_REMINDER } };
  }
  if (!isPlainObject(supplied)) {
    throw invalidRequest('tool-todo config must be a plain object');
  }
  for (const key of Object.keys(supplied)) {
    if (key !== 'allowParallelInProgress' && key !== 'reminder') {
      throw invalidRequest(`unsupported tool-todo config field: ${key}`);
    }
  }
  if (typeof supplied.allowParallelInProgress !== 'boolean') {
    throw invalidRequest('tool-todo allowParallelInProgress must be a boolean');
  }
  const reminderInput = supplied.reminder === undefined ? {} : supplied.reminder;
  if (!isPlainObject(reminderInput)) {
    throw invalidRequest('tool-todo reminder must be a plain object');
  }
  for (const key of Object.keys(reminderInput)) {
    if (!['enabled', 'intervalSteps', 'maxReminderChars'].includes(key)) {
      throw invalidRequest(`unsupported tool-todo reminder field: ${key}`);
    }
  }
  const enabled = reminderInput.enabled === undefined
    ? TOOL_TODO_DEFAULT_REMINDER.enabled : reminderInput.enabled;
  const intervalSteps = reminderInput.intervalSteps === undefined
    ? TOOL_TODO_DEFAULT_REMINDER.intervalSteps : reminderInput.intervalSteps;
  const maxReminderChars = reminderInput.maxReminderChars === undefined
    ? TOOL_TODO_DEFAULT_REMINDER.maxReminderChars : reminderInput.maxReminderChars;
  if (typeof enabled !== 'boolean') {
    throw invalidRequest('tool-todo reminder.enabled must be a boolean');
  }
  if (!Number.isSafeInteger(intervalSteps) || intervalSteps < 1) {
    throw invalidRequest('tool-todo reminder.intervalSteps must be a positive safe integer');
  }
  if (!Number.isSafeInteger(maxReminderChars) || maxReminderChars < TOOL_TODO_MIN_REMINDER_CHARS) {
    throw invalidRequest(`tool-todo reminder.maxReminderChars must be a safe integer >= ${TOOL_TODO_MIN_REMINDER_CHARS}`);
  }
  return {
    allowParallelInProgress: supplied.allowParallelInProgress,
    reminder: { enabled, intervalSteps, maxReminderChars },
  };
}

function isPlainObject(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function registryConfigOverride(supplied) {
  if (!isPlainObject(supplied)) {
    throw invalidRequest('tool-registry-native config override must be a plain object');
  }
  for (const key of Object.keys(supplied)) {
    if (key !== 'allow') {
      throw invalidRequest(`unsupported tool-registry-native config field: ${key}`);
    }
  }
  if (supplied.allow !== undefined
    && (!Array.isArray(supplied.allow)
      || !supplied.allow.every(name => typeof name === 'string' && name.length > 0))) {
    throw invalidRequest('tool-registry-native allow must be omitted or an array of nonempty strings');
  }
  return supplied.allow === undefined ? {} : { allow: supplied.allow.slice() };
}

function webFetchHttpConfig(supplied) {
  if (supplied === undefined) return { ...WEB_FETCH_HTTP_DEFAULT_CONFIG };
  if (!isPlainObject(supplied)) {
    throw invalidRequest('web-fetch-http config must be a plain object');
  }
  const allowed = new Set([
    'maxResponseBytes', 'maxBodyChars', 'timeoutMs', 'maxRedirects', 'userAgent',
  ]);
  for (const key of Object.keys(supplied)) {
    if (!allowed.has(key)) throw invalidRequest(`unsupported web-fetch-http config field: ${key}`);
  }
  const pick = field => supplied[field] === undefined
    ? WEB_FETCH_HTTP_DEFAULT_CONFIG[field] : supplied[field];
  const result = {
    maxResponseBytes: pick('maxResponseBytes'),
    maxBodyChars: pick('maxBodyChars'),
    timeoutMs: pick('timeoutMs'),
    maxRedirects: pick('maxRedirects'),
    userAgent: pick('userAgent'),
  };
  for (const field of ['maxResponseBytes', 'maxBodyChars', 'timeoutMs']) {
    if (typeof result[field] !== 'number' || !Number.isFinite(result[field]) || result[field] <= 0) {
      throw invalidRequest(`web-fetch-http ${field} must be a positive finite number`);
    }
  }
  if (result.timeoutMs > WEB_FETCH_HTTP_MAX_TIMEOUT_MS) {
    throw invalidRequest(`web-fetch-http timeoutMs must be no greater than ${WEB_FETCH_HTTP_MAX_TIMEOUT_MS}ms (bridge callback budget)`);
  }
  if (!Number.isInteger(result.maxRedirects) || result.maxRedirects < 0) {
    throw invalidRequest('web-fetch-http maxRedirects must be a non-negative integer');
  }
  if (typeof result.userAgent !== 'string') {
    throw invalidRequest('web-fetch-http userAgent must be a string');
  }
  return result;
}

function componentConfig(instance, supplied) {
  if (instance === 'tool-fs') return toolFsConfig(supplied);
  if (instance === 'web-fetch-http') return webFetchHttpConfig(supplied);
  if (instance === 'persistent-bash') return persistentBashConfig(supplied);
  if (instance === 'tool-todo') return toolTodoConfig(supplied);
  if (instance === 'tool-skill') return toolSkillConfig(supplied);
  if (instance === 'skill-filesystem') return skillFilesystemConfig(supplied);
  if (instance === 'present') return toolPresentConfig(supplied);
  if (instance === 'tool-ask-user') return toolAskUserConfig(supplied);
  if (supplied !== undefined) {
    if (instance !== 'tool-registry-native') {
      throw invalidRequest(`config override is unsupported for DSH component: ${instance}`);
    }
    return registryConfigOverride(supplied);
  }
  switch (instance) {
    case 'persistent-bash': return PERSISTENT_BASH_CONFIG;
    case 'tool-registry-native': return TOOL_REGISTRY_CONFIG;
    case 'tool-schedule': return TOOL_SCHEDULE_CONFIG;
    case 'filesystem': return {};
    default: throw invalidRequest(`missing explicit config for DSH component: ${instance}`);
  }
}

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function connectionOptions() {
  return {
    worker: process.env.AIOS_INTEROP_WORKER,
    socketPath: process.env.AIOS_INTEROP_CONTROL,
    syncSocketPath: process.env.AIOS_INTEROP_SYNC,
    token: process.env.AIOS_INTEROP_TOKEN,
  };
}

function dshRequire(root) {
  if (typeof root !== 'string' || root.length === 0) {
    throw invalidRequest('mount requires AIOS_DSH_ROOT, a dshRoot argument, or payload.dshRoot');
  }
  return createRequire(resolve(root, 'package.json'));
}

async function loadCordis(root) {
  const require = dshRequire(root);
  const { Context } = await Promise.resolve().then(() => require('@deepseek-ai/cordis'));
  return Context;
}

async function loadPlugin(root, moduleName) {
  const require = dshRequire(root);
  return import(pathToFileURL(require.resolve(moduleName)).href);
}

function descriptorsFrom(payload, instance) {
  const required = COMPONENT_SERVICES[instance];
  if (!required) throw invalidRequest(`unsupported DSH component: ${instance}`);
  const descriptors = payload?.descriptors;
  if (!Array.isArray(descriptors)) throw invalidRequest('mount requires a descriptors array');
  const seen = new Set();
  for (const descriptor of descriptors) {
    if (!descriptor || typeof descriptor.service !== 'string'
      || !required.includes(descriptor.service)) {
      throw invalidRequest(`unsupported DSH service descriptor: ${descriptor?.service ?? '<missing>'}`);
    }
    if (seen.has(descriptor.service)) {
      throw invalidRequest(`duplicate DSH service descriptor: ${descriptor.service}`);
    }
    seen.add(descriptor.service);
  }
  for (const service of required) {
    if (!seen.has(service)) throw invalidRequest(`missing DSH service descriptor: ${service}`);
  }
  return descriptors;
}

function exportsFrom(payload, instance) {
  const required = COMPONENT_EXPORTS[instance] ?? [];
  const supplied = payload?.exports ?? [];
  if (!Array.isArray(supplied) || supplied.length !== required.length) {
    throw invalidRequest(`unexpected exports for DSH component: ${instance}`);
  }
  for (let index = 0; index < required.length; index += 1) {
    const expected = required[index];
    const actual = supplied[index];
    if (actual?.service !== expected.service || String(actual?.version) !== String(expected.version)
      || JSON.stringify(actual?.methods) !== JSON.stringify(expected.methods)) {
      throw invalidRequest(`invalid export descriptor for DSH component: ${instance}`);
    }
  }
  return required;
}

function fiberDescription(fiber) {
  return {
    name: fiber.name,
    state: fiber.state,
    ...(fiber._error ? { error: String(fiber._error.stack ?? fiber._error) } : {}),
  };
}

function isFiberDescendant(root, candidate) {
  const unwrapped = Object.getPrototypeOf(root);
  for (let fiber = candidate; fiber?.runtime; fiber = fiber.parent?.fiber) {
    if (fiber === root || fiber === unwrapped) return true;
  }
  return false;
}

function mountedFibers(mounted) {
  return [...mounted.fiber.ctx.registry.values()]
    .flatMap(runtime => [...runtime.fibers])
    .filter(fiber => isFiberDescendant(mounted.fiber, fiber));
}

function mountDescription(instance, mounted) {
  return {
    instance,
    module: mounted.module,
    callback: mounted.fiber.runtime?.callback?.name,
    config: { ...mounted.config },
    services: mounted.services.slice(),
    exports: (mounted.exports ?? []).map(descriptor => ({
      service: descriptor.service,
      version: descriptor.version,
      methods: descriptor.methods,
    })),
    fiberState: mounted.fiber.state,
    fibers: mountedFibers(mounted).map(fiberDescription),
    cleanup: mounted.cleanup ?? (mounted.fiber.state === 2 ? 'active' : 'pending'),
    ...(mounted.fiber._error ? { startupError: String(mounted.fiber._error.stack ?? mounted.fiber._error) } : {}),
    ...(mounted.disposeError ? { disposeError: mounted.disposeError } : {}),
  };
}

function isRevokedCleanup(error) {
  if (['dependency_unavailable', 'binding_retired', 'outcome_unknown'].includes(error?.code)) {
    return true;
  }
  return Array.isArray(error?.errors) && error.errors.length > 0
    && error.errors.every(isRevokedCleanup);
}

export async function startWorker(options = {}) {
  const mounts = new Map();
  let endpoint;
  let mirror;
  let ctx;
  let shuttingDown = false;
  let dshRoot = options.dshRoot ?? process.env.AIOS_DSH_ROOT ?? process.argv[2];

  async function disposeMounted(mounted) {
    if (!mounted) return;
    mounted.closed = true;
    let failure;
    for (const disposer of mounted.disposers.splice(0).reverse()) {
      try {
        await disposer();
      } catch (error) {
        failure ??= error;
      }
    }
    try {
      await mirror.disposeCaller(mounted.fiber);
    } catch (error) {
      failure ??= error;
    }
    try {
      await mounted.fiber.dispose();
    } catch (error) {
      failure ??= error;
    }
    if (failure) {
      if (isRevokedCleanup(failure) && mounted.fiber.state === 4) {
        mounted.cleanup = 'revoked';
        return;
      }
      mounted.cleanup = 'failed';
      mounted.disposeError = String(failure?.message ?? failure);
      throw failure;
    }
    mounted.cleanup = 'disposed';
  }

  async function mount(payload = {}) {
    if (shuttingDown) throw invalidRequest('worker is shutting down');
    const instance = payload.instance ?? 'tool-fs';
    const descriptors = descriptorsFrom(payload, instance);
    const exports = exportsFrom(payload, instance);
    if (mounts.has(instance)) throw invalidRequest(`duplicate mount instance: ${instance}`);
    dshRoot = payload.dshRoot ?? dshRoot;
    const plugin = await loadPlugin(dshRoot, COMPONENT_MODULES[instance]);
    const config = componentConfig(instance, payload.config);
    const componentPlugin = instance === 'filesystem' ? plugin.default : plugin;
    const fiber = ctx.plugin(componentPlugin, { ...config });
    const mounted = {
      fiber,
      services: descriptors.map(descriptor => descriptor.service),
      exports,
      module: COMPONENT_MODULES[instance],
      config: { ...config },
      supportPlugins: [],
      disposers: [],
      cleanup: undefined,
      closed: false,
    };
    // Publish the real fiber immediately so describe can observe PENDING while
    // native Cordis waits for synchronized services.
    mounts.set(instance, mounted);
    try {
      await fiber;
      return mountDescription(instance, mounted);
    } catch (error) {
      mounts.delete(instance);
      await fiber.dispose().catch(() => {});
      throw error;
    }
  }

  async function unmount(payload = {}) {
    const instance = typeof payload === 'string' ? payload : payload.instance;
    if (typeof instance !== 'string' || !mounts.has(instance)) {
      throw invalidRequest(`unknown mount instance: ${instance ?? '<missing>'}`);
    }
    const mounted = mounts.get(instance);
    await disposeMounted(mounted);
    mounts.delete(instance);
    return mountDescription(instance, mounted);
  }

  function describe() {
    const closeFlag = process.env.AIOS_DSH_TEST_CLOSE_ENDPOINT_FLAG;
    if (closeFlag && endpoint && existsSync(closeFlag)) {
      unlinkSync(closeFlag);
      // Test-only abrupt endpoint close: leaves the process and mounts alive
      // without host-verified unmount (any close disposal is fire-and-forget).
      void endpoint.close().catch(() => {});
    }
    return {
      pid: process.pid,
      mounts: [...mounts].map(([instance, mounted]) => mountDescription(instance, mounted)),
      nativeDependencies: [...mounts.values()].flatMap(mounted => mounted.supportPlugins.slice()),
      mirror: mirror?.describe() ?? null,
    };
  }

  async function disposeAll() {
    const instances = [...mounts.keys()].reverse();
    const results = await Promise.allSettled(instances.map(instance => unmount({ instance })));
    const errors = results.filter(result => result.status === 'rejected').map(result => result.reason);
    if (errors.length > 0) {
      throw new AggregateError(errors, `failed to dispose DSH mounts: ${errors.map(error => error?.stack ?? error).join('\n')}`);
    }
  }

  async function shutdown() {
    if (!shuttingDown) {
      shuttingDown = true;
      try {
        await disposeAll();
        // Root disposal runs the mirror's own native effect and closes the
        // endpoint. No adapter-owned component state machine is involved.
        await ctx.fiber.dispose();
      } catch (error) {
        // A cleanup failure remains retryable. The next shutdown must not be
        // reduced to replaying a cached rejection.
        shuttingDown = false;
        throw error;
      }
    }
    return describe();
  }

  const handlers = new Map(Object.entries({
    'adapter.dsh.worker.mount': mount,
    'adapter.dsh.worker.unmount': unmount,
    'adapter.dsh.worker.describe': describe,
    'adapter.dsh.worker.shutdown': shutdown,
  }));

  const Context = await loadCordis(dshRoot);
  ctx = new Context();
  mirror = await createServiceMirror({
    ctx,
    handlers,
    connection: {
      ...connectionOptions(),
      ...options.connection,
      onClose(error) {
        options.onClose?.(error);
        if (!shuttingDown) {
          shuttingDown = true;
          void disposeAll()
            .then(() => ctx.fiber.dispose())
            .catch(disposeError => {
              process.stderr.write(`DSH worker cleanup failed: ${disposeError.message}\n`);
            });
        }
      },
    },
    dshRoot,
  });
  endpoint = mirror.endpoint;
  return { endpoint, mount, unmount, describe, shutdown };
}

const isMain = process.argv[1]
  && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) {
  try {
    await startWorker();
  } catch (error) {
    process.stderr.write(`DSH worker startup failed: ${error.stack ?? error}\n`);
    process.exitCode = 1;
  }
}
