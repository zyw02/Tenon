# Python 插件事件

Python 插件使用原有 ctx 和同一条 bridge/1 连接调用服务、发布事件和接收 Hook。用 Event 声明主题、模式和版本，在 Plugin 中声明方向。宿主仍需授予对端匹配的主题与方向。

    from bridge import Event, Plugin, Stop

    NOTICE = Event("documents/updated", "emit")
    REVIEW = Event("documents/review", "serial")

    class Reviewer:
        def __init__(self, config):
            self.allowed = config["allowed"]

        async def review(self, ctx, document):
            if document in self.allowed:
                ctx.emit(NOTICE, document)
                return Stop(True)
            return None

    reviewer = Plugin(None, Reviewer, send_events=(NOTICE,), receive_events={REVIEW: "review"})

| 模式 | 发送 | 处理器 |
| --- | --- | --- |
| emit | ctx.emit(event, payload) | 同步、按接收顺序处理 |
| parallel | await ctx.parallel(event, payload) | 同步或异步，发送方等待所有处理结果 |
| serial | await ctx.serial(event, payload) | 返回 None 时继续，Stop(value) 时结束 |
| bail | await ctx.bail(event, payload) | 同步返回 None 或 Stop(value)，发送方异步等待网络 |
| waterfall | await ctx.waterfall(event, payload, terminal) | 可调用一次 await next_step()，也可直接返回结果 |

Stop(None) 和 Stop(False) 都会结束后续处理。卸载撤回该插件的监听声明。已经接纳的有结果事件使用原实例，直到处理完成。跨进程回归在 bridge 目录运行 cargo test --locked --all-features --test language_events。

## 跨进程引用

需要把函数、对象或异步结果交给另一份底座上的插件时，在本机注册插件时指定 `Plugin(..., reference_capacity=64)`。默认值为 0，关闭发布。每条连接最多有一个插件发布默认的 `bridge.references` 服务。另一端仍需授权。

- `ctx.publisher.function(handler)` 传递函数。调用时执行 `handler(ctx, args)`。
- `ctx.publisher.object(handler)` 传递对象。插件在 `handler(ctx, operation)` 中明确允许哪些属性和方法。读取属性的格式为 `{"Get": "n"}`，调用方法的格式为 `{"Method": ["add", [7]]}`。
- `ctx.publisher.future(5, work)` 启动一次异步工作，最多等待 5 秒。多个等待者共享同一份结果。超时或最后一份授权被释放后，底座请求取消工作。`work` 需要响应 asyncio 取消，不能阻塞事件循环。

使用引用的插件在 `inject` 中加上 `REFERENCE_GRANT`，通过当前请求的 `ctx` 使用收到的句柄。

    from references import Reference

    counter = Reference(ctx, handle)
    try:
        await counter.method("add", 7)
        return await counter.get("n")
    finally:
        await counter.release()

使用 `await callback(*args)` 调用函数，使用 `await future.wait()` 等待结果。复制句柄会共用一份授权。需要分别释放时，用 `await counter.retain()` 先预留并确认新授权。预留 30 秒后过期，预留和已确认的授权共同占用容量。确认和清理同时失败时，`CleanupError.handle` 可用于重试释放。发布插件可通过 `ctx.publisher.revoke(handle)` 撤回同一对象的全部授权。插件卸载或连接关闭时，旧句柄失效。
