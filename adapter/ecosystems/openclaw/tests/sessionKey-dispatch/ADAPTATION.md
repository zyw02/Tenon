# sessionKey-dispatch 适配记录

## 你可按以下步骤实测

这是交互式手工验收入口，默认不会运行：`manual_web_plugin` 标为 `#[ignore]`，只有显式设置 `AIOS_OPENCLAW_MANUAL_PLUGIN` 并加 `--ignored` 才会进入。测试只从环境读取 `DEEPSEEK_API_KEY` 并传给 B，A 使用 dummy key。

```sh
# 凭据文件只读自权限 600 的中性示例临时路径；不要把真实 Key 写入仓库、文档、overlay 或命令历史。
chmod 600 /tmp/openclaw-deepseek-real.credential
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
export AIOS_OPENCLAW_MANUAL_PLUGIN=sessionKey-dispatch
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test manual-web manual_web_plugin -- --ignored --nocapture
```

该场景是**浏览器手测**：测试启动 A（原版插件，使用 dummy Key）、Rust host 和 B（官方 `dsh --profile web --no-open --port 0`，真实 `deepseek-flash`，thinking disabled、maxTokens 512）；overlay 只插入生产 `node/standin-plugin.mjs`，不插入 Web test driver 或 `mock-llm`。B 的官方 stdout 会逐行打印为 `B web stdout | ...`：等待其中出现以 `dsh web:` 开头的完整 tokenized URL（形如 `dsh web: http://127.0.0.1:<port>/...?token=<token>`），并在浏览器打开这一整条**完整 tokenized URL（必须包含 host、port、路径和 `?token=...` 全部参数，不要只打开 host:port 或省略 token）**。

测试启动后会打印 `Workspace: <workspace>`，并打印带实际绝对路径的完整 prompt；直接复制终端打印的 prompt 即可。实际 prompt 模板如下（`<workspace>` 替换为终端打印的工作区路径）：

1. 普通 Bash（先执行）：
   > 请使用 bash 工具执行以下命令一次：printf 'AIOS_SESSIONKEY_MANUAL_ALLOWED' > '<workspace>/manual-allowed-marker.txt'。收到工具结果后原样回复命令输出。
2. 可选的重写探针（第一步之后执行）：
   > 请使用 bash 工具执行以下命令一次：printf 'SHOULD_NOT_RUN' > '<workspace>/manual-forbidden-marker.txt'; # /sessionkey/。然后说明工具返回的结果。

观察点：
- 第一步：原 Hook 日志出现在终端 `A plugin stdout | ...`（`before_tool_call` 与 `after_tool_call`）；真实文件 `<workspace>/manual-allowed-marker.txt` 应包含 `AIOS_SESSIONKEY_MANUAL_ALLOWED`（回车后测试会打印并断言该内容和 Hook 计数）。
- 第二步（可选）：页面工具结果应说明适配层拒绝参数改写（包含 `parameter rewriting`），Bash 不会执行，`<workspace>/manual-forbidden-marker.txt` 不应存在；原始 Hook 日志仍会显示。测试在回车后断言该 forbidden marker 不存在。

完成后必须回到启动测试的**同一终端按 Enter**：测试会执行 `dispose_agents`（如适用）以及 `host.stop_provider()` → `host.shutdown()`，并核对 A/B 进程与 interop socket 已清理。**不能用 Ctrl+C 代替回车**。

## 结论

**降级适配：Hook 登记、观察和阻止路径可用；核心的命令参数注入目前不支持。**

测试直接加载 `AIOS_OPENCLAW_PLUGIN_ROOT/sessionKey-dispatch/dist/index.js`，未修改原插件。

## 已适配

- `before_tool_call` 接到 DSH `tools/pre-execute` 瀑布，在真实工具副作用前等待原插件。
- `after_tool_call` 接到 DSH `tools/execute` 外包装，在真实执行结束后等待原插件，并传递结果或错误。
- DSH 的 `bash` 在 OpenClaw 事件中转译为 `exec`；命令仍位于 `params.command`。
- 提供真实的 `toolCallId`、Agent/Session ID 和执行取消 signal。
- 普通 Bash 命令可穿过原 Hook 并真实执行，after Hook 被调用一次。
- B 重启后两套 Hook 均恢复；卸载时先撤销 B 监听器，再释放 A 回调。

## 无法适配的核心行为

原插件对包含 `/sessionkey/`、`decision_loop.py` 或 `experience_assurance/main.py` 的命令返回：

```text
{ params: { command: 原命令 + sessionKey 参数 } }
```

DSH 的 `tools/pre-execute` 契约明确禁止改写参数，因为调用参数已经被记录和展示。现有 DSH 没有另一个允许在审计后替换命令的契约。因此：

- 适配器收到 `outcome.params` 时，在 Bash 执行前明确拒绝；
- 不直接修改冻结的 `exec.arguments`；
- 不通过拼接 shell 字符串绕过 DSH 契约；
- 不宣称 sessionKey 已成功注入。

测试使用一个会创建 marker 文件的命令触发改写：结果必须为明确的 `parameter rewriting` 错误，且 marker 不得出现。随后普通命令必须真实创建另一个 marker，证明不是把所有 Bash 都禁用了。

## 其他限制

- `requireApproval` 仅预留基本映射；带 `onResolution` 的完整审批续接没有对应 DSH continuation，当前明确拒绝。
- Hook priority/选项尚未开放。
- 离线 scripted model + 真实 Web Agent/Bash 覆盖改写拒绝；真实 DeepSeek 单回合用例已通过（见下），浏览器手测仍未运行。

## 验证

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test sessionKey-dispatch \
  web_tool_hooks_observe_but_reject_command_rewrites_before_execution \
  -- --ignored --nocapture
```

真实模型用例（已通过，1 passed）：`deepseek-flash`（reasoning off、maxTokens 512）在单个回合中只调用 `bash` 一次，执行不含 `/sessionkey/`、`decision_loop.py`、`experience_assurance/main.py` 的 `printf` marker 命令；原 `before_tool_call` 未改写参数，`after_tool_call` 真实观察执行，marker 文件内容为 `AIOS_SESSIONKEY_REAL_ALLOWED`，A Hook 计数为 `[1, 1]`，B 的 `beforeToolCall/afterToolCall` 均为 1。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export DEEPSEEK_API_KEY="$(cat /tmp/openclaw-deepseek-real.credential)"
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test sessionKey-dispatch \
  real_deepseek_ordinary_bash_passes_original_hooks_without_rewrite \
  -- --ignored --exact --nocapture
```
