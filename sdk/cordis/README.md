# @plugin-sdk/cordis 0.4.0

适用于 Node.js 22.16 及以上。验证环境为 Node.js 24.16 和 @deepseek-ai/cordis 4.2.1。包入口原样导出 Cordis。插件仍从 @deepseek-ai/cordis 扩展 Context 和 Events，保留类、函数、对象三种插件入口。

在已安装上述 Cordis 版本的项目中执行 `npm install /path/to/plugin-sdk-cordis-0.4.0.tgz`。宿主与插件共用同一份 Cordis。需要定时器时按原方式启用 @deepseek-ai/cordis-plugin-timer。离线环境请使用整包根目录 README.md 中的独立工程安装命令，以免 npm 查找未缓存的版本信息。

## 挂载与退出

~~~js
import { createHost } from '@plugin-sdk/cordis'

const host = createHost()
try {
  const reader = host.plugin({
    inject: ['memory'],
    apply(ctx) {
      ctx.provide('reader', { run(q) { return ctx.memory.search(q) } })
    },
  })
  await host.activate(ctx => {
    ctx.provide('memory', { async search(q) { return 'result:' + q } })
  })
  await reader
  console.log(await host.ctx.get('reader').run('AIOS'))
  await reader.dispose()
} finally {
  await host.close()
}
~~~

host.plugin 原样返回 Cordis 挂载句柄，依赖不齐时允许等待。host.activate 要求本次挂载立即进入 ACTIVE，否则撤销登记并抛错。host.close 等待根挂载清理，支持重复调用和 await using。已有 Cordis 宿主可直接把原生 ctx 传给下述两个入口。

## 由宿主指定受管服务

~~~js
import { routeServices } from '@plugin-sdk/cordis'

const route = await routeServices(ctx, {
  local: { source: 'consumer', scopeId: 'app', revision: 2 },
  peer:  { source: 'kernel', scopeId: 'app', revision: 1 },
  inject: [{ key: 'skills', minVersion: '1.0', methods: ['get'] }],
  send: transport.exchange.bind(transport),
})
try {
  await route.ctx.plugin(consumer)
  // 由宿主驱动任务。consumer 的实现仍然是 ctx.skills.get(name)。
} finally {
  await route.close()
}
~~~

在挂载消费方之前建立路由。route.ctx 是从父 ctx 派生的原生作用域，只有指定的服务换成受管代理。父作用域和兄弟作用域仍使用原绑定。代理撤回后，该作用域不会回退到上层同名服务。需要将父作用域中的服务提供给另一端时，使用 provide 指定允许的键和方法，宿主把入站请求交给 route.receive。配置项来自宿主已批准的契约，不能直接信任调用方的声明。

- bindChannel(ctx, options) 在当前作用域登记服务，适用于没有同名本地绑定的场景。routeServices 会新建作用域，并把该范围内的消费方与路由一并释放。
- inject 和 provide 使用服务契约条目。支持 key、name、methods、version 或 minVersion。local 可为本地起别名，arity 按方法记录参数个数，默认 1。Rust 宿主可通过 Endpoint::grant() 导出已批准的方法及参数个数。不能将未绑定的 multiple 服务组直接装成单一对象。
- send 由宿主实现。request 需要等到收到对应的 response，cancel 只传达取消意图。传输层负责连接身份、帧长、断线处理与关联。currentCall() 在服务处理期间返回本次 requestId、signal 和可选的 deadline。
- 代理支持异步 JSON 服务。零参数对应 null，单个参数原样传递，多个参数按位置组成数组。业务参数后可另传 { signal, deadline }。跨进程对象身份、同步返回、生成器和 next 需要专用适配，不能改成异步服务后声称等价。
- 通道关闭时拒绝新请求，对已接收请求发送取消并等待结束。宿主应在处理器外等待 close，持续读取结束应答。禁止把取消消息当作已完成的确认。

## 同一 JS 运行环境中的调用

两个原版插件运行在同一环境时，优先使用 routeLocalServices 接入需要并发控制的异步方法。被调用的服务应已在父作用域中就绪。将同一提供方的多个方法交给同一个端点。以下代码中的 ctx、transport、consumer 由宿主传入。

~~~js
import { routeLocalServices } from '@plugin-sdk/cordis'

