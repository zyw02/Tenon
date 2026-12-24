// A four-permit FIFO for the JS comparison only. No DSH or Cordis sources
// are changed. The same helper can wrap run() or a tools/execute hook.
function limiter(max) {
  let used = 0;
  const waiting = [];
  return async function withSlot(work) {
    if (used < max) ++used;
    else await new Promise(resolve => waiting.push(resolve));
    try {
      return await work();
    } finally {
      if (waiting.length) waiting.shift()();
      else --used;
    }
  };
}

// All arms have the same per-tool observation hook and eight logical origins.
// Every input is present at the start. A source has no access to another's gate.
export async function origins(ctx, load, n, mode, now) {
  const count = mode.includes("Late") ? 2 : 8;
  const global = limiter(4);
  const local = Array.from({ length: count }, () => limiter(4));
  const marks = new Float64Array(3 * n);
  const probe = await ctx.plugin({
    name: "experiment-read-observer",
    inject: ["tools"],
    apply(owner) {
      owner.on("tools/execute", async (exec, next) => {
        const id = exec.arguments.offset - 1;
        if (exec.name !== "read" || !Number.isInteger(id) || id < 0 || id >= n ||
            exec.callId !== "r-" + id || marks[3 * id]) throw new Error("unexpected tool invocation");
        marks[3 * id] = now();
        const invoke = async () => {
          marks[3 * id + 1] = now();
          try {
            return await next();
          } finally {
            marks[3 * id + 2] = now();
          }
        };
        return mode === "hook4" ? global(invoke) : invoke();
      });
    },
  });
  const module = load("agent-loop");
  const loop = await ctx.plugin(module.default ?? module.AgentLoop,
    mode === "step4" ? { maxParallelToolCalls: 4 } : {});
  const stepLimit = ctx.agentLoop.config.maxParallelToolCalls.get();
  if (probe.state !== 2 || loop.state !== 2 || stepLimit !== (mode === "step4" ? 4 : 10))
    throw new Error("invalid DSH installation or unexpected batch policy");

  return {
    create: (...args) => ctx.agentLoop.create(...args),
    submit(id, run) {
      const invoke = () => run(id);
      if (mode === "perSource4") return local[id % count](invoke);
      if (mode === "shared4") return global(invoke);
      return invoke();
    },
    record: () => ({ mode, count, stepLimit, marks: [...marks] }),
  };
}
