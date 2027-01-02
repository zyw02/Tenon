# dispatch-plugin 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=dispatch-plugin
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景是**浏览器手测**：测试启动 A（原版插件，使用 dummy Key）、Rust host 和 B（官方 `dsh --profile web --no-open --port 0`，真实 `deepseek-flash`，thinking disabled、maxTokens 512）；overlay 只插入生产 `node/standin-plugin.mjs`，不插入 Web test driver 或 `mock-llm`。B 的官方 stdout 会逐行打印为 `B web stdout | ...`：等待其中出现以 `dsh web:` 开头的完整 tokenized URL（形如 `dsh web: http://127.0.0.1:<port>/...?token=<token>`），并在浏览器打开这一整条**完整 tokenized URL（必须包含 host、port、路径和 `?token=...` 全部参数，不要只打开 host:port 或省略 token）**。

实际 prompt（粘贴到 Web 页面）：

> 请只回复：AIOS_OPENCLAW_MANUAL_DISPATCH_DONE

观察点：
- 页面回复之外，终端 `A plugin stdout | ...` 应出现原插件自己打印的 `message_received` 日志；Web UI 不需要显示这个内部 Hook。
- 终端在回车后会打印 A 侧 Hook 计数与 B 侧 `messageReceived` 计数（预期至少 1 次）。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 结论

**部分适配，并已在外部原版插件 + 官方 DSH Web profile 上跑通核心路径。**

原插件位于 `AIOS_OPENCLAW_PLUGIN_ROOT/dispatch-plugin`，测试读取其声明的 `dist/index.js`，没有修改或复制原插件。插件本身只注册一个 `message_received` Hook 并打印事件，不注册工具、Channel 或 Gateway 方法。

## 已适配

- 原插件默认导出对象的加载和同步 `register(api)`。
- `api.on("message_received", handler)` 的登记、回调引用、卸载和 B 重启恢复。
- DSH `agent/pre-step` 在处理真实用户消息前调用原 Hook，并等待异步 Hook 完成后再继续。
- 映射 `content`、`from`、`messageId`、`sessionKey`，以及上下文中的 `sessionId/sessionKey/agentId`。
- 官方 `web` profile、`standard` preset 和真实 Web Agent；mock 只替代模型，不替代被测插件或 Hook。
- 已验证首次执行、B 停止/重启后再次执行、A 进程保持不变、B 监听器撤销、A 回调释放和进程/socket 清理。
- 另有重启故障反例：新 B 已启动但首次 Hook configure 被注入失败时，`provider_mounted` 仍表示该进程需要清理，`stop_provider` 能真正终止它；不会出现“未 mounted 所以不用停”的泄漏。

## 降级与边界

- OpenClaw 的 `message_received` 属于 Gateway 入站消息语义；DSH 没有同名 Gateway 契约。这里使用 Agent 开始处理直接用户消息前的 `agent/pre-step`，所以只覆盖 DSH 用户消息，不覆盖其他 OpenClaw Channel 的入站流量。
- 不伪造 OpenClaw 专有的频道、发送者、trace 或 `runId` 字段。插件当前只打印事件，因此这些缺失不影响已验证行为。
- 多个 Hook 的 priority/选项尚未开放；带选项的注册会明确失败。
- 插件的 `console.log` 是真实执行副作用，但自动测试以 A/B 的 Hook 计数和消息 ID 为断言，不把日志文本当作唯一通过依据。
- 未运行浏览器手工测试；真实 DeepSeek 单回合用例已通过（见下）。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test dispatch-plugin web_message_received_runs_original_hook_and_recovers \
  -- --ignored --nocapture
```

真实模型用例（已通过，1 passed）：在外部原版插件 + 官方 Web profile 上完成一个 `deepseek-flash`（reasoning off、maxTokens 512）文本回合并回复固定 `AIOS_OPENCLAW_DISPATCH_WEB_DONE`；原 `message_received` Hook 调用计数与 B 的 `messageReceived` 均从 0 增到 1，且两侧 `messageId` 一致。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test dispatch-plugin real_deepseek_message_received_runs_original_hook \
  -- --ignored --exact --nocapture
```

缺少 `AIOS_OPENCLAW_PLUGIN_ROOT` 时，外部测试会明确报错，不会改用仓库内 fixture。
