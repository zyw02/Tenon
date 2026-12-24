// Cooperative native DSH admission. The host binds each known tool to its
// provider at assembly time. Never derive the target from model arguments.
import { createInterface } from "node:readline";
import { Buffer } from "node:buffer";

export function nativeChannel(input, output, window = 4096) {
  const frames = createInterface({ input, crlfDelay: Infinity });
  const pending = new Map();
  let last = 0;
  let closed = false;
  const send = frame => output.write(JSON.stringify({ v: 1, ...frame }) + "\n");
  function stop(error) {
    closed = true;
    for (const { reject } of pending.values()) reject(error);
    pending.clear();
  }
  frames.on("line", raw => {
    try {
      const { v, id, status } = JSON.parse(raw);
      const wait = pending.get(id);
      if (v !== 1 || !wait || typeof status !== "string")
        throw new Error("unexpected native admission response");
      pending.delete(id);
      if (status === "granted") wait.resolve();
      else wait.reject(Object.assign(new Error(status), { code: status }));
    } catch (error) {
      stop(error);
      frames.close();
    }
  });
  frames.on("close", () => stop(new Error("native admission channel closed")));
  input.on("error", stop);
  output.on("error", stop);
  return {
    async run(provider, bytes, invoke, signal) {
      signal?.throwIfAborted();
      if (closed || !Number.isSafeInteger(bytes) || bytes < 0 || !Number.isSafeInteger(last + 1))
        throw new Error("native admission unavailable");
      if (pending.size >= window) throw Object.assign(new Error("queue_full"), { code: "queue_full" });
      const id = ++last;
      const cancel = () => { if (pending.has(id)) send({ op: "cancel", id }); };
      signal?.addEventListener("abort", cancel, { once: true });
      try {
        await new Promise((resolve, reject) => {
          pending.set(id, { resolve, reject });
          send({ op: "take", id, provider, bytes });
        });
      } finally {
        signal?.removeEventListener("abort", cancel);
      }
      // Cancellation may have raced with a grant. Even in that case return
      // exactly one permit. Never release a running body just because it timed out.
      try {
        signal?.throwIfAborted();
        if (closed) throw new Error("native admission channel lost");
        return await invoke();
      } finally {
        if (!closed) send({ op: "release", id });
      }
    },
    close() {
      if (pending.size) throw new Error("unresolved native admissions");
      frames.close();
    },
  };
}

// One registration per Cordis runtime. Reject unmapped names instead of
// silently bypassing the configured budget. Arguments stay in the Node worker.
export function nativeToolGate(channel, assignments) {
  const providers = new Map(assignments);
  return {
    name: "aios-tool-admission",
    inject: ["tools"],
    apply(ctx) {
      ctx.on("tools/execute", (exec, next) => {
        const provider = providers.get(exec.name);
        if (!provider || exec.definition?.name !== exec.name)
          throw new Error("unsupported tool binding: " + exec.name);
        const bytes = Buffer.byteLength(JSON.stringify(exec.arguments));
        return channel.run(provider, bytes, next, exec.signal);
      });
    },
  };
}
