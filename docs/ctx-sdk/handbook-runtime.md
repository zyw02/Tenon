# 构建、加载与更新插件

以下步骤使用底座进程 `plugin-host` 的交互控制台。Shell 命令均在源码根目录执行。`status`、`load`、`remove` 等命令在宿主控制台中执行。空底座与常驻模式的启动方式见[底座进程入口](handbook-host.md#底座进程入口)。

## 5. 构建插件

### 准备构建环境

插件和底座可以在不同机器上从源码独立构建。双方使用同一版 SDK 源码、依赖锁文件、Rust 1.98.1 和相同的目标平台，系统链接器及运行库须兼容。各自选择源码目录、Cargo 缓存和输出目录，无需容器或共享文件系统。

构建工具需要 Python 3.9 或更高版本。构建插件时优先使用 Rust 工具链自带的 `rust-objcopy`，缺少时使用 `llvm-objcopy` 或 GNU `objcopy`。GNU/Linux 宿主需要读取 `/proc`，并允许从 `memfd` 加载动态库。`PLUGIN_SDK_HOME` 只指定本机使用的 SDK 和运行目录。下面的 `basic` 示例使用完整构建。

```sh
export PLUGIN_SDK_HOME=target/dylib-lab
cargo fetch --locked
python3 sdk/interop/lab.py prepare
python3 sdk/interop/lab.py sdk-id
```

### 不同单位独立构建

双方首次准备环境时按用途选择同一条构建命令。`prepare` 会初始化运行目录和默认 profile。已部署的底座只需查询现有 SDK 标识，**新增插件、契约或服务时无需重新执行 `prepare`**。

| 开发目标 | 首次构建命令 | 包含内容 |
|---|---|---|
| 运行 `basic` 示例或 `check` 命令 | `python3 sdk/interop/lab.py prepare` | 宿主、SDK、示例契约库和示例插件。`basic` 中的 `caller` 使用示例库中的 `Flow` 契约。 |
| 开发自有插件 | `python3 sdk/interop/lab.py prepare --minimal` | 宿主和 SDK。业务契约随插件交付。 |

各自在本机执行 `python3 sdk/interop/lab.py sdk-id`。工具会核对本机库文件并输出兼容标识。标识相同即可继续交付，插件的服务契约、授权及系统依赖仍需在目标机核验。两种构建模式共存时，用不同的 `PLUGIN_SDK_HOME` 分开存放。

| 环节 | 插件开发机 | 底座所在机器 |
|---|---|---|
| 准备 | 获取相同源码，运行 `cargo fetch --locked` 和所选的 `prepare` 命令 | 首次部署时按相同方式准备，已有环境直接查询 `sdk-id` |
| 交付 | 运行 `build`，交付对应版本的整个目录 | 将目录放在本机接收目录，核对审核记录中的动态库摘要 |
| 装配 | 无需访问目标机的配置和审批记录 | 在 profile 中登记插件，执行 `approve`，再在运行中的控制台执行 `load` |

**标识不同如何排查。** 比对两端运行目录中 `compiler.json` 的编译器、共享标准库、ABI、SDK 和示例契约摘要。先确认源码版本、目标平台、构建模式和依赖锁文件，再核对链接器与系统库。构建工具会统一 SDK 记录的本地路径，并在链接 ABI 库时排除编译器写入的版本注释。最终仍逐项核对库文件的完整摘要。不要通过编辑清单或复制批准记录强行安装。若系统工具链存在差异，可在与目标底座配套的 SDK 上只编译该插件。

### 编译插件

`build` 只编译目标插件。第一个参数指定构建名称，`--src` 指定包含 `apply` 的入口文件，`--dist` 指定输出根目录。工具在独立进程中加载本次构建的动态库并读取声明，不调用 `apply`。只构建可信源码。

**仅构建 provider**：将 `api.rs` 和 `echo.rs` 放在 `sdk/interop/basic/` 下，执行以下命令。编译器根据 `echo.rs` 中的 `mod api;` 自动引入 `api.rs`。

```sh
python3 sdk/interop/lab.py build echo-v1 \
  --src sdk/interop/basic/echo.rs --dist target/basic
```

**运行完整示例**：第 7 节的控制台操作需要 `echo`、`caller` 和 `listener` 三个插件，可执行以下命令分别构建。`caller.rs` 和 `listener.rs` 还会引用同目录下的 `events.rs`。

```sh
for name in echo caller listener; do
  python3 sdk/interop/lab.py build "$name-v1" \
    --src "sdk/interop/basic/$name.rs" --dist target/basic || break
done
```

### 交付构建文件

**每个版本交付一个目录，内含两个文件。** 例如，开发机将 `target/basic/echo-v1/` 整个目录交给集成方。不同版本使用不同的构建名称，清单互不覆盖。

```text
echo-v1/
├── echo-v1.so
└── plugin.json
```

| 文件 | 用途 |
|---|---|
| `echo-v1.so` | 动态库，包含编译后的插件实现。 |
| `plugin.json` | 由插件声明自动生成。公开字段列出服务、依赖、事件及 Hook。`dylib` 字段保存动态库摘要、兼容信息与装载所需的接口签名。 |

插件作者只在源码中声明一次。构建工具将[清单摘要](manifest.md#13-动态库交付清单)写入动态库，安装时检查两者是否配套。请保留原文件，勿在构建后修改清单或剥离动态库中的节。目标机自行维护 `profile.json` 和安装批准记录。两者均不随插件交付。

## 6. 配置并安装插件

### 配置启动项

示例宿主使用一个 `profile.json` 文件保存一组插件的启动配置，这组配置称为 profile。以下 `basic` 配置指定宿主启动时加载 `echo` 和 `caller`，并允许在运行期间手动加载 `listener`。

[profile.json](../../sdk/interop/profiles/basic/profile.json)

`id` 标识插件，`name` 指定该插件使用的动态库。例如，`id` 为 `echo`、`name` 为 `echo-v1` 时，宿主将为插件 `echo` 加载 `echo-v1.so`。更换动态库时保留 `id`，只修改 `name`。服务键 `example.echo` 由服务契约定义，不用于指定插件或文件。

| 字段 | 说明 |
|---|---|
| `id` | 必填。与源码中 `#[plugin(name = …)]` 的值一致，在同一个 profile 中不能重复。 |
| `name` | 必填。使用 `build` 指定的构建名称，不含 `.so` 后缀。 |
| `disabled` | 默认为 `false`。设为 `true` 时，宿主启动时跳过该插件，仍允许手动加载。 |
| `config` | 传给插件的配置。`ctx.config_text()` 读取文本，对象和数组以 JSON 文本传入。 |
| `discover` | 调用方获准按名发现的增量服务。支持完整键 `["example.echo"]` 和命名空间 `["example.*"]`。默认关闭，最多 64 项，每项最多 128 字节，不能使用单独的 `*`。 |
| `groups` | 调用方声明的服务组。示例 `[{"service":"format","name":"steps","members":["b","a"]}]` 指定按 b、a 的顺序取得客户端。 |
| `owner` | 独立子插件的父插件 ID。须指向同一 profile 中的插件，禁止循环归属。省略时该插件为根插件。 |
| `scheduling` | 可选。产品指定并发、缓冲和超时预算。未指定时，含异步服务或异步监听的 SDK 插件默认自适应调节。插件显式指定的 `single` 始终生效。详见[插件并发控制](channels.md)。 |

若要让一个插件控制另一个独立动态库的启停，可为子插件设置 `owner`。以下示例授权 `parent` 管理 `memory`。

~~~json
[
  {"id": "parent", "name": "parent"},
  {"id": "memory", "name": "memory", "owner": "parent"}
]
~~~

宿主先登记子插件的服务和依赖。父插件通过 `ctx.child("memory")` 获取管理句柄，在调用期间请求挂载。父插件停用后，子插件不会自动转成根插件。管理授权与服务访问权限分别校验。需要读取记忆服务时，父插件还应声明可选依赖或获得 `discover` 授权。

### 校验并安装插件

在目标机上，`--dist` 指向包含各版本目录的接收目录。例如收到 `inbox/echo-v1/plugin.json` 和 `inbox/echo-v1/echo-v1.so` 后，将 `echo` 登记到 `basic` profile，并用独立审核记录中的 SHA-256 执行安装。

```sh
python3 sdk/interop/lab.py --profile basic approve echo-v1 \
  --dist inbox --sha256 "$APPROVED_SHA256"
```

`approve` 核对动态库与清单的摘要、SDK 兼容信息及插件 ID 授权，由本机宿主根据声明重新生成公开字段并逐项核对。通过后才安装并生成本机批准记录。安装期间不运行交付的插件。目标机已有配套运行目录时，查询标识和安装插件只需 Python 与本机宿主，无需 Rust 工具链。已启动的控制台可执行 `load echo-v1`，新启动的宿主按 profile 选择插件。

以下命令适用于已审阅并在本地构建的示例。若只安装 `echo`，请在配置文件中仅保留 `echo` 条目，并将循环中的 `echo caller listener` 改为 `echo`。

```sh
profile="$PLUGIN_SDK_HOME/plugins/profiles/basic"
mkdir -p "$profile"
cp sdk/interop/profiles/basic/profile.json "$profile/profile.json"
for name in echo caller listener; do
  digest=$(sha256sum "target/basic/$name-v1/$name-v1.so") || break
  python3 sdk/interop/lab.py --profile basic approve "$name-v1" \
    --dist target/basic --sha256 "${digest%% *}" || break
done
```

**安装外部插件时**，`--sha256` 的值必须来自独立可信的审核记录。直接对收到的文件计算摘要，无法确认该文件是否为审核通过的版本。动态库加载后与宿主进程拥有相同的权限。

## 7. 启动宿主并验证调用

使用 `basic` 配置启动宿主控制台：

```sh
python3 sdk/interop/lab.py --profile basic console
```

宿主按服务依赖关系安排启动顺序，不要求开发者按顺序排列配置项。示例中，`caller` 声明了 `inject(EchoService)`，因此宿主会等到 `echo` 注册服务后再调用 `caller` 的 `apply`。

`status` 返回的 `selected` 列出宿主当前选择的插件和构建版本，其中可能包含仍在等待依赖的插件。确认服务是否可用，还需实际调用服务并检查结果。

### 检查服务和监听器

`services` 列出当前宿主作用域内已就绪的增量服务。用 `call example.echo send "hello"` 可直接调用新服务。`stats` 和 `action` 是完整示例为 `Flow` 提供的专用命令。

| 命令 | 预期结果 |
|---|---|
| `status` | `selected` 中包含 `echo` 和 `caller`，不包含 `listener`。 |
| `stats` | 返回 `hello`，说明 `caller` 能够调用 `echo`。 |
| `action 42` | 返回 `42`。此时尚未注册 Hook 处理器，调用方执行默认操作。 |
| `load listener-v1` | 加载监听插件，注册 `Ping` 和 `Wrap` 的回调。 |
| `action 42` | 监听器向标准错误流写入 `ping: 42`，调用结果为 `[42]`。 |
| `action 0` | 返回 `skip`，不执行 `Echo::send`。 |

### 检查卸载和依赖恢复

`load` 接受构建名称，`remove` 接受插件 ID。继续在同一控制台中执行以下命令，观察卸载监听器和卸载必需服务对调用方的不同影响。

| 命令 | 预期结果 |
|---|---|
| `remove listener`，再输入 `action 42` | 返回 `42`。卸载监听插件后，调用方恢复默认行为。 |
| `remove echo`，再输入 `stats` | 返回 `flow unavailable`。`caller` 缺少必需服务，暂时无法处理请求。 |
| `load echo-v1`，再输入 `stats` | 返回 `hello`。宿主自动重新启动 `caller`，无需再次手动加载。 |

## 8. 在运行期间新增服务或替换实现

### 本次变更需要编译什么

| 变更 | 需要构建 | 运行中的宿主和其他插件 |
|---|---|---|
| 新增服务，已有通用调用方获授权 | 仅新提供方 | 无需重编，下一次调用可发现新服务 |
| 首次在业务代码中写 `ctx.echo().send(...)` | 新增强类型调用的插件。已有提供方可直接复用 | 未引用该接口的插件和宿主无需重编 |
| 仅修改服务实现，接口不变 | 仅变更的提供方 | 调用方沿用原契约 |
| 为现有主题增加监听或 Hook | 仅新增的监听插件 | 发布方无需重编 |
| 新定义事件或 Hook | 编写或修改相应声明的发布方、订阅方 | 无关插件和已启用增量契约的宿主无需重编 |
| 切换已批准的实现、移除后恢复、修改发现授权 | 无 | 操作控制台或调整 profile 后重新加载相关插件 |
| 仅更新宿主程序，ABI 库完全一致 | 仅重建宿主程序 | 保留已批准的插件、SDK 与 profile，重启宿主后新程序生效 |
| Rust 工具链或底层 ABI 变化 | 重新构建匹配的宿主、SDK 和动态库 | 按整套运行环境升级 |

### 只更新宿主程序

仅当宿主程序本身需要更新时执行 `rebuild-host`。工具按已安装 SDK 的构建规则生成候选程序，保留现有插件和配置。常规插件换版只需 `build`、`approve` 和 `load`。

| 变量 | 默认路径 | 作用 |
|---|---|---|
| `PLUGIN_SDK_HOME` | `target/dylib-lab` | 指向已有的受信任运行目录，包含宿主、SDK、插件与审批记录。 |
| `PLUGIN_SDK_TARGET` | `target/dylib-build` | 指定本机的 Cargo 构建缓存，可与插件开发机不同。 |

```sh
python3 sdk/interop/lab.py rebuild-host
```

该命令核对已安装 SDK 的编译器、制品摘要和本次构建的 ABI 库、共享标准库。校验通过后只替换磁盘上的 `plugin-host`。运行中的宿主仍使用原程序，需按正常流程停机再启动。校验失败时保留原程序，不会自动修改审批记录。

如确需升级底层 ABI，应在独立运行目录执行 `prepare` 并重新构建、审核插件。保留原环境以便回退。

### 新插件如何调用后装入的服务

宿主可以在没有业务插件和业务契约的情况下启动。以自定义的 `memory` 服务为例，先装入提供方 `memory`，再开发调用方 `reader`。两者只需共享 `memory_api.rs` 中的接口定义，宿主和其他插件无需引用或重新编译。

`reader` 导入 `MemoryService` 和 `MemoryExt`，在 `#[plugin]` 中声明 `inject(MemoryService)`，即可在服务方法中写 `ctx.memory().search(query).await?`。`memory()` 由契约宏在编译 `reader` 时生成。撤下 `memory` 后，宿主暂停 `reader`，服务恢复时自动重新启用它。

源码包中的 `sdk/interop/basic/` 包含 `memory_api.rs`、`memory.rs` 和 `reader.rs`。在源码根目录执行下列命令即可运行这个示例。`prepare --minimal` 只需在准备宿主环境时执行一次。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/dylib-minimal"
cargo fetch --locked
python3 sdk/interop/lab.py prepare --minimal
python3 sdk/interop/late_memory.py
~~~

### 动态启停记忆召回

沿用上一节的最小宿主。在同一终端运行 `python3 sdk/interop/scoped_memory.py`。这次先装入 `reader`，再装入、撤下并重新装入 `memory`。脚本在每一步都发起相同的查询，并检查宿主进程、`reader` 实例编号和动态库映射。

| 操作 | 查询结果 | 记忆召回 Hook |
|---|---|---|
| 仅装入 `reader` | `basic` | 等待记忆服务 |
| 装入 `memory` | `AIOS` | 开始处理查询 |
| 撤下 `memory` | `basic` | 自动撤销 |
| 重新装入 `memory` | `AIOS` | 重新启用 |

`basic` 是示例插件自行定义的默认结果。底座只管理依赖和登记，不处理记忆查询的业务逻辑。将以下两个文件放在同一目录，编译入口为 `scoped_reader.rs`。

[记忆服务契约](../../sdk/interop/basic/memory_api.rs)

[调用方与召回 Hook](../../sdk/interop/basic/scoped_reader.rs)

### 已运行的插件如何调用新服务

以下示例先运行通用调用插件 `browser`，再单独构建并装入 `echo`。`browser` 的源码不含 `Echo`、`example.echo` 或 `send` 的定义。服务键、方法名和参数由请求提供。部署方只授权它访问 `example.*` 下的服务。

**第一步，准备独立的示例目录。** 下面的摘要计算只适用于已审核的本地示例源码。使用外部制品时应核对发布方经独立审核提供的摘要。

```sh
export PLUGIN_SDK_HOME="$PWD/target/dylib-discovery"
cargo fetch --locked
python3 sdk/interop/lab.py prepare --minimal
python3 sdk/interop/lab.py build browser-v1 --src sdk/interop/basic/browser.rs --dist target/discovery
digest=$(sha256sum target/discovery/browser-v1/browser-v1.so)
python3 sdk/interop/lab.py --profile discovery approve browser-v1 --dist target/discovery --sha256 "${digest%% *}"
python3 sdk/interop/lab.py --profile discovery console
```

`prepare` 已复制下列配置到 `$PLUGIN_SDK_HOME/plugins/profiles/discovery/profile.json`。`echo` 的配置只预留可手动加载的插件 ID，未提供服务契约。新插件 ID 也可以在宿主启动后写入当前 profile 再审批。

[profile.json](../../sdk/interop/profiles/discovery/profile.json)

保持控制台运行，输入 `call demo.browser describe "example.echo"`。此时 `echo` 尚未装入，`ctx.get("example.echo")` 返回 `None`，示例插件据此报告 `service unavailable`。

**第二步，在另一终端新增服务。** 从同一源码根目录执行。`echo.rs` 中的 `mod api;` 会将服务契约编入新插件，无需更改宿主或 `browser`。

```sh
export PLUGIN_SDK_HOME="$PWD/target/dylib-discovery"
python3 sdk/interop/lab.py build echo-v1 --src sdk/interop/basic/echo.rs --dist target/discovery
digest=$(sha256sum target/discovery/echo-v1/echo-v1.so)
python3 sdk/interop/lab.py --profile discovery approve echo-v1 --dist target/discovery --sha256 "${digest%% *}"
```

**第三步，回到原控制台逐行执行。**

| 控制台命令 | 预期结果 |
|---|---|
| `load echo-v1` | 新增 `echo`，`browser` 仍为原实例 |
| `call demo.browser invoke ["example.echo","send","hello"]` | `{"result":"hello"}`，请求由原有 `browser` 通过自己的 `ctx` 发起 |
| `call demo.browser describe "example.echo"` | 可见版本 `1.0`、方法 `send`、参数个数和签名 |
| `remove echo` | 停止并卸载 `echo` |
| `call demo.browser invoke ["example.echo","send","hello"]` | `service unavailable`，已撤回的服务对新调用不可见 |
| `load echo-v1` | 不编译任何代码即可恢复 |
| `stop` | 退出本示例的宿主 |

`services` 和 `call` 是受信宿主的本地管理命令。插件使用自己的 `ctx`，无权直接读取宿主全量目录。示例 `browser` 允许转发请求，实际产品还应限制调用来源、业务方法及参数，避免把它直接暴露给不受信用户。

**授权与生命周期。** `discover` 只允许当前作用域中已就绪的增量服务，默认关闭。`example.*` 不匹配 `examples.secret`。单项精确授权优先选用 `["example.echo"]`。调整已加载调用方的授权时，先执行 `remove browser`，再执行 `load browser-v1`。只改配置文件不会立即撤权。新调用按新装配查找服务，在途调用沿已接纳的装配完成。

### 通用调用方源码

`invoke` 直接通过 `ctx.get(key)?` 取得当前调用的服务代理，再用 `call(method, payload)` 发起调用。已知方法和参数时可直接调用，无需预先查询目录或读取契约。调用沿用底座的并发控制、载荷计量和生命周期管理。

示例还为目录工具提供两个独立操作。`describe` 读取方法和版本。`list` 使用 `plugin_sdk::discovery::keys(ctx)` 列出 `discover` 授权范围内已就绪的增量服务。该列表不含已声明的依赖，不能用它判断 `ctx.get(key)` 能否成功。需要查看宿主目录时使用管理命令 `services`。

[browser.rs](../../sdk/interop/basic/browser.rs)

通用调用方可以转发运行时数据。若需增加业务判断、改变参数含义或触发新的 Hook，仍需在调用方实现相应逻辑。

### 替换实现并回退版本

本节使用第 7 节的 `basic` 示例及其运行目录。只修改方法实现时，保持插件 ID 和接口声明不变，为每个版本指定独立的构建名称，便于回退。

将 `sdk/interop/basic/echo.rs` 复制为同目录下的 `echo_v2.rs`，把 `Ok(text)` 改为 `Ok(text.to_uppercase())`。保持控制台运行，在另一终端进入 SDK 根目录，设置相同的 `PLUGIN_SDK_HOME`，然后构建并安装新版本：

```sh
python3 sdk/interop/lab.py build echo-v2 \
  --src sdk/interop/basic/echo_v2.rs --dist target/basic
digest=$(sha256sum target/basic/echo-v2/echo-v2.so)
python3 sdk/interop/lab.py --profile basic approve echo-v2 \
  --dist target/basic --sha256 "${digest%% *}"
```

回到原控制台，执行以下命令：

| 命令 | 预期结果 |
|---|---|
| `load echo-v2`，再输入 `stats` | 返回 `HELLO`。新请求由新版本处理。 |
| `load echo-v1`，再输入 `stats` | 返回 `hello`。服务已回退到原版本。 |
| `stop` | 停用插件并退出宿主。 |

切换版本时，已开始的调用由原版本继续处理。如果新版本启动失败，原版本继续提供服务。`load` 和 `remove` 只改变当前进程的运行状态。要让更新在下次启动时生效，还需修改 `profile.json` 中的 `name` 或 `disabled`。

**契约约束**　示例宿主要求同一服务键的版本、方法与签名一致，同一事件主题的类型、派发方式和 Hook 阶段一致。卸载插件后仍保留契约登记。
