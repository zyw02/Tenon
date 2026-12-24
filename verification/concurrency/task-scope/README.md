# 服务通道与任务组开销

在 Linux 上使用优化构建。测试只调用 kernel 公开接口，服务返回一个整数，不涉及模型、会话或网络。比较版本时使用相同的测试代码、Rust 工具链、服务上限、等待预算和阻塞池大小。

```sh
cargo run --release --locked --example channel_idle -- direct 256
cargo run --release --locked --example channel_idle -- channels 256
cargo run --release --locked --bin task-scope-probe -- burst 1000 6
cargo run --release --locked --bin task-scope-probe -- cancel-mixed 1000 6
cargo run --release --locked --features structured --bin task-scope-probe -- cancel-mixed 1000 6
```

在本目录运行。channel_idle 比较同一程序的两个构建入口。每个提供方先调用一次，随后输出模式、提供方数、RSS、匿名 RSS 和线程数。内存单位为 KiB。

服务测试使用一个执行名额，按输入条数设置队列上限。ready 逐次发起立即完成的调用。burst 占用唯一名额，依次将所有请求送入队列，再释放名额并按顺序轮询至完成。timeout-ready 与 timeout-burst 对应带截止时间的调用。withdraw 逆序撤销等待请求。

取消测试先占用共享池的四个工作线程。cancel 撤回全部等待任务，cancel-mixed 撤回四分之三，其余任务属于另一提供方。默认使用原接口逐项取消。structured 使用任务组批量取消。两者都等待撤销确认并核对实际执行数量。

每行依次给出轮次、主要阶段用时、整批用时、排队调用完成时间的 P95、进程 CPU 时间、初始 RSS、采样 RSS 和线程数。时间单位为纳秒。主要阶段分别为立即调用、释放后的队列处理、撤回或取消确认。整批用时还计入提交和保留任务的执行。采样 RSS 包含测试程序本身，不代表峰值。P95 为 0 表示该模式未统计。
