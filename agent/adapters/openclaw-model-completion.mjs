// The capability is borrowed from this context operation and its Rust assembly.
export function boundOpenClawCompletion(host, operationSignal, { id, agentId: scopedAgent, sessionKey }) {
  return Object.freeze({
    async complete(params) {
      if (!params || typeof params !== "object") throw new Error("invalid model completion request");
      const { agentId, signal, messages, purpose, systemPrompt, maxTokens, temperature, model,
        reasoning, responseFormat, ...unsupported } = params;
      if (agentId !== undefined && agentId !== scopedAgent) throw new Error("cross-agent model completion is denied");
      const extras = Object.keys(unsupported);
      if (extras.length) throw new Error("unsupported model completion options: " + extras.join(", "));
      if (purpose !== undefined && typeof purpose !== "string") throw new Error("invalid model completion purpose");
      const cancelled = signal ? AbortSignal.any([operationSignal, signal]) : operationSignal;
      cancelled.throwIfAborted();
      const reply = await host("model.complete", {
        messages, model, system_prompt: systemPrompt, max_tokens: maxTokens, temperature, reasoning,
        response_format: responseFormat,
      }, cancelled);
      cancelled.throwIfAborted();
      const fields = {
        inputTokens: reply.usage.input_tokens,
        outputTokens: reply.usage.output_tokens,
        cacheReadTokens: reply.usage.cache_read_tokens,
        totalTokens: reply.usage.total_tokens,
      };
      const usage = Object.fromEntries(Object.entries(fields).filter(([, value]) => value != null));
      return { text: reply.text, provider: reply.provider, model: reply.model,
        ...(reply.response_model != null && { responseModel: reply.response_model }),
        stopReason: reply.reason, agentId: scopedAgent, usage,
        execution: { mode: "direct-provider", owner: { kind: "provider", id: reply.provider } },
        audit: { caller: { kind: "context-engine", id }, purpose, sessionKey } };
    },
  });
}
