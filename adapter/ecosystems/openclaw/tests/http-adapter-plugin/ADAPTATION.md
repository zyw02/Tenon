# http-adapter-plugin 适配记录

**大白话：部署时的绝对路径依赖可以用显式别名解决，但当前宿主没有实现 HTTP 路由所需的跨进程请求/响应/流式/鉴权契约，插件仍不能收发 HTTP 请求。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件；默认路径不改写原源码中的绝对 import。

## 结论

**当前版本默认仍停在未改写的绝对 import；即使通过显式模块别名和 `ws` 许可越过加载，也只到达当前未实现的 `registerHttpRoute`，HTTP route/req/res/stream/auth 跨进程契约未实现，不能宣称已适配或兼容。**

## 已加载/已验证

- 入口文件 BOM 可正常读取。
- 第一轮默认测试 `http_adapter_absolute_import_is_not_rewritten` 实际运行，观察到的预期失败包含原源码绝对路径 import `/home/cosightprodata/extensions/noe-websocket-channel/index.js`，且失败后 interop socket 已清理。
- 第二轮使用 `AIOS_OPENCLAW_MODULE_ALIASES` 把原绝对路径显式映射到外部 `noe-websocket-channel` 入口，并设置 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 后，测试 `http_adapter_with_explicit_alias_reaches_http_route_boundary` 实际顺序运行通过，到达当前未实现的 `registerHttpRoute`，且失败后 interop socket 已清理。
- 默认路径行为没有改变：不设置显式别名时仍按原绝对路径失败，不做自动改写或静默重写。

## 依赖阻塞与 HTTP 路由边界

- 第一轮默认环境加载阶段即停在原源码绝对路径 import，目标文件不存在。
- 显式 `AIOS_OPENCLAW_MODULE_ALIASES` 与 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 只是测试操作者显式补齐部署布局/依赖准入，不是默认行为，也不是源码改写。
- 越过加载后，当前宿主没有实现 `registerHttpRoute`。

## 缺失契约

- 当前宿主缺少 `registerHttpRoute` 对应的跨进程 HTTP 请求/响应契约。
- 缺少 body、流式响应、方法、auth 与 upgrade 等跨进程 HTTP 契约。
- 没有自动改写原绝对 import 路径的默认路径映射/重写契约。

## 未验证

- `registerHttpRoute`、`session_workflow`、日志等功能均未运行、未验证。
- 未运行真实外部服务/API。
- 两轮测试通过都只表示观察到了预期边界且资源清理完成，不表示插件功能通过。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission http_adapter_absolute_import_is_not_rewritten -- --ignored --nocapture
```

### 第二轮显式别名与 ws 许可

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要按测试设置 `AIOS_OPENCLAW_MODULE_ALIASES`（将原绝对路径显式映射到外部 `noe-websocket-channel` 入口）和 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws`：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_MODULE_ALIASES='{"/home/cosightprodata/extensions/noe-websocket-channel/index.js":"/path/to/noe-websocket-channel/index.js"}'
export AIOS_OPENCLAW_ALLOW_UNDECLARED=ws
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission http_adapter_with_explicit_alias_reaches_http_route_boundary -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用或 HTTP 路由可用。