const route = await routeLocalServices(ctx, {
  local: { source: 'cordis', scopeId: 'app', revision: 2 },
  peer: { source: 'rust', scopeId: 'app', revision: 1 },
  inject: [{ key: 'skills', version: '1.0', methods: ['get'] }],
  send: frame => transport.exchange(frame),
})
// transport 将来自该 Rust 端点的回调和取消信号交给 route.receive。
try {
  await route.ctx.plugin(consumer)
  // 宿主在此驱动任务。consumer 沿用 ctx.skills.get(name, options)。
} finally {
  await route.close()
}
~~~

Rust 端用 AdmissionService 的 Remote 实现，绑定同一对端，按目标插件设置并发声明和产品预算。通道只转交一次性调用标识。收到有效的回调后，JS 使用原方法、原实参和调用方的 Cordis 配置执行。原对象、可选参数、异常及 undefined 均留在 JS 环境。最后一个实参为 AbortSignal 或含 signal 的普通选项对象时，取消也会传给通道。

中间服务通过 `this.ctx` 调用受管服务时，`inject` 配置取自声明该依赖的插件，`intercept` 保留本次调用的上下文。逐次准入和通道委托都在取得名额后解析当前服务实现。

只选用异步方法。作用域内同名服务只暴露已选方法。需要其他方法时，先核对完整接口，不能直接把依赖同步返回、生成器或长生命周期对象的整个服务换成异步代理。父服务撤销后原代理失效。宿主在新一轮挂载时重新取得 route.ctx。该路由不对已经保存的原服务对象施加限制。

## DSH 作用域事件索引

同一宿主中有大量独立作用域订阅同一主题时，可在创建宿主时指定需要加速的主题。宿主和插件必须加载同一个 @deepseek-ai/dsh-scope 实例。下例适用于 DSH 0.3.0-rc.4 和 Cordis 4.2.1。

~~~ts
import { createHost } from '@plugin-sdk/cordis'
import * as scope from '@deepseek-ai/dsh-scope'

const host = createHost({ scopedEvents: { scope, topics: ['session/event'] } })
// 后续仍通过 host.ctx 或 host.plugin 挂载原版插件。
~~~

仅为使用 DSH 原生 scopeTarget、监听器作用域在登记期间保持稳定、过滤器无副作用的通知启用。宿主先选取全局、无标签、本作用域和祖先作用域的候选监听器，再由 Cordis 执行原过滤器并生成回调快照。父级变更在下一次派发时生效。

该索引仅读取 Cordis 4.2.1 的监听登记表。原生模块和插件源码保持不变。普通 ctx.emit、Hook、非 DSH 接收对象、启用 internal/dispatch 观测的主题，以及监听器少于 8 个的场景沿用原生路径。已有宿主自行重写监听器顺序或过滤语义时，请保留默认的 createHost()。升级 Cordis 版本前须复核登记顺序及撤销规则。

## 可选的专用通道委托

当服务只供一个可信 JS 宿主使用，且所有消费方均可挂载在受管作用域下时，可由 Rust 一次性授予该宿主独占的通道额度。插件保持原有调用方式。下例中连接收发、身份校验和工作进程监督由产品宿主提供。

~~~ts
const route = await routeLocalServices(ctx, {
  local: workerIdentity,
  peer: kernelIdentity,
  grant: await connection.readGrant(),
  signal: connection.revokedOrDisconnected,
  release: receipt => connection.sendReceipt(receipt),
})
try {
  await route.ctx.plugin(consumer)
  await serveUntilStopped()
} finally {
  await route.close()
}
~~~

授权期间只保留一处排队。受管宿主签发的 `backpressure: true` 允许 JS 在原调用上等待发送，进入同一条 FIFO。`backpressured` 和 `peakBackpressured` 记录当前等待发送数和峰值，缓冲区内的请求数和字节数仍单独受限。route.load() 返回 running、queued、queuedBytes、三个对应峰值，以及 admitted、settled、rejected、cancelled、expired。取消或超时的运行中调用要到真正结束时才释放名额。请从处理器外执行 close，避免等待自己退出。宿主必须把撤回和断线都传给 signal。若工作进程无响应，监督端需确认进程退出后才能收回名额。

共享预算、多实例路由、跨宿主调用或需要 Rust 逐次审计时，继续使用逐次准入。授权拒绝、服务撤回和排队超限均不得退回到无管控的直接调用。插件在其他作用域持有的原对象、内部线程及自行发起的 I/O 不在代理范围内。

## 验证

源码包根目录的 README.md 给出可执行命令。examples/roundtrip.mjs 演示双向回调，examples/burst.mjs 用同一 Cordis 根下的真实插件验证并发上限。额外指定含 @deepseek-ai/dsh-skill 0.3.0-rc.4 的安装目录，还会调用官方技能服务。
