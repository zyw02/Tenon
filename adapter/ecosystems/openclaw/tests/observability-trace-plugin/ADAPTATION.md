# observability-trace-plugin 适配记录

## 结论

**入口定位到 runtime 产物后，仅验证到依赖解析失败；尚未进入 Hook 适配，不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- manifest entry 指向不存在的 `src/index.ts`，但 package `runtimeExtensions` 的 `dist/index.js` 存在，定位器优先使用 runtime 入口。
- 测试 `observability_dependencies_are_explicit` 实际运行，观察到的预期失败包含 `@opentelemetry/sdk-trace-base`，且失败后 interop socket 已清理。

## 依赖阻塞

- 缺少 `@opentelemetry/sdk-trace-base`；exporter、resources 等 OpenTelemetry 依赖也未安装，因此停在依赖解析阶段。

## 缺失契约

- 尚未进入 Hook 适配；gateway/session/llm/tool hooks 与 global fetch/SSE/OTel 相关宿主契约均未建立或验证。

## 未验证

- gateway/session/llm/tool hooks、global fetch、SSE、OTel 导出均未验证。
- 未运行真实外部服务/API；不能把依赖失败说成 Hook 语义已证明不可适配。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission observability_dependencies_are_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
