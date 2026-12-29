# sessionKey-dispatch 适配记录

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
