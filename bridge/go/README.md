# Go 插件事件

Go 插件通过原有 Ctx 和 bridge/1 使用事件。用 Event 声明主题、模式和版本，将契约放进 Plugin.SendEvents 或 Plugin.ReceiveEvents。宿主授权相同的方向。只有接收事件的插件需要实现 EventHandler。Plugin.Provide 的零值可用于仅接收或仅发送事件的插件。

| 模式 | 发送 | 处理器 |
| --- | --- | --- |
| Emit | ctx.Emit(event, payload) | 同步按到达顺序运行 |
| Parallel | ctx.Parallel(event, payload) | 各监听源并行，发送方等待所有结果 |
| Serial | ctx.Serial(event, payload) | 返回 nil 时继续，返回 Stop{Value: value} 时结束 |
| Bail | ctx.Bail(event, payload) | 同步返回继续或终止决定 |
| Waterfall | ctx.Waterfall(event, payload, terminal) | 可以调用一次传入的 Next，也可以直接返回结果 |

请求处理器返回以后 Ctx 失效。Emit 的接收处理器可发送其他 Emit，但没有可供同步等待网络请求的父请求。Serial 和 Bail 返回的 Stop.Value 是 json.RawMessage。Waterfall 的 Next 在发起该操作的 Go 调用中执行。

在仓库根目录运行 sh bridge/verification/go_events.sh，可构建实际 Go 子进程并用同一套 Rust Bridge 验证五种模式。
