import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const dshRoot = process.env.AIOS_DSH_ROOT
  ?? resolve(here, '../../../../../../dsh-releases/0.3.0-rc.4');
const requireFromDsh = createRequire(join(dshRoot, 'package.json'));

// The pinned package bundles transport-failure.js into lib/index.js without
// re-exporting it, and Node refuses native TS stripping inside node_modules.
// Evaluate the exact shipped transport-failure section unmodified (it has no
// imports) from an in-memory ESM data URL.
const bundle = readFileSync(requireFromDsh.resolve('@deepseek-ai/dsh-web-fetch-http'), 'utf8');
const regionStart = '//#region lib/types/transport-failure.js';
const start = bundle.indexOf(regionStart);
const end = start < 0 ? -1 : bundle.indexOf('//#endregion', start + regionStart.length);
assert.ok(start >= 0 && end > start, 'pinned transport-failure region must exist in lib/index.js');
const classifierSource = `${bundle.slice(start, end)}\nexport { classifyTransportFailure };\n`;
const { classifyTransportFailure } = await import(
  `data:text/javascript;base64,${Buffer.from(classifierSource).toString('base64')}`
);
assert.equal(typeof classifyTransportFailure, 'function');

function systemError(code, message = `detail for ${code}`) {
  return Object.assign(new Error(message), { code });
}

function undiciFailure(code, message) {
  return new TypeError('fetch failed', { cause: systemError(code, message) });
}

test('classifies every pinned transport failure family from undici-style causes', () => {
  const cases = [
    ['ENOTFOUND', 'WEB_FETCH_DNS_FAILED', 'could not resolve the host name'],
    ['EAI_AGAIN', 'WEB_FETCH_DNS_FAILED', 'could not resolve the host name'],
    ['ECONNREFUSED', 'WEB_FETCH_CONNECTION_REFUSED', 'the server refused the connection'],
    ['ETIMEDOUT', 'WEB_FETCH_CONNECTION_TIMEOUT', 'the connection timed out'],
    ['UND_ERR_CONNECT_TIMEOUT', 'WEB_FETCH_CONNECTION_TIMEOUT', 'the connection timed out'],
    ['ECONNRESET', 'WEB_FETCH_CONNECTION_INTERRUPTED', 'the connection was interrupted'],
    ['ECONNABORTED', 'WEB_FETCH_CONNECTION_INTERRUPTED', 'the connection was interrupted'],
    ['EPIPE', 'WEB_FETCH_CONNECTION_INTERRUPTED', 'the connection was interrupted'],
    ['UND_ERR_SOCKET', 'WEB_FETCH_CONNECTION_INTERRUPTED', 'the connection was interrupted'],
    ['ENETUNREACH', 'WEB_FETCH_NETWORK_UNREACHABLE', 'the network or host is unreachable'],
    ['EHOSTUNREACH', 'WEB_FETCH_NETWORK_UNREACHABLE', 'the network or host is unreachable'],
    ['CERT_HAS_EXPIRED', 'WEB_FETCH_CERTIFICATE_INVALID', 'the server certificate could not be verified'],
    ['SELF_SIGNED_CERT_IN_CHAIN', 'WEB_FETCH_CERTIFICATE_INVALID', 'the server certificate could not be verified'],
    ['ERR_TLS_CERT_ALTNAME_INVALID', 'WEB_FETCH_CERTIFICATE_INVALID', 'the server certificate could not be verified'],
  ];
  for (const [systemCode, expectedCode, summary] of cases) {
    const detail = `detail for ${systemCode}`;
    assert.deepEqual(classifyTransportFailure(undiciFailure(systemCode, detail)), {
      code: expectedCode,
      message: `${summary} (${systemCode}): ${detail}`,
    }, systemCode);
  }
});

test('classifies unknown, codeless, non-Error, and mixed-class failures as generic network errors', () => {
  assert.deepEqual(classifyTransportFailure(undiciFailure('E_AI_OS_UNKNOWN')), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed (E_AI_OS_UNKNOWN): detail for E_AI_OS_UNKNOWN',
  });
  assert.deepEqual(classifyTransportFailure(new Error('socket closed without code')), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed: socket closed without code',
  });
  // systemCodeOf only trusts Error instances, not arbitrary code-bearing objects.
  assert.deepEqual(classifyTransportFailure({ code: 'ECONNREFUSED', message: 'spoofed' }), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed: [object Object]',
  });
  assert.deepEqual(classifyTransportFailure('string rejection'), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed: string rejection',
  });
  // Mixed DNS + connection-refused classes cannot be narrowed to one class.
  const mixed = new AggregateError([
    systemError('ENOTFOUND'),
    systemError('ECONNREFUSED'),
  ], 'two different failure classes');
  const mixedOut = classifyTransportFailure(mixed);
  assert.equal(mixedOut.code, 'WEB_FETCH_NETWORK_ERROR');
  assert.ok(mixedOut.message.startsWith('the network request failed: '));
  // Non-aggregate detail falls back to the outer rejection text for an empty message.
  const emptyInner = classifyTransportFailure(new Error('outer fallback', { cause: new Error('') }));
  assert.equal(emptyInner.code, 'WEB_FETCH_NETWORK_ERROR');
  assert.equal(emptyInner.message, 'the network request failed: Error: outer fallback');
});

