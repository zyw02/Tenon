# hai-protocol 适配记录

**大白话：插件要接入完整的 OpenClaw Channel 消息宿主，当前 DSH Web 没有 `registerChannel` 和配套 runtime，不是只缺一个函数。**

## 结论

**当前版本缺少完整 OpenClaw Channel 消息宿主：真实 SDK 兼容别名已生效，但 DSH Web 没有 `registerChannel` 及配套 runtime，启动明确失败，不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 真实 SDK 兼容别名 `openclaw/plugin-sdk` -> `openclaw/plugin-sdk/core` 已生效。
- 测试 `hai_protocol_channel_is_not_faked` 实际运行，随后明确失败于未实现 `api.registerChannel`（错误包含 `registerChannel`），且失败后 interop socket 已清理。
- 未启动假 Channel。

## 依赖阻塞

- 无（已越过后到达宿主契约边界）。

## 缺失契约

- 缺少 `api.registerChannel` 的真实适配。
- 原插件还依赖 `before_agent_start`、`agent_end`、`before_tool_call`、`after_tool_call`、HTTP routes 以及 runtime/session/凭据等能力，均未适配。
- manifest 声明了 `skills/hai-protocol`，但该目录缺失。

## 未验证

- Channel、生命周期 Hook、HTTP 路由、runtime/session 与凭据相关行为均未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission hai_protocol_channel_is_not_faked -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
