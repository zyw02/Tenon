# AIOS Kernel 开发准则

本仓库的底座内核、插件 SDK、动态库加载器和跨进程适配器都遵循 [项目设计准则](docs/architecture.md#项目设计准则) 中的十一项时空可组合性要求。设计和评审以该节为准。

十一项能力必须全部通过验收。每项安全性和活性要求都要明确适用范围、环境假设、机器可检查的证明或模型、对应的 Rust 实现及反例测试。变更装配规则时同步更新证明和测试。有限状态检查、源码级证明和集成测试分别报告，禁止用单项结果替代整体验收。

维护[十一项准则的验收清单](docs/composability-status.md)和[形式化验证范围](docs/reliability.md#形式化检查及范围)。用 `sh verification/prove.sh --mutations` 检查正向证明与违规改动，用 `sh verification/check.sh --mutations` 检查时序模型和反例，用 `RUSTUP_TOOLCHAIN=1.98.1 python3 verification/runtime_mutations.py` 验证十一项能力的运行时反例。同步运行内核公开接口测试、装配顺序对照和相关宿主测试。

底座仅保留 `host/src/main.rs` 作为宿主入口。应用和业务适配器在上层使用公开接口，底座与加载器不依赖业务组件。用 `python3 verification/check_layout.py` 检查入口和依赖边界。

新增或修改插件能力时，通过统一 Context 解析依赖、登记能力和管理副作用。核对实例归属、作用域、依赖变化时的行为以及撤销路径。涉及热替换时，验证新旧调用的绑定、旧实例回收和重复装配的结果。

每项准则至少保留一条能通过编译、且能被指定行为测试检出的反例。涉及多个准则的修改还须通过[十一项联合验收](tests/extension_contract.rs)。[Cordis 对照](docs/cordis-parity.md)记录论文机制、DSH 行为及本项目采用的约束。
