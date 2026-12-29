# workspace-isolation 适配记录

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
