# 多插件共享服务的并发验证

[对照结果](../../../research/concurrency/shared-services.md) · [SDK 调用示例](src/main.rs) · [连续请求](src/sustain.rs) · [调度对照](../managed_calls.rs) · [两版对照与复核](compare.py)

## 工作负载

`titles` 和 `search` 是分别注册、装配和授权的两个 Rust 插件。前者提取文档标题，后者检索正文行。二者都通过 SDK 生成的 `ctx.documents().read(id)` 访问第三个插件 `store`。每项请求顺序读取四篇文档，逐项核对预期内容、实例编号与实际调用总数。常规负载下，插件不创建线程，也不主动获取信号量。过载用例单独设置闸门以确定性地占满队列。

| 模式 | 文档服务 | 观察重点 |
| --- | --- | --- |
| serial | 1 个实例，1 个名额，内存取数 | 多个插件争用同一串行服务 |
| cache | 1 个实例，最多 8 个名额，内存取数 | 无须排队时的调用开销 |
| keyed | 8 个串行实例，每个逻辑客户端持有独立的路由凭据 | 同一凭据是否始终落到同一个实例 |
| file | 8 个无状态串行实例，Tokio 读取真实文件 | 文件读取、执行器唤醒和名额交接 |
| skew | 同 serial，两路请求数之比为 99 比 1 | 单独检查请求较少的插件 |
| overload | 8 个串行实例，64 个等待位置，每项只读一次 | 暂停处理直到本批全部到达，核对拒绝数、释放后排空和下一次请求 |

每个进程准备 256 篇约 1 KiB 的文档。文件在本地临时目录中创建，读操作可能命中系统页缓存。对照使用相同数据、同一份插件代码和宿主配置。两路入口各有 8,192 个执行名额，`--queue-ingress` 允许各自排队 8,192 项。普通文档通道允许排队 8,192 项，计量载荷上限为 1 MiB。过载通道的载荷上限为 8 KiB。每个进程固定 4 个 Tokio 工作线程，阻塞线程上限为 2。所有测试均打开底座的服务并发管理。

## 运行

需要 Linux、Python 3.11 或更高版本、Rust 1.98.1、GNU strip。准备锁文件列出的 Cargo 依赖后离线构建。以下命令在仓库根目录执行。初次运行若本地没有依赖缓存，先运行 `cargo fetch --locked --manifest-path verification/concurrency/shared-services/Cargo.toml`。

~~~sh
export RUSTUP_TOOLCHAIN=1.98.1
pkg=verification/concurrency/shared-services
cargo run --release --locked --offline --manifest-path "$pkg/Cargo.toml" -- file 1000 8 --queue-ingress
cargo run --release --locked --offline --manifest-path "$pkg/Cargo.toml" -- steady-file 1000 8 --queue-ingress
cargo run --release --locked --offline --manifest-path "$pkg/Cargo.toml" -- overload 1000 8 --queue-ingress
~~~

两版对照需要两个源码目录，都要含内核和配套 SDK。验证包的 `before` 和 `after` 可直接作为两版目录。`before_root` 必须指向修改前的完整副本。工作区有尚未提交的改动时，直接使用 HEAD 会混入其他修改。验证材料中的补丁可在匹配的新版副本中用 `git apply --reverse` 还原旧版。脚本只在临时目录中编译同一测试程序，保留传入的两份源码。结果目录须尚未存在。

~~~sh
before_root=/absolute/path/to/before
out="$HOME/Documents/aios-shared-$(date +%s)"
python3 -B "$pkg/compare.py" --before-root "$before_root" --out "$out" \
  --rounds 24 --micro-rounds 18 --steady-rounds 12
python3 -B "$pkg/compare.py" --verify --out "$out"
~~~

`--bins` 可替代 `--before-root`，使用已构建的 `before-real`、`after-real`、`before-probe`、`after-probe`。正式对照前先确认两个真实插件程序使用相同的测试源码。`--verify` 直接复核落盘的轮次、顺序、配置、计数、名额、拒绝及内存记录，并重算汇总表。请求正文、单项结果正确性以及保序断言由 Rust 程序在运行时检查。汇总文件不保存用户文档。

### 保序与分类队列的专项对照

在相同的两份源码上运行以下命令。脚本复用上面的原生 SDK 客户端，并将[同一份排队探针](../queue_paths.rs)分别链接到两个内核。

~~~sh
qout="$HOME/Documents/aios-queues-$(date +%s)"
python3 -B "$pkg/queue_paths.py" --before-root "$before_root" --out "$qout" --rounds 16
python3 -B "$pkg/queue_paths.py" --verify --out "$qout"
~~~

| 场景 | 输入与计时范围 |
|---|---|
| hot-key、many-keys | 固定 8 个保序实例，同一个标识或每项各一个标识。阻止队列提前执行，计入入队及按固定随机排列全部撤销的时间，释放后检查能否再次服务 |
| one-source、many-sources | 1 个异步名额已占用，按一个或多个来源提交受管任务。随机撤销其中 7/8，放行并核对其余任务恰好执行一次 |
| mixed | 在多个来源的异步积压下，首个来源的阻塞任务排在自身异步任务后面。测量另一个独立来源从提交阻塞任务到工作线程响应的时间。等待总额与单类上限均固定 |
| burst-cache、steady-cache | 相同的两个读者插件，每次请求读四篇文档，服务由 8 个固定的串行无状态实例提供。同步起点的突发请求另计最晚响应。持续请求合计 64,000 项 |

