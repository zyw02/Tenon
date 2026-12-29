# observability-trace-plugin 适配记录

**大白话：插件要监听 OpenClaw 的 gateway 等生命周期事件，但当前 DSH 不会天然发出这些事件；不配 endpoint 时插件自己禁用，不算适配成功。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 结论

**当前版本缺少 OpenClaw gateway 生命周期 Hook 映射：第一轮默认停在 OTel 依赖解析；无 endpoint 时原插件主动 return，不是适配成功；隔离补齐 OTel 依赖并配置 dummy endpoint 后只到达当前未映射的 `gateway_start`，Hook 与 OTel 导出仍未验证。**

## 已加载/已验证

- manifest entry 指向不存在的 `src/index.ts`，但 package `runtimeExtensions` 的 `dist/index.js` 存在，定位器优先使用 runtime 入口。
- 第一轮默认测试 `observability_dependencies_are_explicit` 实际运行，观察到的预期失败包含 `@opentelemetry/sdk-trace-base`，且失败后 interop socket 已清理。
- 第二轮在隔离环境提供 OpenTelemetry 依赖，并配置 dummy `pluginConfig.endpoint=http://127.0.0.1:4318` 后，测试 `observability_with_dummy_endpoint_reaches_gateway_hook_boundary` 实际顺序运行通过，到达当前未映射的 `gateway_start`，且失败后 interop socket 已清理。
- 不配置 endpoint 时，原插件自己主动 `return`；这不是适配成功，也不代表 Hook 或 OTel 导出已工作。

## 依赖阻塞与 Hook 边界

- 第一轮默认环境缺少 `@opentelemetry/sdk-trace-base`；exporter、resources 等 OpenTelemetry 依赖也未安装，因此停在依赖解析阶段。
- 第二轮隔离补齐依赖并设置 dummy endpoint 后可以越过依赖解析，但当前宿主没有映射 `gateway_start`。
- dummy endpoint 只是回环地址 `http://127.0.0.1:4318`，没有把任何真实外部服务或 OTel 后端说成已运行。

## 缺失契约

- 当前宿主缺少 gateway/session/llm/tool 生命周期 Hook 的映射；`gateway_start` 未映射。
- global fetch、SSE 与 OTel 导出的宿主契约均未建立或验证。
- 无 endpoint 时原插件主动禁用自己，不能用这种提前返回冒充适配完成。

## 未验证

- gateway/session/llm/tool hooks、global fetch、SSE、OTel 导出均未验证。
- 未运行真实外部服务/API；不能把依赖失败或 `gateway_start` 边界说成 Hook 语义已证明不可适配。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission observability_dependencies_are_explicit -- --ignored --nocapture
```

### 第二轮补齐依赖和 dummy endpoint

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要指向隔离 OpenTelemetry 依赖目录的 `AIOS_OPENCLAW_DEPENDENCY_ROOT`，测试 payload 内配置 dummy endpoint：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_DEPENDENCY_ROOT='/path/to/isolated-deps'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission observability_with_dummy_endpoint_reaches_gateway_hook_boundary -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用或 Hook/OTel 功能通过。
