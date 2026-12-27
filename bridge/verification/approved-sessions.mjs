import assert from 'node:assert/strict'
import { createPrivateKey, X509Certificate } from 'node:crypto'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import tls from 'node:tls'
import { serveCordisPeer } from '../cordis/index.mjs'
import { currentCall } from '../../sdk/cordis/index.mjs'

const [port, keys] = process.argv.slice(2)
const read = file => readFileSync(join(keys, file))
const pem = file => new X509Certificate(read(file)).toString()
const socket = tls.connect({
  host: '127.0.0.1', port: Number(port), servername: 'control.test',
  ca: pem('ca.der'), cert: pem('owner.der'),
  key: createPrivateKey({ key: read('owner.key.der'), type: 'pkcs8', format: 'der' }).export({
    type: 'pkcs8', format: 'pem',
  }),
  minVersion: 'TLSv1.3', ALPNProtocols: ['bridge/1'],
})
await once(socket, 'secureConnect')
assert(socket.authorized && socket.alpnProtocol === 'bridge/1')
assert(socket.getPeerCertificate().raw.equals(read('control.der')))

const approved = {
  key: 'bridge.sessions', name: 'owner-session', local: 'sessions', version: '1.0',
  methods: ['open', 'run', 'close'], arity: { open: 1, run: 2, close: 1 },
}
const report = {
  key: 'session.test-probe', version: '1.0', methods: ['report', 'rotate', 'retry', 'blocked'],
  arity: { report: 0, rotate: 0, retry: 0, blocked: 0 },
}
await serveCordisPeer(socket, {
  id: 'owner', scope: 'client', peer: 'control', peerScope: 'app',
  plugins: {
    probe: {
      inject: [approved],
      provide: [report],
      configure(value) {
        assert.equal(value, null)
      },
      async activate(host) {
        await host.activate({
          inject: ['sessions'],
          async apply(ctx) {
            const sessions = ctx.get('sessions')
            assert.equal(currentCall(), undefined)
            await assert.rejects(sessions.open('unapproved-target'))
            let live = await sessions.open('approved-target')
            const initial = live
            assert.deepEqual(await sessions.open('approved-target'), live)
            await assert.rejects(sessions.run(live, 'unapproved-deployment'))
            await sessions.run(live, 'show')
            ctx.provide('session.test-probe', {
              async report() {
                return initial.epoch
              },
              async rotate() {
                const old = live
                await sessions.close(old)
                await assert.rejects(sessions.run(old, 'show'))
                live = await sessions.open('approved-target')
                assert.notEqual(live.epoch, old.epoch)
                await assert.rejects(sessions.close(old))
                await sessions.run(live, 'show')
                return live.epoch
              },
              async blocked() {
                await assert.rejects(sessions.open('approved-target'))
                return true
              },
              async retry() {
                live = await sessions.open('approved-target')
                await sessions.run(live, 'show')
                return live.epoch
              },
            })
          },
        })
      },
    },
  },
})
