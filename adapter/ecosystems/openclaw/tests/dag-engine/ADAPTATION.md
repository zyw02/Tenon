# dag-engine 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=dag-engine
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景是**浏览器手测**：测试启动 A（原版插件，使用 dummy Key）、Rust host 和 B（官方 `dsh --profile web --no-open --port 0`，真实 `deepseek-flash`，thinking disabled、maxTokens 512）；overlay 只插入生产 `node/standin-plugin.mjs`，不插入 Web test driver 或 `mock-llm`。B 的官方 stdout 会逐行打印为 `B web stdout | ...`：等待其中出现以 `dsh web:` 开头的完整 tokenized URL（形如 `dsh web: http://127.0.0.1:<port>/...?token=<token>`），并在浏览器打开这一整条**完整 tokenized URL（必须包含 host、port、路径和 `?token=...` 全部参数，不要只打开 host:port 或省略 token）**。

实际 prompt（粘贴到 Web 页面）：

> 请只调用一次 dag_send_advance，参数必须严格为 {"correlation_id":"fault-manual-web","session_key":"truncated-key","status":"ok","reply":"{}"}。不要修正 session_key，reply 必须保持字符串 "{}"，不要调用其他工具。收到工具结果后，把返回的提示原样告诉我。

观察点：
- 页面应显示原插件自己的 `session_key 不完整` 校验提示（参数固定为 `correlation_id=fault-manual-web`、`session_key=truncated-key`、`status=ok`、`reply="{}"`）；测试不会伪造完整 DAG 状态。
- 终端在回车后会打印观测到的 `dag_send_advance` 调用次数（预期至少 1 次）及原始 Hook 计数。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 结论

**部分适配成功：直接工具、prompt Hook、工具前围栏和工具后 Hook 已在外部原版 + Web 环境跑通；完整 DAG 编排尚未验收。**

## 实际验证范围

测试加载 `AIOS_OPENCLAW_PLUGIN_ROOT/dag-engine/index.js`，原插件无 SDK import，默认导出和本地 `engine.js/graph-loader.js` 均保持原样。

一次真实 Web Agent 回合包含：

1. scripted model 请求 Bash 执行 `cat dag_state`；原插件 `before_tool_call` 返回围栏阻断，DSH 在实际执行前生成带 `[DAG 围栏]` 的失败结果。
2. scripted model 调用真实的 `dag_send_advance`，传入故意截断的 `session_key`；原插件自己的校验逻辑返回“session_key 不完整”提示。
3. `before_prompt_build`、三个 Hook 的调用次数及真实工具结果均被检查。
4. B 停止/重启后恢复工具和监听器，通过原生 Session resume 再次调用原工具；最后撤销 B 注册/监听器和 A 回调。

## 通用适配修正

OpenClaw 的这类工具可以只返回 `{ content }`，省略 `details`。B 的内部规范值现在使用 `details: null` 表示“原结果没有 details”，不会伪造成插件返回了 `{}`。

DSH 输出 Schema 使用其支持的 `oneOf: object|null`；已有 correlation 插件仍必须返回真实 details 对象，原断言未放宽。

围栏同时接受 OpenClaw 当前的 `blockReason` 和原插件使用的旧式 `reason` 字段。

## 降级和未适配范围

- `before_prompt_build` 接到 DSH `agent/pre-step`；本次没有绑定文件，因此原插件选择不注入。完整图加载、冷启动判断、DAG 状态推进和 prepend 指令内容尚未做场景验收。
- `after_tool_call` 通过 DSH `tools/execute` 等待执行结果；原插件把它当 fire-and-forget 使用，当前适配会等待回调，错误传播策略可能与 OpenClaw 的异常包含策略不同。
- 未提供 OpenClaw 的 `sessions_spawn/sessions_send/sessions_yield` 同名原生工具；因此子代理 spawn 记账、send 推进、yield 围栏的完整业务链尚未跑通。
- DSH 的参数不可改写限制仍生效；本插件目前验证的围栏不需要改写参数。
- prompt 注入若发生，会使用 DSH Session 上下文消息，持久化语义属于降级项。
- 真实 DeepSeek 单回合用例已通过（见下）；真实外部排障数据和浏览器手测仍未运行。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test dag-engine web_dag_tool_and_hooks_run_with_explicit_partial_scope \
  -- --ignored --nocapture
```

真实模型用例（已通过，1 passed）：`deepseek-flash`（reasoning off、maxTokens 512）以 `sessionId=fault-diagnosis` 只调用 `dag_send_advance` 一次，参数为固定 `correlation_id=fault-20261229-000000-beef`、`session_key=truncated-key`、`status=ok`、`reply="{}"`；原插件返回“session_key 不完整”且 `details=null`，A Hook 计数为 `[1, 1, 1]`，B 的 `promptBuild/beforeToolCall/afterToolCall` 均为 1。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test dag-engine \
  real_deepseek_dag_advance_reports_original_incomplete_session_key \
  -- --ignored --exact --nocapture
```
