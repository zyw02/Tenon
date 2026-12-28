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

## 函数、对象和异步结果

在 `Plugin.Inject` 里同时声明业务服务和 `bridge.ReferenceGrant()`。插件把服务返回的 JSON 明确解码为 `bridge.Reference`，然后用当前请求的 `ctx` 调用 `Call`、`Get`、`Method` 或 `Await`。函数和方法各接收一个 JSON 值，多个位置参数可放在数组里。复制 Go 变量仍共用同一份授权。需要分别释放时，先用 `Retain` 申请独立授权，使用结束后分别调用 `Release`。

已有代码若按位置初始化 `Plugin`，升级时需改为按字段名初始化。原来按字段名初始化的代码无需修改。

发布引用的插件在 `Plugin` 上设置 `ReferenceCapacity`，取值为 1 到 65536，默认值 0 表示关闭。同一条连接只允许一个插件发布默认的 `bridge.references` 服务。插件通过 `ctx.Publisher()` 取得本次启动的发布接口，用 `Function`、`Object` 或 `Future` 返回引用。插件自行判断允许读取哪些属性、执行哪些方法。调用 `Revoke` 会撤销同一对象的全部授权。连接关闭或插件卸载后，原来的引用失效。

预留授权与已确认的授权共用容量，预留 30 秒后过期。异步任务最长运行 30 秒。所有等待者共享一份 JSON 结果，单个等待者取消不影响其他等待者。最后一份授权释放时，底座会取消任务，任务代码要响应它收到的 `context.Context`，不要保存原请求的 `ctx`。每次启动缓存的异步结果总计最多 8 MiB，发送结果还须满足双方约定的帧上限。

[跨进程测试插件](cmd/references-worker/main.go)演示了发布与使用引用的完整过程。
