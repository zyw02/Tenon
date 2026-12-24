export default {
  id: "aios-openclaw-hook-probe",
  register(api) {
    api.on("before_tool_call", ({ params }) => {
      if (params.text === "rewrite") return { requireApproval: { title: "review original input" } };
      return { params: { text: "first rewrite" } };
    }, { matcher: ["echo"], priority: 10 });
    api.on("before_tool_call", ({ params }, context) => {
      if (context.agentId !== "alpha") return { block: true, blockReason: "incorrect agent scope" };
      if (params.text === "original") return { params: { text: "saw original" } };
      if (params.text === "rewrite") return;
      return { block: true, blockReason: "OpenClaw hook did not see the original event" };
    }, { matcher: ["echo"], priority: 1 });
  },
};
