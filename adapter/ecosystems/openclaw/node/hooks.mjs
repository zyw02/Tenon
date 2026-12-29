import { randomUUID } from 'node:crypto';

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function toolEventParams(exec) {
  const params = { ...exec.arguments };
  if (['read', 'write', 'edit'].includes(exec.name)
    && typeof params.file_path === 'string' && params.path === undefined) {
    params.path = params.file_path;
  }
  return params;
}

function textContent(message) {
  return (message.content ?? [])
    .filter(block => block?.type === 'text')
    .map(block => block.text)
    .join('\n');
}

/**
 * Install only explicitly mapped OpenClaw hooks onto real DSH lifecycle seams.
 * The plugin callbacks already contain authorized references owned by A.
 */
export function createOpenClawHookBridge(ctx) {
  let configured = false;
  let disposers = [];
  let messageReceived = 0;
  let beforeToolCall = 0;
  let afterToolCall = 0;
  let promptBuild = 0;
  let lastMessageId = null;
  let lastInjectedCharacters = 0;
  let subagentSpawned = 0;
  let subagentEnded = 0;
  let sessionEnd = 0;
  let agentEnd = 0;
  let listenerFailures = 0;
  const pending = new Set();
  const waterfalls = new Set();

  function configure(description) {
    if (configured) throw invalidRequest('OpenClaw hooks are already configured');
    const hooks = description?.hooks;
    if (!Array.isArray(hooks)) {
      throw invalidRequest('OpenClaw configure requires a hooks array');
    }
    const supported = [
      'message_received', 'before_prompt_build', 'before_agent_start',
      'before_tool_call', 'after_tool_call', 'subagent_spawned', 'subagent_ended', 'session_end',
      'agent_end',
    ];
    const unsupported = hooks.find(hook => !supported.includes(hook?.event));
    if (unsupported) {
      throw invalidRequest(`unsupported OpenClaw hook ${unsupported.event}: no versioned DSH mapping is installed`);
    }
    if (hooks.some(hook => typeof hook.handler !== 'function' || hook.options !== null)) {
      throw invalidRequest('OpenClaw hook handlers must be functions; hook options are not currently supported');
    }
    if (hooks.length === 0) {
      configured = true;
      return;
    }

    const messageHooks = hooks.filter(hook => hook.event === 'message_received');
    const beforeHooks = hooks.filter(hook => hook.event === 'before_tool_call');
    const afterHooks = hooks.filter(hook => hook.event === 'after_tool_call');
    const promptHooks = hooks.filter(hook => ['before_prompt_build', 'before_agent_start']
      .includes(hook.event));
    const spawnedHooks = hooks.filter(hook => hook.event === 'subagent_spawned');
    const endedHooks = hooks.filter(hook => hook.event === 'subagent_ended');
    const sessionEndHooks = hooks.filter(hook => hook.event === 'session_end');
    const agentEndHooks = hooks.filter(hook => hook.event === 'agent_end');
    try {
      if (messageHooks.length > 0) {
      // agent/pre-step is an awaited waterfall. Unlike a post-commit notification,
      // it lets the original async hook finish before DSH enters the model step.
      disposers.push(ctx.on('agent/pre-step', (payload, next) => trackWaterfall(async () => {
        const messages = payload.messages.filter(message => message?.source?.kind === 'user');
        for (const message of messages) {
          for (const hook of messageHooks) {
            const sessionId = payload.agent.session.id;
            await hook.handler({
              content: textContent(message),
              from: 'user',
              messageId: message.id,
              sessionKey: sessionId,
            }, {
              sessionId,
              sessionKey: sessionId,
              agentId: String(payload.agent.id),
            });
          }
          messageReceived += 1;
          lastMessageId = message.id;
        }
        return next();
      })));
    }
    if (spawnedHooks.length > 0) {
      disposers.push(ctx.on('subagent/start', info => {
        observe(async () => {
          for (const hook of spawnedHooks) {
            await hook.handler({
              childSessionKey: info.id,
              agentId: info.id,
              runId: String(info.runId),
              resolvedProvider: info.provider,
            }, {
              runId: String(info.runId),
              childSessionKey: info.id,
              requesterSessionKey: info.parentSessionId,
            });
            subagentSpawned += 1;
          }
        });
      }));
    }
    if (endedHooks.length > 0) {
      disposers.push(ctx.on('subagent/end', info => {
        observe(async () => {
          for (const hook of endedHooks) {
            await hook.handler({
              targetSessionKey: info.id,
              targetKind: info.local ? 'subagent' : 'acp',
              reason: String(info.stopReason),
              runId: String(info.runId),
            }, {
              runId: String(info.runId),
              childSessionKey: info.id,
              requesterSessionKey: info.parentSessionId,
            });
            subagentEnded += 1;
          }
        });
      }));
    }
    if (sessionEndHooks.length > 0) {
      disposers.push(ctx.on('session/disposed', session => {
        observe(async () => {
          const events = await session.readEvents();
          for (const hook of sessionEndHooks) {
            await hook.handler({
              sessionId: session.id,
              sessionKey: session.id,
              messageCount: events.length,
              reason: 'unknown',
            }, { sessionId: session.id, sessionKey: session.id });
            sessionEnd += 1;
          }
        });
      }));
    }
    if (agentEndHooks.length > 0) {
      disposers.push(ctx.on('session/event', (session, event) => {
        if (event.type !== 'turn/end') return;
        observe(async () => {
          const events = await session.readEvents();
          for (const hook of agentEndHooks) {
            await hook.handler({
              messages: events,
              success: event.data?.reason?.kind === 'completed',
              error: event.data?.reason?.error?.message,
            }, {
              sessionId: session.id,
              sessionKey: session.id,
              agentId: String(session.id),
            });
            agentEnd += 1;
          }
        });
      }));
    }
    if (promptHooks.length > 0) {
      disposers.push(ctx.on('agent/pre-step', (payload, next) => trackWaterfall(async () => {
        const messages = payload.messages.filter(message => message?.source?.kind === 'user');
        if (messages.length === 0) return next();
        const prompt = messages.map(textContent).join('\n');
        const prepend = [];
        const append = [];
        for (const hook of promptHooks) {
          const sessionId = payload.agent.session.id;
          const event = {
            prompt,
            currentUserMessage: prompt,
            currentUserMessageId: messages[0]?.id,
            messages,
            sessionId,
            sessionKey: sessionId,
          };
          const context = {
            sessionId,
            sessionKey: sessionId,
            agentId: String(payload.agent.id),
            abortSignal: payload.signal,
          };
          promptBuild += 1;
          const outcome = await hook.handler(event, context);
          for (const key of ['systemPrompt', 'toolsAllow', 'modelOverride', 'providerOverride', 'fallbacksOverride']) {
            if (outcome?.[key] !== undefined) {
              throw invalidRequest(`OpenClaw prompt result ${key} has no adapted DSH pre-step contract`);
            }
          }
          if (outcome?.prependContext !== undefined) {
            if (typeof outcome.prependContext !== 'string') {
              throw invalidRequest('OpenClaw prependContext must be a string');
            }
            prepend.push(outcome.prependContext);
          }
          if (outcome?.appendContext !== undefined) {
            if (typeof outcome.appendContext !== 'string') {
              throw invalidRequest('OpenClaw appendContext must be a string');
            }
            append.push(outcome.appendContext);
          }
        }
        const decision = await next();
        if (decision.kind !== 'enter' || prepend.length + append.length === 0) return decision;
        const contextMessage = (text, placement) => ({
          id: randomUUID(),
          role: 'user',
          content: [{ type: 'text', text }],
          source: { kind: 'openclaw-plugin', placement },
        });
        lastInjectedCharacters = [...prepend, ...append].reduce((sum, text) => sum + text.length, 0);
        return {
          ...decision,
          messages: [
            ...prepend.map(text => contextMessage(text, 'prepend')),
            ...decision.messages,
            ...append.map(text => contextMessage(text, 'append')),
          ],
        };
      })));
    }
    if (beforeHooks.length > 0) {
      disposers.push(ctx.on('tools/pre-execute', (exec, next) => trackWaterfall(async () => {
        const toolName = exec.name === 'bash' ? 'exec' : exec.name;
        const event = {
          toolName,
          params: toolEventParams(exec),
          toolCallId: exec.callId,
        };
        const context = {
          agentId: exec.agent?.id === undefined ? undefined : String(exec.agent.id),
          sessionId: exec.agent?.session?.id,
          sessionKey: exec.agent?.session?.id,
          toolName,
          toolCallId: exec.callId,
          abortSignal: exec.signal,
        };
        for (const hook of beforeHooks) {
          beforeToolCall += 1;
          const outcome = await hook.handler(event, context);
          if (outcome?.params !== undefined) {
            throw invalidRequest('OpenClaw before_tool_call parameter rewriting is unsupported: DSH tools/pre-execute intentionally forbids argument rewrites');
          }
          if (outcome?.block === true) {
            return {
              kind: 'deny',
              reason: outcome.blockReason ?? outcome.reason ?? `OpenClaw hook blocked ${toolName}`,
            };
          }
          if (outcome?.requireApproval !== undefined) {
            if (outcome.requireApproval.onResolution !== undefined) {
              throw invalidRequest('OpenClaw requireApproval.onResolution has no DSH pre-execute continuation');
            }
            return {
              kind: 'ask',
              reason: outcome.requireApproval.description ?? outcome.requireApproval.title,
            };
          }
        }
        return next();
      })));
    }
    if (afterHooks.length > 0) {
      disposers.push(ctx.on('tools/execute', (exec, next) => trackWaterfall(async () => {
        const started = Date.now();
        const toolName = exec.name === 'bash' ? 'exec' : exec.name;
        let result;
        let failure;
        try {
          result = await next();
        } catch (error) {
          failure = error;
        }
        const event = {
          toolName,
          params: toolEventParams(exec),
          toolCallId: exec.callId,
          result,
          error: failure === undefined ? undefined : String(failure?.message ?? failure),
          durationMs: Date.now() - started,
        };
        const context = {
          agentId: exec.agent?.id === undefined ? undefined : String(exec.agent.id),
          sessionId: exec.agent?.session?.id,
          sessionKey: exec.agent?.session?.id,
          toolName,
          toolCallId: exec.callId,
          abortSignal: exec.signal,
        };
        for (const hook of afterHooks) {
          afterToolCall += 1;
          await hook.handler(event, context);
        }
        if (failure !== undefined) throw failure;
        return result;
      })));
      }
      configured = true;
    } catch (error) {
      // Rollback retains disposers whose removal failed (mirroring close()):
      // their listeners are still installed, so close() must retry them and
      // reconfiguration must stay blocked until rollback converges.
      const failures = [];
      const remaining = [];
      for (const dispose of disposers.slice().reverse()) {
        try {
          dispose();
        } catch (disposeError) {
          failures.push(disposeError);
          remaining.push(dispose);
        }
      }
      disposers = remaining.reverse();
      if (failures.length > 0) {
        throw new AggregateError([error, ...failures], 'OpenClaw hook configuration rollback failed');
      }
      configured = false;
      disposers = [];
      throw error;
    }
  }

  function describe() {
    return {
      configured,
      messageReceived,
      beforeToolCall,
      afterToolCall,
      promptBuild,
      subagentSpawned,
      subagentEnded,
      sessionEnd,
      agentEnd,
      listenerFailures,
      pendingObservers: pending.size,
      lastMessageId,
      lastInjectedCharacters,
      hookDisposers: disposers.length,
    };
  }

  function trackWaterfall(run) {
    const task = Promise.resolve().then(run);
    waterfalls.add(task);
    // Bookkeeping must handle both settlements: a rejected waterfall keeps its
    // original rejection for the caller (DSH maps it to a tool failure), but
    // the cleanup callback itself must not become an unhandled rejection.
    void task.then(
      () => waterfalls.delete(task),
      () => waterfalls.delete(task),
    );
    return task;
  }

  function observe(callback) {
    const task = (async () => {
      try {
        await callback();
      } catch (error) {
        listenerFailures += 1;
        ctx.logger.warn(`OpenClaw observer hook failed: ${error?.message ?? error}`);
      }
    })();
    pending.add(task);
    void task.then(() => pending.delete(task));
  }

  async function close() {
    const failures = [];
    const remaining = [];
    for (const dispose of disposers.reverse()) {
      try {
        dispose();
      } catch (error) {
        failures.push(error);
        remaining.push(dispose);
      }
    }
    disposers = remaining.reverse();
    await Promise.all([...pending]);
    if (failures.length > 0) {
      throw new AggregateError(failures, 'OpenClaw hook cleanup failed');
    }
    configured = false;
  }

  return { configure, describe, close };
}