排队深度为 1,000、2,000、8,192。8 个无状态实例以 1、1,000、2,000、4,000、8,192 项突发请求对照，持续请求使用 1,000 和 2,000 个客户端。每轮在独立进程中交替测试新旧版本，保留所有轮次。`extra_rss_kib` 为本轮排队前后 RSS 的差值。入队和撤销列记录整批耗时。汇总中的正值代表改善，吞吐以增幅表示，时间和内存以降幅表示。

[保序轨迹](../ordered_trace.rs)单独对照请求被选中的顺序、实际副本、取消和每一步的负载，与性能采样互相独立。以下命令从仓库根目录运行。

~~~sh
trace_dir=$(mktemp -d)
for label in before after; do
    root=$before_root
    if [ "$label" = after ]; then root=$PWD; fi
    rustc --edition 2024 -O --crate-name aios_kernel --crate-type rlib \
        --cfg 'feature="ctx"' --cfg 'feature="scheduling"' --cfg 'feature="contract-metadata"' \
        "$root/src/lib.rs" -o "$trace_dir/lib$label.rlib"
    rustc --edition 2024 -O --extern "aios_kernel=$trace_dir/lib$label.rlib" \
        verification/concurrency/ordered_trace.rs -o "$trace_dir/$label"
    "$trace_dir/$label" >"$trace_dir/$label.txt"
done
cmp "$trace_dir/before.txt" "$trace_dir/after.txt"
~~~

## 结果如何解读

- **同时提交**　每种模式单独启动进程，异步任务准备完毕后统一放行。所有请求共用一个起点，计入执行器初次派发、排队、四次文档读取和处理结果返回。计时不含实例装配、测试数据准备及放行前创建任务的时间。`requests.jsonl` 记录逐轮统计，`summary.csv` 取各轮统计量的中位数。`last_ms` 对应当轮最晚成功响应。过载用例对拒绝单独计时。
- **持续请求**　1,000 个逻辑客户端各预热 4 次，再各完成 64 次请求。每个客户端在上次请求完成后立即发起下一次。`steady.jsonl` 和 `steady-summary.csv` 统计每项请求从实际发起到返回的时延，吞吐按 64,000 项除以放行到最后一次校验结束的总时间计算。记录的负载峰值含预热阶段。闭环负载下的响应时间与同时放行的等待时间不能直接比较。
- **对照顺序**　按固定种子打乱各场景的次序，各场景逐轮交替新旧版本的先后顺序。同时提交与调度测试各舍弃一轮预热，连续请求在进程内预热。降幅为 1 减去新版中位数与旧版中位数之比。区间按整轮成对重抽样 2,000 次，分别取 2.5% 和 97.5% 分位。区间跨零时不判定稳定改善。单轮复现仅用于检查程序。
- **资源**　峰值内存取进程 `VmHWM`，包含插件、运行时、客户端任务、文档和采样数据。CPU 时间取进程内存活线程的 Linux `schedstat` 运行时间增量，精度受采样时刻和线程退出影响。`live_threads` 为请求结束时的快照。`peak_running` 包含已预留尚未执行的名额。`idle.csv` 另测无 Tokio 的单线程程序，装配 1 个提供方、8 个处理实例、空队列，40 对样本。`sizes.json` 列出完整测量程序的文件体积。
- **内核开销**　`probes.csv` 与 `probe-summary.csv` 单独测量按键路由、排队、取消及嵌套调用。排队测试先占住一个名额，再提交 1,000 项，单项值包含 Future 构建、轮询、入队、交接或取消。`g1000` 表示 1,000 个分组，`r16` 表示 16 个副本。`nested_future_bytes` 为该类型的静态大小，不能直接折算成进程 RSS。

## 多名额循环等待与跨生态验证

~~~sh
cargo test --release --locked --offline --manifest-path "$pkg/Cargo.toml" \
  --test peer_cycle -- --nocapture
cargo test --offline --locked --features ctx,scheduling --test ctx -- peer_waits
cargo test --offline --locked --manifest-path sdk/Cargo.toml --all-features \
  --test channels concurrent_sdk_peers_reject_the_closing_edge_and_keep_serving
~~~

[多名额等待测试](../../../tests/ctx.rs)用手动轮询判断新增请求被接纳、等待或拒绝，避免按超时猜测是否发生互等。[SDK 回归](../../../sdk/tests/channels.rs)让两个插件分别占满八个名额，再通过对方的代理发起子调用。仅闭合等待环的子调用应收到 `would_deadlock`，其余任务在释放名额后应完成。