test('follows at most four cause hops and terminates on cause cycles', () => {
  // Four cause links reach depth 4; five links stop one hop short of the code.
  const atDepth4 = new Error('level 0', { cause: new Error('level 1', {
    cause: new Error('level 2', { cause: new Error('level 3', {
      cause: systemError('ECONNRESET', 'depth-four reset'),
    }) }),
  }) });
  assert.deepEqual(classifyTransportFailure(atDepth4), {
    code: 'WEB_FETCH_CONNECTION_INTERRUPTED',
    message: 'the connection was interrupted (ECONNRESET): depth-four reset',
  });

  const tooDeep = new Error('top', { cause: new Error('d1', { cause: new Error('d2', {
    cause: new Error('d3', { cause: new Error('d4', {
      cause: systemError('ENOTFOUND', 'depth-five dns'),
    }) }),
  }) }) });
  assert.deepEqual(classifyTransportFailure(tooDeep), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed: d4',
  });

  const first = systemError('ECONNREFUSED', 'cycle-refused');
  const second = new Error('cycle-node-without-code');
  first.cause = second;
  second.cause = first;
  assert.deepEqual(classifyTransportFailure(first), {
    code: 'WEB_FETCH_CONNECTION_REFUSED',
    message: 'the server refused the connection (ECONNREFUSED): cycle-refused',
  });

  const loopA = new Error('loop-a');
  const loopB = new Error('loop-b');
  loopA.cause = loopB;
  loopB.cause = loopA;
  const loopOut = classifyTransportFailure(loopA);
  assert.equal(loopOut.code, 'WEB_FETCH_NETWORK_ERROR');
});

test('applies AggregateError attempt cap, unreachable mixing, and 500-char detail cap', () => {
  const attempts = [1, 2, 3, 4, 5, 6].map(index => systemError('ECONNREFUSED', `attempt#${index}`));
  const capped = classifyTransportFailure(new AggregateError(attempts, 'connect failed'));
  assert.equal(capped.code, 'WEB_FETCH_CONNECTION_REFUSED');
  assert.ok(capped.message.startsWith('the server refused the connection (ECONNREFUSED): '));
  for (const kept of ['attempt#1', 'attempt#2', 'attempt#3', 'attempt#4']) {
    assert.ok(capped.message.includes(kept), capped.message);
  }
  assert.ok(!capped.message.includes('attempt#5'), capped.message);
  assert.ok(!capped.message.includes('attempt#6'), capped.message);
  assert.ok(capped.message.endsWith('; 2 more'), capped.message);

  // Aggregate attempts resolve codes through their own cause chains.
  const nested = classifyTransportFailure(new AggregateError([
    new Error('outer-1', { cause: systemError('ENOTFOUND', 'dns-one') }),
    new Error('outer-2', { cause: systemError('ENOTFOUND', 'dns-two') }),
  ], 'all attempts failed'));
  assert.equal(nested.code, 'WEB_FETCH_DNS_FAILED');
  assert.ok(nested.message.includes('dns-one; dns-two'));

  // Unreachable + refused narrows to refused; distinct system codes omit (code).
  const mixedOrigin = classifyTransportFailure(new AggregateError([
    systemError('ENETUNREACH', 'v6 unreachable'),
    systemError('ECONNREFUSED', 'v4 refused'),
  ], 'dual stack'));
  assert.equal(mixedOrigin.code, 'WEB_FETCH_CONNECTION_REFUSED');
  assert.ok(mixedOrigin.message.startsWith('the server refused the connection: '));
  assert.ok(mixedOrigin.message.includes('v6 unreachable; v4 refused'));

  // Same timeout class with two system codes also omits the parenthesized code.
  const twoTimeouts = classifyTransportFailure(new AggregateError([
    systemError('ETIMEDOUT', 'os timeout'),
    systemError('UND_ERR_CONNECT_TIMEOUT', 'undici timeout'),
  ], 'timeouts'));
  assert.equal(twoTimeouts.code, 'WEB_FETCH_CONNECTION_TIMEOUT');
  assert.ok(twoTimeouts.message.startsWith('the connection timed out: '));

  assert.deepEqual(classifyTransportFailure(new AggregateError([], 'empty attempts')), {
    code: 'WEB_FETCH_NETWORK_ERROR',
    message: 'the network request failed: empty attempts',
  });

  const longSingle = classifyTransportFailure(undiciFailure('ECONNRESET', 'x'.repeat(650)));
  const singleDetail = longSingle.message.slice(longSingle.message.indexOf(': ') + 2);
  assert.equal(singleDetail.length, 501);
  assert.ok(singleDetail.endsWith('…'));
  assert.equal(singleDetail, `${'x'.repeat(500)}…`);

  const longAggregate = classifyTransportFailure(new AggregateError([
    new Error('a'.repeat(200)),
    new Error('b'.repeat(200)),
    new Error('c'.repeat(200)),
    new Error('d'.repeat(200)),
  ], 'long attempts'));
  const aggregateDetail = longAggregate.message.slice(longAggregate.message.indexOf(': ') + 2);
  assert.equal(aggregateDetail.length, 501);
  assert.ok(aggregateDetail.endsWith('…'));
});
