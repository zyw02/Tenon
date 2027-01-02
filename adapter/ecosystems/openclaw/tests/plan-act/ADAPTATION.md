# plan-act 适配记录

**大白话：插件需要真实宿主的 plugins/Gateway 配置才能启动，当前宿主没有 `api.config`，不能编一份配置让它继续。**

## 结论

**SDK 导出迁移门面已生效；当前版本/当前宿主缺少真实的 `api.config.plugins` 宿主配置，插件能力仍未运行。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 能够定位外部原版并进入加载流程。
- 适配器现在为旧 `agent-harness-runtime` 创建一个显式兼容门面：保留原模块全部导出，并从 `plugin-runtime` 补充真实 `getGlobalHookRunner`，不再因迁移后的符号位置失败。
- 测试 `plan_act_host_config_boundary_is_explicit` 实际运行，当前失败为原插件读取尚未提供的 `api.config.plugins`（错误包含 `reading 'plugins'`），且失败后 interop socket 已清理。

## 依赖阻塞

- 无（已越过后到达 SDK 导出契约边界）。

## 缺失契约

- 当前没有向插件提供真实 `api.config` 的宿主配置契约；不能编造 `plugins.entries` 或 Gateway 凭据来让它继续。
- `registerTool` factory、options、middleware、runtime state、gateway 调用均未适配，且位于当前配置边界之后。

## 未验证

- `registerTool`、options、middleware、runtime state 与 gateway 调用均未运行、未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission plan_act_host_config_boundary_is_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
