# correlation-id-generator 的 OpenClaw 直接工具适配说明

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=correlation-id-generator
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景是**浏览器手测**：测试启动 A（原版插件，使用 dummy Key）、Rust host 和 B（官方 `dsh --profile web --no-open --port 0`，真实 `deepseek-flash`，thinking disabled、maxTokens 512）；overlay 只插入生产 `node/standin-plugin.mjs`，不插入 Web test driver 或 `mock-llm`。B 的官方 stdout 会逐行打印为 `B web stdout | ...`：等待其中出现以 `dsh web:` 开头的完整 tokenized URL（形如 `dsh web: http://127.0.0.1:<port>/...?token=<token>`），并在浏览器打开这一整条**完整 tokenized URL（必须包含 host、port、路径和 `?token=...` 全部参数，不要只打开 host:port 或省略 token）**。

实际 prompt（粘贴到 Web 页面）：

> 请调用 generate_correlation_id 工具两次（每次单独调用），然后把生成的两个 fault- 开头的 ID 原样返回给我。

观察点：
- 页面应出现两次 `generate_correlation_id` 工具调用结果，返回两个 `fault-YYYYMMDD-HHmmss-xxxx` ID；工具结果的 details 中 `correlation_id` 与对应 ID 一致。
- 终端在回车后会打印观测到的 `generate_correlation_id` 调用次数（预期 2 次）以及 A/B 清理结果。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 当前适配范围

本适配只覆盖 OpenClaw 插件 SDK 的直接 `api.registerTool` 子集：`worker.mjs` 用局部 `module.registerHooks` 解析公开的 `openclaw/plugin-sdk/plugin-entry`，原样加载 `tests/fixtures/correlation-id-generator/index.ts`，把单个具名工具及其 `execute(toolCallId, params, signal, onUpdate)` 回调翻译为 DSH 原生 `ToolDefinition`。

该插件不使用 Gateway、Channel、Agent Loop、Hook、后台任务、工厂式工具或工具选项；本记录不表示对 OpenClaw 多插件生态或完整 OpenClaw 兼容性的支持，也不以这一个插件推断其余插件可用。

## 离线 Web deterministic 验证范围

`tests/web-correlation.rs` 使用官方 `dsh --profile web`（由 `web_provider_worker_spec` 启动）、未修改的 `standard` preset、原样 fixture、`tests/fixtures/mock-llm.mjs` 和测试专用组合驱动 `tests/fixtures/web-direct-tool-driver.mjs`：

- overlay 只配置 `session-title-llm`、`session-log-deepseek`，并插入组合测试驱动与 mock-llm；不禁用或替代标准 Web 工具组件，`read`、`bash`、`web_fetch` 等仍保持在 `visibleTools` 中。
- Web driver 与 OpenClaw direct-tool handler 复用同一套实现，并安装在同一个 handlers Map 上，由同一个 `createServiceMirror` 建立该 B 进程唯一的 interop endpoint；不修改通用 interop 协议。
- 通过 provider 自身绑定的 `adapter.dsh.test.webAgent.run/dispose` 驱动真实 Web Agent；Web profile 没有 stdio，因此不调用 `take_provider_stdio`。
- mock script 连续两次调用 `generate_correlation_id`，断言 `profile=web`、`preset=standard`、`webApp/webServer` 为真、原插件 callback 确实执行、工具结果的 content/details 与 `meta.openclaw.details` 一致。
- 执行一次 B 的 stop/restart 后，工具按 `restore` 恢复并再次完成两次调用；A 的 PID 保持不变，最后清理 A/B 进程与 interop socket。
- 该测试完全离线，不访问真实 DeepSeek API。
- `web_profile_calls_external_openclaw_tool_and_recovers` 另外通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 加载外部目录的原版插件，执行同一套完整 Web 断言；该路径已经实际运行通过。缺环境变量时明确报错，不回退到 fixture。

## 已知限制与未验证项

- 真实 DeepSeek 已实际通过两条路径：现有 sdk-minimal `real_deepseek_calls_original_openclaw_tool`，以及外部原版 + 官方 Web 的 `real_deepseek_web_calls_external_openclaw_tool_and_recovers`。后者在首次启动和 B 重启后各由原工具生成两次真实 ID，并保留 content/details 与进程清理断言。两者均使用 deepseek-flash、关闭推理、512 output tokens。
- 仅验证 `web` profile + `standard` preset 下该单个直接工具的动态注册/执行/恢复；不代表其他 preset、浏览器 UI、Typert/HTTP 客户端或其它 Web/base 组件。
- 无 Gateway、Channel、Agent Loop、Hook、多插件协作或后台任务行为。
- 不声明完整 OpenClaw 兼容，也不声明 23 个插件可用。

## 测试命令

```sh
unset RUSTUP_TOOLCHAIN
CARGO_TARGET_DIR=/tmp/unified-openclaw-subagent-web CARGO_INCREMENTAL=0 \
  cargo fmt --manifest-path adapter/Cargo.toml --all

CARGO_TARGET_DIR=/tmp/unified-openclaw-subagent-web CARGO_INCREMENTAL=0 \
  cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test web-correlation -- --nocapture

CARGO_TARGET_DIR=/tmp/unified-openclaw-subagent-web CARGO_INCREMENTAL=0 \
  cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test correlation-id-generator -- --nocapture

# 外部原版；路径由执行环境提供。
AIOS_OPENCLAW_PLUGIN_ROOT=/path/to/openclaw插件 \
CARGO_TARGET_DIR=/tmp/unified-openclaw-subagent-web CARGO_INCREMENTAL=0 \
  cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test web-correlation web_profile_calls_external_openclaw_tool_and_recovers \
  -- --ignored --nocapture

# 真实模型需显式提供环境变量；不把 Key 写入命令、源码或 overlay。
DEEPSEEK_API_KEY=... AIOS_OPENCLAW_PLUGIN_ROOT=/path/to/openclaw插件 \
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test web-correlation real_deepseek_web_calls_external_openclaw_tool_and_recovers \
  -- --ignored --nocapture
```
