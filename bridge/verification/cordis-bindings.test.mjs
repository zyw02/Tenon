import assert from 'node:assert/strict'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { EventEmitter, on, once } from 'node:events'
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { createConnection, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { generateCordisBindings } from '../cordis/generate-bindings.mjs'

const project = resolve(process.env.AIOS_DSH_ROOT ?? fileURLToPath(
  new URL('../../verification/concurrency/cordis-sdk', import.meta.url),
))
const npm = createRequire(join(project, 'package.json'))
const generator = fileURLToPath(new URL('../cordis/generate-bindings.mjs', import.meta.url))
const timer = {
  package: '@deepseek-ai/cordis-plugin-timer',
  service: 'timer',
  key: 'cordis.timer',
  version: '1.0',
  trait: 'CordisTimer',
  methods: [{ name: 'timeout', arity: 1 }],
}
const llm = {
  package: '@deepseek-ai/dsh-llm',
  service: 'llm',
  key: 'cordis.llm',
  version: '1.0',
  trait: 'CordisLlm',
  methods: [{ name: 'listProviders', arity: 0 }],
}

function scratch(t) {
  const directory = mkdtempSync(join(tmpdir(), 'bridge-cordis-bindings-'))
  t.after(() => rmSync(directory, { force: true, recursive: true }))
  return directory
}

function trial(t) {
  const root = scratch(t)
  const modules = join(root, 'node_modules')
  const pkg = join(modules, 'bindings-test-shapes')
  mkdirSync(pkg, { recursive: true })
  for (const name of ['@deepseek-ai', 'typescript']) {
    symlinkSync(join(project, 'node_modules', name), join(modules, name), 'dir')
  }
  writeFileSync(join(root, 'package.json'), '{"type":"module"}')
  writeFileSync(join(pkg, 'package.json'), JSON.stringify({
    name: 'bindings-test-shapes',
    type: 'module',
    exports: { '.': { types: './index.d.ts', default: './index.mjs' } },
  }))
  writeFileSync(join(pkg, 'index.mjs'), 'throw new Error("the generator must not execute plugin JS")')
  writeFileSync(join(pkg, 'index.d.ts'), String.raw`
import '@deepseek-ai/cordis'
import type { Branded, BrandedNumber } from '@deepseek-ai/dsh-brand'
type CatalogId = Branded<'CatalogId'>
type LabelId = Branded<'LabelId'>
type CatalogOffset = BrandedNumber<'CatalogOffset'>
type Flavor = 'ready' | 'has space' | 'has-space' | '字段' | 'quote"and\\slash' | 'line\nbreak'
type RuntimeMetadata = string & { readonly metadata: 'Visible' }
interface Entry {
  readonly entryName: string
  readonly active: boolean
  readonly registered?: boolean
  readonly coordinates: readonly [number, number]
  readonly tags?: readonly string[]
}
interface Input {
  readonly id: CatalogId
  readonly label: LabelId
  readonly offset: CatalogOffset
  readonly flavor: Flavor
  readonly optionalText?: string
  readonly optionalNullable?: string | null
  readonly requiredNullable: string | null
  readonly nullableEntries: readonly (string | null)[]
  readonly reserved: null
}
interface Catalog {
  listItems(limit: number, after?: string): Promise<readonly Entry[]>
  inspect(input: Input): Input
  acceptsUnknown(input: unknown): Promise<void>
  acceptsCallback(continuation: () => void): Promise<void>
  acceptsObject(input: { read(): number }): Promise<void>
  acceptsRuntimeMetadata(input: RuntimeMetadata): Promise<void>
  acceptsUndefined(input: { required: string | undefined }): Promise<void>
  maybePromise(): number | Promise<number>
  ambiguous(input: boolean): Promise<number>
  ambiguous(input: number): Promise<number>
}
declare module '@deepseek-ai/cordis' { interface Context { sampleCatalog: Catalog } }
`)
  return {
    root, spec: {
      package: 'bindings-test-shapes', service: 'sampleCatalog', key: 'catalog', version: '1.0',
      trait: 'CordisCatalog', methods: [{ name: 'listItems', arity: 1 }],
    },
  }
}

function rustc(root, name, code, mode, externs) {
  const src = join(root, name + '.rs')
  const artifact = join(root, name)
  writeFileSync(src, code)
  const imports = Object.entries(externs).flatMap(([key, path]) => [
    '-L', 'dependency=' + dirname(resolve(path)), '--extern', key + '=' + resolve(path),
  ])
  execFileSync('rustc', ['--edition=2024', ...mode, '-Dwarnings', ...imports, '-o', artifact, src],
    { stdio: 'inherit' })
  return artifact
}

function compile(root, name, code, checks = '') {
  // A recipient can run this against the SDK from its normal Cargo build.
  // Reuse that artifact so testing generated code does not rebuild kernel.
  const sdk = process.env.PLUGIN_SDK_RLIB
  if (!sdk) return
  if (checks) {
    const artifact = rustc(root, name, code + checks, ['--test'], { plugin_sdk: sdk })
    execFileSync(artifact, { stdio: 'inherit' })
  } else {
    rustc(root, name + '.rmeta', code, ['--crate-type=lib', '--emit=metadata', '--crate-name', name],
      { plugin_sdk: sdk })
  }
}

test('published TimerService produces a compilable contract and working Cordis grant', async t => {
  assert.equal(npm('@deepseek-ai/cordis-plugin-timer/package.json').version, '1.3.1')
  const root = scratch(t)
  const spec = join(root, 'timer.json')
  writeFileSync(spec, JSON.stringify(timer))
  execFileSync(process.execPath, [generator, project, spec, root])
  const grant = JSON.parse(readFileSync(join(root, 'grant.json'), 'utf8'))
  assert.deepEqual(grant, {
    key: 'cordis.timer', local: 'timer', version: '1.0', methods: ['timeout'], arity: { timeout: 1 },
  })
  const code = readFileSync(join(root, 'bindings.rs'), 'utf8')
  assert.match(code, /async fn timeout\(&self, arg1: f64\) -> ::plugin_sdk::Result<\(\)>;/u)
  compile(root, 'timer', code)

  symlinkSync(join(project, 'node_modules'), join(root, 'node_modules'), 'dir')
  for (const file of ['host.mjs', 'channel.mjs', 'local.mjs']) {
    copyFileSync(new URL(`../../sdk/cordis/${file}`, import.meta.url), join(root, file))
  }
  const { createHostWith } = await import(pathToFileURL(join(root, 'host.mjs')))
  const { bindChannel } = await import(pathToFileURL(join(root, 'channel.mjs')))
  const { Context, symbols } = await import(pathToFileURL(npm.resolve('@deepseek-ai/cordis')))
  const { default: TimerService } = await import(pathToFileURL(npm.resolve(timer.package)))
  const owner = { source: 'cordis', scopeId: 'app', revision: 1 }
  const caller = { source: 'rust', scopeId: 'app', revision: 1 }
  const host = createHostWith(Context)
  t.after(() => host.close())
  await host.activate(TimerService)
  const channel = bindChannel(host.ctx, {
    local: owner, peer: caller, provide: [grant],
    send: async () => { throw new Error('timer should not send a reverse request') },
  })
  t.after(() => channel.close())
  const request = {
    protocolVersion: '0.1', ...caller, kind: 'request', version: grant.version,
    key: grant.key, method: 'timeout', requestId: 'one', payload: 1,
  }
  const service = host.ctx.get('timer')
  const reply = await channel.receive(request, service[symbols.original] ?? service)
  assert.equal(reply.status, 'ok')
  assert.equal(reply.payload, null)
  const ungranted = await channel.receive({ ...request, requestId: 'two', method: 'setTimeout' })
  assert.equal(ungranted.error.code, 'unsupported')
  assert.equal(ungranted.error.started, false)
  const revoked = await channel.receive({ ...request, requestId: 'three' }, {})
  assert.equal(revoked.error.code, 'revoked')
  assert.equal(revoked.error.started, false)
})

test('Cordis service replacement publishes a fresh lease and preserves admitted calls', { timeout: 8000 }, async t => {
  const root = scratch(t)
  symlinkSync(join(project, 'node_modules'), join(root, 'node_modules'), 'dir')
  for (const [folder, files] of [
    ['sdk/cordis', ['index.mjs', 'host.mjs', 'channel.mjs', 'local.mjs', 'scoped-events.mjs']],
    ['bridge/cordis', ['index.mjs', 'stream.mjs', 'events.mjs']],
  ]) {
    mkdirSync(join(root, folder), { recursive: true })
    for (const file of files) copyFileSync(new URL(`../../${folder}/${file}`, import.meta.url), join(root, folder, file))
  }
  const { serveCordisPeer } = await import(pathToFileURL(join(root, 'bridge/cordis/index.mjs')))
  const { Link, control, tag } = await import(pathToFileURL(join(root, 'bridge/cordis/stream.mjs')))
  const owner = { id: 'cordis', scope: 'app', peer: 'client' }
  const server = createServer()
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => server.close())
  const accepted = once(server, 'connection')
  const client = createConnection(server.address().port, '127.0.0.1')
  t.after(() => client.destroy())
  const [socket] = await accepted
  const link = new Link(client, { id: 'client', scope: 'app', peer: 'cordis', timeout: 3000 })
  const mailbox = new EventEmitter()
  const frames = on(mailbox, 'frame', { signal: AbortSignal.timeout(5000) })
  const started = Promise.withResolvers()
  const release = Promise.withResolvers()
  const staging = Promise.withResolvers()
  const finishStage = Promise.withResolvers()
  let context, withdraw
  const makeCounter = value => ({
    value,
    read() { return this.value },
    async hold() {
      started.resolve()
      await release.promise
      return this.value
    },
    swapThenFail() {
      context.set('counter', makeCounter('after-error'))
      throw new Error('after replacement')
    },
  })
  const auxiliary = (key, prepare = () => {}) => ({
    provide: [{ key, version: '1.0', methods: ['read'], arity: { read: 0 } }],
    configure: value => value,
    async activate(host) {
      await prepare()
      return host.activate(ctx => { ctx.provide(key, { read: () => key }) })
    },
  })
  const serving = serveCordisPeer(socket, {
    ...owner,
    plugins: {
      probe: {
        provide: [
          { key: 'counter', version: '1.0', methods: ['read', 'hold', 'swapThenFail'], arity: { read: 0, hold: 0, swapThenFail: 0 } },
          { key: 'other', version: '1.0', methods: ['read'], arity: { read: 0 } },
        ],
        configure: value => value,
        activate: host => host.activate(ctx => {
          context = ctx
          withdraw = ctx.provide('counter', makeCounter('first'))
          ctx.provide('other', { read: () => 'unchanged' })
        }),
      },
      auxiliary: auxiliary('auxiliary'),
      slow: auxiliary('slow', () => {
        staging.resolve()
        return finishStage.promise
      }),
    },
  })
  const reading = link.run((kind, serial, _lease, data) => {
    if (kind === tag.hello) link.write(tag.catalog, 1, 0, { plugins: [], services: [], topics: [] })
    if (kind === tag.desired) link.write(tag.ack, serial, 0, { accepted: true, waiting: [] })
    if (kind === tag.catalog || kind === tag.ack) mailbox.emit('frame', kind, control(data))
  })
  const finished = Promise.allSettled([serving, reading])
  t.after(async () => {
    release.resolve()
    finishStage.resolve()
    link.shutdown()
    socket.destroy()
    await frames.return()
    await finished
  })

  async function nextFrame(kind) {
    for (;;) {
      const frame = await frames.next()
      if (frame.done) throw new Error('bridge ended before the expected frame')
      if (frame.value[0] === kind) return frame.value[1]
    }
  }
  let sequence = 0
  const call = (key, method, lease) => link.send({
    protocolVersion: '0.1', ...link.local, kind: 'request', version: '1.0',
    key, method, requestId: `call-${++sequence}`, payload: null,
  }, lease)
  const serviceLease = (catalog, key) => catalog.services.find(offer => offer.key.service === key)?.lease
  const revoked = response => assert.deepEqual(response.error, {
    code: 'revoked', message: 'revoked', stage: 'admission', started: false,
  })
  const catalog = () => nextFrame(tag.catalog)

  assert.deepEqual((await catalog()).plugins, ['probe', 'auxiliary', 'slow'])
  link.write(tag.desired, 1, 0, { probe: null })
  const initial = await catalog()
  const first = serviceLease(initial, 'counter')
  const other = serviceLease(initial, 'other')
  assert.ok(first && other)
  assert.equal((await nextFrame(tag.ack)).accepted, true)

  const held = call('counter', 'hold', first)
  await started.promise
  context.counter = makeCounter('assigned')
  revoked(await call('counter', 'read', first))
  const assigned = await catalog()
  const second = serviceLease(assigned, 'counter')
  assert.ok(second > first)
  assert.equal(serviceLease(assigned, 'other'), other)
  assert.equal((await call('counter', 'read', second)).payload, 'assigned')
  release.resolve()
  assert.equal((await held).payload, 'first')

  assert.equal((await call('counter', 'swapThenFail', second)).error.code, 'service_error')
  const third = serviceLease(await catalog(), 'counter')
  assert.ok(third > second)
  revoked(await call('counter', 'read', second))
  assert.equal((await call('counter', 'read', third)).payload, 'after-error')

  context.set('counter', makeCounter('silent'))
  revoked(await call('counter', 'read', third))
  const fourth = serviceLease(await catalog(), 'counter')
  assert.ok(fourth > third)
  assert.equal((await call('counter', 'read', fourth)).payload, 'silent')

  await withdraw()
  assert.equal(serviceLease(await catalog(), 'counter'), undefined)
  context.provide('counter', makeCounter('registered'))
  const registered = await catalog()
  const fifth = serviceLease(registered, 'counter')
  assert.ok(fifth > fourth)
  assert.equal(serviceLease(registered, 'other'), other)
  revoked(await call('counter', 'read', fourth))
  assert.equal((await call('counter', 'read', fifth)).payload, 'registered')
  assert.equal((await call('other', 'read', other)).payload, 'unchanged')

  // A live row can advertise a new generation while other rows are staged.
  // Newly advertised leases from those rows must still advance the catalog.
  link.write(tag.desired, 2, 0, { probe: null, auxiliary: null, slow: null })
  await staging.promise
  context.counter = makeCounter('during-staging')
  const inProgress = await catalog()
  const sixth = serviceLease(inProgress, 'counter')
  assert.ok(sixth > fifth)
  assert.equal(serviceLease(inProgress, 'auxiliary'), undefined)
  finishStage.resolve()
  const committed = await catalog()
  assert.equal(serviceLease(committed, 'counter'), sixth)
  assert.ok(serviceLease(committed, 'auxiliary') > sixth)
  assert.ok(serviceLease(committed, 'slow') > sixth)
  assert.equal((await nextFrame(tag.ack)).accepted, true)
})

