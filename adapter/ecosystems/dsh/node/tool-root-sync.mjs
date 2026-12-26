const TOOL_ROOT_METHODS = new Set(['register', 'include', 'get', 'getAll']);
const SYNC_TOOL_CALLBACKS = new Set([
  'isConcurrencySafe',
  'presentCall',
  'presentResult',
  'projectContent',
  'finalizeContent',
  'resolveHost',
  'output.render',
  'output.presentationMeta',
  'guidance.text',
]);

function semanticPath(path) {
  return path.filter(segment => segment !== 'args' && !Number.isInteger(segment));
}

export function isSyncToolCallback(path) {
  return SYNC_TOOL_CALLBACKS.has(semanticPath(path).join('.'));
}

/** Path-sensitive sync rules for the original root and B's registrations view. */
export function toolRootValueSync(path, value) {
  const relative = path[0] === 'dsh.tools.root' && path[1] === 'setRoot'
    ? path.slice(2)
    : path;
  // invokeLocalSync encodes disposers at a fresh empty result path.
  if (relative.length === 0) return typeof value === 'function';
  // The unfiltered root and B's class-based registrations are synchronous handles.
  if (relative.length === 2 && relative[0] === 'args' && relative[1] === 0) return true;
  const semantic = semanticPath(relative);
  if (semantic.length === 1 && TOOL_ROOT_METHODS.has(semantic[0])) return true;
  // In particular, execute remains asynchronous while presentation callbacks
  // retain the same path-sensitive rules as ordinary tool registration.
  return isSyncToolCallback(relative);
}
