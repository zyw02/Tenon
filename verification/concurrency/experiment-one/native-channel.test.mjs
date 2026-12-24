import test from "node:test";
import assert from "node:assert/strict";
import { PassThrough } from "node:stream";
import { nativeChannel, nativeToolGate } from "../../../agent/adapters/dsh-admission.mjs";

const nextTask = () => new Promise(resolve => setImmediate(resolve));
function link(max = 4) {
  const input = new PassThrough();
  const output = new PassThrough();
  const messages = [];
  output.on("data", line => messages.push(JSON.parse(line)));
  const channel = nativeChannel(input, output, max);
  return {
    channel, messages, input,
    grant(id, status = "granted") {
      input.write(JSON.stringify({ v: 1, id, status }) + "\n");
    },
  };
}

test("awaiting a decision never calls a tool and queue_full is reported", async () => {
  const { channel, messages, grant } = link(1);
  let entered = 0;
  const invoke = () => ++entered;
  const a = channel.run("files", 11, invoke);
  await assert.rejects(channel.run("files", 1, invoke), { code:"queue_full" });
  assert.deepEqual(messages, [{v:1, op:"take", provider:"files", id:1, bytes:11}]);
  grant(1, "queue_full");
  await assert.rejects(a, { code:"queue_full" });
  assert.equal(entered,0);
  assert.equal(messages.length,1);
  channel.close();
});

test("concurrent grants can arrive out of order, a throwing handler still releases once", async () => {
  const { channel, messages, grant } = link();
  const order = [];
  const a = channel.run("a", 1, () => { order.push("a"); throw new Error("handler failure"); });
  const b = channel.run("b", 1, () => order.push("b"));
  grant(2);
  await b;
  assert.deepEqual(order, ["b"]);
  grant(1);
  await assert.rejects(a, /handler failure/);
  assert.deepEqual(order, ["b","a"]);
  assert.deepEqual(messages.slice(2), [{v:1, op:"release",id:2},{v:1, op:"release",id:1}]);
  channel.close();
});

test("when cancellation races with a grant, skip the handler and return that grant", async () => {
  const { channel, messages, grant } = link();
  const ctl = new AbortController();
  let entered = false;
  const reply = channel.run("files",1,() => { entered=true; },ctl.signal);
  ctl.abort();
  grant(1);
  await assert.rejects(reply,{ name:"AbortError" });
  assert.equal(entered,false);
  assert.deepEqual(messages.map(m=>m.op),["take","cancel","release"]);
  channel.close();
});

test("cancelling a still-running body never grants extra capacity", async () => {
  const { channel, messages, grant } = link();
  const ctl = new AbortController();
  const done = Promise.withResolvers();
  const started = Promise.withResolvers();
  const reply = channel.run("files",1,() => { started.resolve(); return done.promise; },ctl.signal);
  grant(1);
  await started.promise;
  ctl.abort();
  await nextTask();
  assert.equal(messages.length,1);
  done.resolve("stopped");
  assert.equal(await reply,"stopped");
  assert.deepEqual(messages[1],{v:1,op:"release",id:1});
  channel.close();
});

test("a closed controller never turns an unanswered request into permission", async () => {
  const { channel, input } = link();
  let runs = 0;
  const reply = channel.run("files",1,()=>++runs);
  input.end();
  await assert.rejects(reply,/closed/);
  await assert.rejects(channel.run("files",1,()=>++runs),/unavailable/);
  assert.equal(runs,0);
});

test("a trusted binding selects the budget and only argument size crosses the link", async () => {
  const { channel, messages, grant } = link();
  let around;
  nativeToolGate(channel,[["read","files"]]).apply({
    on(event, hook) { assert.equal(event,"tools/execute"); around=hook; },
  });
  const call = { name:"read", definition:{name:"read"}, arguments:{provider:"other",text:"测试"} };
  let entered=0;
  assert.throws(()=>around({...call,name:"unmapped"},()=>++entered),/unsupported/);
  assert.throws(()=>around({...call,definition:{name:"write"}},()=>++entered),/unsupported/);
  const work=around(call,()=>++entered);
  assert.equal(entered,0);
  assert.deepEqual(messages,[{v:1,id:1,op:"take",provider:"files",bytes:Buffer.byteLength(JSON.stringify(call.arguments))}]);
  grant(1);
  await work;
  assert.equal(entered,1);
  channel.close();
});