test('published Cordis LLM service supplies a synchronous generated wire client', {
  skip: !(process.getuid && process.env.PLUGIN_SDK_RLIB && process.env.BRIDGE_RLIB && process.env.TOKIO_RLIB)
    ? 'Unix and matching PLUGIN_SDK_RLIB, BRIDGE_RLIB, TOKIO_RLIB required' : false,
  timeout: 30000,
}, async t => {
  const root = scratch(t)
  const { rust, grant } = generateCordisBindings(project, llm)
  assert.match(rust, /fn list_providers\(&self\)/u)
  assert.doesNotMatch(rust, /async fn list_providers/u)
  assert.deepEqual(grant, {
    key: 'cordis.llm', local: 'llm', version: '1.0', methods: ['listProviders'], arity: { listProviders: 0 },
  })
  const client = rustc(root, 'llm_client', rust + String.raw`
use bridge::{NodeBuilder, Result};
use plugin_sdk::{channel::WireService, host::Target, serde_json::Value};
use std::time::Duration;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    assert_eq!(CordisLlmService::SYNC_METHODS, &["listProviders"]);
    let args: Vec<_> = std::env::args().collect();
    let mut builder = NodeBuilder::new("control", "app");
    builder.peer("edge").import::<CordisLlmService>("provider.inventory")?;
    let node = builder.start(Target::default()).await?;
    let link = node.dial_local("edge", &args[1], args[2].parse()?)?;
    tokio::time::timeout(Duration::from_secs(5), node.wait_ready("edge")).await??;
    assert!(node.deploy("edge", "inventory", Value::Null).await?.waiting.is_empty());
    let service = node.kernel().service::<CordisLlmService>(node.scope()).ok_or("missing inventory")?;
    let providers = CordisLlmService::bind(&service).list_providers()?;
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].id, "demo-route");
    assert_eq!(providers[0].name, "Local test adapter");
    node.unmount("edge", "inventory").await?;
    assert!(CordisLlmService::bind(&service).list_providers().is_err());
    link.close().await
}
`, [], {
    plugin_sdk: process.env.PLUGIN_SDK_RLIB, bridge: process.env.BRIDGE_RLIB, tokio: process.env.TOKIO_RLIB,
  })
  symlinkSync(join(project, 'node_modules'), join(root, 'node_modules'), 'dir')
  for (const [dir, files] of [
    ['sdk/cordis', ['index.mjs', 'host.mjs', 'channel.mjs', 'local.mjs', 'scoped-events.mjs']],
    ['bridge/cordis', ['index.mjs', 'stream.mjs', 'events.mjs']],
  ]) {
    mkdirSync(join(root, dir), { recursive: true })
    for (const file of files) {
      copyFileSync(new URL('../../' + dir + '/' + file, import.meta.url), join(root, dir, file))
    }
  }
  const { serveCordisPeer } = await import(pathToFileURL(join(root, 'bridge/cordis/index.mjs')))
  const { default: LlmRuntime } = await import(pathToFileURL(npm.resolve(llm.package)))
  const address = join(root, 'edge.sock')
  const server = createServer().listen(address)
  t.after(() => server.close())
  await once(server, 'listening')
  const accepted = once(server, 'connection')
  const child = spawn(client, [address, String(process.getuid())],
    { stdio: 'inherit', timeout: 12000 })
  t.after(() => { if (child.exitCode === null) child.kill() })
  const exited = once(child, 'exit')
  const [socket] = await Promise.race([accepted, exited.then(([status]) => {
    throw new Error('Rust client exited before connecting: ' + status)
  })])
  t.after(() => socket.destroy())
  await serveCordisPeer(socket, {
    id: 'edge', scope: 'edge-app', peer: 'control', peerScope: 'app',
    plugins: {
      inventory: {
        provide: [grant],
        configure(value) { assert.equal(value, null); return value },
        async activate(host) {
          await host.activate(LlmRuntime)
          await host.activate({
            inject: ['llm'],
            apply(ctx) {
              ctx.llm.registerAdapter(['demo-route'], {
                providerInfo: id => ({ id, name: 'Local test adapter' }),
                providerRetryPolicy: () => undefined,
              })
            },
          })
        },
      },
    },
  })
  assert.deepEqual(await exited, [0, null])
})

