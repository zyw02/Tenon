// Run with node --test verification/concurrency/manifest.test.mjs and Ajv 8.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { readPluginManifest } from "../../sdk/cordis/plugin-manifest.mjs";

const Ajv = createRequire(import.meta.url)("ajv/dist/2020").default;
const load = name => JSON.parse(readFileSync(new URL("../../docs/ctx-sdk/" + name, import.meta.url)));
const policy = load("scheduling.schema.json");
const ajv = new Ajv({strict: true, strictRequired: false});
ajv.addSchema(policy);
const versions = new Map([
  ["0.1", ajv.compile(load("manifest.v0.1.schema.json"))],
  ["0.2", ajv.compile(load("manifest.schema.json"))],
]);
const read = json => readPluginManifest(json, versions);
const plain = load("examples/plugin.json");
const consumer = load("examples/consumer.json");

test("ordinary providers need no scheduling fields or factory", () => {
  const {scheduling, ...unspecified} = plain;
  assert.equal(read(unspecified).provide, "text.normalize");
  assert.ok(!("scheduling" in read(unspecified)));
  assert.deepEqual(scheduling, {concurrency:"unlimited", execution:"async", replication:"singleton"});
  assert.deepEqual(read(plain).scheduling, scheduling);
  assert.deepEqual(read(consumer).scheduling, scheduling);
  assert.equal(read(consumer).contracts.inject[0].required, true);
  assert.ok(!("required" in consumer.contracts.inject[0]));
  assert.equal(read(load("examples/replicated-plugin.json")).scheduling.replication, "stateless");
});

test("preserve DSH injection configuration, slash names, optional imports and registration order", () => {
  const input = structuredClone(consumer);
  input.inject = { "text.normalize": false, tools: null, llm: { temperature: 0 } };
  input.intercept = { tools: true };
  input.hooks = [{ hook: "tools/execute", version: "1.0" }];
  input.observes = [{topic: "session/event",version:"1.0"}];
  input.contracts.inject.push({ key: "audit", minVersion:"1.0", methods:["record"] });
  const p = read(input);
  assert.deepEqual(p.inject, input.inject);
  assert.deepEqual(p.hooks, input.hooks);
  assert.deepEqual(p.intercept, input.intercept);
  assert.deepEqual(p.contracts.inject.map(i => i.required), [true, false]);
});

test("keep v0.1 optional named dependencies distinct from required dependencies", () => {
  const { contracts, provide, ...legacy } = consumer;
  const entry = contracts.inject[0];
  const old = { ...legacy, manifestVersion:"0.1", provides:contracts.provide,
    inject:[{...entry, name:"primary", required:true}, {...entry, name:"secondary", required:false}] };
  const p = read(old);
  assert.deepEqual(p.provide, [provide]);
  assert.deepEqual(p.inject, [entry.key]);
  assert.deepEqual(p.contracts, { provide: old.provides, inject: old.inject });
});

test("reject contradictory metadata and unrecognized formats", () => {
  for (const fields of [
    {provides:[]}, {inject:[{key:"tools"}]}, {provide:"wrong"}, {inject:["tools","tools"]},
    {scheduling:{concurrency:"unlimited",execution:"local"}},
    {scheduling:{concurrency:{limited:0},execution:"async"}},
  ]) assert.throws(() => read({...plain,...fields}), /invalid_configuration/);
  assert.throws(() => read({...plain, manifestVersion:"unknown"}), /unsupported/);
});

test("one manifest carries Rust build information without changing the public service shape", () => {
  const digest = "a".repeat(64);
  const dylib = {
    sha256: digest,
    compatibility: {
      target: "x86_64-unknown-linux-gnu", rustc: "rustc 1.97.1",
      std: digest, abi: digest, sdk: digest, contract: null,
    },
    description: {
      name: plain.id, inject: [], optional: [],
      provide: plain.contracts.provide.map(({key, version, methods}) => ({
        key, version,
        methods: Object.fromEntries(methods.map(method => [method, 1])),
        signatures: Object.fromEntries(methods.map(method => [method, "String -> Result<String>"])),
      })),
    },
  };
  const {dylib: build, ...publicFields} = read({...plain, dylib});
  assert.deepEqual(publicFields, read(plain));
  assert.deepEqual(build, dylib);
  for (const invalid of [
    {...dylib, sha256:"short"}, {...dylib, shared:true},
    {...dylib, description:{...dylib.description, grants:["*"]}},
    {...dylib, compatibility:{...dylib.compatibility, abi:null}},
  ]) assert.throws(() => read({...plain, dylib:invalid}), /invalid_configuration/);
});

test("queue fields and optional policy name belong to the product", () => {
  const valid = ajv.getSchema(policy.$id + "#/$defs/product");
  const product = load("examples/product-scheduling.json");
  assert.ok(valid(product));
  assert.ok(valid({...product, senderCapacity:0}));
  assert.ok(valid({...product, senderBytes:0}));
  assert.ok(valid({...product, senderCapacity:8, senderBytes:4294967295}));
  for (const key of ["senderCapacity", "senderBytes"]) {
    for (const bad of [null, -1, 1.5, 4294967296]) {
      assert.ok(!valid({...product, [key]:bad}));
    }
    assert.throws(() => read({...plain,scheduling:{[key]:1}}), /invalid_configuration/);
  }
  assert.ok(valid({...product, scaling:"custom", policy:"autoscale"}));
  assert.ok(!valid({...product, queueCapacity:0}));
  assert.ok(!valid({...product, scaling:"custom"}));
  assert.ok(!valid({...product, policy:"autoscale"}));
  assert.throws(() => read({...plain,scheduling:product}), /invalid_configuration/);
});
