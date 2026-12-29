# frontend-refresh-trigger 适配记录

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
