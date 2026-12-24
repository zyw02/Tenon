// A Rust controller mounts a real Cordis service and calls it in both
// directions. Set AIOS_DSH_ROOT to use the locked official skill plugin.
import { strict as assert } from 'node:assert'
import { spawn, execFileSync } from 'node:child_process'
import { createPrivateKey, X509Certificate } from 'node:crypto'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { createServer as tlsServer } from 'node:tls'
import { fileURLToPath } from 'node:url'
import { serveCordisPeer } from '../cordis/index.mjs'
import { currentCall } from '../../sdk/cordis/index.mjs'
import { grants, probe } from './events.mjs'

const [binary, listenAddr, certRoot] = process.argv.slice(2)
const device = binary === '--device'
assert(binary, 'provide the path to the built node example')
const root = await mkdtemp(join(tmpdir(), 'aios-interop-'))
const mode = device || process.argv.includes('--tls') ? 'tls' : 'local'
const dsh = process.env.AIOS_DSH_ROOT && createRequire(resolve(process.env.AIOS_DSH_ROOT, 'package.json'))
const Registry = dsh && dsh('@deepseek-ai/dsh-skill').default
const enter = [], closed = [], activated = []

const format = {
  ...grants,
  inject: [{ key: 'lookup', version: '1.0', methods: ['label'] }],
  provide: [
    { key: 'render', version: '1.0', methods: ['format'] },
    { key: 'round', version: '1.0', methods: ['start'], arity: { start: 0 } },
    ...(Registry ? [{ key: 'skills', version: '1.0', methods: ['get'] }] : []),
  ],
  configure(value) {
    if (!['blue', 'green'].includes(value)) throw new Error('unknown color')
    return value
  },
  async activate(host, color) {
    if (Registry) await host.activate(Registry, {})
    await host.activate({
      inject: Registry ? ['lookup', 'skills'] : ['lookup'],
      apply(ctx) {
        probe(ctx, color)
        if (Registry) ctx.skills.register({
          name: 'item-42', content: color, description: 'test entry', source: 'runtime',
        })
        ctx.provide('render', {
          async format(id) {
            assert(currentCall()?.requestId)
            if (id < 100000) enter.push(color)
            const name = await ctx.lookup.label(id)
            const content = Registry ? (await ctx.skills.get('item-42')).content : color
            return content + '/' + name
          },
        })
        ctx.effect(() => () => { closed.push(color) })
      },
    })
    activated.push(color)
  },
}

let child, socket, server
try {
  let address = join(root, 'edge.sock')
  let credential = String(process.getuid())
  let pin
  if (mode === 'tls') {
    if (!device) execFileSync('sh', [fileURLToPath(new URL('./identities.sh', import.meta.url)), join(root, 'tls')],
      { stdio: 'pipe' })
    const read = path => readFileSync(join(device ? certRoot : join(root, 'tls/edge'), path))
    const [ip, port] = device ? listenAddr.split(':') : ['127.0.0.1', 0]
    const pem = path => new X509Certificate(read(path)).toString()
    pin = read('control.der')
    server = tlsServer({
      ca: pem('ca.der'), cert: pem('edge.der'),
      key: createPrivateKey({ key: read('edge.key.der'), type: 'pkcs8', format: 'der' })
        .export({ type: 'pkcs8', format: 'pem' }),
      minVersion: 'TLSv1.3', requestCert: true, rejectUnauthorized: true,
      ALPNProtocols: ['aios-bridge/1'],
    }).listen(Number(port), ip)
    credential = join(root, 'tls/control')
  } else {
    server = createServer().listen(address)
  }
  await once(server, 'listening')
  if (pin) address = '127.0.0.1:' + server.address().port
  const accepted = once(server, pin ? 'secureConnection' : 'connection')
  let exited
  if (device) {
    console.log('Cordis listening on', listenAddr)
    socket = (await accepted)[0]
  } else {
    child = spawn(binary, ['control', mode, address, credential],
      { stdio: ['ignore', 'inherit', 'inherit'], timeout: 30000,
        env: { ...process.env, AIOS_BRIDGE_JS_EVENTS: '1',
          ...(Registry ? { AIOS_BRIDGE_REQUIRE_SKILLS: '1' } : {}) } })
    exited = once(child, 'exit')
    socket = (await Promise.race([accepted, exited.then(() => [null])]))[0]
  }
  assert(socket)
  server.close()
  if (pin) {
    assert(socket.authorized && socket.getPeerCertificate().raw.equals(pin))
    assert.equal(socket.alpnProtocol, 'aios-bridge/1')
  }
  await serveCordisPeer(socket, {
    id: 'edge', scope: 'device', peer: 'control', peerScope: 'control-app',
    host: dsh ? { Context: dsh('@deepseek-ai/cordis').Context } : {},
    plugins: { format },
  })
  if (exited) assert.deepEqual(await exited, [0, null])
  assert.deepEqual(enter, ['blue', 'blue', 'green'])
  assert.deepEqual(activated, ['blue', 'green', 'blue'])
  assert.deepEqual(closed, activated)
  if (Registry) console.log('PASS @deepseek-ai/dsh-skill', dsh('@deepseek-ai/dsh-skill/package.json').version)
  console.log('PASS ' + mode + ' Rust ↔ Cordis: callback, hot replacement, rollback and disconnect cleanup')
  if (device) console.log('PASS edge: all Cordis roots disposed')
} finally {
  if (child && child.exitCode === null) child.kill()
  socket?.destroy()
  if (server?.listening) server.close()
  await rm(root, { recursive: true, force: true })
}
