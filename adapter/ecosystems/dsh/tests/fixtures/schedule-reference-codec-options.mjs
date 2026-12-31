import { createValueCodec } from '../../../../interop/node/proxy.mjs';
import { createScheduleContextReferencePolicy } from '../../node/service-mirror.mjs';

/**
 * Test codec factory mirroring the dsh.tools.register codec options for the
 * narrow schedule reference policy. Tests add only session.append to the
 * methodSync allowlist as a non-listed preserveUndefinedMethods control.
 */
export function createScheduleTestCodec(endpoint, deps, { requestTimeoutMs = 60_000, overrides = {} } = {}) {
  const policy = createScheduleContextReferencePolicy(deps);
  const codec = createValueCodec(endpoint, {
    requestTimeoutMs,
    cleanupSignals: true,
    preserveUndefined: false,
    preserveUndefinedMethods: policy.preserveUndefinedMethods,
    referenceScopeForResult: policy.referenceScopeForResult,
    onMethodResult: policy.onMethodResult,
    onReferenceRelease: policy.onReferenceRelease,
    isMethodSync(method, tag, localValue, args, argRefs) {
      if (method === 'session.append' || method?.endsWith?.('.session.append')) return true;
      return policy.methodSync(method, tag, localValue, args, argRefs);
    },
    authorizeMethodCall(method, tag, localValue, args, argRefs, synchronous) {
      if (method === 'session.append' || method?.endsWith?.('.session.append')) return true;
      return policy.authorizeCall(method, tag, localValue, args, argRefs, synchronous);
    },
    referenceSnapshot(path, value, exportReference, scopeKey) {
      const presetSnapshot = policy.referenceSnapshot(path, value, exportReference, scopeKey);
      if (presetSnapshot !== undefined) return presetSnapshot;
      if (path.at(-1) !== 'agent' || !value || typeof value !== 'object'
        || typeof value.id !== 'string' || !value.options || !value.session?.header) {
        return undefined;
      }
      return {
        id: value.id,
        'options.subagentDepth': value.options.subagentDepth,
        'session.id': value.session.id,
        'session.header': value.session.header,
      };
    },
    ...overrides,
  });
  return { codec, policy };
}
