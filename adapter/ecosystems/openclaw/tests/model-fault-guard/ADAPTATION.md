# model-fault-guard 适配记录

**大白话：插件要在模型最终消息里注入工具调用，但当前 DSH 传递的是另一种 StreamChunk 流，没有同样的 `push(done)` 入口。**

## 结论

**当前版本尚未适配核心 Provider 包装能力：当前宿主缺少 OpenClaw AssistantMessageEventStream 到 DSH StreamChunk 的等价转换和 `push(done)` 注入契约；已验证为显式失败。**

## 原插件真正依赖的语义

`registerProvider(provider)` 中的 `wrapStreamFn` 返回 OpenClaw `StreamFn`。原插件不是简单地遍历数据块，而是：

- 接收 `(model, context, streamOptions)`；
- 得到带 `push(event)` 的 AssistantMessageEventStream；
- 在 `push(done)` 进入最终结果前检查 `done.message.content/tool_calls`；
- 空响应时注入完整的 exec tool call，并把 stopReason 改成 tool_use；
- 通过 Proxy 保留原流对象、异步迭代器和下游替换行为。

## 为什么现有 DSH 接缝不能直接对应

DSH 确有同步 `llm/stream` waterfall，但它传递的是 `AsyncIterable<StreamChunk>` 和 `next()`，不是 OpenClaw 的 AssistantMessageEventStream，也没有原插件要求的 `source.push(done)` 注入点。

如果只把 `next()` 包成函数：

- 原插件无法获得预期的 model/context/streamOptions 结构；
- 收不到同样的 done/message/tool_calls 事件；
- 即使注入 DSH chunk，也不等价于在最终 AssistantMessage 前增加工具调用；
- 会出现“Provider 注册成功但故障守卫永远不生效”的假兼容。

当前 Rust 底座也没有另一套 AssistantMessageEventStream 转换契约，因此没有实现这层伪适配。

## 实际验证

外部原插件会先探测 runtime/config；两者不可用时按缺省处理。执行到 `api.registerProvider?.(...)` 时，适配器明确拒绝未实现的 `registerProvider`，启动失败并清理 socket。测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用或功能通过。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test model-fault-guard \
  provider_wrapper_fails_instead_of_claiming_an_incompatible_stream \
  -- --ignored --nocapture
```

## 重新开放所需条件

需要一个专门的版本化 Provider/Stream 适配契约，完整转换 OpenClaw AssistantMessageEvent、DSH StreamChunk、最终消息提交顺序、工具调用身份和取消/清理。仅有 `llm/stream` 同名“流”入口不足以完成该插件。
