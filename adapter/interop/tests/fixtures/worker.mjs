import net from 'node:net';
import crypto from 'node:crypto';

const worker = process.env.AIOS_INTEROP_WORKER;
const epoch = Number(process.env.AIOS_INTEROP_EPOCH);
const token = process.env.AIOS_INTEROP_TOKEN;
const mode = process.env.FIXTURE_MODE || '';
const sockets = new Map();
const pending = new Map();
const callbacks = new Map();
const abortedSignals = new Set();
let releaseDelayMs = 0;
let abortOnSignal = false;
let ignoreOnSignal = false;
const cancellable = new Map();
const cancelReasons = [];
const childRequests = new Map();
let cancellationCount = 0;

function reference(kind, token, sync = false) {
  return {
    $aiosRef: {
      kind,
      owner: worker,
      ownerEpoch: epoch,
      token,
      sync,
    },
  };
}

callbacks.set('callback-token', async (method, args) => ({
  callback: true,
  method,
  args,
  owner: worker,
  epoch,
}));
callbacks.set('sync-token', (method, args) => ({ syncCallback: true, method, args }));

function write(channel, frame) {
  const socket = sockets.get(channel);
  if (!socket || socket.destroyed) return false;
  return socket.write(`${JSON.stringify(frame)}\n`);
}

function common(kind, channel) {
  return { v: 1, kind, worker, epoch };
}

function response(channel, requestId, status, value) {
  const frame = { ...common('response', channel), requestId, status };
  if (status === 'ok') frame.payload = value;
  else frame.error = value;
  write(channel, frame);
}

function protocolError(code, message) {
  return { code, message, stage: 'fixture', started: true };
}

function requestOn(channel, service, method, payload, parent = null, deadline = null, requestId = crypto.randomUUID()) {
  const frame = {
    ...common('request', channel),
    requestId,
    service,
    version: '1',
    method,
    payload,
    sync: channel === 'sync',
  };
  if (parent) frame.parentRequestId = parent;
  if (deadline) frame.deadline = deadline;
  const result = new Promise((resolve, reject) => {
    pending.set(requestId, { resolve, reject });
  });
  write(channel, frame);
  return result;
}

async function invokeReference(request) {
  const tag = request.payload?.reference?.$aiosRef;
  if (!tag || tag.owner !== worker || tag.ownerEpoch !== epoch) {
    throw protocolError('permission_denied', 'reference is not owned by this worker');
  }
  const callback = callbacks.get(tag.token);
  if (!callback) throw protocolError('invalid_request', 'unknown reference');
  const value = callback(request.payload.method ?? null, request.payload.args || []);
  if (tag.sync && value && typeof value.then === 'function') {
    throw protocolError('invalid_request', 'synchronous callback returned a Promise');
  }
  return await value;
}

async function execute(request, channel) {
  if (request.service === 'interop.reference') {
    if (request.method === 'invoke') return await invokeReference(request);
    if (request.method === 'release') {
      if (releaseDelayMs > 0) {
        const delay = releaseDelayMs;
        releaseDelayMs = 0;
        await new Promise(resolve => setTimeout(resolve, delay));
      }
      const references = request.payload?.references ?? [request.payload?.reference];
      for (const value of references) {
        const tag = value?.$aiosRef ?? value;
        if (!tag || tag.owner !== worker || tag.ownerEpoch !== epoch) {
          throw protocolError('permission_denied', 'reference is not owned by this worker');
        }
        callbacks.delete(tag.token);
      }
      return { released: true };
    }
    if (request.method === 'signalAbort') {
      const tag = request.payload?.reference?.$aiosRef ?? request.payload?.reference;
      if (!tag || tag.ownerEpoch !== epoch) {
        throw protocolError('permission_denied', 'invalid signal owner');
      }
      if (abortOnSignal) process.exit(0);
      if (ignoreOnSignal) return { handled: 'ignored' };
      abortedSignals.add(tag.token);
      return { aborted: tag.token };
    }
    throw protocolError('unsupported', 'unsupported reference operation');
  }
  if (request.service !== 'fixture.rpc') {
    throw protocolError('unsupported', 'unknown service');
  }
  switch (request.method) {
    case 'echo':
      if (request.payload?.delayMs) {
        await new Promise((resolve) => setTimeout(resolve, request.payload.delayMs));
      }
      return request.payload;
    case 'syncEcho':
      return request.payload;
    case 'syncCallback':
      return await requestOn(
        'sync',
        'interop.reference',
        'invoke',
        { reference: request.payload, method: 'render', args: ['nested'] },
        request.requestId,
        request.deadline,
      );
    case 'syncOuter':
      return {
        nested: await requestOn(
          'sync',
          'fixture.rpc',
          'syncCallback',
          request.payload,
          request.requestId,
          request.deadline,
        ),
      };
    case 'slow':
      await new Promise((resolve) => setTimeout(resolve, request.payload?.delayMs || 100));
      return { finished: true };
    case 'never':
      return await new Promise(() => {});
    case 'cancel':
      return await new Promise((_, reject) => {
        cancellable.set(request.requestId, reject);
      });
    case 'cancelCount':
      return cancellationCount;
    case 'cancelReasons':
      return cancelReasons;
    case 'pendingCancel':
      return request.payload?.requestId
        ? cancellable.has(request.payload.requestId)
        : cancellable.size > 0;
    case 'startChild': {
      const requestId = crypto.randomUUID();
      const child = requestOn(
        'control', 'fixture.rpc', 'cancel', null, null, null, requestId,
      );
      // Cancellation may reject before finishChild awaits the stored promise.
      // Observe it now without changing the rejection that finishChild reads.
      child.catch(() => {});
      childRequests.set(requestId, child);
      return { requestId };
    }
    case 'sendCancel': {
      const frame = {
        ...common('cancel', 'control'),
        requestId: request.payload.requestId,
      };
      if (request.payload.includeReason !== false) frame.reason = request.payload.reason;
      write('control', frame);
      return null;
    }
    case 'finishChild': {
      const result = childRequests.get(request.payload?.requestId);
      childRequests.delete(request.payload?.requestId);
      try {
        await result;
        return { code: 'ok' };
      } catch (error) {
        return { code: error?.code ?? null };
      }
    }
    case 'disconnect':
      process.exit(0);
      break;
    case 'makeReference':
      return reference(request.payload?.kind || 'callback', request.payload?.token || 'callback-token', !!request.payload?.sync);
    case 'returnReference':
      return request.payload;
    case 'signalState':
      return { aborted: abortedSignals.has(request.payload?.token) };
    case 'armAbortDisconnect':
      abortOnSignal = true;
      return null;
    case 'armAbortIgnore':
      ignoreOnSignal = true;
      return null;
    case 'holdRelease':
      releaseDelayMs = request.payload?.delayMs ?? 0;
      return null;
    case 'nestedEcho': {
      const value = await requestOn(
        'control',
        'fixture.rpc',
        'echo',
        { value: request.payload?.value },
        request.requestId,
        request.deadline,
      );
      return { nested: value };
    }
    case 'nestedExtend':
      return await requestOn(
        'control',
        'fixture.rpc',
        'echo',
        { value: 'must not run' },
        request.requestId,
        request.deadline + 10_000,
      );
    default:
      throw protocolError('unsupported', `unknown method ${request.method}`);
  }
}