[三个插件循环互调](tests/peer_cycle.rs)将 1,000 项请求分别发给 A、B、C。三个插件各有四个无状态副本，总名额分别为 500、300、200。屏障确保外层请求占满所有名额后，才允许通过生成的服务代理发起 A → B、B → C、C → A 的子调用。每轮核对 999 项结果、1 个明确拒绝、归零的排队字节以及三个服务的恢复请求。一次运行连续四轮。15 秒是整项测试的退出保护，不计入时延收益。

在旧版副本验证时，复制同一份测试程序到相同相对目录，保持其 SDK 路径不变。下列命令只写入临时副本，`before_root` 指向此前准备的旧源码。

~~~sh
scratch=$(mktemp -d)
cp -R "$before_root/." "$scratch/"
mkdir -p "$scratch/$pkg/tests" "$scratch/$pkg/src"
cp "$pkg/Cargo.toml" "$pkg/Cargo.lock" "$scratch/$pkg/"
cp "$pkg"/src/*.rs "$scratch/$pkg/src/"
cp "$pkg/tests/peer_cycle.rs" "$scratch/$pkg/tests/"
cargo test --release --locked --offline --manifest-path "$scratch/$pkg/Cargo.toml" \
  --test peer_cycle -- --nocapture
~~~

在本次修改前的副本上，预期该用例因循环等待不能排空而超时。检查输出中的 `cross-provider wait did not drain`，不能将编译失败视为复现。

完整 Agent 任务沿用[混合插件测试](../README.md#混合插件的端到端异步执行)。当两版程序均已支持异步执行时，以 `--both-async` 检查两版都实际进入了异步路径。该选项不修改 Rust 执行方式。模型采用本地 HTTP 回放，文件读取、工具、Hook 和各进程间通信正常执行。

~~~sh
bench=verification/concurrency/async_ecosystem.py
for driver in rust dsh; do
  python3 -B "$bench" --both-async --before "$before" --after "$probe" \
      --driver "$driver" --sessions 1 1000 --rounds 6 --out "$out/agent-$driver"
  python3 -B "$bench" --verify --out "$out/agent-$driver"
done
python3 -B "$pkg/turn_timing.py" "$out/agent-rust" "$out/agent-dsh" > "$out/turns.csv"
~~~

`first_request_spread_p95_ms` 统计各会话首个模型请求抵达回放端的时刻，以全批最早抵达的请求为零点。它反映了各会话进入模型环节的时间差，含调度、排队、任务准备和传输。`first_to_final_http_p95_ms` 先逐会话计算从首次抵达到第三次响应即将发出的间隔，再取 P95，包含模型等待、工具、Hook 和中间通信，不含最终答复写回。以上两个分位数不能相加或从总时延中直接扣减。

### 怎样估算进入 Agent Loop 前的等待

`turn_timing.py` 的 `pre_loop_p95_lower_ms` 和 `pre_loop_p95_upper_ms` 是本批成功会话从提交返回到进入 Agent Loop 的 P95 上下界。若提交返回前已进入，按零等待计。两端都在本机使用单调时钟，只比较各自记录的时长，不假定两个进程的计时起点相同。

- 每项任务只调用一次 Agent Loop，第三次模型响应返回前仍持有执行名额。设 P95 的排序位置为 k，实测同时在途的峰值为 C。第 k 项进入前至少已有 k−C 项归还名额。以最早到达的模型请求为零点，将第 k−C 个末次响应发出前的时间减去整批从放行到最后提交的时间，得到等待下界。k 不大于 C 时下界为零。
- 任务结束一定晚于自身末次模型响应。将每项任务的结束时间减去末次响应相对于最早模型请求的时间，取最小值，得到首个请求相对于统一放行时刻的偏移上界。每项任务进入 Agent Loop 一定早于自身首个模型请求抵达回放端。由此得到逐项等待上界，再取 P95。
- 以上只适用于这组完整回放，要求模型请求属于同一轮、响应按顺序返回、每个任务都正常结束，且名额覆盖整轮模型交互。脚本按宿主时间截断的精度放宽 1 微秒。该区间包括执行器调度、前置准备、任务和服务排队，不能解释成单次 ctx 操作的耗时。

### 怎样区分模型耗时与两次工具调用的耗时

`model_server_mean_ms` 为三次模型请求从回放端读完请求头至准备发回响应的时长之和，再按会话取均值。`read_gap_mean_ms` 和 `metrics_gap_mean_ms` 分别是前一轮准备发回响应至收到下一次请求头的平均间隔。两个间隔中分别执行文件读取、文本统计，也包含相应的 Hook、传输与排队。每个会话的三段合计等于从首个请求至第三次响应的时长，脚本按整轮纳秒总数校验这一等式。

每个会话从首次模型请求到第三次响应都持续占用 Agent Loop 的一个执行名额。设这些区间的总时长为 T，在途峰值为 C，整批最后完成时间为 H。在相同名额和区间时长的条件下，T ≤ C × H，`min_batch_at_observed_peak_ms` 为 T / C。脚本逐轮校验这个条件，再对各轮下界取中位数。单会话时的 C 为 1，不能据此推断配置上限。多会话测试中相关配置见 [任务执行额度](../src/main.rs)和[跨进程通道额度](../src/ecosystem.rs)。