test('portable data generates DTOs and preserves method names and exact arity', t => {
  const { root, spec } = trial(t)
  const { rust, grant } = generateCordisBindings(root, spec)
  assert.match(rust, /pub struct CordisCatalogData1/u)
  assert.match(rust, /serde\(rename = "entryName"\)/u)
  assert.match(rust, /pub active: bool/u)
  assert.match(rust, /pub registered: ::std::option::Option<bool>/u)
  assert.match(rust, /pub coordinates: \(f64, f64,\)/u)
  assert.match(rust, /Option<::std::vec::Vec<::std::string::String>>/u)
  assert.match(rust, /method\(name = "listItems"\)/u)
  assert.match(rust, /async fn list_items\(&self, arg1: f64\)/u)
  assert.deepEqual(grant.arity, { listItems: 1 })
  compile(root, 'catalog', rust)

  const expanded = generateCordisBindings(root, { ...spec, methods: [{ name: 'listItems', arity: 2 }] })
  assert.match(expanded.rust, /list_items\(&self, arg1: f64, arg2: ::std::string::String\)/u)
  assert.deepEqual(expanded.grant.arity, { listItems: 2 })
})

test('sync catalog wire data preserves literal, brand and field presence at runtime', t => {
  const { root, spec } = trial(t)
  const { rust, grant } = generateCordisBindings(root, {
    ...spec, methods: [...spec.methods, { name: 'inspect', arity: 1 }],
  })
  assert.match(rust, /fn inspect\(&self, arg1: CordisCatalogData2\)/u)
  assert.doesNotMatch(rust, /async fn inspect/u)
  assert.match(rust, /pub enum CordisCatalogFlavor/u)
  assert.match(rust, /pub struct CordisCatalogCatalogId/u)
  assert.match(rust, /pub struct CordisCatalogCatalogOffset\(pub f64\)/u)
  assert.match(rust, /pub optional_nullable: ::std::option::Option<::std::option::Option</u)
  assert.deepEqual(grant.arity, { listItems: 1, inspect: 1 })
  compile(root, 'rich_shapes', rust, String.raw`
#[test]
fn generated_json_and_sync_wire_contract() {
    use plugin_sdk::channel::WireService;
    use plugin_sdk::serde_json::{from_value, json, to_value};
    use std::any::TypeId;
    type Entry = CordisCatalogData2;
    type Flavor = CordisCatalogFlavor;
    assert_eq!(CordisCatalogService::SYNC_METHODS, &["inspect"]);
    assert_ne!(TypeId::of::<CordisCatalogCatalogId>(), TypeId::of::<CordisCatalogLabelId>());
    let absent = json!({
        "id": "catalog-7", "label": "label-7", "offset": 27,
        "flavor": "ready", "requiredNullable": null, "nullableEntries": ["value", null],
        "reserved": null,
    });
    let decoded = from_value::<Entry>(absent.clone()).unwrap();
    assert_eq!(decoded.id.0, "catalog-7");
    assert_eq!(decoded.label.0, "label-7");
    assert_eq!(decoded.offset.0, 27.0);
    assert_eq!(decoded.optional_text, None);
    assert_eq!(decoded.optional_nullable, None);
    assert_eq!(decoded.required_nullable, None);
    assert_eq!(decoded.nullable_entries, vec![Some("value".into()), None]);
    let mut encoded = to_value(decoded).unwrap();
    assert!(encoded.get("optionalText").is_none());
    assert!(encoded.get("optionalNullable").is_none());
    assert!(encoded["requiredNullable"].is_null());
    assert_eq!(encoded["offset"].as_f64(), Some(27.0));
    encoded["optionalNullable"] = json!(null);
    let decoded = from_value::<Entry>(encoded.clone()).unwrap();
    assert_eq!(decoded.optional_nullable, Some(None));
    assert_eq!(to_value(decoded).unwrap(), encoded);
    encoded["optionalNullable"] = json!("present");
    assert_eq!(from_value::<Entry>(encoded.clone()).unwrap().optional_nullable,
        Some(Some("present".into())));
    encoded["optionalText"] = json!(null);
    assert!(from_value::<Entry>(encoded).is_err());
    let mut missing = absent.clone();
    missing.as_object_mut().unwrap().remove("requiredNullable");
    assert!(from_value::<Entry>(missing).is_err());
    let mut invalid_null = absent.clone();
    invalid_null["reserved"] = json!("unexpected");
    assert!(from_value::<Entry>(invalid_null).is_err());
    let mut wrong_brand_scalar = absent;
    wrong_brand_scalar["id"] = json!(7);
    assert!(from_value::<Entry>(wrong_brand_scalar).is_err());
    for label in ["ready", "has space", "has-space", "字段", "quote\"and\\slash", "line\nbreak"] {
        let wire = json!(label);
        assert_eq!(to_value(from_value::<Flavor>(wire.clone()).unwrap()).unwrap(), wire);
    }
    assert!(from_value::<Flavor>(json!("undeclared")).is_err());
}
`)
})

