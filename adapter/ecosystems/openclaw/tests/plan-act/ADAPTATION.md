# plan-act 适配记录

## 结论

**实际失败于 SDK 导出不匹配；仅验证到该契约边界，未运行插件能力，不能宣称适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 能够定位外部原版并进入加载流程。
- 测试 `plan_act_sdk_export_mismatch_is_explicit` 实际运行，实际先失败于其 `openclaw/plugin-sdk/agent-harness-runtime` 导入不提供 `getGlobalHookRunner`（错误包含 `getGlobalHookRunner`），且失败后 interop socket 已清理。

## 依赖阻塞

- 无（已越过后到达 SDK 导出契约边界）。

## 缺失契约

- 当前 pinned release 在 `plugin-runtime` 中虽有 `getGlobalHookRunner` 符号，但直接整模块替换会丢失其他导出，因此不能作为等价适配。
- `registerTool` factory、options、middleware、runtime state、gateway 调用均未适配。

## 未验证

- `registerTool`、options、middleware、runtime state 与 gateway 调用均未运行、未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission plan_act_sdk_export_mismatch_is_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
