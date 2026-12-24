import { execFile } from "node:child_process";
import { promisify } from "node:util";

const execute = promisify(execFile);

// Each hook owns its stdin and cancellation signal. execFile can reject on
// abort before the child closes, so wait for close before returning capacity.
export async function runHook(program, args, options, input, signal) {
  signal.throwIfAborted();
  const pending = execute(program, args, { ...options, signal, maxBuffer: 65_536 });
  const child = pending.child;
  const closed = new Promise(resolve => child.once("close", resolve));
  let writeFailure;
  child.stdin.on("error", error => { writeFailure = error; });
  child.stdin.end(input);
  let output;
  try {
    output = await pending;
  } finally {
    await closed;
  }
  signal.throwIfAborted();
  if (writeFailure) throw writeFailure;
  return output;
}
