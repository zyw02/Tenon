import { createConnection } from "node:net";

async function gatewayLifecycle(event) {
  const socket = createConnection(process.env.AIOS_GATEWAY_SOCKET);
  socket.setTimeout(2_000, () => socket.destroy(new Error("Gateway lifecycle relay timed out")));
  socket.setEncoding("utf8");
  socket.write(JSON.stringify(event) + "\n");
  let body = "";
  for await (const part of socket) body += part;
  const reply = JSON.parse(body);
  if (reply.error) throw new Error(reply.error);
}

export function registerGatewayLifecycle(api) {
  if (process.env.AIOS_GATEWAY_RELAY_LIFECYCLE !== "1") return;
  api.on("gateway_start", async ({ port }, ctx) => {
    await gatewayLifecycle({ gateway_lifecycle: "start", port });
    const drain = () => void gatewayLifecycle({ gateway_lifecycle: "drain" }).catch(console.error);
    if (ctx.abortSignal?.aborted) drain();
    else ctx.abortSignal?.addEventListener("abort", drain, { once: true });
  });
  api.on("gateway_stop", ({ reason }) => gatewayLifecycle({ gateway_lifecycle: "stop", reason }));
}
