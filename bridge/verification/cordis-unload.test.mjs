import assert from 'node:assert/strict'
import { fork } from 'node:child_process'
import { EventEmitter, on, once } from 'node:events'
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, symlinkSync } from 'node:fs'
import { createConnection, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'

const file = fileURLToPath(import.meta.url)
const topics = {
  work: 'unload/work', notice: 'unload/notice', clean: 'unload/clean', private: 'unload/private',
}
const grant = (name, mode) => ({ name, mode, version: '1.0' })

async function device(root, port) {
  const { serveCordisPeer } = await import(pathToFileURL(join(root, 'bridge/cordis/index.mjs')))
  const socket = createConnection(Number(port), '127.0.0.1')
  await once(socket, 'connect')
  let context, readOther
  const listeners = { work: Promise.withResolvers(), notice: Promise.withResolvers() }
  process.on('message', async ({ release, late }) => {
    if (release) listeners[release].resolve()
    if (late) {
      await assert.rejects(readOther, /channel closed/)
      try {
        await context.parallel(topics.clean, 'late')
        process.send('late-completed')
      } catch {
        process.send('late-rejected')
      }
    }
  })
  const accepted = message => async () => {
    process.send('accepted-' + message)
    await listeners[message].promise
    process.send('finished-' + message)
  }
  try {
    await serveCordisPeer(socket, {
      id: 'device', scope: 'app', peer: 'client',
      plugins: { owner: {
        provide: [{ key: 'old.service', version: '1.0', methods: ['read'], arity: { read: 0 } }],
        inject: [{ key: 'other.service', version: '1.0', methods: ['read'], arity: { read: 0 } }],
        receiveEvents: [grant(topics.work, 'parallel'), grant(topics.notice, 'emit')],
        sendEvents: [grant(topics.clean, 'parallel')],
        configure: input => input,
        activate: host => host.activate(ctx => {
          context = ctx
          readOther = ctx.get('other.service').read
          ctx.provide('old.service', { read: () => 'live' })
          ctx.on(topics.work, accepted('work'))
          ctx.on(topics.notice, accepted('notice'))
          ctx.effect(() => async () => {
            process.send('cleanup-started')
            await assert.rejects(readOther, /plugin is unloading/)
            await ctx.parallel(topics.private, 'local-only')
            await ctx.parallel(topics.clean, 'cleanup')
            process.send('cleanup-finished')
          })
        }),
      } },
    })
  } finally {
    process.disconnect()
  }
}

if (process.argv[2] === '--device') {
  await device(...process.argv.slice(3))
} else {
  test('Cordis withdrawal drains admitted listeners before the cleanup event and acknowledgement', { timeout: 10000 }, async t => {
    const source = resolve(dirname(file), '../..')
    const project = resolve(process.env.AIOS_DSH_ROOT ?? join(source, 'sdk/cordis'))
    const root = mkdtempSync(join(tmpdir(), 'bridge-cordis-unload-'))
    t.after(() => rmSync(root, { recursive: true, force: true }))
    symlinkSync(join(project, 'node_modules'), join(root, 'node_modules'), 'dir')
    for (const [folder, files] of [
      ['sdk/cordis', ['index.mjs', 'host.mjs', 'channel.mjs', 'local.mjs', 'scoped-events.mjs']],
      ['bridge/cordis', ['index.mjs', 'stream.mjs', 'events.mjs']],
    ]) {
      mkdirSync(join(root, folder), { recursive: true })
      for (const name of files) copyFileSync(join(source, folder, name), join(root, folder, name))
    }
    const { Link, control, inbox, tag } = await import(pathToFileURL(join(root, 'bridge/cordis/stream.mjs')))
    const server = createServer().listen(0, '127.0.0.1')
    await once(server, 'listening')
    const connected = once(server, 'connection')
    const child = fork(file, ['--device', root, String(server.address().port)])
    const ended = once(child, 'exit')
    t.after(async () => {
      server.close()
      child.kill()
      await ended
    })
    const [socket] = await connected
    const wire = new Link(socket, { id: 'client', scope: 'app', peer: 'device', timeout: 3000 })
    const mailbox = new EventEmitter()
    const frames = on(mailbox, 'frame', { signal: AbortSignal.timeout(7000) })
    const phases = []
    child.on('message', phase => { phases.push(phase); mailbox.emit('frame', 'phase', phase) })
    const requested = []
    const acknowledgements = []
    const pump = wire.run((kind, serial, lease, bytes) => {
      if (kind === tag.hello) {
        wire.write(tag.catalog, 1, 0, {
          plugins: [], services: [{ key: { service: 'other.service', name: null, major: 1 },
            minor: 0, methods: { read: 0 }, lease: 1, path: ['client'] }],
          topics: [topics.clean, topics.private].map(name =>
            ({ name, mode: 'parallel', major: 1, minor: 0 })),
        })
      } else if (kind === tag.desired) {
        wire.write(tag.ack, serial, 0, { accepted: true, waiting: [] })
      } else if (kind === tag.catalog) {
        mailbox.emit('frame', 'catalog', control(bytes))
      } else if (kind === tag.ack) {
        acknowledgements.push(serial)
        mailbox.emit('frame', 'ack', control(bytes))
      } else if (kind === tag.request) {
        const request = wire.decode(bytes, 'request')
        requested.push(request.payload)
        mailbox.emit('frame', 'request', { serial, lease, request })
      }
    })
    const pumped = Promise.allSettled([pump])
    t.after(async () => {
      wire.shutdown()
      await frames.return()
      await pumped
    })
    const waiting = []
    async function observe(kind, matches = () => true) {
      for (;;) {
        const at = waiting.findIndex(([actual, value]) => actual === kind && matches(value))
        if (at >= 0) return waiting.splice(at, 1)[0][1]
        const next = await frames.next()
        if (next.done) throw new Error('bridge closed before ' + kind)
        waiting.push(next.value)
      }
    }
    const header = { ...wire.local, protocolVersion: '0.1', version: '1.0' }
    let sequence = 0
    const request = (key, method, lease, payload, name) => wire.send({
      ...header, kind: 'request', key, method, payload, requestId: 'test-' + ++sequence,
      ...(name ? { name } : {}),
    }, lease)
    const deliver = () => request('bridge.inbox', 'deliver', inbox, {
      ...header, kind: 'event', topic: topics.work, payload: 1,
    }, 'client')
    const notify = n => wire.write(tag.notify, n, 0, {
      ...header, kind: 'event', topic: topics.notice, payload: n, sequence: n,
    })
    const read = lease => request('old.service', 'read', lease, null)
    const revoked = result => assert.deepEqual(result.error, {
      code: 'revoked', message: 'revoked', stage: 'admission', started: false,
    })

    assert.deepEqual((await observe('catalog')).plugins, ['owner'])
    wire.write(tag.desired, 1, 0, { owner: null })
    const ready = await observe('catalog')
    const lease = ready.services.find(offer => offer.key.service === 'old.service').lease
    assert.equal((await observe('ack')).accepted, true)
    assert.equal((await read(lease)).payload, 'live')
    const admitted = deliver()
    admitted.catch(() => {}) // Teardown may close a still-pending call after an assertion fails.
    notify(1)
    await observe('phase', phase => phase === 'accepted-work')
    await observe('phase', phase => phase === 'accepted-notice')

    wire.write(tag.desired, 2, 0, {})
    const withdrawn = await observe('catalog')
    assert.deepEqual(withdrawn.services, [])
    assert.ok(withdrawn.topics.every(topic => topic.name !== topics.work && topic.name !== topics.notice))
    revoked(await deliver())
    notify(2)
    assert.deepEqual(acknowledgements, [1])
    child.send({ release: 'work' })
    assert.equal((await admitted).status, 'ok')
    assert.deepEqual(acknowledgements, [1])
    assert.ok(!phases.includes('cleanup-started'))
    child.send({ release: 'notice' })
    const cleanup = await observe('request')
    assert.equal(cleanup.request.payload.topic, topics.clean)
    assert.equal(cleanup.request.payload.payload, 'cleanup')
    revoked(await read(lease))
    assert.deepEqual(acknowledgements, [1])
    wire.result(cleanup.serial, cleanup.lease, cleanup.request, {
      ...header, kind: 'response', requestId: cleanup.request.requestId, status: 'ok', payload: null,
    })
    assert.equal((await observe('ack')).accepted, true)
    assert.deepEqual(acknowledgements, [1, 2])
    await observe('phase', phase => phase === 'cleanup-finished')
    assert.deepEqual(phases, ['accepted-work', 'accepted-notice', 'finished-work', 'finished-notice',
      'cleanup-started', 'cleanup-finished'])
    revoked(await read(lease))
    revoked(await deliver())
    child.send({ late: true })
    assert.equal(await observe('phase', phase => phase.startsWith('late-')), 'late-rejected')
    assert.deepEqual(requested.map(payload => payload.topic), [topics.clean])
  })
}
