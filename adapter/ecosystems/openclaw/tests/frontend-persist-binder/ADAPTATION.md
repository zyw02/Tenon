# frontend-persist-binder 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=frontend-persist-binder
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景**不是浏览器手测步骤**：`manual_web_plugin` 使用 `common::external_real_web_provider` + combined Web test driver（`tests/fixtures/web-direct-tool-driver.mjs`）直接驱动官方 Web profile 的真实 Web Agent 一次，仍然**没有 `mock-llm`**。官方 Web profile 没有 SDK stdio，而这里需要测试注入固定 `sessionId`/`pluginConfig` 等编程输入，浏览器 UI 无法提供这些输入；因此测试走原生 Agent 引导流程并打印可观察结果，不打印 tokenized URL。

测试设置 `sessionId=fault-diagnosis`、临时 `CRED_ROOT`/`FAULT_DATA_ROOT`，并写入 dummy 凭证 `{"username":"dummy-user","credential":"dummy-not-secret"}`。实际 prompt（由测试作为真实模型的一次原生回合输入）：

> 请只回复 AIOS_OPENCLAW_MANUAL_BINDER_DONE，不要调用任何工具。

观察点：
- 测试打印事件、原插件注入的 `correlation_id`、真实 `CRED_ROOT/bindings/<sha256(sessionId)>.json`（含 `sessionKey=fault-diagnosis` 与同一 `correlation_id`），以及 `FAULT_DATA_ROOT/<cid>/userInfo.json` 的路径和内容（应与 dummy 凭证一致）。
- 测试会检查并打印上述 binding 与 `userInfo.json`/cid 对应关系。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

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
- 浏览器手测仍未运行；真实 DeepSeek 单回合用例已通过（见下），离线用例的模型为 scripted mock，被测文件和 Hook 均为原插件真实逻辑。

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

真实模型用例（已通过，1 passed）：`deepseek-flash`（reasoning off、maxTokens 512）以 `sessionId=fault-diagnosis` 完成一个文本回合；原插件真实创建 `bindings/<hash>.json`、把 dummy 凭证复制为 `fault-data/<cid>/userInfo.json`，并通过 `openclaw-plugin` 上下文事件注入相同 CID；A Hook 计数为 1，B 的 `promptBuild` 为 1 且 `lastInjectedCharacters > 0`。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test frontend-persist-binder \
  real_deepseek_before_agent_start_binds_real_files_and_injects_cid \
  -- --ignored --exact --nocapture
```

为此，测试专用 Web Agent driver 新增了显式 `resume: true` 输入，调用原生 `ctx.agents.resume`；默认创建行为不变，已存在的 live Session 不允许被伪装成再次 resume。