test('unknown, live objects, callbacks and ambiguous signatures are refused', t => {
  const { root, spec } = trial(t)
  for (const [name, arity, expected] of [
    ['acceptsUnknown', 1, /unsupported wire type unknown/u],
    ['acceptsCallback', 1, /unsupported wire type \(\) => void/u],
    ['acceptsObject', 1, /unsupported wire type.*read/u],
    ['acceptsRuntimeMetadata', 1, /unsupported wire type RuntimeMetadata/u],
    ['acceptsUndefined', 1, /\.required: unsupported wire type/u],
    ['maybePromise', 0, /unsupported wire type number \| Promise<number>/u],
    ['ambiguous', 1, /exactly one overload.*found 2/u],
  ]) {
    assert.throws(() => generateCordisBindings(root, { ...spec, methods: [{ name, arity }] }), expected)
  }
  for (const [method, expected] of [
    [{ name: 'timeout', arity: 2 }, /unsupported wire type \(\) => void/u],
    [{ name: 'interval', arity: 1 }, /generic methods are unsupported/u],
  ]) {
    assert.throws(() => generateCordisBindings(project, { ...timer, methods: [method] }),
      expected)
  }
  const source = join(root, 'negative.json')
  writeFileSync(source, JSON.stringify({ ...spec, methods: [{ name: 'unavailable', arity: 0 }] }))
  const output = join(root, 'negative')
  const failed = spawnSync(process.execPath, [generator, root, source, output], { encoding: 'utf8' })
  assert.equal(failed.status, 1)
  assert.match(failed.stderr, /no declared public package method/u)
  assert.throws(() => readFileSync(join(output, 'grant.json')), { code: 'ENOENT' })
})
