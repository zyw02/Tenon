# frontend-refresh-trigger 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=frontend-refresh-trigger
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景**不是浏览器手测步骤**：`manual_web_plugin` 使用 `common::external_real_web_provider` + combined Web test driver（`tests/fixtures/web-direct-tool-driver.mjs`）直接驱动官方 Web profile 的真实 Web Agent 一次，仍然**没有 `mock-llm`**。官方 Web profile 没有 SDK stdio，而这里需要测试注入固定 `sessionId`/`pluginConfig` 等编程输入，浏览器 UI 无法提供这些输入；因此测试走原生 Agent 引导流程并打印可观察结果，不打印 tokenized URL。

测试设置 `sessionId=fault-execute-auto`、固定 `correlation_id=fault-20261228-040506-cafe`、临时 `HOME`/`COSIGHTPRO_HOME` 和受限 `PATH=/usr/bin:/bin`；不会调用真实 `cosight`/`cosightpro`。实际 prompt（由测试作为真实模型的一次原生回合输入，含换行）：

> Original task header correlation_id=fault-20261228-040506-cafe
> 请只回复 AIOS_OPENCLAW_MANUAL_REFRESH_DONE，不要调用任何工具。

观察点：
- 终端打印事件与 Session 文本中的固定 CID，并等待原插件 detached 刷新脚本在临时 HOME 下写入 `logs/frontend-refresh-trigger/trigger-*` 日志。
- 测试会打印日志文件路径和内容；日志应同时包含 `fault-20261228-040506-cafe` 与 `找不到 cosight CLI`，证明原脚本真实执行且因受限 PATH 未调用真实 cosight。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 结论

**降级适配成功：原插件的 agent_end 回调和自带 detached shell 脚本均真实执行；实际 cosight 前端刷新未执行，因为测试环境刻意不提供该 CLI。**

## 已验证

- 加载外部原版 `frontend-refresh-trigger/index.js`。
- `api.runtime` 不可用时为 `undefined`，原插件对 `getSessionEntry` 的可选探测按自身 fail-open 逻辑继续；没有伪造 Session Store。
- `agent_end` 接到 DSH `session/event` 的真实 `turn/end`。
- 原插件从 Session 事件文本中提取 `fault-...` CID，经过真实 timer 去抖后，启动原版 `trigger-frontend-refresh.sh`。
- 脚本的 HOME、COSIGHTPRO_HOME 和日志全部位于临时目录，PATH 只含系统基本命令。
- 原脚本确实写下“找不到 cosight CLI”日志，证明不是只触发了 A 侧计数而没有运行脚本。
- B 重启后 Hook 恢复，同一个持久 Session 经原生 resume 再次触发原逻辑。
- 卸载时移除监听器并等待在途观察回调，最后清理进程和 socket。

## 降级与限制

- OpenClaw `agent_end` 表示一次完整 Agent run；当前接缝是 DSH 的单个 `turn/end`。测试每次 followup 只有一个 turn，多 turn run 的聚合语义尚未覆盖。
- DSH 事件是 post-commit emit，不提供 OpenClaw Hook 的 30 秒阻塞执行边界。适配器跟踪异步回调并在卸载时等待，但不能反向阻塞已经完成的 turn。
- `messages` 使用真实 Session 事件序列，不是 OpenClaw 的模型消息快照；原插件的 JSON 文本 CID 提取可工作，其他依赖精确消息结构的消费者不能据此推断兼容。
- 没有真实 `runId` 时保持缺省；`success` 只在 DSH reason 为 `completed` 时为真。
- 插件没有显式 dispose API，已创建的 detached timer/脚本不属于 SDK 可撤销句柄；测试等脚本结束后再卸载。
- 未调用真实 cosight/cosightpro，不宣称 fault-frontend 已刷新；真实 DeepSeek 单回合用例已通过（见下），浏览器手测仍未运行。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test frontend-refresh-trigger \
  web_agent_end_runs_original_detached_refresh_script \
  -- --ignored --nocapture
```

真实模型用例（已通过，1 passed）：`deepseek-flash`（reasoning off、maxTokens 512）以 `sessionId=fault-execute-auto` 完成一个回合，Session 事件包含固定 CID `fault-20261228-040506-cafe` 且回复 `AIOS_OPENCLAW_FRONTEND_REFRESH_DONE`；原 `agent_end` Hook 计数到 1，detached 脚本在临时目录与受限 `PATH` 下写下包含该 CID 的“找不到 cosight CLI”日志，B 的 `agentEnd` 为 1。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test frontend-refresh-trigger \
  real_deepseek_agent_end_runs_original_detached_refresh_script \
  -- --ignored --exact --nocapture
```
