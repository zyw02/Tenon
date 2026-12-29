# task-management 适配记录

**大白话：插件的 17 个 `tm.*` 方法是 Gateway RPC，当前宿主没有注册和调用入口，所以它们无法使用。**

## 结论

**依赖可部分回退，但当前版本缺少 `registerGatewayMethod` 对应的 Gateway RPC 注册/调用入口，17 个 `tm.*` 方法均未适配；不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- `croner` 可从 pinned OpenClaw release 回退。
- 测试 `task_management_gateway_methods_are_not_faked` 实际运行，随后明确失败于未实现 `registerGatewayMethod`（错误包含 `registerGatewayMethod`），且失败后 interop socket 已清理。

## 依赖阻塞

- 无（依赖回退后越过依赖解析，到达宿主契约边界）。

## 缺失契约

- 缺少 `registerGatewayMethod` 的真实适配，因此未伪造 `tm.*` 方法。
- 17 个 `tm.*` Gateway 方法及相关 Hook、存储、定时任务均未适配。
- 原源码中创建了 HTTP handler 但未注册；该事实仅记录，不代表 HTTP 能力已可用。

## 未验证

- 17 个 `tm.*` Gateway 方法、Hook、存储、定时任务和 HTTP handler 均未验证、未运行。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission task_management_gateway_methods_are_not_faked -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
