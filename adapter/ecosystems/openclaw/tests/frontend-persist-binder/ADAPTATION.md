# frontend-persist-binder 适配记录

## 结论

**降级适配成功：原插件的绑定文件、凭证快照和模型上下文注入均已真实运行；上下文持久化语义与 OpenClaw 不完全相同。**

测试直接读取 `AIOS_OPENCLAW_PLUGIN_ROOT/frontend-persist-binder/index.js`，不修改原插件。测试 Agent 的原生 `sessionId` 使用插件要求的 `fault-diagnosis`，没有绕过插件的主 Agent 判断。

## 已适配并验证

- `before_agent_start` 接到真实 DSH `agent/pre-step` 瀑布，等待原插件完成后再进入模型步骤。
- 原插件根据真实 Session ID 计算 SHA-256，并创建 `CRED_ROOT/bindings/<hash>.json`。
- 原插件生成 `fault-...` correlation ID，并把它放进 `prependContext`。
- 适配器把该文本作为来源明确为 `openclaw-plugin` 的上下文消息加入本轮；真实模型请求记录中能看到同一个 ID。
- 原插件把 `CRED_ROOT/sessions/<hash>.json` 原样复制到 `fault-data/<cid>/userInfo.json`。
- B 停止/重启后，通过 DSH 原生 `AgentRegistry.resume` 恢复同一个 Session；原插件复用相同 binding/cid，并复制更新后的 dummy 凭证文件。
- A 的 Hook 调用累计两次，B 的新进程恢复监听器；卸载后 B 监听器和 A 回调均撤销。
- 所有凭证内容都是 dummy 数据，不使用真实凭据。

## 降级和未覆盖

- OpenClaw 的 `prependContext` 是 prompt-build 贡献；当前 DSH 接缝使用 `PreStepDecision.messages`。该上下文会作为来源为 `openclaw-plugin` 的 user-role 消息进入 Session 记录，因此**持久化和历史语义是降级项**，不能宣称与 OpenClaw 的临时注入完全一致。
- 当前只支持 `prependContext` 和 `appendContext`；`systemPrompt`、工具白名单、模型/Provider 覆盖等返回字段会明确失败。
- 只处理真实用户消息进入的 pre-step，不伪造 OpenClaw Channel 特有字段。
- 未运行真实 DeepSeek API 或浏览器手测；模型为 scripted mock，被测文件和 Hook 均为原插件真实逻辑。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test frontend-persist-binder \
  web_before_agent_start_binds_real_files_and_injects_cid \
  -- --ignored --nocapture
```

为此，测试专用 Web Agent driver 新增了显式 `resume: true` 输入，调用原生 `ctx.agents.resume`；默认创建行为不变，已存在的 live Session 不允许被伪装成再次 resume。
