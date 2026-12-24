// Exercise the pinned DSH runtime's actual service resolution and session ownership.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const require = createRequire(resolve(process.argv[2], "package.json"));
const { Context } = require("@deepseek-ai/cordis");
const { SessionStore } = await import(pathToFileURL(require.resolve("@deepseek-ai/dsh-session")));
class AlternateStore extends SessionStore {}

const root = new Context();
const isolated = root.isolate("sessions");
const fibers = [];
try {
  const original = await root.plugin(SessionStore);
  fibers.push(original);
  assert.equal(original.state, 2);
  await assert.rejects(async () => root.plugin(AlternateStore), /service "sessions" has been registered/);

  const other = await isolated.plugin(AlternateStore);
  fibers.push(other);
  assert.equal(other.state, 2);
  const write = (ctx, text) => {
    const session = ctx.sessions.create("same-visible-id");
    session.append("user/message", { role: "user", content: [{ type: "text", text }],
      source: { kind: "user" } }, { surfaceOp: "append" });
    return session;
  };
  fibers.push(await root.plugin({ inject: ["sessions"], apply: ctx => { write(ctx, "original history"); } }));
  fibers.push(await isolated.plugin({ inject: ["sessions"], apply: ctx => { write(ctx, "isolated history"); } }));
  const read = ctx => ctx.sessions.get("same-visible-id").deriveMessages().map(row => row.content[0].text);
  assert.deepEqual(read(root), ["original history"]);
  assert.deepEqual(read(isolated), ["isolated history"]);
  console.log("PASS DSH rejects a duplicate sessions provider in one scope; separate scopes own independent histories");
} finally {
  for (const fiber of fibers.reverse()) await fiber.dispose();
}
