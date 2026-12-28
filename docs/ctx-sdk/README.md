# AIOS 插件开发规范 · ctx 与插件 SDK

常驻与动态库 Rust 插件通过 `ctx.instances` 和 `ctx.at` [发现并调用实例](distributed-routing.md)，需要等待时使用 `ctx.watch_instances`。插件决定选路策略，需要续接同一任务时可通过 [`ctx.affinity`](ctx.md#ctx.affinity) 查询归属。[Bridge 内置节点发现](distributed-routing.md#用标准宿主按-profile-启动)，在 Profile 中选择固定清单或 Kubernetes。需要跨底座保持实例绑定时，可按需启用 [Bridge 内置绑定管理](distributed-routing.md#bridge-内置绑定管理)。

**ctx 是插件使用内核能力的统一入口。** 插件通过 ctx 获取依赖、登记服务、收发事件和管理资源。SDK 向开发者提供插件入口、服务与事件类型、调用接口和打包工具。宿主负责选择服务实现、校验权限，并在插件停用时撤回登记。

## 1. AIOS 插件接口与 DSH 兼容

**Rust 插件统一使用 `plugin-sdk`。** 内置插件和动态库插件均通过 `ctx` 登记、查询和调用服务。以[内置示例](quickstart.md)的同步服务为例，按契约查询用 `ctx.get(MemoryService)?`，已声明启动依赖时可直接调用 `ctx.memory().search(query)?`。[动态库按需查询](handbook-runtime.md#按需查询服务)也支持按名称写 `ctx.get("memory")?`。

首次开发动态库，运行 `kernel new greeting` 和 `kernel dev greeting`，在另一终端执行 `kernel call greeting greet '"Ada"' --dev`。参见[第一个动态库插件](handbook-plugins.md#第一个动态库插件)。

在 `#[plugin]` 入口或内联模块中把服务或事件放在第一个参数，例如 `ctx.provide(MemoryService, store)?`、`ctx.inject([MemoryService], apply)?` 和 `ctx.on(Recall, handler)?`。共享契约负责类型检查。回调可以拆到[其他文件](dylib-api.md#拆出回调与辅助函数)。多个插件可以用一条 [`kernel dev` 命令启动](handbook-runtime.md#同时调试多个插件)。

| 接入方式 | 开发者使用的接口 | 要求 |
|---|---|---|
| AIOS 原生插件（新开发） | `plugin-sdk` 的 `Ctx`、契约声明、服务客户端和事件类型 | 用 AIOS 接口编写插件；`apply`、`inject`、`provide`、`on`、`emit` 等采用熟悉的命名和语义，不要求导入 Cordis |
| AIOS 原生扩展（按需使用） | 受管并发、具名服务、任务作用域等 | 可以定义 DSH 没有的能力；不改变基础调用的参数，不让不需要这些能力的插件承担额外配置 |
| 现有 DSH 插件（兼容接入） | 原插件及其既有 Cordis 接口，通过适配层运行 | 在已覆盖的范围内不改源码、不新增必填字段；对照原有服务、事件、Hook、错误及撤销行为。原来依赖 Cordis timer 的插件保留原接法 |

- **调用方照常写。** 宿主启用并发控制后，仍通过 AIOS `Ctx` 上的原服务方法、原业务参数调用，不必申请名额、提交任务或传入调度对象。
- **provider 按需声明。** 并发和副本是 AIOS 原生能力。动态库异步服务和监听默认共用自适应并发额度。需要互斥时用 `Scheduling::SINGLE`，队列、预算、超时和副本范围由产品宿主配置。
- **原生接口和兼容层分别验收。** AIOS 原生插件验证契约、热装和调度；现有 DSH 插件验证结果、错误、Hook 顺序与短路以及撤销是否等价。兼容层不把同步方法或 Hook 悄悄改成异步，也不把跨进程对象身份和借用的 `next` 算作透明兼容。跨进程服务按[通信协议](protocol.md)返回结构化错误。

开发 Rust 插件请从[统一的 plugin-sdk 入口](handbook-plugins.md)开始。可选择[内置构建](quickstart.md)或[动态库构建](handbook-runtime.md)，条件见[接口范围](dylib-api.md)。本地试运行动态库插件可用 [`kernel dev`](handbook-runtime.md#本地开发与热加载)。调用运行期间新增的服务，参见[按名发现示例](handbook-runtime.md#已运行的插件如何调用新服务)。接入已有 DSH/JS 插件时，参见[兼容范围](compatibility.md)与 [@plugin-sdk/cordis 适配层](../../sdk/cordis/README.md)。

## 2. 插件如何使用 ctx


插件是可装配的软件单元。宿主每挂载一次插件，就为这次挂载建立独立的生命周期。插件启动后形成运行实例。作用域决定该实例可以使用哪些服务、配置和权限。多个实例可以共享服务，也可以为同一个服务键分别绑定实现。

- **启动**　插件用 inject 声明启动依赖。在 apply(ctx, config) 中通过 ctx.provide 登记服务，通过 ctx.on 登记监听器，通过 ctx.effect 登记资源清理动作。
- **调用**　调用方按原服务键调用方法。SDK 和适配层关联本次调用的身份、时限和取消信号。多次调用可以共用同一实例，各自的请求信息相互独立。
- **局部启停**　只有部分功能依赖某项服务时，通过 ctx.inject 登记该功能。依赖撤回时，宿主只清理这部分功能的登记。依赖恢复时重新激活。
- **停用**　宿主撤回该实例登记的服务、监听器及子插件，等待相关清理结束。依赖这些服务的插件按依赖范围停用，其余插件继续运行。

## 3. 从声明服务到调用服务

### 3.1 使用 plugin-sdk 开发原生插件

以下示例使用 `plugin-sdk` 的内置构建模式。[共享契约包](rust-sdk.md#21-共享契约包)将 TextNormalizerService 绑定到 text.normalize。宿主向处理函数传入本次调用的 ctx。通过该 ctx 取得的客户端已关联本次调用，调用 run 时只传原参数 text。

```rust
use plugin_sdk::prelude::*;

fn manifest() -> Manifest {
    Manifest::new("text-index")
        .provide::<TextIndexService>(0)
        .inject::<TextNormalizerService>(0)
        .emits::<TextIndexed>()
}

impl TextIndex for Indexer {
    async fn prepare(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String> {
        let result = ctx.text_normalizer().run(text).await?;
        ctx.emit::<TextIndexed>(&result)?;
        Ok(result)
    }
}
```

text_normalizer() 使用契约中登记的服务键。TextIndexed 对应事件 text/indexed。SDK 将该事件写入[示例清单](manifest.md#21-生成结果)的 emits。插件启动时通过 ctx.provide 登记 Indexer，详见[完整插件入口](rust-sdk.md#22-插件声明与实现)。

### 3.2 接入现有 DSH/Cordis 插件（兼容对照）

这一节演示兼容层接入的原有写法，不是新建 AIOS 插件的入口。示例中，text-normalizer 提供 text.normalize，text-index 提供 text.index 并依赖 text.normalize。两个服务键中的点均为名称的一部分。将四个 TypeScript 文件放在同一目录，使用 ESM、NodeNext 和 @deepseek-ai/cordis 4.2.1 编译，运行编译后的 main.js。

#### 3.2.1 共享类型声明 contract.ts

```ts
import type {} from '@deepseek-ai/cordis'

declare module '@deepseek-ai/cordis' {
  interface Context {
    'text.normalize': { run(text: string): Promise<string> }
    'text.index': { prepare(text: string): Promise<string> }
  }
  interface Events {
    'text/indexed'(text: string): void
  }
}
```

#### 3.2.2 提供服务 normalizer.ts

```ts
import type { Context } from '@deepseek-ai/cordis'
import type {} from './contract.js'

export const name = 'text-normalizer'
export const provide = 'text.normalize'

export function apply(ctx: Context) {
  ctx.provide('text.normalize', {
    async run(text: string) {
      return text.trim()
    },
  })
}
```

#### 3.2.3 依赖并调用服务 indexer.ts

```ts
import type { Context } from '@deepseek-ai/cordis'
import type {} from './contract.js'

export const name = 'text-index'
export const inject = ['text.normalize']
export const provide = 'text.index'

export function apply(ctx: Context) {
  ctx.provide('text.index', {
    async prepare(text: string) {
      const result = await ctx['text.normalize'].run(text)
      ctx.emit('text/indexed', result)
      return result
    },
  })
}
```

provide 声明插件提供的服务名，ctx.provide 登记可调用的对象。inject 决定插件何时可以启动。调用方通过服务方法取得结果，通过事件接收通知，两者的返回规则分别由服务契约和事件契约规定。

#### 3.2.4 挂载与撤回 main.ts

```ts
import { Context } from '@deepseek-ai/cordis'
import * as normalizer from './normalizer.js'
import * as indexer from './indexer.js'

const ctx = new Context()
const off = ctx.on('text/indexed', text => console.log(text))
const provider = ctx.plugin(normalizer)
const consumer = ctx.plugin(indexer)
try {
  await provider
  await consumer
  const index = ctx.get('text.index')
  if (!index) throw new Error('text.index unavailable')
  await index.prepare('  AIOS  ')
} finally {
  off()
  await consumer.dispose()
  await provider.dispose()
}
```

以上代码输出 AIOS。入口使用 ctx.get 检查服务是否可用。await 等待当前加载过程结束，依赖尚未满足时，挂载仍可能处于等待状态。

## 4. 规范索引

[开发者文档（单文件 HTML）](developer.html)包含[插件开发](handbook-plugins.md)、[构建与加载](handbook-runtime.md)、[宿主与跨进程接入](handbook-host.md)，以及 [SDK 接口](sdk.md)、[ctx 运行时上下文](ctx.md)、[内置 Rust 插件接口](release-api.md)和[动态库插件接口](dylib-api.md)。修改 `handbook-*.md`、接口参考或示例源码后，在仓库根目录运行 `python3 verification/build-developer-html.py` 重新生成。构建依赖 `markdown-it-py` 和 `beautifulsoup4`。

| 文档 | 查阅内容 |
|---|---|
| [Rust 插件开发与 profile 装配](plugin-tutorial.md) | 定义契约、审批制品、装配服务、在线换版与挂接 Hook |
| [跨进程装配与远程 Hook](bridge-guide.md) | 启动工作进程、配置重载、远程 `next()` 与协议选择 |
| [SDK 接口参考](sdk.md) | 契约、插件入口、宿主装配、调度、通信和跨节点接口 |
| [ctx 运行时上下文](ctx.md) | SDK 上下文在各阶段的接口：作用域、服务、注入、事件、任务、清理和日志 |
| [动态库插件接口](dylib-api.md) | 动态库装载方式下的接口子集、事件和 Hook 签名、宿主装载和能力边界 |
| [内置 Rust 插件接口](release-api.md) | 与宿主一起编译的插件接口、宏、清单和调用约束 |
| [JS/TS 宿主](../../sdk/cordis/README.md) | 原版 DSH 插件挂载、同宿主受管调用、双向服务代理 |
| [实例发现与定向调用](distributed-routing.md) | 按 Profile 装配跨节点服务，使用 ctx 发现实例、传递身份和续接任务 |
| [跨进程与跨设备装配](../../bridge/README.md) | 用 bridge-node 配置节点和语言运行时、发现服务、远程装卸、多跳调用及断开重连 |
| [独立外部协议适配器](../../bridge/compat5/README.md) | 按需添加的 Protocol 5 服务互通驱动，原生节点无需引入 |
| [节点协议 bridge/1](node-link.md) | 节点认证、目录、装配回执、S3 数据帧、事件和回调 |
| [兼容范围](compatibility.md) | Cordis 原版行为、Rust 对应写法及移植限制 |
| [插件并发控制](channels.md) | 单实例声明、产品授权、排队、拒绝与取消 |
| [Rust SDK 与 manifest 接口基线](rust-sdk.md) | 开发入口、共享契约、Rust 声明到清单字段的映射及原型验收条件 |
| [ctx 与 SDK 接口](developer-api.md) | 插件入口、依赖、服务、作用域、事件、Hook、清理及 Rust 接口 |
| [插件描述文件与运行配置](manifest.md) | 插件元数据、服务与依赖、兼容读取、可选配置 |
| [跨进程服务调用与错误处理](protocol.md) | 调用信封、截止时间、取消确认和错误 |
| [构建、发布与兼容](distribution.md) | SDK 交付、制品、装配校验和升级 |
| [现有 Rust 接口使用指南](native-guide.md) | 内置组件和动态库接入示例 |
| [并发、路由与生命周期](runtime.md) · [并发接口与配置规划](scheduling-api.md) | 宿主侧设计资料，插件接入无需使用专门的线程或任务提交接口 |

## 5. 上游基线

采用 [DSH v0.3.0-rc.4](https://github.com/deepseek-ai/deepseek-harness/releases/tag/dsh-v0.3.0-rc.4) 候选发布版作为兼容对照，提交 22a53e17f6b4c38096bfa655da76c46f2f9887b3。DSH 适配层对照 [@deepseek-ai/cordis 4.2.1](https://github.com/deepseek-ai/deepseek-harness/tree/dsh-v0.3.0-rc.4/vendor/cordis/src)，可选定时器对应 [@deepseek-ai/cordis-plugin-timer 1.3.1](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/timer/src/index.ts)。DSH 版本、插件框架版本、AIOS 规范版本分别管理。

本规范的 SDK 面向插件开发。DSH 的 [进程外 SDK](https://github.com/deepseek-ai/deepseek-harness/tree/dsh-v0.3.0-rc.4/packages/sdk) 用于客户端通过 JSON-RPC 驱动 Harness，单独维护。宿主与插件的匹配要求见[版本兼容](distribution.md#5-版本兼容)。
