# 构建、加载与更新插件

以下步骤使用底座进程 `plugin-host` 的交互控制台。Shell 命令均在源码根目录执行。`status`、`load`、`remove` 等命令在宿主控制台中执行。空底座与常驻模式的启动方式见[底座进程入口](handbook-host.md#底座进程入口)。

## 5. 构建插件

### 准备构建环境

插件与宿主必须使用相同的目标平台和配套的 Rust 工具链。示例宿主运行于 GNU/Linux，进程内的动态库加载器需要读取 `/proc`，并依赖系统允许从 `memfd` 加载动态库。构建插件需要 Rust 1.98.1、系统链接器和 Python 3.9 或更高版本。

`PLUGIN_SDK_HOME` 指定运行目录。构建、安装和启动插件时应使用同一目录。首次使用源码包时，执行下列命令构建宿主、SDK 和示例契约。

```sh
export PLUGIN_SDK_HOME=target/dylib-lab
cargo fetch --locked
python3 sdk/interop/lab.py prepare
```

### 编译插件

宿主、SDK 和插件须使用匹配的 ABI。**同一套运行环境中新增契约和服务时，无需再次执行 `prepare`。**

| 开发目标 | 首次构建命令 | 包含内容 |
|---|---|---|
| 运行 `basic` 示例或 `check` 命令 | `python3 sdk/interop/lab.py prepare` | 宿主、SDK、示例契约库和示例插件。`basic` 中的 `caller` 使用示例库中的 `Flow` 契约。 |
| 开发自有插件 | `python3 sdk/interop/lab.py prepare --minimal` | 宿主和 SDK。业务契约随插件交付。 |

两种构建同时使用时，请分别设置 `PLUGIN_SDK_HOME` 目录，确保构建、安装与启动使用同一套宿主和 SDK。

`build` 仅编译指定插件一次，输出一个动态库和两份声明文件。构建端在独立进程读取本次编译生成的契约元数据，不调用 `apply`。仅对可信源码执行构建。`approve` 校验元数据和制品摘要，运行中的宿主在装载前独立核验制品。`build` 的第一个参数指定构建名称，`--src` 指定包含 `apply` 的入口文件，`--dist` 指定输出目录。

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

每次构建生成三个文件，交付时应保留同一次构建的全部文件。以 `echo-v1` 为例，输出目录 `target/basic/` 中包含：

| 文件 | 用途 |
|---|---|
| `echo-v1.so` | 动态库，包含编译后的插件实现。 |
| `echo-v1.plugin.json` | 插件清单，列出插件提供和使用的接口。 |
| `echo-v1.decl.json` | 包含插件声明，以及用于检查兼容性的 SDK 和共享契约标识。 |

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

先将 `profile.json` 复制到运行目录，再对每个构建版本执行 `approve`。该命令检查插件 ID 是否列入当前 profile，核对动态库的 SHA-256 摘要，并检查插件清单、接口声明、SDK 和共享契约。检查通过后，工具将文件安装到运行目录。安装操作不会启动插件。

以下命令适用于已审阅并在本地构建的示例。若只安装 `echo`，请在配置文件中仅保留 `echo` 条目，并将循环中的 `echo caller listener` 改为 `echo`。

```sh
profile="$PLUGIN_SDK_HOME/plugins/profiles/basic"
mkdir -p "$profile"
cp sdk/interop/profiles/basic/profile.json "$profile/profile.json"
for name in echo caller listener; do
  digest=$(sha256sum "target/basic/$name-v1.so") || break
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

更新插件实现时，继续使用 `build`、`approve` 和控制台的 `load`。只有宿主程序本身需要更新时，才执行以下命令。请使用原来的源码路径、工具链和构建目录，按下表确认环境变量。旧的独立宿主构建在此步骤需要 Python 3.11 或更高版本。

| 变量 | 默认路径 | 作用 |
|---|---|---|
| `PLUGIN_SDK_HOME` | `target/dylib-lab` | 指向已有的受信任运行目录，包含宿主、SDK、插件与审批记录。 |
| `PLUGIN_SDK_TARGET` | `target/dylib-build` | 指向当初执行 `prepare` 时使用的 Cargo 构建目录。如曾自定义路径，重建时沿用原值。 |

```sh
python3 sdk/interop/lab.py rebuild-host
```

该命令核对已安装 SDK 的编译器、制品摘要和本次构建的 ABI 库、共享标准库。校验通过后只替换磁盘上的 `plugin-host`。运行中的宿主仍使用原程序，需按正常流程停机再启动。校验失败时保留原程序，不会自动修改审批记录。

Rust 动态符号可能受构建路径和依赖版本影响。若 ABI 不匹配，应在新的运行目录执行 `prepare` 并重新构建、审核插件。不要将不同构建的 `.so` 和批准记录直接混用。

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
digest=$(sha256sum target/discovery/browser-v1.so)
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
digest=$(sha256sum target/discovery/echo-v1.so)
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
digest=$(sha256sum target/basic/echo-v2.so)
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
