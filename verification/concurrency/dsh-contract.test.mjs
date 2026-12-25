// Exercise the upstream interfaces used by the SDK contract. No changes to
// the upstream modules, host globals or user installation are required.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { test } from "node:test";

const root = process.env.AIOS_DSH_ROOT;
assert.ok(root, "set AIOS_DSH_ROOT to a DSH installation with Cordis and the timer plugin");
const require = createRequire(resolve(root, "package.json"));
const { Context } = require("@deepseek-ai/cordis");

test("serial and bail keep zero and empty strings as decisions", async () => {
  for (const decision of [0, ""]) {
    for (const method of ["bail", "serial"]) {
      const ctx = new Context();
      const observed = [];
      const dispose = [false, null, undefined, decision, "unreachable"].map(value =>
        ctx.on("check", () => { observed.push(value); return value; }));
      try {
        const returned = ctx[method]("check");
        if (method === "bail") assert.equal(returned, decision);
        else assert.equal(await returned, decision);
        assert.deepEqual(observed, [false, null, undefined, decision]);
      } finally {
        dispose.forEach(off => off());
      }
    }
  }
});

test("waterfall keeps the synchronous return value and enforces one next", () => {
  const ctx = new Context();
  let calls = 0;
  const off = ctx.on("wrap", next => {
    const result = next();
    assert.throws(() => next(), /multiple times/);
    return result + 1;
  });
  try {
    assert.equal(ctx.waterfall("wrap", () => ++calls), 2);
    assert.equal(calls, 1);
  } finally {
    off();
  }
});

test("parallel waits for both branches and reports errors in registration order", async () => {
  const ctx = new Context();
  const later = Promise.withResolvers();
  const other = Promise.withResolvers();
  const off1 = ctx.on("parallel-check", async () => {
    await later.promise;
    throw new Error("first");
  });
  const off2 = ctx.on("parallel-check", async () => {
    other.resolve();
    throw new Error("second");
  });
  try {
    const result = ctx.parallel("parallel-check");
    await other.promise;
    later.resolve();
    await assert.rejects(result, error => {
      assert.ok(error instanceof AggregateError);
      assert.deepEqual(error.errors.map(e => e.message), ["first", "second"]);
      return true;
    });
  } finally {
    off2();
    off1();
  }
});

test("timer overloads keep callback-first ordering, await and disposal", {timeout:3000}, async () => {
  const ctx = new Context();
  const timer = await ctx.plugin(require("@deepseek-ai/cordis-plugin-timer").default);
  try {
    const fired = Promise.withResolvers();
    const live = () => ctx.fiber.getEffects().map(effect => effect.label)
      .filter(label => /^ctx\.(timeout|interval|debounce|throttle)\(\)$/.test(label));
    const cancel = ctx.timeout(() => fired.resolve(live()), 1);
    assert.equal(typeof cancel, "function");
    const off = ctx.interval(() => {}, 1000);
    const debounced = ctx.debounce(() => {}, 10);
    const throttled = ctx.throttle(() => {}, 10);
    assert.deepEqual(live(), ["ctx.timeout()", "ctx.interval()", "ctx.debounce()", "ctx.throttle()"]);
    assert.deepEqual(await fired.promise, ["ctx.interval()", "ctx.debounce()", "ctx.throttle()"]);
    debounced.dispose();
    throttled.dispose();
    assert.deepEqual(live(), ["ctx.interval()"]);
    assert.equal(typeof off, "function");
    off();
    assert.deepEqual(live(), []);
    await ctx.timeout(1);
    const every = ctx.interval(1);
    assert.equal((await every.next()).done, false);
    await every.return();
    assert.deepEqual(live(), []);
  } finally {
    await timer.dispose();
  }
});
