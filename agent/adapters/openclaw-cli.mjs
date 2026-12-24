// CLI backend receiving authenticated submissions from the local product gateway.
import { readFile, unlink } from "node:fs/promises";
import { join } from "node:path";
import { createConnection } from "node:net";

function arg(name) {
  const index = process.argv.indexOf(name);
  if (index === -1 || !process.argv[index + 1]) throw new Error("missing backend argument " + name);
  return process.argv[index + 1];
}

const thread = arg("--backend");
const system = await readFile(arg("--system"), "utf8");
const refs = [...system.matchAll(/^AIOS_DISPATCH ([a-f0-9-]{36})$/gm)];
if (refs.length !== 1) throw new Error("expected one trusted dispatch, found " + refs.length);
const record = join(process.env.AIOS_DISPATCH_DIRECTORY, refs[0][1]);
const identity = JSON.parse(await readFile(record, "utf8"));
await unlink(record);
let text = "";
process.stdin.setEncoding("utf8");
for await (const part of process.stdin) text += part;
const socket = createConnection(process.env.AIOS_GATEWAY_SOCKET);
socket.setTimeout(30_000, () => socket.destroy(new Error("entry timed out")));
socket.setEncoding("utf8");
socket.write(JSON.stringify({ ...identity, text }) + "\n");
let body = "";
for await (const part of socket) body += part;
const reply = JSON.parse(body);
if (reply.error) throw new Error(reply.error);
console.log(JSON.stringify({ session_id: thread, text: reply.answer }));
