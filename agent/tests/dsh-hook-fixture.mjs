// A plug-in using the native DSH Cordis events. The adapter must call it through Cordis.
export function apply(ctx) {
  ctx.on("tools/pre-execute", async (exec, next) => {
    if (exec.args.text === "blocked") return { kind: "deny", reason: "DSH veto" };
    return next();
  });
  ctx.on("tools/execute", async (_exec, next) => {
    const result = await next();
    if (result.isError) return result;
    return { ...result, value: "DSH:" + result.value };
  });
  ctx.on("tools/post-execute", async (_exec, result, next) => {
    if (result.isError) return next();
    return { kind: "accept", value: result.value + ":post" };
  });
}
