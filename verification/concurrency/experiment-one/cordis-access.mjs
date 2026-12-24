// Direct observation of the installed Cordis version; no adapter is loaded.
import { createRequire } from "node:module";
import { join } from "node:path";
import { strict as assert } from "node:assert";
const root = process.env.AIOS_DSH_ROOT;
const { Context } = createRequire(join(root, "package.json"))("@deepseek-ai/cordis");
const ctx = new Context();
let current = 0, peak = 0;
const stop = Promise.withResolvers();
const provider = { async hold() {
  peak = Math.max(peak, ++current);
  await stop.promise;
  --current;
}};
const result = {};
try {
  let owner = await ctx.plugin({ name:"provider", apply(c) { c.provide("sample", provider); } });
  assert.equal(owner.state, 2);
  owner = await ctx.plugin({ name:"undeclared", apply(c) {
    try { void c.sample; } catch (e) { result.denied = e.message; }
    result.explicitGet = c.get("sample") === provider;
  }});
  assert.equal(owner.state, 2);
  const consumer = await ctx.plugin({ name:"consumer", inject:["sample"], async apply(c) {
    const ref = c.sample;
    result.sameObject = ref === provider;
    const batch = Array.from({ length:1000 }, () => ref.hold());
    result.peak = peak;
    stop.resolve();
    await Promise.all(batch);
  }});
  assert.equal(consumer.state, 2);
  assert.match(result.denied, /without inject/);
  assert.equal(result.peak, 1000);
  assert.equal(current, 0);
  console.log(JSON.stringify(result));
} finally { stop.resolve(); await ctx.fiber.dispose(); }
