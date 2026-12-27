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
