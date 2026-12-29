# noe-http-plugin 适配记录

**大白话：插件要在自己的 HTTP 路由上收发请求，但当前宿主没有实现 `registerHttpRoute` 对应的跨进程请求/响应/流式/鉴权契约。**

## 结论

**入口可加载，但当前版本/当前宿主缺少 `registerHttpRoute` 的真实适配及跨进程 HTTP 请求/响应/流式/鉴权契约；路由与外部 HTTP 均未验证，不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 入口文件 BOM 可正常加载。
- 测试 `noe_http_routes_are_not_faked` 实际运行，明确失败于未实现 `registerHttpRoute`（错误包含 `registerHttpRoute`），且失败后 interop socket 已清理。

## 依赖阻塞

- 无（已越过后到达宿主契约边界）。

## 缺失契约

- DSH Web 虽有底层 WebServer route，但尚未实现跨进程 `IncomingMessage`/`ServerResponse`、body、流式响应、方法/auth/upgrade 的专属契约。
- 未伪造 `registerHttpRoute`。

## 未验证

- 4 条路由均未注册、未验证。
- 外部 HTTP 访问未运行。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission noe_http_routes_are_not_faked -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