function onLine(channel, line) {
  let frame;
  try {
    frame = JSON.parse(line);
  } catch {
    sockets.get(channel)?.destroy();
    return;
  }
  if (frame.kind === 'response') {
    const entry = pending.get(frame.requestId);
    if (!entry) return;
    pending.delete(frame.requestId);
    if (frame.status === 'ok') entry.resolve(frame.payload);
    else entry.reject(frame.error);
    return;
  }
  if (frame.kind === 'cancel') {
    const reject = cancellable.get(frame.requestId);
    if (reject) {
      cancellable.delete(frame.requestId);
      cancellationCount += 1;
      cancelReasons.push(frame.reason ?? 'cancelled');
      reject(protocolError(frame.reason ?? 'cancelled', 'request cancelled by host'));
    }
    return;
  }
  if (frame.kind !== 'request') return;
  execute(frame, channel)
    .then((payload) => response(channel, frame.requestId, 'ok', payload))
    .catch((error) => {
      const normalized = error?.code
        ? error
        : protocolError('internal', error?.message || String(error));
      response(channel, frame.requestId, 'error', normalized);
    });
}

function connect(channel, path) {
  const socket = net.createConnection(path);
  sockets.set(channel, socket);
  let buffered = '';
  socket.setEncoding('utf8');
  socket.on('data', (chunk) => {
    buffered += chunk;
    for (;;) {
      const newline = buffered.indexOf('\n');
      if (newline < 0) break;
      const line = buffered.slice(0, newline);
      buffered = buffered.slice(newline + 1);
      if (line.length > 1024 * 1024) {
        socket.destroy();
        return;
      }
      if (line) onLine(channel, line);
    }
  });
  socket.on('error', () => {});
  socket.on('connect', () => {
    if (mode === 'malformed' && channel === 'control') {
      socket.write('{not-json}\n');
      return;
    }
    if (mode === 'oversize' && channel === 'control') {
      socket.write(`${'x'.repeat(1024 * 1024 + 1)}\n`);
      return;
    }
    const hello = {
      ...common('hello', channel),
      token: mode === 'bad_token' && channel === 'control' ? 'wrong' : token,
      pid: mode === 'wrong_pid' && channel === 'control' ? process.pid + 1 : process.pid,
      channel,
    };
    socket.write(`${JSON.stringify(hello)}\n`);
  });
  return socket;
}

if (mode === 'control_only') {
  connect('control', process.env.AIOS_INTEROP_CONTROL);
} else {
  connect('control', process.env.AIOS_INTEROP_CONTROL);
  connect('sync', process.env.AIOS_INTEROP_SYNC);
}

if (process.env.FIXTURE_STDIO === '1') {
  process.stdin.setEncoding('utf8');
  let input = '';
  process.stdin.on('data', (chunk) => {
    input += chunk;
    for (;;) {
      const newline = input.indexOf('\n');
      if (newline < 0) break;
      const line = input.slice(0, newline);
      input = input.slice(newline + 1);
      process.stdout.write(`stdio:${line}\n`);
    }
  });
}

setInterval(() => {}, 60_000);
