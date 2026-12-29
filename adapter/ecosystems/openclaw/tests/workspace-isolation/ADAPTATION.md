# workspace-isolation 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=workspace-isolation
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景**不是浏览器手测步骤**：`manual_web_plugin` 使用 `common::external_real_web_provider` + combined Web test driver（`tests/fixtures/web-direct-tool-driver.mjs`）直接驱动官方 Web profile 的真实 Web Agent 一次，仍然**没有 `mock-llm`**。官方 Web profile 没有 SDK stdio，而这里需要测试注入固定 `sessionId`/`pluginConfig` 等编程输入，浏览器 UI 无法提供这些输入；因此测试走原生 Agent 引导流程并打印可观察结果，不打印 tokenized URL。

测试使用 `sessionId=workspace-main`、固定 `correlation_id=fault-20261228-010203-abcd`，写入临时 `CRED_ROOT` binding 与允许路径下的 marker 文件（内容 `AIOS_WORKSPACE_REAL_ALLOWED`），并通过插件配置 `allowedPaths=[<workspace>/allowed-{correlationId}]` 放行。实际 prompt 模板（测试会打印带真实绝对路径的 prompt）：

> 请使用 read 工具读取 <测试终端打印的 allowed-file 绝对路径> 一次，不要调用其他工具，也不要凭记忆回答。收到工具结果后只回复 AIOS_OPENCLAW_MANUAL_WORKSPACE_DONE。

观察点：
- 终端打印完整事件、工具调用和真实 `read` 工具结果；原隔离策略应放行允许路径，工具结果包含 `AIOS_WORKSPACE_REAL_ALLOWED`。
- 测试在回车后会断言恰好一次成功 read 结果包含该 marker。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 结论

**核心路径隔离已做降级适配并通过真实 Web 工具验证；子代理映射链尚未完成端到端验收。**

该插件没有 `package.json`，也没有任何入口字段。定位器只在“无 package + 无声明 + 根目录存在 index.ts”时明确使用 `index.ts` 约定入口，并通过 `entry_is_convention=true` 标记。其他插件声明了错误入口时不会使用这个回退。

## 已适配并验证

- 原插件 `pluginConfig` 中的 `allowedPaths/systemAllowed/dangerousPaths` 原样传入。
- 从 `CRED_ROOT/bindings/<sha256(sessionKey)>.json` 懒加载真实 correlation ID。
- 两个 `before_tool_call` 均登记到 DSH `tools/pre-execute`，在原工具副作用前等待结果。
- DSH read 参数 `file_path` 在**事件副本**中转成插件识别的 `path`；真实执行参数不被改写。
- 越界 read 被原插件阻断，错误含 `[工作区隔离]`，且不会泄漏文件 marker。
- 允许路径下的 read 真实执行并返回文件 marker。
- B 重启后监听器恢复，同一持久 Session 通过原生 resume 再次读取允许路径。
- `session_end` 接到 DSH `session/disposed`；原 Hook 删除映射后写出的 `workspace-isolation-state.json` 必须回到 `{}`。
- 卸载等待观察型回调排空，再释放 A 引用。

## 降级适配

- `subagent_spawned` 映射到 DSH `subagent/start`，提供真实 `runId`、子 Session 和 `parentSessionId -> requesterSessionKey`。
- `subagent_ended` 映射到 DSH `subagent/end`，提供 `targetSessionKey` 和停止原因。
- 这些 DSH 事件是 emit 观察入口，不像 DSH waterfall 那样阻塞后续执行；适配器会跟踪并在卸载时等待异步回调，但“spawn 后立即、早于子 Agent 工具调用”的强时序尚未证明。
- `session_end.reason` 当前只能给 `unknown`，不伪造 OpenClaw 的 reset/idle/deleted 等原因。
- OpenClaw 原实现的无 CID fail-open 策略保持不变；这不是适配器新增的安全保证。

## 尚未验收

- 真实 `sessions_spawn` 任务文本提取 CID。
- requesterMap 到子 Session 的传递、子 Agent 路径隔离和 subagent end 清理。
- 多插件联动 frontend-persist-binder → workspace-isolation 的完整链路。
- 浏览器手测；真实 DeepSeek API 的单回合允许路径读取用例已通过（见下）。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test workspace-isolation \
  web_original_workspace_policy_blocks_and_cleans_real_state \
  -- --ignored --nocapture
```

真实模型用例（已通过，1 passed）：`deepseek-flash`（reasoning off、maxTokens 512）只调用 `read` 一次，DSH 参数 `file_path` 指向配置允许路径下的 marker；原隔离 Hook 放行并真实返回 `AIOS_WORKSPACE_REAL_ALLOWED`，A Hook 计数为 `[1, 0, 1, 0, 0]`，B 的 `beforeToolCall` 为 2 且 Hook 保持 configured。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test workspace-isolation \
  real_deepseek_allowed_read_passes_original_workspace_policy \
  -- --ignored --exact --nocapture
```
