# 内核可靠性方案

## 微内核设计原则

- 内核只持有必须统一判断的服务绑定、作用域、修订、调用准入和资源归属。组件的执行、数据管理与业务策略由上层实现。组件启动、调用、清理和订阅者逻辑在内核状态锁之外执行。
- 用私有构造的接口约束权限。组件通过当前调用借用服务，准备结果消耗后才能提交一次。运行时通过当前服务绑定和实例准入状态检查长期句柄。
- 原生同进程组件属于可信代码。内核管理通过 Context 登记的服务、配置、监听、清理回调和任务。操作系统权限由部署环境管理。
- 每项内核要求关联失效后果、预期处理和验证证据。参考 seL4 对可信代码范围和验证假设的明确定义。参考 ISO 26262-6 软件开发阶段的需求、架构、单元及集成验证要求。ISO 26262 的适用范围是道路车辆功能安全。以下证据用于 AIOS 底座的工程验收。[seL4 验证范围](https://sel4.systems/Verification/proofs) · [ISO 26262-6](https://www.iso.org/standard/68388.html)

## 运行时依赖与锁顺序

[运行时](../src/runtime.rs)保留公开类型、共享状态和实例身份。[构建器](../src/runtime/builder.rs)把初始登记与宿主限制写入运行时。下表中的箭头代表调用或处理顺序。嵌套持锁和需要先解锁的步骤分别在右侧列出。

| 路径 | 持锁边界 |
| --- | --- |
| [注册变更](../src/runtime/registration.rs) → 标记旧目录失效 → [刷新目标](../src/runtime/composition.rs) | 同时访问两把锁时先取 `Runtime.state`，再取 `Runtime.components`。更新后释放两把锁再刷新目标。只读目录可单独取读锁，准备阶段在状态锁内复核登记身份。 |
| [预览与预留](../src/runtime/preparation.rs) → [私有启动](../src/runtime/startup.rs) → [发布](../src/runtime/publication.rs) | 在状态锁内核对作用域与名额，锁外轮询启动。在状态锁内复核修订、登记和可用性后切换代际。持锁记录[修订事件](../src/runtime/events.rs)，释放状态锁后激活任务并发送批量唤醒。 |
| [调用准入](../src/runtime/admission.rs) → [任务派发](../src/runtime/tasks.rs) | 顶层调用在状态锁内核对绑定并进入该代的调用门。派发任务时检查调用门并固定所需资源。调用退出先释放门锁，再检查是否需要通知回收等待者。 |
| [可用性协调](../src/runtime/reconciliation.rs)或关键任务失败 → [撤销与传播](../src/runtime/withdrawal.rs) | 从状态锁进入代际调用门，按父到子检查失效依赖。普通替换允许旧调用沿已固定的绑定完成。 |
| [关闭与排空](../src/runtime/retirement.rs) → [清理](../src/runtime/reaper.rs) | 在状态锁内复制待回收列表，锁外从子到父等待调用与任务结束。领取清理工作时先锁清理槽，检查调用门后释放门锁，再检查任务和资源。释放槽锁后轮询清理，最后回到状态锁登记结果。 |
| 诊断 → 服务池采样 | [诊断模块](../src/runtime/diagnostics.rs)在状态锁内取得同一修订的快照，释放锁再采样服务池。 |
| 轮询观测 → 窗口决策 → 名额分配 | 在服务队列锁内读取反馈。需要探测可用内存时先解锁，重新加锁后复核条件。锁内更新窗口并分配名额，锁外投递批量唤醒。 |

## 失效模式与影响分析

FMEA 条目按功能记录失效、影响、处理与证据。严重程度取决于具体产品的使用场景，产品接入时评估其系统级后果。[IEC 60812](https://webstore.iec.ch/en/publication/26359)

标为“历史”的应用层用例已移出底座，不计入当前验收。保留完整提交历史时，可在本地运行 `git show 243b4ac6ece0:agent/tests/async_ecosystem.py` 查阅 K97 的联调测试。其他历史用例使用同一修订，替换冒号后的路径即可。

| 编号 | 失效模式与影响 | 内核要求 | 验证证据 |
| --- | --- | --- | --- |
| K01 | 选中的服务版本或类型错误，消费者启动后调用错误实现 | 注册时固定服务标识的 Rust 契约。运行任何组件前校验版本、唯一提供者与依赖图 | `tests/assembly.rs` 的缺失、版本冲突、契约碰撞和环检测 |
| K02 | 候选组件启动失败，部分新服务对外可见或旧组合中断 | 候选服务保持私有，失败后逆序清理登记资源，旧配置保持有效 | `failed_candidate_disposes_owned_effects_and_preserves_active_assembly` |
| K03 | 过期候选覆盖已提交配置 | 提交消耗准备结果，校验内核身份和基准修订 | TLA+ `CurrentBaseOnly`，Rust 并发边界用例和提交二次使用的编译失败检查 |
| K04 | 组件撤下后，旧句柄继续启动调用，或者正常切换导致在途调用失去原有依赖 | 停止接纳新工作，已经接纳的调用持有原修订对应的依赖。宿主报告故障后的调用准入另见 K09 | TLA+ `AdmissionUsesCurrent`，Rust 跨切换调用测试及服务借用逃逸的编译失败检查 |
| K05 | 下线时仍有任务使用资源，或任务卡住而底座误报清理完成 | 发出协作取消信号，排空完成前保留资源，超时后列出未结束的任务和调用 | TLA+ `NoReapWhileBusy`，Rust 协作取消及任务上限测试 |
| K06 | 订阅者积压或漏收状态变化，继续按过期状态行动 | 提交和事件写入同一状态临界区。历史溢出后返回最新状态 | TLA+ `NoticesFollowCommit`，`tests/events.rs` 的排序、隔离和快照恢复用例 |
| K07 | 清理回调失败，中断同一组件的其他清理 | 逐项记录清理失败，继续执行剩余回调 | `cleanup_failure_does_not_skip_remaining_callbacks` |
| K08 | 应用错过回收，或连续切换使多个退役修订积压，耗尽资源 | 每个作用域有单独的退役预算。超额时保留现行配置，回收后允许重试 | TLA+ `RetirementIsBounded`，`retirement_backlog_blocks_only_changes_in_the_affected_scope`。目标设备资源测量待验收 |
| K09 | 宿主已报告故障，替代组件启动失败或旧候选提交，使失效能力继续接收请求 | 独立撤回故障分支并通知任务取消。每次提交校验最新可用性。恢复后重新装配 | `observed_dependency_loss_revokes_callers_before_a_failing_replacement`、`latest_availability_blocks_prepared_components_even_without_an_active_assembly` 及在途依赖和恢复用例 |
| K10 | 成功变更仍重建无关组件，导致内部状态丢失、后台任务中断或资源占用增加 | 留用健康且依赖实例未变的组件。留用实例的句柄和后台任务连续有效 | `unrelated_switch_preserves_instance_handle_and_accounted_background_work`。在途调用测试覆盖传递依赖更换 |
| K11 | 候选或旧视图仍需访问依赖时，退出清理提前销毁共享实例 | 资源持有包含依赖闭包。待清理报告列出仍被其他视图持有的退役实例，持有结束后逆序回收 | `stale_candidate_releases_shared_dependency_after_its_own_cleanup` |
| K12 | 未提交或失效实例继续收发通知，或者跨主题读取不兼容的消息 | 校验主题契约、声明权限、作用域和当前实例。撤回时唤醒事件订阅者 | `tests/events.rs` 的契约冲突、跨作用域、实例更换和受管任务等待用例 |
| K13 | 生产者持续发送导致消息历史无界增长，或者慢订阅者看不到缺口 | 每个作用域和主题各自限制保留条数。返回缺口标记与保留的消息，按序继续读取 | `native_topics_preserve_scope_and_instance_authority_across_commits`。消息体积由产品约束 |
| K14 | 被挤出的消息在内核锁内运行析构，重入事件总线时死锁 | 先完成队列更新并释放内核锁，再释放消息 | `evicted_message_payloads_are_dropped_outside_the_kernel_lock` |
| K15 | 并行准备耗尽资源，或启动失败后的清理尚未完成便接受更多候选 | 启动前按内核及作用域取得候选名额。提交或私有清理完成后归还 | `capacity_counts_startup_until_candidate_cleanup_finishes` |
| K16 | 作用域关闭后仍接收新工作，或同名重建时旧权限与历史被沿用 | 先撤销准入，等待候选与退役工作结束。完成消息释放后归还作用域名额 | `closing_a_scope_stops_preparation_at_the_next_start_boundary`、`close_revokes_active_services_even_with_a_full_retirement_backlog`、`reopening_a_scope_starts_new_history_and_rejects_previous_authority` 及跨作用域回收用例 |
| K17 | 宿主根据旧服务版本选择能力，查询时却获得新版本或同名作用域的服务 | 原子读取当前绑定，并在按快照获取服务时同时校验作用域身份、修订和准入状态 | `registry_lookup_uses_the_inspected_revision_and_scope_incarnation` 及依赖失效、恢复用例 |
| K18 | 延迟到达的装配或关停指令影响已经变更、或同名重建的作用域 | 按快照执行的准备和关停在状态锁内同时校验作用域身份和修订。装配提交再次校验修订 | `registry_lookup_uses_the_inspected_revision_and_scope_incarnation` |
| K19 | 作用域得到错误的启动配置，或更新配置后留用不再匹配的实例 | 启动前校验配置类型和存在性。沿用实例要求配置对象和所有依赖实例一致。配置校验失败时仍执行已报告故障的撤回 | `configuration_is_validated_before_any_component_start`、`configured_updates_rebuild_only_the_changed_branch_in_one_scope`、`invalid_configured_selection_still_applies_a_reported_dependency_loss` |
| K20 | 并发装配或快速切换让两个实例争用一个独占资源 | 在启动回调前原子检查并预留本次全部独占资源。实例通过正常回收结束占用 | TLA+ `ReservationCoversEveryInstance`、`ReleaseFollowsCleanup`，以及冲突、在途调用和清理中的 Rust 测试 |
| K21 | 回收失败仍允许新实例争用资源，或过期恢复指令解除新故障 | 任何登记的清理失败都会保留该实例的独占资源。只有宿主基于当前失败凭据才能解除占用 | TLA+ `FailedResourcesRemainUnassigned`、`RecoveryUsesTheCurrentFailure`，以及 `failed_exclusive_cleanup_can_only_be_released_by_the_matching_observation` |
| K22 | 延迟的健康报告覆盖更新的故障判断，或向同名新作用域写入旧运行实例的状态 | 报告凭据绑定原作用域及派发顺序。内核原子校验并应用报告，过期结果不更改可用集合 | `asynchronous_availability_rejects_delayed_results_without_stopping_healthy_services`、`availability_tickets_cannot_override_combined_reports_or_cross_scope_incarnations` |
| K23 | 目标组件在候选准备期间失效后恢复，导致故障前的实例发布，或恢复后的组件被旧降级计划遗漏 | 记录目标组件的可用性变化，在启动边界和提交时重新校验。按最新记录重新计算可运行子集 | TLA+ `PublishingUsesCurrentAvailability`、`latest_availability_blocks_prepared_components_even_without_an_active_assembly`、`recorded_reconciliation_rejects_a_plan_when_a_suspended_component_recovers` |
| K24 | 同接口的命名服务被错误绑定，或组件借接口相同调用未声明的名称 | 用接口与名称一起校验发布、版本、准入和实例。保留同一接口的公共 Rust 契约 | `named_service_requirements_resolve_each_provider_and_version_separately`、`named_services_share_an_interface_and_switch_independent_bindings`、`a_factory_must_publish_the_exact_named_address_it_declared` |
| K25 | 异步挂起和取消过程中提前清理依赖，或调用恢复后进入已撤回的依赖 | 从首次成功准入到回调 Future 完成析构持续持有调用视图。每次进入依赖重新检查可用性 | `async_calls_keep_their_original_named_dependency_during_reconfiguration`、`dropping_an_async_call_unpins_the_retiring_instance_after_dropping_its_future`、`async_calls_cannot_enter_a_dependency_after_its_fault_is_reported`，以及异步借用逃逸的编译失败测试 |
| K26 | 大量挂起调用持续占用资源，或被拒绝的调用遗留额度 | 作用域与内核可限制在途顶层调用数。额度覆盖现行和退役修订，通过调用生命周期释放 | `scope_call_limit_counts_async_calls_through_retirement`、`kernel_call_limit_rolls_back_rejected_and_unwound_admissions` |
| K27 | 批次校验失败留下部分声明，或准备中的组件读到不一致的清单和工厂 | 先在私有快照校验整个批次，再发布完整注册表。候选准备始终使用同一份注册快照 | `a_live_catalog_update_preserves_preparing_assemblies_and_registers_new_dependencies`、`failure_in_a_runtime_batch_keeps_every_declaration_out_of_the_catalog` |
| K28 | 仍在使用的组件被撤销，或同名重新登记后沿用旧工厂和旧就绪状态 | 撤销前原子检查所有作用域持有关系。准备前复核工厂身份。撤销时废止待提交的旧可用性报告 | TLA+ `OutstandingWorkRetainsItsRegistration`，以及持有检查、旧报告和旧规划的 Rust 回归测试 |
| K29 | 可选服务失效造成可降级组件停摆，或降级后仍绑定失效提供者 | 只沿必须依赖传播撤回。已进入的服务调用在访问可选依赖时继续检查可用性。重组按最新的实际依赖重建 | `optional_imports_allow_absence_and_check_selected_provider_versions`、`losing_an_optional_provider_preserves_admission_and_rebuilds_changed_bindings` |
| K30 | 提供者集合未变但依赖绑定已互换，导致错误复用消费者，或可选目标失效后接入未经选择的服务 | 规划时校验声明的依赖和实际地址，按消费者比较绑定。调用与清理读取接纳时所在修订的绑定。可选目标失效后保留已配置的地址 | `swapping_dependency_routes_rebuilds_consumers_and_preserves_admitted_views`、`optional_dependency_routes_keep_their_targets_after_provider_loss` |
| K31 | 未发布候选的任务提早执行，准备失败后占满额度，或同修订候选的任务阻塞现行实例回收 | 准备期间占用同一作用域额度，线程等待提交结果。撤销候选时先结束等待线程。每次准备分配独立的任务归属身份 | TLA+ `TaskActivation`，以及 `an_activation_subscriber_receives_messages_and_wakes_when_withdrawn`、`startup_failure_returns_already_reserved_tasks_to_the_scope`、`parallel_candidates_share_task_budget_without_sharing_ownership` |
| K32 | 事件在读空和登记等待之间发生而导致漏唤醒，或取消等待后额度未归还 | 检查并登记在同一状态锁内完成。按等待身份撤销登记，按主题和实例权限选择唤醒对象。宿主唤醒回调在状态锁之外执行 | `async_topic_wait_preserves_lag_and_releases_its_registration_on_cancellation`、`async_event_waits_wake_for_commits_withdrawal_and_scope_close` |
| K33 | 服务组重排后沿用旧顺序、跳过故障成员，或在隔离后仍能调用外层成员 | 规划时校验全部成员，将有序地址纳入实例留用判断。每个成员都参加依赖检查和故障撤回。调用时先检查组的导入权限，再按组地址判断是否隔离。Verus 检查 `visible_group_size` 在隔离时返回零，否则返回原长度 | `a_group_reorders_independently_of_its_providers_and_pins_admitted_order`、`group_plans_validate_members_and_allow_an_explicitly_empty_collection`、`scoped_discovery_excludes_other_scopes_self_and_group_members` 和 `dependency_group` 的编译失败用例 |
| K34 | 关键任务失效后服务继续对外提供能力，或晚到的故障撤回了健康的替代实例 | 按任务所属实例检查现行和排空中的视图，沿必须依赖撤回。受影响的现行装配发布新的修订和故障通知。候选启动检查依赖的撤回状态 | `critical_activation_failure_revokes_reused_services_and_private_dependency_access`、`retired_critical_task_failure_leaves_a_replacement_with_the_same_id_active` |
| K35 | 宿主批准的装配影响与实际启动不一致，或目标状态变化后仍使用旧预览 | 预览与准备共用同一套留用规则。准备时复核作用域身份和修订、目标组件登记和可用性变化记录 | `previews_match_instance_changes_without_starting_or_reserving_components`、`previews_detect_selected_availability_and_factory_changes_without_a_new_revision` |
| K36 | 外部装配配置中的同名服务接到错误接口，或配置文本释放后依赖地址失效 | 通过已登记依赖的接口、主版本和角色解析地址。规划再次校验实际选择的提供者和最低次版本。计划只保存清单声明的地址 | `borrowed_route_names_are_checked_against_registered_contracts`、`runtime_configured_names_produce_the_same_bindings_as_typed_selections` |
| K37 | 多主题消息历史累计占用作用域内存，或者跨主题淘汰使订阅者漏报丢失 | 限定作用域内历史总条数和可选载荷额度，超限时淘汰最旧消息。单条超限在更改历史之前拒绝。保留主题最后淘汰的序号，使订阅者被唤醒后仍能读到丢失标记。载荷析构在状态锁外执行 | TLA+ `MessageRetention`，以及跨主题淘汰、超限拒绝和锁外析构的 Rust 测试 |
| K38 | 多个作用域各自符合任务上限却累计超出设备容量，或仅发出取消信号就过早释放额度 | 各作用域共享可配置的内核任务额度。任务票据持有额度，直到候选放弃或任务及其资源持有结束 | TLA+ `TaskActivation`，以及 `kernel_task_budget_spans_scopes_preparation_and_retirement`、`startup_failure_returns_already_reserved_tasks_to_the_scope` |
| K39 | 一套产品的清理回调长时间未返回，拖延另一套产品释放旧组件或关停 | 按作用域回收时，只处理指定作用域实例的在途工作、组件与事件历史。同步清理回调在状态锁外执行 | `scope_retirement_excludes_other_ready_or_running_cleanups`、`closing_scope_retains_its_slot_without_blocking_another_scope_cleanup` |
| K40 | 后台任务绕过依赖权限、调用限额，或借用同名替代实例的权限 | 从原任务实例申请当前组合上的调用准入。共用顶层调用额度，仅在本次借用操作中暴露声明依赖。退出后拒绝新操作 | `managed_task_service_operations_follow_owner_identity_and_call_admission` 和 `TaskContext::with_services` 的编译失败用例 |
| K41 | 低资源产品误用其他产品的容量配置，或首次装配放弃时失去专用额度 | 作用域实例保存自己的固定额度，并与全局准入同时检查。显式作用域只有完成关停和回收才释放名额。同名重开采用新配置和新事件身份 | TLA+ `ScopePolicyFollowsIncarnation`，以及独立额度、首次候选放弃和空作用域事件身份的 Rust 测试 |
| K42 | 已失去发布资格的候选继续启动组件，或回滚失败在中止时丢失 | 每次启动及准备结束时检查候选的基准修订。失效后停止新增启动，先释放受管任务，再回收组件，报告清理失败并保留失败的独占资源 | TLA+ `StartupUsesCurrent`，以及 `newer_commit_stops_following_startups_and_reports_interrupted_cleanup` |
| K43 | 后台任务取消异步操作时提前归还调用额度或释放回调仍借用的依赖 | 首次轮询校验任务实例与额度。回调 Future 结束或析构完成后归还调用额度。跨修订持有原视图，过期任务的新操作拒绝进入 | `dropping_a_task_service_future_retains_its_view_and_quota_through_destruction` 和 `TaskContext::with_services_async` 的编译失败用例 |
| K44 | 宿主漏算旧组合仍占用的额度，或把清除历史中的作用域视为已关闭 | 用量查询读取现行及退役组合，并报告作用域阶段。消息从总线移交清理后，用量显示清理阶段，作用域继续占用名额直至清理完成 | 异步调用退役、独立作用域配置、消息字节预算及作用域并行清理的 Rust 测试 |
| K45 | 空作用域尚无提交修订时无法校验运维指令，或旧回收指令作用于同名的新产品作用域 | 显式空作用域返回带作用域身份的修订零快照。按快照回收绑定作用域身份，并允许回收同一作用域后续修订产生的退役工作 | `explicit_empty_scopes_allow_guarded_control_before_the_first_commit` |
| K46 | 共享执行器提前运行私有任务，或退役后任务仍挂起并占用旧依赖 | 只在发布后交付任务。取消标记与执行器唤醒登记使用同一任务锁，唤醒在状态锁外执行。内核在 Future 析构完成前保留任务与依赖 | `asynchronous_tasks_dispatch_after_commit_and_drain_on_the_host_executor` |
| K47 | 执行器丢弃关键任务，或任务轮询失败后服务仍保持可用 | 活跃任务的意外析构、回调错误及轮询 panic 通过任务失败路径回报。按原实例身份撤回需要该任务的服务 | `executor_loss_and_poll_panics_withdraw_only_the_critical_async_task_owner` |
| K48 | 热切换或并行候选同时占用过多实例，或旧实例仍有引用或正在清理时便归还容量 | 候选启动前批量预留作用域和内核名额。按实例持有名额，留用时保持原预留，失败或排空后归还 | TLA+ `InstanceCapacity` 及 Rust 的私有候选、调用排空、清理和启动失败用例 |
| K49 | 宿主已撤销候选，候选仍启动后续组件、发布服务或隐藏清理错误 | 独立控制对象接纳一次取消请求，唤醒协作启动。发布前与取消竞争同一个决策点，失败后清理候选并返回清理错误 | TLA+ `CancelledCandidateCannotAdvance` 和 Rust 的启动等待、就绪取消与并发提交用例 |
| K50 | 异步启动挂起后依赖被提前释放，或中断时遗漏已登记的清理及独占资源故障 | 每次轮询先验证启动资格。私有准备保持依赖和名额，Future 析构先于任务与组件清理，捕获的析构错误纳入已有的独占资源保护 | `async_native_startup_uses_private_dependencies_and_typed_configuration` 和 `suspended_async_startup_disposes_its_future_before_private_cleanup` |
| K51 | 失效的异步候选一直挂起，耗尽装配名额或独占资源 | 使用同一个状态锁核验候选资格、保存当前执行器唤醒句柄，以及撤下失效候选的等待。作用域关闭、修订推进和目标可用性变化在锁外唤醒 | TLA+ `InvalidStartupReleases`，以及 `availability_changes_during_async_startup_poll_still_schedule_cleanup` 等 Rust 回归用例 |
| K52 | 等待异步替代服务就绪或取消时，故障服务仍可接纳调用或重新可见 | 先应用可用性并撤回故障分支，再等待私有启动。撤回生效后不随候选撤销。重试校验快照并按最新可用性重新解析依赖 | `async_reconcile_withdraws_faults_before_waiting_for_a_private_replacement` |
| K53 | 宿主低估新旧实例共存需要的名额，或把预览的容量当成已获得的名额 | 预览显示额外实例需求及观测到的额度。实际准备和提交各自检查当时用量。回收归还额度后，仍在有效修订上的预览可以使用 | `previews_match_instance_changes_without_starting_or_reserving_components` 和 `preview_reports_capacity_without_reserving_it_or_requiring_a_new_revision` |
| K54 | 宿主把计划移除的实例视为已释放资源，或把未发现冲突的预览视为已预留资源 | 预览和实际预留读取同一张占用表，包含私有启动、退役和清理失败尚未解除的占用。实际预留重新检查全部声明 | `preview_reports_exclusive_conflicts_from_start_through_retirement` 和 `failed_exclusive_cleanup_can_only_be_released_by_the_matching_observation` |
| K55 | 两个产品的服务地址与修订号相同，或关停后同名重建，导致旧引用操作了另一个实例 | 快照操作校验作用域身份和修订。调用只接纳句柄绑定的当前服务实例，已接纳的调用排空之前保留原作用域 | TLA+ `ScopedBindings` 和 `reopening_one_product_scope_preserves_the_others_bindings_and_rejects_old_authority` |
| K56 | 宿主分别读取注册表和创建游标，其间发生装配提交，造成漏收生命周期变更 | 在一次状态读取中获取注册表与同一修订的游标。历史溢出后可用相同接口重新建立完整基准 | `registry_subscriptions_pair_full_metadata_with_the_next_lifecycle_change` 和独立 Rust 包装配测试 |
| K57 | 宿主异步等待漏掉生命周期变更、绕过作用域额度或在同名重建后继续等待 | 等待前在同一状态锁内校验游标、检查历史和登记唤醒。宿主与组件共用额度。关停和取消均清除等待登记 | `host_lifecycle_waits_share_the_scope_quota_with_component_subscriptions` 和 `host_async_events_report_history_gaps_and_stop_at_scope_reopening` |
| K58 | 宿主刷新资源读数时把已过期的装配计划视为重新有效 | 刷新和实际准备共用作用域、修订、工厂身份和目标可用性检查。失败保留原预览，成功只更新资源读数 | Rust 的容量归还、独占资源故障恢复和工厂变更测试，以及独立 Rust 包装配测试 |
| K59 | 刷新后有其他候选抢先取得资源，宿主重建计划时改变已检查的配置 | 允许宿主保留原预览，用共享计划与配置的克隆尝试准备。每次尝试独立校验并预留，提交后旧预览不再生效 | Rust 的实例额度、独占资源测试及独立 Rust 包在准备竞争后的重试用例 |
| K60 | 异步宿主漏掉退役工作的完成通知，或等待期间占住执行器 | 在内核状态锁内检查已选退役组合并登记唤醒。调用和任务退出后释放各自的锁，再通知原作用域。取消归还等待额度 | `awaiting_retired_work_tracks_calls_and_tasks_of_the_inspected_retirements` |
| K61 | 插件撤回误删另一作用域或替代实例的登记 | 清理权按实例和登记持有。按存活登记重新计算共享配置 | Verus `exact_withdrawal`、`old_cleanup_cannot_erase_new` 和 Rust 交错卸载测试 |
| K62 | 回收中断后遗漏或重复执行清理 | 保留同一个 Future、已完成的进度和剩余动作，直到清理结束才释放独占资源 | Verus `every_prefix`、`drain_completes`，TLA+ `EffectCleanup`、`RetirementWake` |
| K63 | 缺失的注册在异步启动期间补齐，候选仍以旧目录发布 | 监视目标中的所有组件标识。变化使相应准备失效，唤醒后先回滚再计算 | TLA+ `CatalogWake` 和 Rust `mid_start_registration_wakes_only_interested_assemblies_and_replans` |
| K64 | 子作用域越过隔离地址或改变父级服务的下游依赖 | 服务携带原提供者身份，继承路径检查父级创建身份与版本 | Verus `isolation`、`inheritance`，TLA+ `ManagedAssembly` 和三层嵌套调用测试 |
| K65 | 换版后在途调用混用新旧配置、监听或服务 | 一个调用持有同一份视图，故障只撤回进入资格 | Verus `stable_for_history`、`commit_contract`，Rust 调用内事件、配置与故障测试 |
| K66 | 装卸历史改变回调次序，或同一目标漏启动组件 | 按拓扑序计算可运行集合和监听顺序，等值配置复用健康实例 | Verus `unique_order`、`greatest_closed_subset`，Rust 288 组装卸和 16,384 组健康状态变化对照 |
| K67 | 关键任务故障后，迟到的旧报告重新启用故障组件 | 使已派发的健康检查失效，重新选择备用实现。恢复首选需要更新的检查结果 | TLA+ `FailureRecovery`、Verus `accept_report` 和 Rust `critical_failure_activates_the_standby_and_rejects_a_stale_health_check` |
| K68 | 自动装配在未迁移状态时重建会话所有者 | 宿主为预览声明须留用实例，自动更新遇到状态所有者变化时拒绝发布 | Rust `automatic_recovery_must_not_reset_the_session_owner` |
| K69 | 失败工厂被无限重试，或前一候选清理失败仍启用备用实现 | 清理完成且无错误后，每次重试排除一个失败项。全部替代项都失败时显式变更保留原装配 | Verus `can_retry`、`retry_progress` 和 Rust 备用工厂失败测试 |
| K70 | 装配名额在拒绝与登记等待之间归还，导致失效组件一直无法恢复 | 同一把状态锁下复查额度并记录等待，归还后按最新目标重算，无效命令不会入队 | TLA+ `CapacityResume`，Rust 准备、实例、退役三类额度恢复测试 |
| K71 | 失效的准备持有旧实例或祖先视图，退出后无人继续回收 | 准备释放本地和父级持有后通知原作用域，校验父级身份 | TLA+ `RetirementWake` 和 Rust `dropping_a_superseded_startup_releases_the_last_local_pins` |
| K72 | 子作用域重新接入同一父级服务时，已撤销的旧句柄恢复调用权限 | 继承授权按作用域和服务地址分配，提供者及上游授权均连续时才留用 | Verus `no_revival`，TLA+ `ComposedLifecycle` 和 Rust 五种继承路径变更测试 |
| K73 | 宿主中止异步回收，清理任务的后续通知发给已经退出的等待方 | 归还原任务后，持续装配接手剩余回收并重新登记唤醒 | Verus `finish_preserves_wakes`，TLA+ `Rescheduled` 和连续取消两次的 Rust 测试 |
| K74 | 父级发布后宿主停止等待，子级滞留在旧视图 | 旧视图拒绝新准入。宿主执行器接手原更新任务，未配置执行器时通过 `stale_parent` 识别待更新子级 | TLA+ `TreeHandoff` 和 Rust `cancelling_the_waiter_preserves_only_work_due_to_an_already_published_change` |
| K75 | 其他插件使用借来的服务上下文改变父插件的装配 | 同时核对实例凭据、当前修订、归属和授权，拒绝跨实例修改 | Verus `may_edit_child`、TLA+ `OwnedPlugins` 和越权测试 |
| K76 | 已经退出的父插件留下活动子插件或旧请求 | 每条归属关系加入必需依赖。仅留用原实例的请求。解析地址冲突前排除确定失效的旧请求 | Verus `recursive_withdrawal`、`keep_child_request` 和四组件归属枚举 |
| K77 | 局部功能缺少依赖时重启无关分支，或停用后自行恢复 | 按请求和必需前驱计算活动集合，未请求的授权不触发装配 | Verus `local_activation`、`wants_child` 和晚登记测试 |
| K78 | 调用方已撤回，仍通过之前取得的组成员访问服务 | 在进入服务时检查调用方和提供方，清理仅使用原依赖 | Verus `denied`、TLA+ `ScopedCalls` 和撤回后重入测试 |
| K79 | 多个使用方共用一个服务时配置丢失或串用 | 按修订、作用域、直接使用方、声明地址、实际地址和配置类型选择有序配置 | Verus `dispatch_isolation`、TLA+ `ScopedCalls` 和嵌套调用测试 |
| K80 | 旧装配在异步启动恢复后继续执行或发布 | 再次轮询和提交前检查基准修订、上级视图、登记和可用性，失效时回滚 | Verus `activation_fault`、`no_stale_activation` 和挂起启动测试 |
| K81 | 多个调用并发提前撤销同一操作，或卸载时遗漏刚完成的登记 | 唯一撤销函数只能被取走一次。在途调用结束前禁止释放。清理失败的独占资源保持隔离 | TLA+ `EffectSlots` 和并发登记、提前撤销及资源隔离测试 |
| K82 | 可选依赖变化时重启父组件，或沿用已失效的回调和监听 | 区分整插件的激活条件和局部挂载的依赖。仅当登记、依赖绑定均未变化且未撤销时，才能留用同一次激活 | Verus `activation_edge`、`reuse_fiber`，TLA+ `ScopedFibers`，[SDK 局部挂载测试](../sdk/tests/scopes.rs) |
| K83 | 已进入排空阶段的旧调用修改新装配中的服务，或隔离地址错误回退到公开实现 | 更新时校验当前装配、提供方和登记归属。隔离地址缺少绑定时返回不可用 | [内核 ctx 测试](../tests/ctx.rs)和[运行时故障注入](../verification/runtime_mutations.py) |
| K84 | 嵌套调用占满多个插件的执行名额，彼此等待 | 同一调用链回到已占用的实例时只尝试立即进入。不同调用链在排队前按独立名额检查循环等待。拒绝使集合内所有名额互等的新增子调用。获准时立即撤销等待记录，取消或超时同样撤销 | TLA+ `SerialWaits` 与 `CapacityWaits`、[等待图枚举](../src/scheduling/waits.rs)和 [SDK 调用回归](../sdk/tests/channels.rs) |
| K85 | 新配置未通过校验，或撤销后依赖恢复导致错误激活 | 将候选配置、已生效配置与服务就绪分开管理。发布失败保留旧绑定，显式撤销后禁止重新激活 | Verus `keep_activation`、`provision_ready`，TLA+ `FiberControl` 和[配置测试](../sdk/tests/fiber_control.rs) |
| K86 | 旧修订回收时误停留用分支，或停止插件后定时器继续执行 | 仅取消属于退出修订的任务分支。持续计时沿用挂载的取消信号 | Verus `retire_branch`、[任务分支测试](../tests/ctx.rs)与[定时器测试](../sdk/tests/timers.rs) |
| K87 | 异步安装失败遗留空登记，或撤销等待时丢失清理 | 按唯一登记移除未完成的安装，保存未完成的逆序清理步骤，下一次持有者继续执行 | [安装取消反例](../tests/ctx.rs)与[资源组测试](../sdk/tests/effects.rs) |
| K88 | 错误回调关联父请求、超时被延长，或撤销后仍接收新工作 | 核对身份、修订、父请求和授权的方法。回调时限不得晚于父请求。关闭时通知取消并等待仍在执行的请求 | [Rust 端点](../sdk/tests/wire_services.rs)及 [JS 通道](../sdk/cordis/tests/channel.test.mjs) |
| K89 | 同宿主插件互调丢失对象身份，或重复回调导致同一业务操作执行两次 | 每次调用分配独立标识，在所属 JS 环境保留原参数及结果。检查有效父请求并在执行前标记已使用 | [本地互调](../sdk/cordis/tests/local.test.mjs)与[实际跨进程准入](../sdk/cordis/examples/burst.mjs) |
| K90 | 本地通道委托后 Rust 仍发放名额，或断线导致重复授权 | 在原服务锁内判断同一所有者及空闲状态。原入口保持关闭，等待匹配的排空回执或监督方确认工作进程退出。丢失授权对象时该通道继续隔离 | Verus can_delegate、TLA+ LocalChannel、[内核测试](../tests/local_channel.rs)、[端点测试](../sdk/tests/local_channel.rs) |
| K91 | 作用域索引保留已撤销的监听器，换版后误用其他组件的回调 | Rust 索引按装配版本保存弱引用，执行前核验归属和撤销状态。DSH 只索引宿主允许的纯过滤通知，再由原生分发器核验每个候选 | [版本隔离和一次性订阅](../tests/inline_events.rs)、[DSH 差分](../verification/concurrency/cordis-sdk/scoped-events.test.mjs) |
| K92 | 取消请求后旧处理器继续执行，新调用过早占用同一名额 | 等待项直接退队，在执行的调用等处理器结束后才释放。关闭宿主时拒绝新调用，清空队列，等待运行中的调用结束 | [宿主通道测试](../sdk/cordis/tests/delegated.test.mjs) |
| K93 | 在途请求未看见撤回，或回收线程错过最后一次归还 | 撤回前先发布标识。已置位时在锁内检查提供方。关闭和归还共用准入锁，关闭时检查存量调用，退役后的最后一次归还唤醒等待者 | [Verus 判定](../verification/admissions.rs)、[GateDrain](../verification/GateDrain.tla)、[运行回归](../tests/inline_events.rs) |
| K94 | 传输方重复使用帧对象，先发请求应答错配或关闭时残留在途记录 | 进入处理器前保存请求标识和契约版本，应答和清理使用同一份凭据。迟到回调还须匹配当前调用对象 | [JS 重叠调用和迟到回调测试](../sdk/cordis/tests/channel.test.mjs) |
| K95 | 异步等待长期占用阻塞线程，或取消后名额提前释放 | 两类执行上限分别计量，共用等待预算。取消后先销毁任务和依赖引用，再交还名额并通知提交方 | Verus `finite_slot`、TLA+ `FiniteDispatch`、[混合任务与取消测试](../tests/scheduling.rs) |
| K96 | 同一插件的包裹 Hook 与工具重复申请串行名额，或独立请求借用其他实例的名额 | 当前同步或异步调用链持有临时凭据。核对提供方、调用方、装配视图及请求来源，复查服务和时限，借用期间拒绝重复借用 | Verus `continuation_allowed`、[内核反例](../tests/scheduling.rs)、历史联调 `agent/tests/composition.rs` |
| K97 | 多路请求在同一线程上执行时误用彼此的回调权限 | 同步调用保留原线程栈，异步调用只在经校验的回调轮询期间恢复父请求。拒绝重复调用 next，独立请求不得继承父请求 | 历史 IPC 回归 `agent/src/adapter/async_process_tests.rs`、历史联调 `agent/tests/async_ecosystem.py` |
| K98 | 查询工具目录时占用服务并等待连接，导致该连接上的 Hook 无法调用工具 | 共享连接的异步路径先取得对应的传输名额。嵌套调用仅在所有相关名额都等待彼此时拒绝，允许独立持有者完成后唤醒等待者 | 历史排队测试 `agent/src/adapter/channel_tests.rs`、[回调模型](../verification/CallbackQueue.tla) |
| K99 | 远端尚未结束即归还连接名额，或在唯一的执行线程上等待清理而超时 | 取消后保留传输名额直至终态。卸载可协助处理取消回执。同一连接的子调用结束后再应答父回调。对端无响应则关闭连接 | 历史取消与卸载测试 `agent/src/adapter/async_process_tests.rs`、[异步收尾模型](../verification/AsyncCallback.tla) |
| K100 | 预解析误用其他插件的依赖、覆盖隔离规则或保留已撤销的调用资格 | 各装配版本独立索引，按调用实例、Rust 服务类型和声明名称查找。局部覆盖优先。索引仅存登记的弱引用，执行前检查双方状态 | [索引](../src/service/imports.rs)、[作用域与换绑](../tests/ctx.rs)、[排队后撤回](../tests/scheduling.rs)、[原版对照](../verification/concurrency/cordis-sdk/compare.test.mjs) |
| K101 | 服务从分片转入排队或委托时，已授名额被重复使用或遗漏 | 在提供方锁内回收全部分片或原子取走位图。旧持有者归还时检查当前归属。等待及在途归零后才恢复 | [交接模型](../verification/CreditHandoff.tla)、[跨线程交接测试](../tests/scheduling.rs)、[委托测试](../tests/local_channel.rs) |
| K102 | 总额度比副本容量小，仅向归还方交接造成其他可用实例长期等待 | 仅在无扩缩、无未绑定队首且可证明只有本实例新增机会时局部交接。其他情形执行全局匹配 | [交接条件](../src/rules.rs)、[整数模型](../verification/concurrency/theory/credit_return.smt2)、[跨副本唤醒测试](../tests/replica_routing.rs) |
| K103 | 等待位置复用导致旧回执误撤销新任务或保序调用插队 | 单任务撤销复查信号对象身份。保序队列另用单调票号，只有持有等待记录的调用能领取或撤回预留 | [回执回归](../tests/scheduling.rs)、[位置复用与保序](../tests/replica_routing.rs) |
| K104 | 阻塞和异步任务同源时越序，或一种任务占满名额而另一种得不到调度 | 只向分类索引登记各来源的队首。发生混合队首撤销后按全局轮次重建索引。两类共用等待预算，单独计量 | [轮转对照](../src/scheduling/blocking/pending.rs)、[配额和取消](../tests/scheduling.rs)、[宿主统计](../sdk/tests/channels.rs) |
| K105 | 多次调用共享 SDK 代理时，一次参数计量污染并行调用，或超时后 Future 仍占用名额 | 只变更本次调用的计量下界。取消时先释放受借用的工作再归还名额，实际运行的阻塞任务仍要等待退出 | [并行调用与超时](../sdk/tests/channels.rs)、[执行器撤销测试](../tests/scheduling.rs) |
| K106 | 旧连接或迟到的回执覆盖新装配 | 每次连接分配新代次，校验目录和目标修订号。断开时只撤回本代连接的授权 | [连接模型](../verification/NodeLink.tla)、[重连](../bridge/tests/network.rs) |
| K107 | 连接断开后健康报告恢复旧服务，或退役额度不足导致旧授权继续可用 | 先撤销连接的根组件与依赖分支，记录独立的撤销原因，目标移除前拒绝复活。等旧调用结束再完成回收 | [撤权模型](../verification/GrantDrain.tla)、[旧授权](../tests/target_overlay.rs) |
| K108 | 远端能访问隔离服务或未经授权的方法，或形成转发环 | 只在授权范围内导出本地可用服务。发现模式排除隔离项、私有项和未声明传输契约的服务。中继须逐跳开启 | [装配与权限](../bridge/tests/assembly.rs)、[发现与隔离](../bridge/tests/product.rs) |
| K109 | 双向调用串错响应、缺少父请求的回调进入内核、断连后重复执行 | 核对双方身份、请求、序号、授权和父请求。发送后失去结果报告不确定，不自动重放业务操作 | [回调](../sdk/tests/reverse_identity.rs)、[帧校验](../bridge/src/protocol/tests.rs) |
| K110 | 服务过载导致控制消息和应答无法发送 | 分开计量请求、应答、控制消息及在途数。执行后无法返回结果时保留执行状态的不确定性 | [过载](../bridge/tests/pressure.rs)、[发送队列](../bridge/src/channel.rs) |
| K111 | 多条路径重复投递同一事件、异步 Hook 重复调用下一步 | 每个来源选一条授权路径，逐跳校验并缩短路径。异步下一步使用一次性授权，绑定原调用 | [多路径事件](../bridge/tests/mesh_events.rs)、[远端事件与 Hook](../bridge/tests/events.rs)、[JS 事件授权](../bridge/verification/events.test.mjs) |
| K112 | 主动断开时只写出结束帧就退出，对端尚未接收且仍在发送心跳 | 双方均发送、接收结束帧后再关闭传输。等候确认期间停止新准入，超时撤回 | [双向确认、迟到请求与关闭超时](../bridge/src/protocol/tests.rs) |
| K113 | 监听器内的回调阻塞收帧，或事件请求先于较早的通知完成分发 | 将用户处理移出收帧任务。以每条连接的通知完成序号约束后续事件，对当前通知的嵌套回调放行 | [顺序模型](../verification/InboxOrder.tla)、[同一连接嵌套回调](../bridge/tests/mesh_events.rs) |
| K114 | 受监督进程重启后使用失效句柄或未确认的配置 | 新连接重新装配已确认的目标，旧句柄不跨代复用。工厂和进程启动命令由本机配置 | [进程恢复模型](../verification/RuntimeRestore.tla)、[语言运行时测试](../bridge/tests/languages.rs) |
| K115 | 重连时旧连接阻塞监听，或身份不符的连接顶替当前节点 | 限制并行握手数量。身份、作用域和协议全部匹配且允许接管时，先撤回旧代次再接入新代次 | [本机接管](../bridge/tests/product.rs)、[多节点共享监听](../bridge/tests/network.rs) |
| K116 | 同步调用占用唯一收发线程或引入循环等待 | 在单线程运行时发包前拒绝同步调用。多线程宿主在等待中处理已授权的嵌套回调，并限制嵌套深度 | [同步与异步混合调用](../bridge/tests/synchronous.rs) |
| K117 | 停用一条连接误伤共用监听端口的其他节点，或恢复时旧握手仍能发布服务 | 单独控制每个已授权对端，握手前后比对启停修订号。恢复前暂存最新装配目标 | [启停模型](../verification/LinkSuspend.tla)、[过期握手](../bridge/src/protocol/tests.rs)、[共享端口](../bridge/tests/network.rs) |
| K118 | 只更新服务时遗漏新增的子插件，或同一候选重复初始化 | 首次局部登记与单服务换版互斥。含局部登记的候选随完整目标提交，沿用已经完成的初始化 | [分支模型](../verification/ImageBranches.tla)、[候选回退与清理](../native/dylib/tests/services.rs) |
| K119 | 外围调用已结束，执行线程仍能修改服务或持有清理权限 | 宿主只借出本次调用的编辑权限，核对所属实例、当前版本和局部登记。服务替换后，原实现随最后一次调用释放 | [编辑权限](../src/service/scoped/edits.rs)、[通道测试](../tests/local_channel.rs)、[动态库实测](../sdk/interop/tests/scopes.py) |
| K120 | 初始化回滚或停用时清理失败，宿主仍将动态库解除映射 | 每个库实例保存首个清理错误。即使候选未发布，宿主也保留映射与资源占用并报告 `restart_required` | [清理结果](../native/dylib/sdk/src/scope.rs)、[卸载检查](../native/dylib/src/owner.rs)、[失败用例](../native/dylib/tests/services.rs) |
| K121 | 异步初始化尚未完成就把请求切到候选版本，或取消后遗留已登记的资源 | 初始化和提交分开。候选准备期间旧服务继续接收调用。拒绝、超时和取消触发候选清理，清理失败会阻止卸载 | [宿主初始化](../native/dylib/src/owner.rs)、[实际换版与取消](../native/dylib/tests/services.rs)、[错误注入](../native/dylib/verification/runtime_mutations.py) |
| K122 | 清理回调取得新版本的服务或借机发现未授权服务 | 启动、调用和清理分别借用所属实例的依赖。未移交的回滚没有依赖视图。已移交的清理只访问原绑定，不开放按名发现 | [依赖视图](../native/dylib/src/services/startup.rs)、[回收](../native/dylib/src/services/effects.rs)、[原绑定](../sdk/interop/tests/late_init.py)、[有序服务组](../sdk/interop/tests/groups.py) |
| K123 | 私有服务与任务组重复使用同一并发名额 | 同一次调用的委托共享原执行名额。父调用结束时先撤销授权并取消任务组，再归还名额 | [委托](../src/scheduling/loan.rs)、[公开接口反例](../tests/local_channel.rs)、[动态库任务](../native/dylib/tests/services.rs) |
| K124 | 可选的反向调用导致升级时重建调用方，或候选根据过期服务完成初始化 | 单服务实现换版时，插件只在初始化期间借用已声明的可选依赖。提交时校验注册身份、作用域修订和就绪状态。所需服务、监听器或装配结构变化时按完整目标处理 | [换版校验](../src/service/scoped/provision.rs)、[注册与权限反例](../tests/ctx.rs)、[可选依赖联调](../sdk/interop/tests/optional_init.py) |
| K125 | 旧发现快照、同名新副本或延迟握手复用撤回的授权 | 本机按独立授权审查清单，按单调修订整体替换。先隔离退役端口并撤回旧连接，再发布新身份与授权。仅导入的按需连接要等最后一个在途使用者离开才因空闲关闭。连接重建保留健康提供者的身份，重新装配产生新身份 | [成员管理](../bridge/src/routing/members.rs)、[握手与换版](../bridge/tests/routing/membership.rs) |
| K126 | 扩缩期间用过时的视图发起新调用，或把探测超时误判为已下线 | 具名服务池返回当前可见的实例、排空状态和未确认数量。调用插件决定是否等待和选谁。定向调用复核目标与授权，排空后拒绝新准入，失联时不改投其他实例 | [观察与定位](../bridge/src/routing/consumer.rs)、[执行前复核](../bridge/src/routing/provider.rs)、[发现模型](../verification/InstanceDiscovery.tla)、[慢探测与缩容](../bridge/verification/routing_cluster.py) |
| K127 | 多入口对同一会话作出不同选择，或回执丢失后重复执行 | 调用一旦可能已执行，无法确认结果时报告 `OutcomeUnknown`，底座不会自动重发。示例应用按租户记录首次分配，用操作标识去重。会话归属、外部写入保护和持久恢复由应用负责 | [调用结果](../bridge/src/routing/consumer.rs)、[示例索引与去重](../bridge/tests/routing/application.rs)、[同键争抢与回执丢失](../bridge/verification/routing_cluster.py) |
| K128 | 授权范围外的调用方通过通用代理或普通导出绕过绑定 | 调用方必须是当前作用域的获准实例。保护精确服务地址。两端核对方法模式和目标，实际实现继续通过本地 ctx 准入 | [调用侧](../bridge/src/routing/consumer.rs)、[执行侧](../bridge/src/routing/provider.rs)、[编译反例](../bridge/verification/mutations.py) |
| K129 | 节点源失联、卸载或热替换时，旧结果、错误来源或未清理连接继续授权 | 显式选择本地绑定并核对激活代次。失联超时或视图无效时清表并全量重取。源修订和本机修订分别维护，撤权后旧表即使尚未清理也不能再准入 | [订阅和撤销](../bridge/src/routing/source.rs)、[运行时反例](../bridge/tests/routing/source.rs)、[换版模型](../verification/NodeSource.tla) |
| K130 | 请求可能已执行，调用者却收到可安全重试的超时 | 排队超时和进入定向路由后丢失结果分别处理。申请和关闭的回执丢失后查询同一绑定，禁止自动重发业务写入 | [调用阶段](../sdk/src/channel.rs)、[路由回归](../bridge/tests/routing.rs)、[时序模型](../verification/RoutedDeadline.tla) |
| K131 | 目录重启丢掉已提交归属、发布暂存内容或重新开放已关闭的键 | 目录插件独占预置卷，写入同步后原子替换，父目录同步后才发布。缺失、损坏或 I/O 失败时停止授权 | [测试目录](../verification/distributed-profile/directory.rs)、[恢复模型](../verification/DirectoryRecovery.tla)、[断电验证](../verification/distributed-profile/partitions.py) |
| K132 | 慢节点放大查询等待，固定顺序使后面的节点长期得不到探测 | 每轮共用截止时间，轮换完整窗口并优先继续上轮推迟的探测。重叠的冷查仅在同一授权下共享结果 | [轮转规则](../bridge/src/rules.rs)、[规模与等待测试](../bridge/tests/routing/fanout.rs)、[握手阻塞](../bridge/tests/routing/cluster.rs) |
| K133 | 断连优化漏撤依赖，或索引更新混用不同授权快照的证书 | 在连接代次核对后仅跳过确无装配工作的撤销。对端名和叶证书一一对应，快照独立更新 | [撤销实现](../bridge/src/assembly.rs)、[撤销测试](../bridge/tests/assembly.rs)、[证书测试](../bridge/tests/network.rs) |
| K134 | 目录依赖已被撤销，旧装配仍列出该依赖，入口或执行端把未派发的请求误报为结果未知 | 在解析目录依赖时将失效绑定归为不可用。已发出的写入失去回执仍为结果未知。分别核对断链瞬间与服务撤下后的执行计数 | [目录解析](../bridge/src/routing/affinity.rs)、[固定撤销窗口](../bridge/tests/routing/affinity.rs)、[断链实验](../verification/distributed-profile/partitions.py) |
| K135 | 忽略提示导致冷查唤醒无关节点，或信任提示导致跨池误投与旧授权复用 | 只在获准名称中匹配提示。探测后仍比对完整实例 ID、连接代次和导出授权，接收时复核实际激活 | [定位提示](../bridge/src/routing/locator.rs)、[冷查模型](../verification/DirectedInspect.tla)、[跨池回归](../bridge/tests/routing.rs)、[按需 TLS](../bridge/tests/routing/cluster.rs) |
| K136 | 同池慢目标阻塞其他首次调用，列表与定向查找各自占满额度，或迟到的列表抹掉刚确认的连接 | 每个获准对端独立合并冷查，整池扫描独立等待。探测共用并发名额，合并结果时保留其他仍有效的新连接。实际发送前复核目标 | [探测实现](../bridge/src/routing/consumer/inspect.rs)、[并发模型](../verification/ConcurrentInspect.tla)、[并发上限和重连](../bridge/tests/routing/fanout.rs)、[跨进程双键写入](../verification/distributed-profile/fanout.py) |
| K137 | 节点清单自行决定信任、重载后复用旧权限，或对端公布不同服务形状 | 受信 Profile 选择本地根、独立叶证书、方向、池和方法。双方从本机批准声明校验契约，签发权随激活撤回 | [宿主权限](../host/src/runtime/network/grants.rs)、[准入模型](../verification/StandardProfile.tla)、[错误配置和越权用例](../verification/distributed-profile/standard.py) |
| K138 | 新实例复用旧名称、凭据或服务 ID，或清单不变导致信任撤销无法生效 | 工作负载和服务实例分别标识。独立检查信任文件，未变化的批准快照不推进本机成员版本。长轮询独立保留其截止时间 | [本机策略](../host/src/runtime/network.rs)、[重核与撤销](../bridge/src/routing/source.rs)、[阻塞复核的可控时钟回归](../bridge/src/routing/source/tests.rs)、[信任模型](../verification/ProfileTrust.tla) |
| K139 | 发现或目录在执行器线程上阻塞，或者无限制地启动线程 | 通过可选 `execution` 对接内核任务池。设置在途数、排队数量、字节和时间预算，阻塞工作必须自行设定 I/O 时限 | [Profile 解析](../host/src/runtime/profile.rs)、[动态库作用域](../native/dylib/src/services/task.rs)、[受管目录](../verification/distributed-profile/fixtures/store.rs) |
| K140 | 在线节点撤下最后一个服务插件时，查询误报协议不支持，或新插件接收旧绑定 | 分开处理服务通告缺失、通告不兼容和有效租约。动态池允许空视图，定向调用必须重新匹配实例。 | [服务通告模型](../verification/OfferLifecycle.tla)、[动态成员测试](../bridge/tests/routing/fanout.rs)、[独立扩缩](../verification/distributed-profile/asymmetric.py) |
| K141 | 等待者错过撤回、把无应答当成下线，或在空闲期各自反复探测 | 订阅后重读，按已完成的采样合并静默复查。通知只触发验证，等待结束释放按需连接。答复和超时都要复核当前授权 | [等待模型](../verification/InstanceWatch.tla)、[在途撤销模型](../verification/InspectRevalidation.tla)、[采样实现](../bridge/src/routing/consumer/inspect.rs)、[错峰与静默测试](../bridge/tests/routing/fanout.rs)、[按需连接](../bridge/tests/routing/cluster.rs) |
| K142 | 动态库把不明写入结果误当成拒绝，或静态检查漏掉方法的亲和约束 | 只接受完整的新版契约。调用结果独立返回，已提交的写入失去回执后须查证 | [回执模型](../verification/CallOutcome.tla)、[队列判断](../native/dylib/sdk/src/receipt.rs)、[真实镜像](../native/dylib/tests/preflight.rs)、[单向断链](../verification/distributed-profile/standard.py) |
| K143 | 调大调用预算后，未及时发现静默连接，或半帧输入让坏连接一直留在路由表中 | 可独立配置心跳间隔与整帧读写时限。完整帧才能开始下一次读取。未确认与撤销分别记录 | [时间模型](../verification/LinkTiming.tla)、[协议测试](../bridge/src/protocol/tests.rs)、[正式宿主](../verification/distributed-profile/standard.py) |
| K144 | 旧请求已读到有效绑定，尚在等回执、排队或执行时把键交给下一代 | 提供方在权威读取前登记调用。先冻结，再等全部持有者退出，最后按完整旧绑定持久化排空确认。动态库的所有者线程保留登记到方法 future 销毁 |
| K145 | 退役清单已清零，早先发出的首次申请或接管随后落盘 | 本机先关入口。目录把对激活 ID 的永久封存与申请、接管串行化。没有确认时只能继续查证 |
| K146 | 目录已换代，旧实例发出的外部写入迟到 | 交接中间保留应用步骤。在业务写入处比较代次并原子更新。仅有归属变更无法撤回已发出的 I/O |

## 框架层代码更新

| 失效方式 | 处理规则 | 验收 |
| --- | --- | --- |
| 不同单位的插件与本机 SDK 不匹配，或将某个版本的动态库与另一份清单混用 | 审核时核对目标平台、编译器及配套库摘要。动态库内记录清单摘要，安装前校验独立批准的制品摘要和清单绑定，装载时重新核对封存的字节 | [独立构建、错配拒绝与换版回退](../sdk/interop/tests/delivery.py) |
| 共享文件改变，只重载部分依赖者 | 按入口计算完整导入集合，受影响的服务和 Hook 一次提交 | Verus `reachable`、TLA+ `WholeRelease`、共享依赖联合换版测试 |
| 文件复制不完整、能力握手失败或装配修订过期 | 私有候选校验内容和声明，提交前检查基准修订。失败保持旧版及回退记录 | TLA+ `ApprovedOnly`、`NoAdvanceOnFailure`、实际启动失败和旧修订测试 |
| 长业务调用阻塞管理查询，或写操作与停机交错导致提前确认 | 本机请求分帧，查询与调用共享不可变宿主，装配单写。停机先排空已接手的工作，清理结束才确认 | [管理通道模型](../verification/ManagedControl.tla)、[真实命令测试](../host/tests/commands/control.rs) |
| 业务已成功，调用后的清理故障或旧镜像隔离却让调用方收到失败并重试 | 宿主保留原始业务结果，本轮回收情况单独返回，隔离记录由诊断和生命周期操作核对 | Verus `after_cleanup`、[真实父子插件和服务计数对照](../host/tests/commands/explain.rs) |
| 旧调用尚未返回时删除代码 | 由实例清理回调持有代码副本。缓存额度不足时拒绝新候选 | TLA+ `ImagesHeld`、`DiscardedImagesDrain`、同一调用跨越两次换版的实测 |
| 版本已通过启动检查，运行时发生故障 | 撤下故障服务，保留可恢复版本。操作方使用当前修订发起回退 | 历史回退测试 `agent/tests/hot_update.py` |
| 旧调用尚需执行 Hook，或插件线程、后台任务还在运行 | 保留原调用绑定，待内核允许回收后关闭入口。SDK 等待任务退出，宿主等执行线程和线程局部变量析构结束 | [动态库测试](../native/tests/lifecycle.rs)、TLA+ `ReachableCode` 和 `SafeClose` |
| 同一库反复换版、回退，加载器误用旧代码或提前释放额度 | 为每次加载创建独立的封存文件，检查入口属于这次加载的可执行映射。额度按同时保留的实例和文件大小计算，容量不足时自动监测可重试 | 历史换版及容量恢复测试 `agent/tests/native_libraries.py` |
| 清理、线程退出或系统卸载超时，或系统调用成功但库仍在进程内 | 未取得清理确认和线程退出证据时禁止关闭。已发起的关闭最多一次。未能确认库已释放时保留文件和额度，拒绝同 ID 再次加载，报告 `restart_required` | 额外加载引用、启动失败、任务异常、线程析构和系统析构超时测试，TLA+ `EvidenceRequired` 和 `NoRetry` |

历史实现在 `agent/src/code_update/reachable.rs` 中对导入关系进行遍历，Verus 验证了同一函数。对任意有效有限图，返回集合包含全部入口，对导入关系封闭，且包含于每个满足前两项的集合。队列中的模块索引互不重复，长度不超过模块总数，循环导入也能终止。文件到索引的转换、文件完整性检查、进程通信和回收由集成测试覆盖。依赖分析的输入是发布方声明的图，加载器不推断运行时拼接的文件名。

Verus 直接验证[动态库加载器的三个判断函数](../native/shared/unload.rs)。`may_reserve` 校验隔离状态和容量，`may_close` 校验最后一个持有者、线程退出和清理确认，`released` 要求系统调用成功且观测到映射已消失。[卸载协议证明](../verification/native_unload.rs)对任意自然数规模的调用和任务计数做归纳，证明清理未完成时不能关闭、隔离后不能转为成功、关闭后不能重新接纳调用。还给出了正常退出和映射观测成功时完成清理的有限步骤。

证明以插件遵循 SDK、任务全部登记、线程退出和映射观测结果可信为前提。指针操作、系统调用实现、并发通道与协议之间的对应关系由代码审查和实测覆盖。进程内无法限制任意原生代码自行创建线程、修改宿主内存或中止整个进程。超时只能限制宿主等待结果的时间，不能强制终止插件或释放系统加载器内部的锁。需要这类隔离时应采用独立进程。

## 形式化检查及范围

用[行为清单](../verification/contracts.toml)从生产路径追踪待核对的判定、模型和调用方。比如动态库卸载时，[共享规则](../native/shared/unload.rs)要求最后一个外部租约已归还、执行线程已加入且停止成功。[许可判定](../native/dylib/src/gate.rs)还要求计数清空且未过期。宿主消费许可后，关闭成功且确认映射消失才能报告释放。操作系统映射查询的可靠性属于环境假设。

该路径同时检查两套 Verus 证明、[NativeUnload](../verification/NativeUnload.tla) 和 [RustUnload](../native/dylib/verification/RustUnload.tla) 等有限模型、[旧调用跨越切换](../native/dylib/tests/events.rs)和[延迟关闭](../native/dylib/tests/late_close.rs)等行为。跳过线程加入、忽略关闭证据、仅相信关闭返回值三种变异分别要求证明失败、模型违规和指定行为测试失败。各项结论及限制分开记录，详见[验证报告](../verification/README.md#阅读结果)。

**验收分别检查安全性和活性。** 安全性要求每一步都不越权、不混用绑定、不提前释放资源。活性要求依赖稳定后装配能完成，已结束使用的实例能完成清理。对持续失败、永久挂起或外部无法撤销的操作，底座必须保留失败或占用状态，避免报告错误的成功。

### 请求截止时间和回收等待

标准宿主在业务入口计算单调时钟上的绝对截止时刻，通过 `Contracts::call_with` 及 `CallOptions` 交给服务。示例客户端使用同一个入口。底座在首次准入前按本跳的发送或提交时刻收紧时限，等待名额、重新申请配额和执行沿用该值。进程内镜像转交绝对时刻，避免先换算为剩余时长再重新计时。跨机器通信遵循 [DeadlineTransfer](../verification/DeadlineTransfer.tla) 的独立时钟偏差假设。旧式工具激活命令把截止时刻带入执行队列，执行线程在派发每个后台作业前复核。已经派发的作业仍需等到退出。宿主的收集器仍由 Tokio 限时，超时只表明等待未获确认，已发布的目标不会自动回滚。各阶段见[宿主手册](ctx-sdk/handbook-host.md#调用和回收的时限)。

[Clock::until_service](../src/scheduling/timer.rs) 在轮询前后核对截止时刻。排队、保留名额、配额重试、执行和过期后被父任务丢弃共用一个过期计数。一次受管操作最多计一次，不同服务和任务分别计量。计时请求通过 [WaitCharge](../src/scheduling/service.rs) 标记从入队到领取的等待，包括已预留的名额。请求结束时决定计为排队取消或到期，延后的节点清理只释放资源。挂起的请求借用时钟，复用原来的截止时刻。同一个唤醒器再次轮询时沿用票据。借用的唤醒器可能与其克隆使用不同的函数表。请求预算和作用域等待先比较借用值，无法确认同一任务时再比较克隆。两次都无法确认才重新登记。迁移到其他任务时先登记新票据，再撤销旧票据。已完成的 Future 即使被保留也应撤销计时票据。登记票据失败时立即以执行器不可用结束，迟到的析构不能把同一次操作再记为过期。已经交给驱动的唤醒可能迟到，唤醒本身不授予执行资格。请求时限早于或等于休眠到期时刻时，休眠无法成功，不提供冷启动提前扩容的证据。

共享时钟按来源分别保存请求预算和普通闹钟。多个线程登记的先后次序可能与截止时刻不同。每条队列只在末尾调整最多 8 项，更早的票据放入有序树，避免持锁线性查找插入位置。驱动仍按截止时刻、票据编号合并三者，同一时刻按登记顺序领取。仅当请求预算队列和有序树都没有到期票据时，驱动才直接取出普通闹钟中截至本轮采样时刻的全部到期项，跳过已取消的空位。取消按完整票据精确匹配，唤醒器在锁外释放或执行。

独立执行的动态库服务在投递前登记[执行凭证](../src/scheduling/service.rs)。每次轮询插件前，执行方独立检查调用的绝对截止时刻，即使等待方尚未发出取消信号。取消等待时，尚未退出的执行方保留原名额、路由和分片归还信息。借用视图只持有弱引用，真正执行才延长占用。最后一方退出后归还一次。[跨线程交接测试](../tests/local_channel.rs)覆盖借用、取消和并发退出。[阻塞镜像](../native/dylib/tests/fixtures/blocked_owner.rs)用文件屏障将调用方到期和执行方退出分开。等待方的调用配额与服务执行名额分别结算。

[CallDeadline](../verification/CallDeadline.tla) 在 0 至 4 的离散时间内检查一次调用，父时限和本跳预算可各自缺省。模型允许一次配额重试、迟到交接、正在执行的处理器延后退出和相同时刻的成功与过期竞争。排队或预留时结束的请求可以延后清理，清理期间时钟仍能前进。假设准入、轮询、节点清理和退出得到弱公平调度，实际执行的工作最终能退出。TLC 穷举 1,848 个不同状态，8 个变异分别破坏截止时刻、进入条件、成功边界、过期计数、取消计数、票据撤销、名额归还和最终排空。该模型不证明执行器的实时性，也不强制抢占同步代码。

[调度反例](../tests/scheduling.rs)检查父时限被延长、重复计数、漏记配额等待和接受迟到结果。[宿主测试](../host/src/runtime/timeouts.rs)检查超时与业务错误的来源、发布后等待超时及调用退出后的排空。[真实插件](../host/tests/commands/policy.rs)核对 5 秒上界和 5 毫秒服务预算。动态库退出与关闭仍需通过 [gate::permit](../native/dylib/src/gate.rs) 的源码级判定，并由[线程退出](../native/dylib/tests/failures.rs)和[系统卸载](../native/dylib/tests/late_close.rs)测试核对隔离阶段。现有 Verus 判定不覆盖系统时钟、调度延迟或操作系统卸载本身。

### 异步服务背压与自动并发调节

[AsyncAdmission](../verification/AsyncAdmission.tla) 检查一个实例的共享额度。模型覆盖纯异步服务、混合服务、异步事件监听、异步 Hook、同步入口、未分类接口、显式单路和显式限额八种情况。环境包含 6 个请求、1 或 2 路 CPU，以及无预算、固定产品预算或允许调节的产品预算。单核、无预算的异步冷启动另用 24 个请求覆盖普通连续扩容。6 个请求的场景区分普通挂起与有限计时器等待，其中一个场景将提供方上限提高到 257，检查单核冷启动和后续计时器试探的目标边界。模型要求冷启动的每份初始名额都有独立的等待依据，目标不超过资源允许的宽度。模型把无有效历史或已有 2、4 路有效历史作为初始条件，将计时和内存判断抽象为非确定选择。检查起始额度、分段放量、首次完成后停止放量、回退、在途上限、请求守恒与排空复位。活性要求等待者最终获得名额，已开始的请求能够结束。监听器场景将首个复核点缩小到 2 倍初始宽度，在 6 项请求中覆盖连续两次复核。混合服务场景保留实际的 256 倍初次目标。只有显式允许调节的产品预算可以续扩。每次放宽目标都须满载、有新的计时等待依据，资源上界不能提高，下一档至多翻倍。正向检查共 119,703 个不同状态，20 个错误变体全部产生预期反例。

Verus 检查[自动准入的判定条件](../src/rules.rs)，包括 `cold_ceiling` 在未获授权时保留首段上限。已有策略优先，所有接收契约类型必须明确，且至少有一个异步入口。宏根据服务签名和监听模式提供分类，动态库服务代理在异步通道内执行同步或异步方法。事件和 Hook 的派发语义由各自的契约决定。单次 serial 的监听顺序与实例级 single 分开验证。

[SDK 测试](../sdk/tests/auto_admission.rs)覆盖接收与发布方向、具名服务及显式策略。[混合动态库测试](../sdk/interop/tests/combined_admission.py)直接计数处理中的请求，验证服务与监听共用名额、只含异步监听的实例独立调节、裁决短路、包裹调用、一次性登记和卸载。借用外层名额的嵌套调用不单独反馈处理时间。以上验证不推断插件业务逻辑可安全重入，也不保证外部 I/O 的完成时间。

[SenderBackpressure](../verification/SenderBackpressure.tla) 覆盖三个有限请求（各计 0、1、2 个字节单位）、一到两个服务名额、零或一个缓冲位置、一个独立的共享额度及五组发送等待上限。模型检查了 8,635 个不同状态，检出八个错误变体。检查名额守恒、两类等待的载荷之和与条数、取消和重试的归还、业务至多进入一次及最终完成、取消或拒绝。假设共享额度最终归还、执行会结束、获准的调用能继续轮询。公平队列抽象为已排序的一条线，模型不覆盖任意数量的生产者、真实内存、永久阻塞的下游或线程调度时延。

[服务队列](../src/scheduling/service.rs)按来源维护等待顺序，缓冲请求和等待发送的调用共用同一条调度路径。`queueCapacity`、`queueBytes` 约束接收端缓冲。不能缓冲时，受管调用保留调用方 Future 和唤醒记录。顶层请求遇到作用域或内核额度不足时，[归还目标名额并订阅共享额度](../src/scheduling/service/capacity.rs)。共享配额通知只触发重查，调用前仍须重新确认服务绑定和权限。

[缓冲区外等待](../src/scheduling/service/pressure.rs)在同一服务池锁内计量。`senderCapacity`、`senderBytes` 分别可选，约束等待发送与等待共享配额的合计数量和载荷。`sender_room` 的 [Verus 契约](../src/rules.rs)证明数量与数学字节和必须同时满足上界，检查后再做减法。数量来自已有等待记录。每项声明最多 `usize::MAX` 字节，受支持的 32 和 64 位平台上以 `u128` 累加，输出和峰值在 `usize::MAX` 饱和，撤销后按精确余量恢复。累计拒绝在 `u64::MAX` 饱和。额度不足拒绝新增等待，不登记图边或增加等待峰值。同步调用和显式快速失败保留原行为。

服务名额交接时从对应等待项扣除载荷，预留未领取的名额已计入 `running`。交接前撤销由等待节点析构归还，交接后撤销仅归还执行名额。共享额度订阅只在首次挂起时计费，重新轮询同一订阅不重复计费，通知后仍保留到订阅退出。取消或截止时间到达需要执行器继续轮询或销毁 Future。实际执行尚未退出时继续占用名额。载荷不含捕获对象和调度记录，RSS 需在进程外采样。等待名额在来源间共享，轮转只对已登记的请求生效。

独占委托至 JS 宿主时，原有 `backpressure` 随授权下发，JS 侧使用单一 FIFO，在回执中报告等待发送数和峰值。Rust 核验存量已清零后才收回授权。委托不启用自动增长。当前授权没有独立发送预算和等待字节回执，开启背压并配置任一发送上限时拒绝委托，避免丢失约束。发送字节峰值只覆盖本地内核实际登记的等待。

[名额调节](../src/scheduling/service/window.rs)适用于支持背压的可重入异步单实例。未指定产品预算时保留原有自动调节。指定 `scheduling` 时默认固定，只有宿主插件条目额外设置 `adaptiveAdmission: true` 才在该预算内调节。起始名额 C 取激活时可用 CPU 并行度、插件声明上限和适用的产品上限中的最小值。当前名额记为 W。常规反馈要求还有请求等待。每收集 W 个有效完成样本，按 C × 处理总耗时 ÷ 轮询总耗时估计所需并发。轮询耗时包含同步阻塞，挂起时间可能包含下游拥塞或等待锁。该比值不能视为 CPU 利用率。估计值低于 W 时立即请求缩减，保留嵌套等待所需的名额，让在途调用自然完成。

[轮询观测](../src/scheduling/service/window/observation.rs)区分连续执行、普通挂起和计时器等待。[增长决策](../src/scheduling/service/window/growth.rs)只根据样本和传入的资源余量计算建议，不访问队列。[名额交接](../src/scheduling/service/window/handoff.rs)在服务池锁内复核条件并分配名额，探测内存和投递唤醒都在锁外进行。

扩容后用 W ÷ 平均处理时间估算服务速率。假设名额从 2 增到 4，平均处理时间也翻倍，吞吐就没有提高。单次唤醒延迟可能拖慢一整批请求，原先已在执行的请求也可能让第一批看起来偏快。因此以吞吐不变时的耗时增量为参照。正常翻倍时，实际增量不超过参照值的 1/4 就沿用快速增长路径。增幅不足一倍、退避后的重试或耗时增量较大时，保持当前名额，再取一批样本复测。复测增量达到参照值的 7/8 时视为接近串行，回到扩容前的名额。两个比例是用于过滤测量波动的经验值。

一次扩容确认提速后，如果该批所有请求都经历过短轮询和挂起，批内耗时接近，平均耗时变化不超过八分之一，宿主可将目标设到当前名额的四倍。上一轮也是加速试探且仍满足条件时，目标最多八倍。两档分别要求可用内存至少相当于三份或七份进程常驻内存，且都受轮询耗时估计和提供方上限约束。确认扩容时只要仍有请求等待即可，动态库单个调用方可在消费回复后继续补充请求。

普通扩容先至多翻倍。普通试探逐个释放额外名额，只有窗口已满、任务首次轮询在 32 微秒内挂起时才增加一个。同一任务反复挂起不能连续领取名额。第一条完成反馈即停止本轮放量。若加速试探中的返回耗时不到上一批均值的八分之一，即使经历过动态库异步往返，也退回试探前的名额并进入退避。后续退避到了重试时间，即使只做普通扩容，也会继续检查异常快速回复，避免将连续拒绝误判为吞吐提升。已获准的工作自然结束。快速返回可能是下游拒绝，也可能是正常的缓存命中。

动态库转交执行线程和等待下游都可能先返回 Pending。对于使用宿主计时器的处理器，宿主在本次调用的名额上统计仍在等待的有限计时器。只有调用挂起时仍有这种等待才记一次。调用方的截止时间、无限期等待取消、同次轮询内已丢弃的计时器都不算。嵌套调用使用各自的名额。

冷启动仍从 C 开始。没有近期记录时，同一服务占满 C 个名额，且每个调用都在等待单个宿主计时器，才可能在首条回复前试探。每个调用只记一次。多个计时器重叠、计时器撤销、请求截止时间截短等待都不能提供冷启动依据。同一任务组只有一个异步等待时，直接保存它的唤醒器。多个等待重叠时，按原有票号顺序登记和唤醒。重复轮询同一等待时，只有唤醒器变了才重新登记取消通知。

冷启动要求各次计时器的剩余等待在 1.024 至 250 毫秒之间，与首次等待相差不超过四分之一。不足 4.096 毫秒时，调用到挂起为止的轮询耗时还须不超过本次剩余等待的 1/32。例如剩余 2 毫秒时，轮询最多用 62.5 微秒。剩余 1 毫秒即使轮询很短，也要等首条回复后再考虑扩容。单次调用到挂起为止的轮询耗时不超过首次等待的八分之一，最多 1 毫秒。累计轮询时间受两项限制，一项是 C 乘以首次等待，另一项是每次 32 微秒外加整批共享的 512 微秒余量，用来容纳首次启动计时线程等开销。检查可用内存时释放服务锁，返回后重新核实资格。首条回复、名额撤销、条件失配或首次等待时间耗尽都停止冷启动试探。这个时间区间和轮询预算是经验值。

冷启动的首个目标取 256C、提供方上限、适用的产品上限和可负担宽度中的最小值。可负担宽度是 C 加上每份可用进程常驻内存对应的 C 个名额。每个合格的挂起仍然只增加一个名额。默认冷启动到 256C 为止。仅在产品明确允许调节、满载达到 256C 且原有预算还够时，最后一个在途请求也要提供同类等待依据，随后重新读取内存，下一段目标至多为当前宽度的两倍。此后只在完整的一段用完、仍有余量时继续复核。各次内存读数折算的宽度只取更小值。整个过程共用首次等待的时间和轮询预算、已放行数量及回退基准。检查期间出现极快回复时仍按原规则退让，检查结果不能恢复放量。检查返回零余量时关闭额外预取并丢弃未确认历史。

例如 C 为 4，产品启用调节并将 `maxInFlight` 设为 2,000。若资源充足，前 1,024 个请求全在同类计时等待中，第 1,024 次挂起可以在复核后多放行一个请求。若最初可负担的宽度只有 1,024，未配置产品预算，或产品显式指定 1,024 的上限，则第 1,025 项仍须排队。未声明的下游上限无法从等待时间推断。产品上限应计入其他实例和调用方占用的容量。

收到回复后继续按原有完成样本调节。首个完整的满载窗口中，若所有调用都挂起等待过宿主计时器，每次轮询不超过 128 微秒，总轮询耗时不超过处理总耗时的 1/32，最长处理时间不超过最短的 1.25 倍，则可提前试探。后续扩容还要求上一轮至少翻倍、速率改善、平均耗时变化不超过八分之一，且不在复测或退避中。目标最多 64W，逐档翻倍，每增加 W 份名额都要有一份进程常驻内存的余量，同时受轮询耗时估计和提供方上限约束。起步仍至多翻倍。之后在满载时，每个新观察到计时器等待的调用至多增加一个名额，首次回复停止本轮放量。仅交接执行线程无法取得这个名额。

若最长耗时超过最短的 1.25 倍，且匹配数达到试探前名额又小于当前窗口，下列两种情况会收缩至匹配数并退避。一种是均值超过参考耗时的 1.25 倍。另一种是至少十分之一的样本不匹配，且最长耗时超过参考值的 1.5 倍。若计时器试探的首条回复异常快，则在原名额和已逐个发放的名额数中取较大值回退，后者最多计入当前窗口的一半。再次接近上次快速拒绝的宽度时，先恢复到该宽度减一，再只增加一份名额。普通扩容与额外放量都遵守这一边界。默认模式在排空后保留尚未确认的拒绝边界，直到扩容确认有效或下一次正常排空。显式调节仍在本批排空时清除记录。计时器仅提供进度线索。若处理器先启动超时计时器再排队，仍可能高估下游容量。

排空后名额复位到 C。加速试探末段的完成数至少要达到该段观察到的在途峰值，偏离样本数通常不得超过峰值的八分之一。匹配要求耗时与参考均值相差不超过 1/4。普通挂起要求短轮询且轮询总耗时不超过处理时间的 1/128。计时器试探要求本次也有计时器挂起，并沿用 128 微秒与 1/32 两项限制。由计时器试探产生的历史，只能凭新调用的计时器挂起逐个恢复。取匹配数与峰值中较小的一项作为历史宽度，只有该宽度大于 C 才保留。

当所有回复都能证明只等了一个如期到期的宿主计时器、等待时长与参考均值相差不超过四分之一，且每次轮询不超过 128 微秒、总轮询耗时不超过该次等待的 1/32 时，可以容忍更多延迟回复。偏离样本数最多为峰值的一半，且偏离只能是处理耗时超过参考均值的 1.25 倍、低于两倍。偏离样本仍计入反馈，不计入可复用宽度。

计时器试探未能保留历史宽度时，下一批仍有机会从 C 重新收集冷启动证据。这要求完成数至少达到在途峰值，匹配数必须大于 C，且至少达到峰值的一半（向上取整）。其余回复都要通过计时器和轮询检查，且耗时超过参考耗时的 1.25 倍、低于两倍。例如 C 为 8、峰值为 9 时，即使有 8 条回复匹配，也不会重试。内存不足、快速拒绝或仍在退避时停用这条路径。

如果延迟超出了上述范围，只有该轮达到峰值宽度且收到完整回复、每项请求从首次挂起到结束只等待一个如期到期的宿主计时器，且时长与轮询预算仍匹配，才允许在下一批重新收集冷启动证据。重叠计时器、提前撤销、截止时间截短以及计时器到期后继续挂起都不能提供此证据。仅在判断能否重新试探时，允许每 32 个峰值并发中最多一个调用的最长轮询超过 128 微秒但不超过 1 毫秒。每个调用的累计轮询仍不得超过其计时等待的 1/32。这些慢轮询不计入可复用宽度。仍从 C 起步，下一批的等待和资源检查照常进行。

动态库的普通强类型调用可直接使用宿主返回的 Future。仅当调用借用原上下文、没有附加选项且未指定组成员或别名时，才走这条路径。宿主仍在首次轮询时校验方法、申请并发名额并进入插件。调用中的计时等待沿用当前上下文和较早的截止时间，跨线程等待继续由所属线程发回宿主。

普通已装配调用里的宿主等待直接登记在提供方原有的任务树中，首次登记与离场各持锁一次。撤回提供方时，按登记次序合并通知普通等待与已有任务组。局部分支或可单独取消的私有父组仍用原子树，保留组内取消和排空。动态库传入的绝对等待时间和截止时间保留到宿主，原调用的截止时间仍优先限制等待。

普通调用在第一次轮询时登记计时器和撤销通知。等待期间移动 Future 不会重新登记，执行任务变化时仍更新唤醒句柄。等待完成或被取消时立即释放登记，即使调用方仍持有已完成的 Future。

默认使用内核共享时钟。嵌入式宿主可通过 `HostStartup::with_tokio_wait_timer()` 将上下文的有限休眠交由启动时的 Tokio 驱动。底座通过 `KernelBuilder::wait_timer` 接收定时 Future 工厂，不依赖具体执行器。宿主须保证工厂及时返回、定时器唤醒最新任务、丢弃即撤销，并保持驱动运行到宿主关停。工厂无权决定准入、超时或取消。调用截止时间早于或等于唤醒时间时仍使用共享时钟，提前完成的外部定时器由共享时钟接管剩余时间。任务迁移时复用定时 Future。固定预算和借用原名额的继续调用不记录自动调节样本。可选驱动的到期顺序和精度由宿主决定。

共享时钟内的计时器按绝对到期时间和登记序号排列。短等待和较长的调用截止时间可以交错登记。宿主保留两个有序队列，每次追加到不晚于新计时器且最接近它的队尾；都无法追加时，按完整键放入有序表。唤醒时从三者中选出最早一项。撤销立即释放对应的唤醒句柄，队列中间留下的空位会批量回收。提供方撤回时，任务树按登记序号通知未撤销的调用等待和任务组，序号间的空缺不产生通知。带到期时间的等待在首次轮询中只登记一次取消通知。再次轮询时仍检查任务是否迁移。

复用历史宽度要求同一实例、同一服务的下一批在上次记录结束后 250 毫秒内挂起。重新检查内存后才允许从 C 逐个恢复，目标至多为历史宽度的两倍，并受提供方上限约束。每增加相当于 C 的名额须有一份进程常驻内存的余量，不足一档也按一档计算。可用内存只够恢复部分宽度时，以可负担的宽度为限。计时器放量过程中，每逐个放行 32 项最多容忍一次超过 128 微秒的轮询，仍不能超过参考耗时的八分之一或 1 毫秒。具名服务分别识别，事件与 Hook 不复用服务历史。服务内不同方法或同一方法的下游容量可能变化，短暂挂起无法区分独立等待与下游排队。已知硬上限时，部署预算仍然优先。

计时器记录过期后，旧宽度和参考耗时一起作废。上批已经通过保留历史的完整性和匹配检查，允许少量偏离样本，不再套用无法保留历史时的重试条件。上批没有内存不足、快速拒绝或退避，本批首次计时器挂起来自同一服务且最长轮询不超过 128 微秒时，才可以从 C 重新试探。这次挂起只计一次，仍须收齐所有初始名额的新等待并重新检查内存。不同服务、首答、名额撤销、已经开始恢复后才过期，都不能触发这次试探。模型将合格的过期情况归入无有效历史，时间边界及并发交接由[空闲后重试测试](../src/scheduling/service/window/tests/idle.rs)检查。

确认扩容无益时，先跳过若干批满载样本，再用新样本决定是否扩容。短请求首次跳过 8 批，连续回退时增至 16 批、最多 32 批。为避免慢服务长时间无法恢复，用 64 毫秒除以扩容前的平均处理时间，向下取整，至少保留 4 批，依此缩短等待。例如每次平均 10 毫秒时只跳过 6 批。这个经验值只用来估算批数，实际恢复时间还取决于后续请求的耗时和积压程度。扩容后若轮询占比过高而收缩，首次允许立即再试，反复收缩时也按上述规则退避，避免频繁读取系统内存数据。

复测通常与扩容前最后一批比较。假如单路下游恰好在那一批变慢，恢复正常就可能被误判为扩容带来的提速。退避结束后再次尝试翻倍时，调节器会检查退避末尾连续四批的平均处理时间。只有四批的名额相同、每批至少三个请求，才保留其中第二短的均值作为参考。取最近四批，避免退避越久越容易选中偶然的快请求。允许两批并列，单批缓存命中不会独自决定结果。

如果扩容前最后一批比这个参考值慢，并且复测符合先进先出的排队特征，调节器就用参考值判断是否提速。调节器按采样顺序检查各个请求。所有请求都应在首个样本完成前开始，开始时刻和完成时刻都应依次不减，完成时间跨度还要大于该批平均处理时间的 1/4。例如平均处理时间为 20 毫秒时，在 5 毫秒内集中完成的请求仍沿用通常的基准。调节器复用最后一次轮询的结束时刻。下次退避时长仍按扩容前最后一批的实际均值计算。

这些条件只能帮助判断是否在排队。估算吞吐时只看排空前的满载请求，中间可能有空档。复用历史时还会检查队尾的完成记录。快慢请求混杂时，调节器仍可能高估下游容量或延迟扩容。

确认提速后清除退避记录。退避期间动态库仍允许下一批请求到达准入队列，执行名额保持受限。内存检查未通过时停止扩容及额外预取。如果嵌套等待暂时阻止名额缩回初始值，后续满载采样时会重试收缩。[归还执行名额](../src/scheduling/service.rs)时，若队列和在途调用均已清空，就复位整个反馈状态，解除内存限制。已转交给等待方、尚未领取的名额仍算在途。显式预算始终跳过上述调节。

Verus 对 [probe_width 与 growth_room](../src/rules.rs) 核验增幅不超过当前名额、结果不越过声明上限、可用内存与进程常驻内存的比较条件。[Linux 探测](../src/scheduling/service/memory.rs)读取可见 cgroup v2 各层 memory.high、memory.max 和 memory.current，并与系统可用内存取较小值。仅在增长前探测，读取失败时不扩张。该判断属于试探保护，无法预测单次调用未来的分配量，不能替代宿主总限额和操作系统隔离。证明不覆盖运行时测量精度、吞吐最优性或实际内存峰值。

### 启动预算与换版

标准宿主假设配置与批准记录来自受信任的操作者，启动后不在线替换服务通道、任务池或桥接节点。[Profile](../host/src/runtime/profile.rs) 使用 SDK 校验每份服务预算，将副本范围和准入选项归一化，按插件 ID 保存。全局设置按类型比较。若新配置与启动预算冲突，[预检和加载](../host/src/runtime/updates.rs) 在注册或发布前拒绝，保留原选择。恢复相同预算后可以重新预检。应用不同预算要求操作者重启，并且启动依赖、插件和资源可用。

Verus 对 [`compatible_profile`](../host/src/runtime/rules.rs) 检查三个布尔输入的充要条件，[三个反例](../verification/proof_mutations.py) 分别跳过服务、执行池或桥接比较。`admit_plan` 单独检查条件加载是否持有有效的计划和一致的输入。证明假定输入比较正确。文件解析、摘要采集、预算归一化、拒绝前后的服务行为及重启效果由 [Rust 与 CLI 用例](../host/tests/commands/policy.rs) 检查。下述 `SlotReplacement` 模型只覆盖换版本身。

### 动态库初始化与依赖清理

[SlotReplacement](../verification/SlotReplacement.tla) 检查一次单服务换版。可选服务的绑定、注册身份或就绪状态可以在初始化期间发生一次变化。运行时以注册凭据和插件实例共同校验访问权限，释放临时视图后才允许提交。若准备时的注册或修订已失效，必须放弃候选。模型假定初始化、提交或拒绝最终得到调度。模型不覆盖任意插件的内部状态和外部副作用。

[ImageImports](../verification/ImageImports.tla) 模拟一个在用版本、一个候选、一次旧调用和一个可异步等待的清理动作。候选在初始化成功后才可提交。若插件在移交清理动作前失败，回调没有可借用的依赖。已经移交的回调只能使用所属实例的绑定。清理回调尚在等待服务时不得释放映射，清理失败时应隔离。已提交的旧实例应在旧调用结束后进入清理。

活性假设是初始化能完成、失败或超时，已接收的调用最终结束，清理能成功或明确失败。模型对进入清理后的完成动作采用强公平性，允许清理期间等待依赖。模型不保证任意阻塞代码能够终止，也不验证具体 trait 的 ABI 和 Tokio 的调度实现。33 个状态及 7 组错误变体通过 [TLC 检查](../verification/model_mutations.py)。[初始化与清理测试](../sdk/interop/tests/late_init.rs)直接编译同一份插件源码，核对强类型查询、按名查询、回滚、卸载和依赖替换。清理时没有按名发现入口。

对调用期间的临时授权，[Continuation](../verification/Continuation.tla) 检查一个调用帧最多同时借出一个名额和取消后不再借出，[TaskScope](../verification/TaskScope.tla) 检查任务组的取消与排空。动态库侧的 [任务入口](../native/dylib/src/services/task.rs) 通过宿主使用上述名额。两个调用方同时借用同一执行名额时，无法安全等待的嵌套调用返回 `WouldDeadlock`。模型不覆盖插件自行创建的线程、协程或未经过底座的调用。

### 动态库局部挂载与服务更新

[ImageBranches](../verification/ImageBranches.tla)限定为一个活动版本、一个候选和一个在途调用。检查登记与快速更新互斥、含登记的版本不走单服务更新、旧调用不得向新版本追加登记，以及最后一次调用和清理完成前不能解除映射。假定在途调用最终返回、清理正常完成、卸载获得调度。共 26 个不同状态，5 个违规改动分别触发不变量或活性检查。

[动态库适配器](../native/dylib/src/services/scopes.rs)复用内核的局部挂载、作用域和清理栈。同步编辑经过[调用许可](../src/service/scoped/edits.rs)，异步挂载沿用发起本次调用的上下文。[服务测试](../native/dylib/tests/services.rs)观察清理顺序、放弃候选、重复提交与映射回收。[动态库调用测试](../sdk/interop/tests/scopes.py)核对在途服务更新和越权拒绝。时序模型不覆盖二进制兼容性、原生内存安全及任意并行交错。源码证明的范围仍限于下文列出的判断函数与抽象协议。

服务撤下与代码卸载分开确认。正常停用时若清理失败，内核报告 `Reclamation { published: true, .. }`，表示装配变更已经生效，资源回收仍有错误。初始化回滚时，候选未曾发布，宿主同样检查清理结果。两条路径都要求失败映射进入隔离状态，直至宿主重启。该行为由真实动态库测试覆盖。

### 宿主热更新回执

[宿主](../host/src/runtime.rs)在独占变更期间读取选择，安装目录的共享锁覆盖校验、提交、回收和候选回滚。整批提交和单服务替换都以底座提交结果为准。`Descendant` 和 `Reclamation { published: true, .. }` 证明父级已经发布，此时更新选择、作废计划，并保留后续清理与注销错误。整批提交只在取得目标报告时记录确切修订号。发生回执丢失时，客户端报告 `outcome_unknown`，不重放。

[回执模块](../host/src/runtime/receipts.rs)独立核对旧实例回收和加载器登记。每轮等待只覆盖初次收集时已出现的修订区间，重新收集后仍有工作则报告待完成。等待预算结束不会释放旧调用的绑定，也不会撤销已经生效的选择。进度依赖旧调用和清理动作最终结束，隔离镜像必须通过进程重启清除。并行收集者的失败信息以底座保留的最后一次失败为限。只有获得的错误才会写入回执，回执不提供持久化审计记录。

`contract.host_retirement` 中的 Verus 证明直接使用[生产判定](../host/src/runtime/rules.rs)。`selection_changed` 核对单服务编辑、制品输入及版本变化。`release_stage` 的前提是宿主能按操作前记录的序号在同一加载器读取真实存活和隔离状态。四个[反例](../verification/proof_mutations.py)分别制造无变化发布、版本变化保留旧计划、存活镜像提前释放、隔离误报释放。证明不涉及系统调用、序号采样与异步执行顺序。这些边界分别由[动态库测试](../native/dylib/tests/services.rs)、[宿主测试](../host/src/runtime/receipts/tests.rs)和[命令行回归](../host/tests/commands/receipts.rs)核对。

### 业务调用与回收回执

[标准宿主](../host/src/runtime.rs)先按调用时限确定业务结果。[发布](../src/runtime/publication.rs)在内核锁内将旧装配和本次调用关联，限于实际提交的子插件变更。调用标记跨轮询迁移，限定同一内核和作用域实例，不持有旧装配。清理结束时先保存本次调用的首个失败，再从待回收集合移除旧修订并通知等待者。常驻命令和控制台保留业务值，仅在相关回收异常时附加 `host_cleanup`。嵌入方通过 `call_with_receipt` 读取具体原因。两者同时出错时，`CallCleanupError` 的首要错误仍是业务错误。

有已选子插件时，[调用跟踪](../src/runtime/reaper.rs)在一次轮询内暂存同一内核新发起的自动回收通知。若轮询挂起或因异常展开，则恢复上层后立即发出通知。业务返回时先核对业务时限，再交接自动回收通知。标准宿主用 Tokio 阻塞线程池执行自动回收的首次轮询和后续唤醒，避免把同步清理留给负责唤醒的插件工作线程。原生内核默认在通知线程上推进自动回收。即使最后一个旧名额由其他请求释放，也只有发起变更的调用等待相关回收，等待占用原有的异步等待额度。[子插件变更](../src/runtime/composition.rs)的前后检查会跳过这些已有自动回收任务的旧装配，管理事务与停机仍检查全量。超时或取消只结束观察，不能提前释放镜像。显式收集器、阻塞线程池饱和、插件自身的阻塞代码及受保护的在途请求仍可能延长等待。

[回收归属模型](../verification/CallReclamation.tla)覆盖同一作用域两次发布、最后一个旧名额由其他请求释放、乱序清理、覆盖全局错误、取消和超时。假设旧名额最终归还、执行器持续运行、清理最终返回。模型检查等待条件和失败归属，未模拟原生插件内部的调度与 I/O。[联合测试](../tests/extension_contract.rs)检查跨线程轮询、旧调用释放和各自失败修订号。[宿主测试](../host/tests/commands/control.rs)在真实插件的同步及异步清理期间核对其他请求与重复卸载的回执。

[自动回收模型](../verification/RetirementWake.tla)检查排队、执行和任务被丢弃时的交接。首个通知先取得轮询权，后续通知合并到同一轮询任务。若执行器丢弃提交，提交对象的析构在当前线程接手。该路径可能同步等待，执行器需保证执行或释放提交。[清理交接模型](../verification/CollectorHandoff.tla)假定一次轮询终会返回或展开、宿主执行或释放交接回调、已接手的清理可继续推进。[Rust 测试](../tests/composability.rs)核对嵌套、跨线程交接、另一内核、取消、异常展开和提前完成的并行收集。对应的[行为反例](../verification/runtime_mutations.py)覆盖提前运行、遗失通知和误收其他内核的通知。

`contract.host_retirement` 中的 Verus 规则 [`after_cleanup`](../host/src/runtime/rules.rs)以业务调用和收集器都已给出结果为前提，证明原值或原错误与可选的清理原因同时保留。[反例](../verification/proof_mutations.py)分别把成功改为失败、丢弃清理告警、调换两种错误。[时限测试](../host/src/runtime/timeouts.rs)核对回收超时和结果未知的错误类型。[命令行测试](../host/tests/commands/explain.rs)核对提供方完成数、新发生的子插件清理故障、隔离状态和停机检查。证明不覆盖插件内的外部副作用和回执送达。客户端失联或业务超时仍须按操作标识查证。

### 只读装配与就绪诊断

[作用域快照](../src/runtime/diagnostics.rs)的两个入口都只读取已经发布或显式打开的作用域。`Kernel::scope_readiness` 和 `Kernel::scope_snapshot` 在同一次内核状态锁内获取注册表、目标、用量、容量等待和已生效的撤权。活动调用和任务可以在采样时结束。前者不遍历服务池，后者在锁内只复制所属池的引用，释放锁后逐池读取，返回值不保留实例、服务句柄或池。没有调度功能的构建不提供池字段。挂起原因来自已提交的必需依赖和可用性记录，读取不会执行插件的检查函数或代替回收者。

[宿主诊断](../host/src/runtime/explain.rs)要求调用方保证读取期间宿主的选择集不被写事务替换。只读入口不发起预检、占用名额或修改条件令牌。运行预算取自宿主保存的启动值。磁盘比较使用安装目录共享锁，冲突或文件读取失败时仍报告运行状态，比较结果未知。假设目录由可信操作方控制，文件系统和锁持有者最终返回。加载器映射、队列计数、文件和 `/proc` 互相独立。不能用相同的 `revision` 推断镜像未发生原地替换，不能用某个瞬时计数承诺未来的可用性。进程线程按挂载命名空间中的任务 ID 核对当前线程，其他线程和子进程仍可能在扫描中退出。

[组件注册](../verification/ComponentRegistry.tla)、[目标装配](../verification/ManagedAssembly.tla)、[容量恢复](../verification/CapacityResume.tla) 和 [可用性](../verification/Availability.tla) 模型限定发布、失效、等待和重新装配。活性依赖容量释放、目标稳定和执行器继续推进。[生产规则](../src/rules.rs)中的版本推进、优先选择、通道上限和试探宽度由源码级证明检查。模型和证明不覆盖 JSON 编码、Linux 目录枚举和所有锁交错。

[运行时反例](../verification/runtime_mutations.py)分别引入用量版本错误、把已撤销实例当成优先项、把起步值当成上限、简查读取全部池。要求编译成功并被[快照](../tests/diagnostics.rs)或[调度](../tests/scheduling.rs)测试拒绝。另用 [宿主回归](../host/src/runtime/explain/tests.rs) 和 [CLI 实测](../host/tests/commands/explain.rs) 检查依赖定位、服务就绪、故障分类、隔离和敏感文本。`explain` 只展示错误类别、组件与数字任务 ID，限制回收明细数量。直接嵌入内核得到的 `TargetReport` 仍含原始错误，应留在可信边界内。

### 增量契约与按名访问

对准则 3、4、5、9 和 10，`ctx.get(name)` 先解析调用方已声明的依赖，沿用服务契约对应的编码器、绑定和访问检查。可选依赖缺失或被隔离时不会改用发现授权。只有未声明的增量服务才走 [`discovery_allowed`](../src/rules.rs)。该谓词由 Verus 校验，要求已提交调用、已获授权、非已有声明或路由目标且非自身导出。字符串匹配、声明优先级、目录可见性、实际授权传递及动态库装载由 [SDK 测试](../sdk/tests/lookup.rs)和[动态库调用测试](../sdk/interop/tests/discovery.py)覆盖。

[作用域反例](../tests/ctx.rs)覆盖前缀边界、具名路由、组成员、跨作用域隔离和调用快照。[独立动态库验证](../sdk/interop/tests/discovery.py)在旧插件运行后生成新服务键和方法，核对候选失败、上线、换版、撤回与重新授权。活性以提供方的启动依赖满足、装配成功提交为前提，旧库释放还要求在途调用结束。契约登记不赋予普通调用方访问权，按名授权也不能隔离任意原生代码。

### 实例发现与定向调用

[可选路由模块](ctx-sdk/distributed-routing.md)由宿主授予具名服务和发现能力。调用插件使用当前视图决定目标。发现结果可能滞后，采样和实例 ID 都不能授权执行。应用若需同键归属、顺序、持久恢复或外部写入保护，应在其权限域内定义并验证这些性质。

[内核判定](../src/rules.rs)的 `paired_imports` 检查两个具名导入是否指向同一提供者和实现名，并排除局部遮蔽。调用和发现沿用原有依赖与激活状态复核。[Bridge 判定](../bridge/src/rules.rs)的 `source_update` 检查当前绑定、原始清单容量、正修订及重列时的相等条件，`membership_update` 检查已应用和撤销中的修订边界，`same_grant` 约束缓存定位符的对端、连接代次和导出授权，`route_allowed` 检查请求方法、实例 ID 和排空状态。Verus 仅证明判定函数与规约的一致性。作用域和身份输入由内核和经认证的 Bridge 会话提供。

[标准宿主准入](../verification/StandardProfile.tla)将每个请求分成入队、准入和完成。允许缓存过时，目录失联，租户或调用声明无效，以及同址换代。4,728 个不同状态检查未授权调用不能进入、符合条件的准入不丢失、公平调度下已入队请求可得到决定。12 个模型变体分别移除授权、有效性或公平条件。模型中的“完成”包含明确拒绝。它没有证明跨系统写入恰好一次。

[本地信任](../verification/ProfileTrust.tla)将来源激活、工作负载代号、凭据、采样和发布拆开。1,971 个不同状态覆盖来源撤销期间的迟到结果、同一清单上独立更新凭据和空闲重核。5 个变体分别破坏当前性、凭据匹配、重复发布和两个公平条件。允许物理文件变化到本机完成观察之间有间隔。收敛要求输入最终稳定、读取有限、调度公平，假定 TLS 能正确核对证书。不会由模型推出固定的撤销时延。

[等待变化](../verification/InstanceWatch.tla)在一名获准的调用者、一次等待和七个有序观察点下检查先订阅再采样、通知在采样期间到达、失联无通知、撤权及取消。模型覆盖来自其他激活的游标、过期游标、无游标旧版以及成员变化后恢复原集合的场景。若可见状态最终稳定在变化后或等待已经撤权，且比较、计时器与撤销能够持续获得调度，则等待最终完成或终止。模型有 1,251 个不同状态。具体间隔由 [refresh_ms](../bridge/src/rules.rs) 的整数规则限制，消费端可进一步调低上限。错峰等待与定时复查使用 [Tokio 可控时钟](../bridge/tests/routing/fanout.rs)验证。正式宿主还会在先收到一次正常回包之后静默阻断链路，再恢复原实例。

[在途撤销](../verification/InspectRevalidation.tla)用一个已采样的授权、一次替换和一次并行定位，分别检查成功答复、超时和因预算不足而未发出探测。共 56 个不同状态。假设探测有结果或达到本地预算，且发布动作最终被调度。旧授权撤销后不得保留它的位置，另一个调用刚确认的新位置不能被旧轮次覆盖。失败或延后计数保留原始工作量。模型逐个端点描述复核时的结果，未假设全池快照原子完成，也不涵盖复核后的变化。实际发送仍要检查授权和目标实例。见[实现](../bridge/src/routing/consumer/inspect.rs)及[撤销与换连接测试](../bridge/tests/routing/fanout.rs)。

[调用回执](../verification/CallOutcome.tla)用同一客户端的一读一写穷举提交前终止、提交后拒绝、执行和丢失回执，共 90 个不同状态。对每次调用单独分类，普通字符串不构成执行证据。提交后丢失回执的写入必须报告未知。在决定动作可获得调度的假设下两项操作最终结束。模型中每个请求只能提交一次，不覆盖外部调用者主动重试、服务的副作用幂等或目录副本一致性。真实队列和并发同文错误另由 [动态库 SDK 测试](../native/dylib/sdk/src/services.rs)核对。

[服务通告生命周期](../verification/OfferLifecycle.tla)固定一个已认证连接，不改变节点清单。通告可依次经历缺失、受保护、撤回、版本不兼容、普通和重新受保护，允许观察者错过中间版本。模型区分动态池与显式指定提供方，检查空视图、错误分类、不能将受保护请求降级、旧实例不会命中新激活。有限次变化结束后，假设弱公平的刷新最终执行，观察版本应当追上当前版本。模型中的准入是一项原子判定，不涉及准入后丢包或消息重放。

[发现超时](../verification/SourceDeadline.tla)用离散时钟表示一次长轮询和本机信任目录的复核，允许阻塞读取在取消后继续占用名额。30 个不同状态检查复核不延长原有时限、同一时刻到达的结果需要重验时限、撤回后迟到结果不能恢复授权、每个订阅最多一个在途文件任务。10 个变体破坏上述条件或移除公平性。时钟和超时处理获得调度时，原长轮询最终结束。恢复另需旧读取释放名额、全量重列和重新授权成功。此模型不约束系统调用耗时，也不保证网络清理在指定毫秒内完成。

[正式宿主的反例](../verification/distributed-profile/standard.py)直接执行 `kernel serve`，检查 Profile 的插件角色、审批和具名隔离，动态装入、撤销以及作用域下真实的阻塞任务。源码证明只覆盖共享判定函数。插件发布和持久化语义仍需用各自实现和故障实验检验。

[NodeSource](../verification/NodeSource.tla)枚举固定清单、Kubernetes、外部来源和无来源的配置，检查对等网络的来源唯一性、Kubernetes 执行预算和仅运行目录时的配置。模型还模拟两个修订空间独立的合法来源、中间的空档和未授权提供者，允许结果迟到和撤销延后。模型检查只有当前授权绑定才可发布成员和准入。假设装配最终稳定、旧请求最终完成或取消、失效清单最终撤销、当前健康来源有机会持续返回最新全量视图，成员表最终收敛。模型把一次修订的内容抽象为单个值。同修订重列的内容比较、超时、传输故障与策略回调由实现测试覆盖。

[Bridge](../bridge/src/routing/discovery.rs) 按 Profile 读取固定清单或 Kubernetes EndpointSlice。对等组只能配置一个来源。宿主拒绝将内置发现与旧版 `bridge.source` 混用，Kubernetes 读取还要求执行预算。内置组件与 Bridge 一同装配和撤销。[清单接口](../sdk/src/routing.rs)要求来源合并分片、检测上游缺口并在无法确认时返回错误。只有完整视图才能更新清单。信任配置须独立鉴别允许的地址、证书、角色和权限。插件自身的错误心跳、伪造的平台数据和发放错误的凭证超出了模型的保证。同步审查要及时返回，调度器必须能推进超时和取消。发现中断会以可用性为代价撤回受影响的动态表，已启动的业务仍服从自身的取消与执行语义。

[InstanceDiscovery](../verification/InstanceDiscovery.tla)以一个服务地址、两个实例 ID 和七个有序环境状态模拟重连、授权变化、换版和排空。模型允许选择旧 ID、滞后观察和跳过清单修订，检查旧授权、错误目标与排空中的新调用不会被接收。假设环境最终稳定且观察最终能完成，成员视图收敛。该性质不保证在持续故障、资源耗尽或无限扩缩时取得新快照。

[采样判定](../bridge/src/rules.rs)的 `reuse_sample` 要求样本在时限内且授权集合相同。查询缺失 ID 时还要求集合非空、确认数等于授权数且没有超时。该判定依赖[探测实现](../bridge/src/routing/consumer/inspect.rs)确保每份授权最多返回一个候选、实例 ID 唯一、发布前复查授权。它只决定本轮是否重发探测，不能证明整个集群不存在该 ID。[回归测试](../bridge/tests/routing.rs)使用可控时钟检查窗口过期、授权变化和部分超时后立即恢复的调用。

Verus 检查 `join_search` 只允许同一组授权下的重叠冷查共享一次不完整的结果。`next_probe` 检查循环游标的范围、跨尾部时的算术和剩余距离的递减。对固定顺序的 n 份授权，n 大于 32 时每轮给 8 个连续位置保留整轮预算。若调用持续有足够的预算和空闲探测名额、执行器及时调度、授权集合和顺序保持稳定，至多 ⌈n/8⌉ 次实际扫描即可让每个位置轮到一次。这个推论只保证探测机会，无法保证有应答。缓存命中和中途取消不计为新完成的扫描。

单点定位不推进整池扫描游标。没有待续扫描时，上一轮唯一的应答者可在原有 8 个轮转位置之外使用一个完整窗口，仍受 32 路上限约束。[受控时钟测试](../bridge/tests/routing/fanout.rs)把它放在 64 个静默对端之后，延迟 320 毫秒应答，然后再让其静默。两轮均核对当次的响应，旧候选不能顶替未确认的对端。

[大池压力测试](../bridge/tests/routing/fanout.rs)的 `bounded_rounds_cover_a_stable_pool_under_pressure` 分别检查 4,096 和 2,048 份授权。在同一逻辑 CPU 上同时运行两个独立的四线程执行器时，首轮只确认 2,361 和 2,697 个实例。两组在第三轮都覆盖了全部 4,096 个实例，缩容后都在第一轮覆盖剩余 2,048 个实例，并对每一份实例身份执行定向调用。每轮按确认、已探测未返回、未发出分别记账。500 毫秒限制本轮发出及等待探测的时间，调用侧还会观察到排队、调度和结果处理。以上为进程内独立内核的单次压力记录，无法界定实际网络的收敛时间或承诺三轮内必然完成。

[DirectedInspect](../verification/DirectedInspect.tla) 枚举两名对端、五种提示集合、重连、换授权、撤权和同名替换，检查只探测给定范围、发送时具备完整 ID 确认和有效授权、接收时不会改投后继实例。健康且稳定时，旧格式和正确提示均须到达原目标。223 个不同状态和 8 个错误变体分别检查安全性与进展。假设对端如实报告自己的激活，取得调度的步骤最终返回。模型把提示视为任意集合，没有假定指纹不会冲突，也没有对指纹算法、序列化、真实时延或 TLS 实现做证明。途中的消息仍可能执行，必须按结果未知的规则处理。

[ConcurrentInspect](../verification/ConcurrentInspect.tla) 用两个共享名额模拟慢查询、同一目标的第二个查询、另一目标的健康查询和旧列表。慢查询可以一直占用一个名额、超时或取消。假设其他步骤得到公平调度，其余查询能应答或完成超时处理。检查额度守恒、同目标等待和接替、跨目标进展、旧列表无法恢复旧授权或删除新定位。检查 208 个不同状态和 9 个错误变体。它没有保证在名额持续耗尽时仍能及时返回，也没有证明执行器或信号量的实现。运行时使用 32 个名额，实际检查一个停顿的定向查询与 32 个列表目标同时竞争时，列表先发 31 个，另一个延后，超时后归还全部名额。

[受控时钟测试](../bridge/tests/routing/fanout.rs)在 64 个静默对端后放一个健康对端，另用 256 个静默对端检查推迟后的轮换。65 个慢对端的用例能检出只切短时间片的饥饿问题。8 个重叠冷查共享一次失败，随后新请求立即重试定位。真实 TLS 握手的等待时间从加入采样时起算。[并发握手测试](../bridge/tests/routing/cluster.rs)使 TCP 监听端不响应 TLS。并发上限、定时器调度、缓存失效、完整授权集合的构造和实际吞吐均需运行时验证。

[公开调用测试](../tests/ctx.rs)覆盖成对依赖和单跳附件隔离。[服务测试](../bridge/tests/routing.rs)覆盖授权、排队、取消与结果未知。[成员测试](../bridge/tests/routing/membership.rs)覆盖本地与跨进程代理、非关联装配、重复修订、过期握手及热换。[节点源测试](../bridge/tests/routing/source.rs)验证旧绑定、重列、丢失心跳、拒绝外部替代和授权失败。[容器验收](../bridge/verification/routing_cluster.py)通过独立订阅、回放过期版本、切换发现插件、双向 TLS、独立前端、延迟和断网注入、旧地址复用检验同一套机制。测试用的任务索引是应用插件。该进程不提供持久恢复。

### 调用身份与强绑定

[RemoteBindings](../verification/RemoteBindings.tla)检查两份底座争用一个键时的[事务条件](../bridge/src/routing/bindings/etcd.rs)。在读取与提交之间允许实例退役、标记丢失或另一份底座先写入，也允许写入成功后丢失回执。模型检查首次绑定唯一、计数一致、退役实例不能接收新绑定、标记失效后不得写入以及回执真实。它假设存储按顺序原子提交、没有外部写入和回滚，未证明网络活性、etcd 实现或 Rust 源码。关闭与交接分别由 InvocationAffinity、AffinityHandoff 覆盖。正式宿主的[存储故障实验](../verification/distributed-profile/static_source.py)检查中断期间的拒绝行为与恢复后的原记录。

单机回环测试的 [SharedBindings](../verification/SharedBindings.tla)检查两份 Bridge 同时为一个键申请不同实例时的互斥、首次分配唯一性、关闭后禁止重用和回执一致性。允许进程在取得目录锁、写临时文件、替换文件后退出，也允许存储临时失联。模型假定同一份持久存储、进程退出释放锁、原子替换及记录不回退，不证明文件系统实现、跨机锁兼容性、断电持久性或等待公平性。[实现](../bridge/src/routing/bindings.rs)采用目录锁、文件与目录同步及有界快照。把已提交记录恢复到历史版本超出该实现的能力，故共享文件模式不启用故障接管。五项反例分别放开互斥、覆盖已有归属、重用关闭的键、错报获胜实例，以及在存储失联时确认请求。

[InvocationAffinity](../verification/InvocationAffinity.tla)检查两个隔离域共享同一个业务键、目录中断、实例变化和代次不匹配时的唯一归属与准入条件。另检查已关闭的键能否被同一个实例重新占用，以及错误代次能否释放当前绑定。模型以每键线性化、关闭记录保留、经历重启的实例获新 ID 为假设。源码级验证覆盖 `bridge/src/rules.rs` 的键、实例与代次判定。`python3 bridge/verification/mutations.py --affinity` 检查接收端实际拒绝过期代次。目录协议和凭证校验由装配的插件提供。

[ImageRouting](../verification/ImageRouting.tla) 枚举常驻和动态库两种调用、认证身份、应用传入的主体、具名路由授权和上游准入。验证转交身份只能来自宿主签发的本次调用，只有声明的显式路由可以转交身份，上游亲和准入不能成为下游调用准入。`Preserved` 还要求获准路由保留可委托身份，防止实现丢弃所有合法身份却仍满足安全条件。模型只检查转交时的值，不保证请求一定送达。常驻与动态库使用[同一段 SDK 代码](../sdk/src/affinity.rs)。[动态库 Profile 多进程验收](../verification/distributed-profile.py) 跑同一调用路径的 Rust 实现，实际目录和对端各自复核归属与实例。


成员排空分为宿主是否允许继续传递存量绑定、提供端是否关闭准入两个检查。源码证明覆盖宿主的排空判定函数。运行时用例核对普通调用、新绑定、存量绑定和提供端关闭四种行为。权威读和稍后派发在模型中分开，运行时用例延迟目录响应，在期间释放绑定，再验证先后两个请求的处理结果。

[运行时用例](../bridge/tests/routing/affinity.rs)在独立进程之间核对受管方法准入、目录返回值、信任字段和实际执行实例。归属校验授权一次投递，关闭只阻止后续准入。该模型未覆盖已准入操作的业务状态提交、数据恢复或外部副作用。

### 计划内交接和实例退役

用相同隔离域、规范服务地址、逻辑目标和键识别一个对象。初次分配返回代次 1。每次交接都必须比较完整旧归属，包含旧实例 ID 和非零代次。即使回到同一实例也要增加代次。记录到达最大代次时拒绝继续交接。关闭的键不得重新分配。单个提供方按一次激活跟踪本池内正在处理的键和代次，不保留无调用的键。

- [源码判定](../sdk/src/affinity_rules.rs)由常驻 SDK 和动态库 SDK 共用。[Verus 入口](../verification/kernel_proof.rs)验证后继代次、原归属匹配、阶段转换及目标封存的分支条件。输入中的键和实例比较由 [BindingState](../sdk/src/affinity_values.rs) 完成。证明以比较结果正确、目录原子地应用判定为前提。不会证明存储实现自身。源码反例包括跳过激活身份比较、允许回绕及绕过排空。
- [AffinityHandoff](../verification/AffinityHandoff.tla)限定为一个已授权的键、两个激活、两个可独立延迟的调用位置、最多三代。读取后可延迟、执行或丢失等待者。检查排空确认时没有旧调用、不能跨代执行、关闭不可逆和竞争提交的前置条件。若每次调用最终退出、执行端可达、权威在线且上层持续推进，则可完成准备。提交还需要存在可接收的目标。失联分支不推出强制接管。
- [RetireSeal](../verification/RetireSeal.tla)限定一个准备下线的激活、一笔首次分配和一笔交接。每个键可有一条正在核验或已准入的调用。把封存、清单清空后的本机准入关闭、在途计数清零分为不同步骤。确认退役完成后，迟到的写入不能增加归属，过时的读请求也不能再占用在途名额。活性依赖目录最终恢复、已登记请求最终结束、上层持续查询和处理剩余对象。此前已读到正确归属的请求可能晚于关闭完成。
- [提供端](../bridge/src/routing/provider.rs)在目录读取之前取得[登记](../bridge/src/routing/handoff.rs)。确认冻结后关闭本代当前调用组，等待最后一个持有者释放。没有旧组时，进一步读取已经看不到活动的旧代次。对端取消只撤销等待。[动态库宿主](../native/dylib/src/owner.rs)在真正的执行线程上保持调用登记。回收时不跨 `await` 持有互斥锁。[常驻测试](../bridge/tests/routing/affinity.rs)停在已经读到旧值、尚未返回的位置。[正式宿主](../verification/distributed-profile/handoff.py)分别卡住常规异步调用和专属线程上的方法，丢弃封存、冻结、接管的回执，再核对执行记录。

信任边界为通过审批的插件、宿主、身份签发者和目录。`ctx.binding-handoff` 只交给获授权的提供端。协议依赖目录不回退到旧快照、激活 ID 不重用、所有入口遵守同一条件写规则。恶意或错误的授权宿主、脱离调用生命周期的工作、丢失了封存记录的备份、外部系统的去重和修复都超出证明范围。实际写入点的代次限制由[业务示例](../verification/distributed-profile/fixtures/journal.rs)单独验证。目录中断或原激活无法确认排空时会牺牲可用性。

### 结果未知与目录恢复

[RoutedDeadline](../verification/RoutedDeadline.tla) 枚举一次定向调用的排队、进入路由、发送、拒绝、执行、回执和超时。检查进入路由前的明确失败不伴随业务执行，已经可能执行时丢失结果不应误报拒绝，且一次请求最多发送一次。假设等待者被调度且到期动作具有弱公平性，调用最终终止。14 个不同状态，5 个错误变体。[SDK 调用阶段](../sdk/src/channel.rs)和[显式路由用例](../bridge/tests/routing.rs)核对真实调度边界。主动丢弃 future 时不保证调用者会收到错误。

[DirectoryRecovery](../verification/DirectoryRecovery.tla) 枚举单键、两个候选实例和单个独占存储卷。重命名后至父目录同步前允许恢复任一完整版本。检查已发布读与持久状态一致、已有归属不被改投、关闭不可逆。在卷最终有效且恢复和写入步骤公平执行时，目录重新具备读取机会。47 个不同状态，7 个错误变体。模型假定原子替换、同步语义成立且不会回滚卷。它没有证明具体文件系统或多副本共识。

[FencedRecovery](../verification/FencedRecovery.tla) 枚举单个旧归属、两个竞争目标、一笔迟到旧写入和独立单调水位。恢复要求完整旧归属、确切恢复点和写入屏障、目录连续性，以及尚未封存的可达目标。模型允许目录表回退但保留外部水位，或让目录从空状态启动。它检查竞争请求不能复用已失效的旧代次。检查点、旧写入屏障和连续性的可靠性由部署选定的权威与业务存储保证，状态模型只覆盖这些验证结果进入原子操作的边界。

[AuthorityContinuity](../verification/AuthorityContinuity.tla)单独检查参考目录的发布窗口。测试目录同步待提交镜像，更新独立见证，再发布主镜像。模型允许主镜像回退并保留见证，校验读出的版本与见证一致且从未低于已确认版本。见证必须在同一权威的所有恢复路径中共享且保持不回退，存储需满足锁、原子重命名与同步约定。恢复中断可能要求运维恢复与见证对应的完整镜像。

[DeadlineTransfer](../verification/DeadlineTransfer.tla)检查配置上界内的两端时钟偏差、传输延迟、接收端本地上限及向下一跳传递后的预算。去掉偏差余量或本地上限均能产生反例。模型假设部署满足配置的时钟偏差上界。

[单机分布式实验](../verification/distributed-profile/README.md)以相同脚本驱动真实进程和独立 Linux 虚拟机。动态库只通过 ctx 访问具名池。测试用例交叉核对双租户同键、来源撤回、单向网络中断、权威分区、应答途中崩溃、暂存和关闭后的断电，以及同名实例重建。[测试目录](../verification/distributed-profile/directory.rs)是普通插件。不可用期间拒绝受保护调用。目录恢复只覆盖归属记录，业务副作用和数据迁移需要产品自己的恢复协议。

[实际进程的扩容测试](../verification/distributed-profile/fanout.py)将提供端从 1 扩至 65 再缩至 33。64 个对端只暂停给新入口的回包，另一个入口仍能访问它们。断言核对新入口冷查、部分视图、连续 24 次命中、另一入口的结果、恢复后的全部目标，以及两个入口各自对已撤销实例的拒绝。另用两个新键和两台提供端，在同一入口上等待第一个探测发出后才发出第二个请求。验证健康请求在慢请求结束前完成，且分别核对两台执行端的写入计数。该实验的调用时限、单机竞争和网络条件不构成生产时延上界。

### 节点连接、远端装配和断开撤权

[连接计时](../verification/LinkTiming.tla)检查一个已经握手的连接和一个请求。心跳周期取 1、2 个时间单位，整帧时限取 2 至 4，且大于心跳周期，请求预算取 1 或 5。假设健康期间每次心跳都收到完整帧，隔离后不再收到完整帧，时钟能持续推进。局部进度和出站心跳不续期。模型分别检查帧时限、请求预算、健康期保持连接和持续隔离后最终断开。它没有覆盖网络抖动、握手、重连、写队列竞争和操作系统调度延迟。实际断连不保证恰好在某一毫秒被观测到。

[Bridge 判定](../bridge/src/rules.rs)的 `valid_timing` 按纳秒检查完整精度的时间范围与严格的心跳顺序。Profile 导入和节点启动均通过 `Limits::validate` 检查。默认映射与独立设置由[装配测试](../host/src/runtime/network/config.rs)核对。[传输层](../bridge/src/link.rs)给整个帧读写设置时限。[暂停时钟测试](../bridge/src/protocol/tests.rs)先让连接跨过一个静默时限，再停止回包并仅发送半个帧头。心跳和半帧都不能让该连接留到业务超时。

[成员诊断](../verification/MemberLink.tla)检查一个节点名的两代连接。捕获时排除已在撤销的成员，随后只能从捕获的连接读状态。允许中途换代、排空和反复通断。在两次本地读取最终得到调度的假设下，本次诊断可以结束。模型不保证报告送达时成员仍然有效，也不证明两端的成员表同时更新。[实现](../bridge/src/routing/members.rs)在同一把锁下读取授权并保留对应端口，在锁外读通告。[行为测试](../bridge/tests/routing/membership.rs)分别检查排空、同名重建和移除，错误地用节点名代替代次的变体必须被检出。

[节点决策函数](../bridge/src/rules.rs)与内核的授权保留规则由 Verus 直接检查。范围为连接归属、单调修订、授权匹配与更新、算术容量上限、隔离、双侧中继授权、路径选择和事件放行条件。协议编码、网络库、TLS 及非 Rust 端点通过实际端点测试验证。

[断连判定](../bridge/src/rules.rs)的 `forget_link` 只在没有待完成撤销、完整本地策略没有装配根、实际连接没有导入、插件或主题时允许省去重装配。调用方仍需在锁内核对连接代次、移除准确的连接。Verus 验证布尔条件等价性。输入提取、断开时的清理和重复更新由[装配测试](../bridge/tests/assembly.rs)验证。双向 TLS 的叶证书索引随配置快照一起替换，[网络测试](../bridge/tests/network.rs)核对同名、重复证书、不同快照和实际对端身份。

[LinkSuspend](../verification/LinkSuspend.tla) 在两个身份共用一个监听地址、一个身份被停用和恢复各一次、一个握手可能延迟完成的范围内检查旧握手失效、暂停后无活动授权、另一身份持续可用。活性假设恢复与握手动作可持续获得调度。

[InboxOrder](../verification/InboxOrder.tla) 固定两条通知、一次嵌套回调和一次事件请求。在监听器和对端最终能推进的假设下，检查先行通知完成前不得越序分发事件请求，且断开后不遗留等待。

[ListenerMesh](../verification/ListenerMesh.tla) 固定同一来源的两条候选路径。检查一次分发只选择一条已授权路径。在路由更新持续获得调度且备用路径可用时，后续分发可走备用路径。网络收敛期间不承诺全局有序或严格一次投递。

[RuntimeRestore](../verification/RuntimeRestore.tla) 固定两个配置、一次进程崩溃和一次重启。检查无效更新不改变已确认配置，重启后恢复已确认配置，旧句柄不能调用新进程。假设本机监督者仍持有目标且能够重启进程。

[NodeLink](../verification/NodeLink.tla) 在一个依赖、两个连接代次、三次目录修订和一个已接纳调用的范围内，检查过时目录、错误授权、迟到应答、断开撤回和禁止重放。在连接最终稳定、允许的装配与目录更新持续获得调度、悬挂请求可超时的假设下，服务最终恢复，已接纳请求终止为收到结果或结果未知。

[GrantDrain](../verification/GrantDrain.tla) 固定一个占用旧实例的调用、一个远程根组件、一个必需依赖方和一个独立分支。断连、健康报告与延迟移除可以交错。检查撤权期间不可重新进入、独立分支仍可用，以及原调用结束并持续调度移除与重新授权后可以恢复。实际内核的撤权与目标合并见[作用域测试](../tests/target_overlay.rs)及[远程装配回归](../bridge/tests/assembly.rs)。

节点活性另要求对端遵守协议、有序传输最终恢复、插件初始化与清理能结束、资源最终可用。网络持续分区时只保证本地可撤回。上述检查没有证明跨设备事务、任意拓扑的全局活性、任意第三方插件的终止性或实际时延。

### 服务预解析的等价性

每次装配建立独立的[必需依赖索引](../src/service/imports.rs)。只有已提交视图中的单项必需依赖可以命中。局部隔离、插件自身提供的服务优先解析。可选依赖、服务组、准备及清理阶段沿用原访问规则。服务登记使用弱引用，索引不延长服务对象的生命周期，也不持有执行名额。

[pre_resolving_preserves_invocation](../verification/snapshots.rs) 对已经按作用域选定、未被局部覆盖的单项依赖建模。假设每个装配版本的绑定关系不可变，且调用保留其原视图。任意次提交、撤回和清理后，在调用结束前，提前解析登记并在执行时检查双方状态，与执行时完整查找的结果一致，包含拒绝、服务标识和配置。证明针对抽象的登记关系。Rust 类型匹配、弱引用和局部隔离通过调试断言与公开接口测试核对。运行时故障注入会故意将实际服务名替换为声明名，要求别名路由测试检出错误。

### 并发调度与回收

| 检查范围 | 证据与边界 |
| --- | --- |
| 阻塞任务按提供方限额 | 启用时，[阻塞池](../src/scheduling/blocking.rs) 在锁内检查并授予名额，直接分配和排队交接使用同一提供方键。[ProviderBlocking](../verification/ProviderBlocking.tla) 模拟两个作用域、同一提供方的两个重叠修订、多个调用来源、两个阻塞名额、一个异步名额和共享队列。检查提供方和执行池的额度、销毁完成前持续计量、取消不再启动，以及归还、撤回或新增请求后缓存与队首一致。任务配额最终持续可用，持续可领取的队首和已获准的工作最终获得调度并退出时，已入队或执行中的工作最终排空。TLC 遍历 55,022 个不同状态，检出 8 种故障。[Rust 测试](../tests/scheduling.rs)覆盖继承调用、独立实例、混合排队和取消回收。模型把锁内转换抽象成原子步骤，队首可以被公平地选择，实际轮转顺序由 Rust 测试验证。所有提供方仍共用等待队列。 |
| 有限任务的两类执行名额 | [finite_slot](../src/rules.rs) 检查阻塞与异步名额的上限和计数关系。[FiniteDispatch](../verification/FiniteDispatch.tla) 用两项异步工作、两项阻塞工作、每类一个执行名额及一个共享等待队列，检查 8,193 个状态并检出 4 个违规变体。挂起期间仍计量，已取消且尚未开始的任务不能执行，销毁后才能完成回执。活性依赖可运行任务最终得到轮询和释放。此模型没有模拟实际线程、网络或磁盘 |
| 调用链复用名额 | [Continuation](../verification/Continuation.tla) 检查三个请求在两个串行实例上的回调归属、互斥、撤销及归还。每个请求最多两次回调，假设回调最终返回，检查 9,225 个状态并检出 6 个违规变体。[调用规则](../src/rules.rs)单独验证提供方、调用方、装配视图及请求匹配的判定。模型没有模拟插件内部线程、第三方回调或请求状态在进程间的传递 |
| 单连接的异步回调和卸载 | [AsyncCallback](../verification/AsyncCallback.tla) 使用一个串行连接、一个目录请求、一个环绕型 Hook 和一次嵌套执行，检查 67 个状态和 5 个错误变体。验证已派发请求在回执前保持名额，子调用先于父回调结束，清理不超前。假设正常执行或取消最终收到回复，超出宽限期时允许关闭连接。模型不证明计时器或操作系统进程管理的实现 |
| 多个父请求争用目标 | [CallbackQueue](../verification/CallbackQueue.tla) 中两个目标各有一至两个名额，允许两至三个父请求交叉调用。检查 51 个状态和 5 个错误变体，覆盖容量、同目标等待顺序、误拒、遗漏撤销和最终排空。活性假设已就绪的操作最终推进。范围限于模型中的拓扑和有限到达，不涵盖跨连接任意等待图或第三方插件内部互锁 |
| 通道预算、队列和副本准入 | Verus 直接检查 [channel_bound、enqueue 和 slot_available](../src/rules.rs)。宿主与插件的上限合并后不得超过任一方。等待项数与计量载荷字节同时满足上限才可入队。容量计算不会发生整数溢出。只允许进入就绪且未满的副本，同时满足服务总上限 |
| 请求交接和缩容 | [Scheduling](../verification/Scheduling.tla) 用两个组、两个串行副本、四个请求分别检查等待、已分配未执行、执行中及停止中的状态，包含选中后取消、授权撤回和副本排空。共检查 35,975 个不同状态，检出 5 个违规变体 |
| 名额直接交接 | Verus 检查 [direct_handoff](../src/rules.rs) 的适用条件。仅当可用实例的选择唯一，且没有扩缩、保序路由或联合调度时，才把名额交给下一位排队者。[普通通道](../src/scheduling/service.rs)在锁内完成预留，锁外唤醒。[执行器交接测试](../tests/scheduling.rs)检查等待者改变唤醒目标、获准后取消和多副本释放。证明限于判定函数，未证明锁的实际执行顺序。 |
| 分片与统一队列切换 | Verus 检查 [credit_windows 和 local_route](../src/rules.rs) 的额度守恒、分片大小及分支条件。[CreditHandoff](../verification/CreditHandoff.tla) 对四个有限请求、两个名额检查独占、计量、取消、先预留后唤醒及最终排空。共 655 个状态，检出 4 个反例。假定已预留和执行中的请求最终继续或放弃，且排空后可切回。模型把分片回收和位图交换视作原子动作，不覆盖硬件内存序、CAS 重试次数或锁公平性。 |
| 局部路由与任务分类 | [整数模型](../verification/concurrency/theory/credit_return.smt2)要求交接前没有可立即分配的队首，固定归属且未在扩缩。验证局部交接可用的条件与总额度先耗尽的反例，另检查取消与分类字节守恒。[轮转对照](../src/scheduling/blocking/pending.rs)以逐来源扫描为参照，检查 100,000 次混合操作的出队顺序。这一对照只覆盖实际构造的操作序列。 |
| 多名额循环等待 | [CapacityWaits](../verification/CapacityWaits.tla)检查同一父请求的多个子调用不能重复计量。等待记录在名额分配时解除，后续继续轮询或取消才会使用或释放该名额。[公开接口用例](../tests/ctx.rs)核验额度、回收以及越过不排队的中间调用后仍然识别上层等待。 |
| 任务组与服务名额 | [TaskScope](../verification/TaskScope.tla) 用一个父组、一个子组、一个独立组和一个共享名额检查 3,248 个状态。取消只作用于指定子树，撤销后尚未开始的工作不能执行，全部成员退出后方可完成等待。模型假定被唤醒的工作会继续推进，运行中任务最终返回。4 个错误变体分别破坏取消检查、完成判定、取消范围和退出进展。[运行时测试](../tests/task_scope.rs)另核对同一调用名额的借用、阻塞任务的合作取消、排队与全局调用额度分离、卸载和重新激活 |
| 保序、归属与排空 | [ReplicaRouting](../verification/ReplicaRouting.tla) 用两个保序标识、两个串行副本和三个请求检查同一标识不并行、不越序、归属稳定、缩容不删除仍有归属的副本及关闭后最终回收。2,128 个不同状态，检出 4 个违规变体。[Rust 测试](../tests/replica_routing.rs)另检查授权中断、同一标识从多个服务入口调用和未领取即取消 |
| 原生执行准入 | [NativeAdmission](../verification/NativeAdmission.tla) 模拟两个提供方、三个请求，检查已发出的执行许可在确认归还或宿主退出前持续计量。仅断开控制连接不得提前归还。240 个不同状态，检出 4 个违规变体。活性要求已接纳的执行最终退出，断线后能够确认 Worker 终止 |
| 专用通道委托 | [LocalChannel](../verification/LocalChannel.tla) 检查一条通道、两个名额与两个等待位置的所有权、撤回与排空。检查 21 个不同状态，检出 4 个变体。活性依赖已开始的调用最终返回，或监督端最终确认失联进程退出。身份认证、传输可靠性和 JS 引擎行为由宿主负责，模型未覆盖 |
| 在途访问与退役唤醒 | [GateDrain](../verification/GateDrain.tla) 包含一个装配版本、一个可撤回的提供方、至多两个在途调用和一个回收等待者。检查 30 个状态，检出 3 个错误变体。假设撤回标识在更新集合前发布，只增不减。读取空标识或持锁判断为本次访问的判定点。回收要求关闭、撤回提交、在途返回和等待者复查获得执行机会。模型未覆盖弱内存硬件重排。Verus 检查抽象判定与归还条件，未验证 Rust 原子与锁的具体实现。|
| 数学边界和实现 | Verus 检查 [covered_slot_allowed、prefer_pressure、advance_phase、pacing_limit 和 can_pace](../src/rules.rs) 的判定与整数边界。[Z3](../verification/concurrency/theory/README.md) 检查 77 组代数关系，包括单次分配是否保留可达到的并发数、调度期限及服务量约束。[共享宿主队列测试](../tests/dispatch.rs)独立枚举完成期限并与实际出队顺序对照。[持续到达测试](../tests/dispatch_refill.rs)跟踪同一组请求和各目标的积压。等长批次证明不适用于任意在线时延 |
| 多个服务共享执行额度 | [JointAdmission](../verification/JointAdmission.tla) 在四个提供方分别有一个队首、两个下游各有一个名额的条件下检查互斥、等待登记、交接计费和顺序。假定持续可用的名额最终交付，获准的调用最终归还名额，检查等待能结束。共 4,637 个状态，检出 5 个违规变体。[公开接口测试](../tests/joint_scheduling.rs)另核对实际唤醒、并发归还、嵌套调用、换版与撤销。模型未覆盖任意规模的锁实现、跨进程联合提交或耗时预测准确率 |
| 撤回与实例隔离 | 等待记录同时核对队列身份、票号和目标链表。旧连接或已回收的记录不能取消新请求。历史适配层测试 `agent/tests/replica_channel.rs` 通过原版 DSH 工具验证不同挂载共享一个进程，两个保序标识可以同时获得名额，回收时分别卸载 |
| 多路请求与应答 | [RequestChannel](../verification/RequestChannel.tla) 用两个串行目标、三个独立请求和两个连接名额检查乱序应答、单请求取消、停止前计量和断连。共检查 229 个不同状态，检出 4 个违规变体。模型假定已受理的处理最终结束或连接关闭，不覆盖任意插件代码和传输实现 |
| 跨进程取消通知 | [Node 代理](../adapter/interop/node/proxy.mjs)发送 `signalAbort` 时使用独立的 10 秒时限。只要工作进程、授权和连接仍有效，触发取消的请求先结束也不会使通知因父请求失效而被拒绝。[端点测试](../adapter/interop/node/test/interop.test.mjs)与 [DSH HTTP 联调](../adapter/ecosystems/dsh/tests/web-fetch-http.rs)提供运行时证据。该范围不保证断连后送达。 |
| 跨生态并发 | [有界队列](../tests/transport.rs)检查字节和条数上限、撤回与轮转。历史测试分别检查准入（`agent/src/adapter/channel_tests.rs`）、取消后名额回收和断连（`agent/src/adapter/process_tests.rs`），以及并发时的跨生态回调归属（`agent/tests/channel_composition.rs`） |
| 清理交接 | [CollectorHandoff](../verification/CollectorHandoff.tla) 检查一个自动清理方与一个显式回收方。业务轮询返回、挂起或展开后交还自动回收通知。移除登记后通知等待方，清理中断时归还原任务。共检查 51 个不同状态，检出 5 个违规变体 |
| 运行时接线 | [公开接口测试](../tests/scheduling.rs)覆盖后注册插件自动受限、同一作用域按调用插件轮转、预算合并、别名和继承授权、一次性监听、被取消的 Future、扩缩回滚、阻塞任务、回执和热替换。[回收竞争测试](../tests/composability.rs)检查等待预算与唯一清理权。另用反例分别移除来源区分、跳过激活时绑定、忽略产品上限，要求对应测试失败 |

调度模型假定可执行的动作最终得到调度，运行中的工作最终返回，执行器会继续轮询被唤醒的 Future 或将其释放。轮转约束适用于已排队且可执行的组，不承诺各组相同的 CPU 时间或响应时延。挂起且永不再被轮询的 Future、拒绝停止的原生代码仍会占用名额。模型不涵盖锁实现、插件全部代码或操作系统调度，也不能推出千级部署的时延上限。

### 常驻宿主的本机管理通道

[收发线程](../host/src/control/transport.rs)检查对端用户和完整请求，使用有界队列提交命令。接收和发送各有独立的整帧时限。传输连接数与[队列上限](ctx-sdk/handbook-runtime.md#并发操作常驻宿主)限制每个宿主接手的请求数，未限制插件结果的总字节数。连接或队列饱和时不保证每个查询都能立即执行。

[宿主分派](../host/src/control/server.rs)在执行器上并发轮询借用同一个宿主的服务调用。只有可能改变状态的命令才取得独占访问，包括可能签发令牌的 `plan`。写操作优先于未接手的普通请求，在途调用结束前继续响应实时查询。进入独占阶段后，等待中的查询和调用收到 `control_busy`。信号先于下一次接手，已经取得写入资格的命令继续执行。客户端断连不会触发重放。计划停机通过检查后，宿主完成清理并释放监听地址，再发送最终回执。已建立的连接仍可发送先前的结果。操作方丢失回执仍须核对实际状态。

[ManagedControl](../verification/ManagedControl.tla)从完整请求被接手处开始，枚举最多 3 次调用、2 个调用名额、2 次写操作，以及查询、断连、信号、清理和地址释放。检查写入与调用互斥、查询在共享阶段可执行、后续调用不得插队、已接手的写操作最终结束以及停机回执顺序。假设执行器公平轮询，服务调用、同步文件操作和生命周期清理能结束。共 804 个不同状态，10 个错误变体。模型不描述 Linux 监听队列、线程调度时延和插件内部行为。[通道测试](../host/tests/commands/control.rs)另用真实动态库、命令行和受控阻塞点验证这些边界上的可观察结果。

### Rust ABI 动态库的卸载

命令行与[应用嵌入](../host/src/lib.rs)共用[宿主装配逻辑](../host/src/runtime.rs)。命令行负责构建、校验、安装和进程信号。`kernel serve` 的本机管理通道与 `kernel console` 复用同一装配接口。安装不执行外来动态库，在线装载时再核对封存的字节。嵌入时由应用提供启用计时器的 Tokio 运行时，并等待装载、移除和停机操作结束。宿主只接受可信目录和已审核的同构建制品。更新宿主程序时由[构建工具](../host/src/cli/compiler.rs)核对已安装 SDK、ABI 动态库和共享标准库，校验失败会保留原程序。更新插件时继续使用在线装配路径。

[受管动态库测试](../sdk/interop/tests/embedded_host.py)核对真实动态库和宿主链接的 ABI 库摘要，在同一个测试进程中完成调用与撤回。该证据针对受控构建，不能推出不同编译器、目标平台或任意第三方二进制之间的兼容性。

[服务动态库](../native/dylib/src/services.rs)的装载沿用以下规则。更新时由宿主常驻代理持有相应版本，旧调用结束后才允许回收旧库。[在途调用、取消、作用域及失败回退](../native/dylib/tests/services.rs)通过集成测试验证。现有模型不证明编译器 ABI 兼容、插件声明的真实性、参数编码正确性或任意插件的行为。原生库必须经过审核，使用匹配的编译器和 SDK。动态库的并发声明转换为内核服务通道策略，沿用原有准入和副本路由。异步调用持有映射直至 Future 结束或被取消。跨库代理、副本工厂及多出口的实例归属由[动态库并发集成测试](../native/dylib/tests/scheduled.rs)核对，覆盖宿主预算、过载、取消、扩缩容、路由授权和换版失败回退。

[动态库事件适配](../native/dylib/src/events.rs)复用内核的监听快照、准入与撤销机制。监听、过滤和接收对象存续时持有相应库实例。回调进入后记录调用及 Hook 占用，异步回调持续到返回或 Future 被丢弃。带监听的插件通过一次装配同时提交服务与回调。候选失败不更换原实例。撤销后，等待已进入的回调结束、监听及插件对象析构，并复核代码引用和映射。回调必须可终止或可协作取消。任何脱离宿主管理的外部引用均超出证明假设。[混合插件在途换版](../native/dylib/tests/events.rs)在真实映射上验证这些实现条件。模型覆盖抽象的回调占用与回收协议，未证明跨库 Rust 虚表、任意析构函数和操作系统装载器的行为。

同一库在不同作用域内分别持有注册、一次性监听状态和装配实例。global 选项只跳过接收方筛选，不改变作用域和权限。[双作用域回归](../native/dylib/tests/events.rs)覆盖一侧换版及撤销后另一侧继续调用。[外部监听插件](../native/dylib/verification/late_listener.py)验证同步和异步通知失败仍向其他有效监听器派发，报错包含插件、主题及原因。业务审批需要调用方在执行前发起裁决并检查返回值。

[原型的独立验证](../native/dylib/README.md)覆盖单个插件版本。Verus 直接检查[共享线程准入、计数和关闭许可](../native/dylib/src/gate.rs)及[共享的三个判断函数](../native/shared/unload.rs)，另对[抽象卸载协议](../native/dylib/verification/unload.rs)给出归纳证明与正常清理的递减度量。共通过 9 项验证，检出 12 项违规改动。实际代码须保证清理顺序、等待执行方退出并准确观测映射，源码证明未覆盖系统调用、Tokio 调度或原生插件代码。

[动态库加载器](../native/dylib/src/host.rs)向执行线程交接命令时不复制发送端。受管异步请求已取得名额后，若上一条命令尚未取走，调用方在原 Future 中保留未发出的命令。先订阅空位通知，再复查实例与交接状态。专用线程和共享线程在取走命令后唤醒一名发送者，实例撤销或接收端退出时唤醒所有发送者。等待结束依赖线程继续运行、实例退出或调用被取消。阻塞中的原生代码不能被安全强制中断。这一路径由实际动态库测试覆盖，下面的卸载模型不模拟 Tokio 的通知实现。

[时序模型](../native/dylib/verification/RustUnload.tla)按 5 个调用方分别检查专用线程 16,550 个状态、共享线程 16,358 个状态，共检出 9 项违规改动。专用模式等待线程退出和线程局部析构完成。共享模式需要额外审核，禁止代码遗留线程局部状态或回调，必须等待该版本的本地任务退出。放开未登记回调后，模型即使观察到所有已知计数归零，也能产生旧库关闭后回调仍可达的反例。另有 21 项可编译的[运行时违规改动](../native/dylib/verification/runtime_mutations.py)由指定行为测试检出，包含交接暂满时误拒绝、错误阶段准入、遗漏回调注册、漏计在途 Hook、迟到的后台作业激活、执行方退出前归还名额和到期后再次轮询镜像。三类证据单列，保留原有十一项准则的验收范围。

[服务和监听的联合切换模型](../native/dylib/verification/EventSwitch.tla)限定两个版本和两个调用方。一次装配提交同时生效，候选失败保留旧版。回调可直接拒绝、执行一次 next，或在中途取消。检查覆盖 978 个不同状态，分别检出只切换服务、发布失败版本、回调中途卸载、用新版本回答旧调用、重复 next、拒绝后仍执行这六项违规改动。回收活性假定停止接收新请求后任务可结束或取消，且回收方持续推进。该模型描述已进入的调用，不把取得监听快照等同于开始执行。上述状态数与变异数属于目录扩展前的模型。扩展模型另加入一个增量主题和两种形状，检查默认拒绝、发布方不固定阶段、拒绝声明不污染目录，以及成功准入的定义在卸载后保留；有效输入保持稳定并且新插件获准才会启用监听。真实运行行为及混合声明失败的回归见[增量事件测试](../native/dylib/tests/incremental_events.rs)。模型只覆盖目录和装配协议，不证明 JSON 编解码或 Rust ABI。

### 十一项能力的证明

[Verus 入口](../verification/kernel_proof.rs)直接导入 Cargo 编译的 [Rust 决策函数](../src/rules.rs)。函数上的规格和循环不变量仅在验证时启用。`sh verification/prove.sh --mutations` 开启 `--no-cheating`，先验证源码与协议，再在临时副本里检验故意引入的错误。编译失败不能代替证明失败。

| 准则 | 直接验证的 Rust 代码 | 协议级证明 |
| --- | --- | --- |
| 逆序清理 | `pop_cleanup` 只能取出最后一项。`may_reclaim` 只允许已经关闭且没有调用、任务、子级或额外持有者的视图回收。`request_poll` 和 `finish_poll` 记录轮询期间到达的唤醒。 | [所有权模型](../verification/ownership.rs)对任意有限动作序列证明待执行、执行中、暂停和完成项总数守恒。对已关闭实例构造严格递减的回收过程，证明每项最终都被处理，错误被保留。[逐项清理证明](../verification/cleanup_order.rs)检查任意长度的中断与恢复记录，证明完成项严格逆序，释放时每项恰好处理一次。 |
| 独立撤销 | `claim` 取走唯一登记并清空槽位。 | [登记模型](../verification/scope_proof.rs)证明删除某个作用域内某实例的贡献不改变其他登记，重复删除幂等，独立删除可交换。 |
| 依赖变化 | `runnable` 验证每个必需前驱的索引，计算满足依赖的集合。`first_eligible` 选择首个可用项。`accept_report` 拒绝过期报告。`can_retry` 禁止回滚失败后继续尝试。 | [依赖图证明](../verification/kernel_proof.rs)对任意长度的拓扑有序图证明运行集合包含所有合法子集。固定绑定图时，增加可用组件不会让已运行组件消失。`retry_progress` 证明注册稳定后每次重试都会减少未尝试项。 |
| 作用域隔离 | `inherit` 拒绝隔离、缺失或已撤回的服务。`retain_grant` 判断能否沿用继承授权，`handle_authorized` 校验服务绑定和授权。 | [作用域模型](../verification/scope_proof.rs)对任意有限层级证明，隔离边界以上的变化不影响该地址的解析，本地绑定优先。`no_revival` 证明一旦授权中断，任意次后续更新都不能恢复旧授权。 |
| 调用内一致 | `publication_fault` 校验发布条件，`successor` 拒绝修订溢出，`may_enter` 区分正常退役和故障。`take_call`、`release_call`、`retire` 分别证明准入计数、归还与关闭符合生命周期模型。 | [调用视图模型](../verification/snapshots.rs)证明在同一调用结束前，任意次提交、撤回和回收都不会把它重定向到另一份服务、配置或 Hook。[调用计数证明](../verification/admissions.rs)把逐次准入、返回和发布与该视图内的调用集合对应，证明回收许可不会使仍在使用的视图失效。 |
| 最终收敛 | `complete_edge` 仅在最后一条依赖满足时将组件加入就绪集合。`restart_reason` 核对配置、依赖、导入身份、路由和上游留用。`listener_key` 给出确定的排序键。`reserve` 拒绝容量越界和整数溢出。 | [拓扑排序证明](../verification/ordering.rs)覆盖任意有限图，成功时给出字典序最小的合法顺序，失败时图中存在环。`unique_assembly` 证明固定依赖图和可用集合下的解唯一。`unique_order` 证明不同监听位置没有相同排序键。有限状态模型另行检查输入稳定后的进展。 |
| 递归组装 | `may_edit_child` 校验当前实例及直接授权。`keep_child_request` 只保留同一实例的有效请求。 | [扩展协议](../verification/extensions.rs)中 `recursive_withdrawal` 证明任意有限归属路径上，后代可运行就意味着全部祖先可运行。`resolve_and_withdraw` 直接调用生产求解器，证明上级不可用时后代的登记从可见集合中移除，其他作用域和仍在运行的登记保持不变。`prune_progress` 证明丢弃无效请求后剩余数量严格减少。 |
| 局部启停 | `wants_child` 解析父插件的登记、默认值和运行时选择。`runnable` 分别用于求挂载集合和可运行集合。 | `local_activation` 证明在依赖图固定时，一个分支及其全部前驱的输入都不变，该分支的可运行状态也不变。实例是否留用另由装配差异测试检查。 |
| 依赖访问约束 | `import_allowed` 校验接口和单项、组的声明形式。`may_enter` 与 `handle_authorized` 校验调用资格。 | `denied` 证明针对指定调用关系，删除声明、服务路由或任一方的存活资格都会使准入条件失效。 |
| 按使用方配置服务 | `inherit_policy` 校验服务是否来自上级以及配置是否隔离。`keep_policy_layer` 仅在局部重新声明同一请求键时过滤清单注入值。 | [作用域证明](../verification/scope_proof.rs)以调用方的声明键快照为前提，证明其他键不受影响，作用域和使用方拦截层的顺序与重复次数均保持。`dispatch_isolation` 证明另一调用关系的变动不影响当前配置，专用配置按原顺序追加。`pinned_invocation` 证明在途调用经过任意次提交、故障和回收后，只能读到原提供者和原配置，或被拒绝。 |
| 激活一致性 | `activation_fault` 排除上级、目录、健康或修订过期的准备。`publication_fault` 在提交时重新验证。 | `no_stale_activation` 证明受监视输入的逻辑版本单调递增时，变更后即使值恢复也不会重新等于原版本。撤回与回滚过程另由时序模型和挂起启动测试检查。 |

### 证明边界

局部挂载的生产判定函数 `keep_activation`、`provision_ready` 与 `retire_branch` 分别证明了原激活可留用、服务可用于激活依赖方、任务分支需被取消的充要条件。它们依赖运行时提供正确的来源身份、修订和组件检查结果。JS 代理、传输实现、第三方插件和宿主线程调度由工程测试覆盖，未作源码级形式化证明。

[activation_edge 与 reuse_fiber](../src/rules.rs)直接验证可选依赖是否影响父实例启动，以及局部登记留用的必要和充分条件。判定所用的登记身份、绑定列表、撤销标记由[局部挂载实现](../src/service/scoped.rs)提供。身份和时序正确性还依赖运行时测试。源码反例强制重启父实例或复用已撤销的挂载。行为反例另检查强制重启父实例或忽略绑定变化。

- 直接证明覆盖表内的 Rust 函数。协议证明使用实例、层级、登记、调用视图与操作序列的数学模型。依赖图从清单到索引的转换、锁与引用计数、异步调度及回调执行路径由测试对照。尚无覆盖全部 Rust 实现的逐步等价证明。
- 活性依赖输入最终稳定、所需容量可用、启动与清理最终返回、任务响应取消以及执行器继续调度。清理完成包括明确记录失败。共享配置合并和等值比较应遵守相同输入产生相同结果的契约。
- 同进程原生组件的外部写入、操作系统、编译器和外部插件宿主位于证明范围之外。业务操作的补偿由对应接口实现。跨生态联调检验已接入的协议行为。
- [故障注入](../verification/proof_mutations.py)覆盖错误放行、误删、越界、重复登记消费、提前回收和旧调用重定向等违规改动。Rust [行为测试](../tests/composability.rs)和[独立对照算法](../tests/assembly_exhaustive.rs)检查从公开接口到实际装配结果的对应关系。[运行时反例检查](../verification/runtime_mutations.py)在临时副本中改错调用规则的代码，每处改动必须通过编译，并使指定的公开接口测试失败。

要把证明范围扩大到整个 Rust 运行时，仍需逐项证明以下实现与模型的对应关系。

| 需要核对的实现 | 必须证明的性质 |
| --- | --- |
| 清单、路由与依赖图 | 每项声明按权限和版本映射到正确的服务地址，所有必需依赖都进入求解器，可选服务失效时不扩大撤回范围。 |
| 并发发布与调用 | 真实锁、引用和授权标识与模型中的一次提交、一次准入、一份持有记录一一对应。父级变更不能绕过子级的准入检查。 |
| 异步启动与回收 | 每次取消、任务退出和清理中断都能交还唯一的执行权。所需资源归还后，符合条件的等待者会被重新调度。 |

### 有限状态检查

**跨进程连接、权限与回收**

| 需要保证的行为 | 检查范围 | 条件与边界 |
| --- | --- | --- |
| 一个节点失联不会无限占用其他节点的连接名额 | [DialBudget](../verification/DialBudget.tla) 检查同时建立的连接数和失效节点退出。[DialRetry](../verification/DialRetry.tla) 检查重试间隔和失败后恢复。[LinkSuspend](../verification/LinkSuspend.tla) 检查暂停前已发起的握手。 | 恢复要求网络、凭据最终可用且调度公平。模型不预测恢复用时。 |
| 两个节点只建立一条双向连接 | [MeshLinks](../verification/MeshLinks.tla) 检查三个节点在不同时间收到清单、获得和撤回权限时的行为。发起连接的一端不因此获得调用权限。 | 每端各有一轮发现、授权和撤回。活性依赖授权稳定、连接可达。未覆盖重复换代和丢包。 |
| 同一实例在本机和远端遵守相同的退出规则 | [MixedPool](../verification/MixedPool.tla) 检查请求是否命中指定实例、排空是否共享和其他实例能否继续服务。 | 实例 ID 表示一次激活。重连和重启是两种变化。 |
| 连接和插件可以按授权启停 | [ApprovedSession](../verification/ApprovedSession.tla) 检查连接代次和释放。[NamedPeerAssembly](../verification/NamedPeerAssembly.tla) 检查提议、确认、撤回和重装。[ProfileEventSlots](../verification/ProfileEventSlots.tla) 检查事件的发送、接收和重新授权。 | 发现插件报告的地址不产生权限。远端发来的插件名必须经过本机批准。 |
| 活动引用可以独立释放 | [ReferenceGrants](../verification/ReferenceGrants.tla) 检查对象共享和撤销。[ReferenceReservations](../verification/ReferenceReservations.tla) 检查确认之前不能调用、过期不能确认、重复确认不额外占用名额。[RelayReferenceGrants](../verification/RelayReferenceGrants.tla) 检查迟到的回执和断开时的清理。 | [跨语言验证](../bridge/verification/references.sh)检查多份授权能独立释放、未确认的授权不能使用、插件重启后旧引用失效。模型只覆盖授权状态转换，语言运行时的任务取消依赖插件配合。过期的预留在需要名额时回收。中继清理要求原连接最终允许处理清理请求，或者原连接确认关闭。永久丢失的单步复制回执无法据此找回。 |
| 卸载完成时尚未结束的工作不能被漏掉 | [RetirementReceipts](../verification/RetirementReceipts.tla) 检查不同线程接手清理、等待取消、事件退出和失败回执。 | 宿主等待的修订范围和时限固定。最后一次回执后重新收集，若还有待清理的修订，宿主报告清理未完成。模型只处理插件系统向宿主报告的清理结果。某语言运行时自行吞掉的异常对宿主不可见。 |

这些模型分别检查一小组状态和交错顺序。真实进程里的服务调用、事件和插件启停共用连接，还要运行[组合实验](../verification/distributed-profile/combined.py)。模型没有证明操作系统调度、TLS 库、插件代码或生产集群的可用性。


[ScopedFibers](../verification/ScopedFibers.tla) 检查一个父插件、两个可替换的提供方、至多四轮提交下的局部挂载。检查依赖丢失和重现、显式撤销、未变更时不重复激活，以及旧视图最终排空。排空动作需要弱公平性。共 150 个不同状态，两组违规变体分别破坏撤销和排空。

[FiberControl](../verification/FiberControl.tla) 以一个提供方、一个可变配置的局部挂载、最多四个修订和一个在途调用，检查服务就绪、候选回滚、显式撤销、在途绑定保护与最终释放。释放在途引用和清理待退役对象需要弱公平性。共 996 个不同状态，四个反例变体分别检查约束是否有效。

[SerialWaits](../verification/SerialWaits.tla) 以三个串行实例、七个候选请求检查等待关系无环。其中两条请求的起止点相同，可以分别取消。每个请求的结束动作满足弱公平性时，所有等待最终移除。共 37 个不同状态，两组违规变体分别引入环路和永久等待。Rust 的有向图实现另用四节点传递闭包穷举核对。模型未覆盖多名额资源之间的任意等待、外部进程或插件内部锁。

[CapacityWaits](../verification/CapacityWaits.tla) 在三个服务间枚举八种嵌套等待。其中一个服务可在一个和两个名额间调整，其余两个分别有两个和一个名额。多个等待可以共用父名额，也可关联多级调用。逐步剔除仍有独立名额的服务，与枚举所有非空服务子集的结果核对。TLC 检查 358 个不同状态，并检出六个违规变体，包括按初始容量误判、按过大容量漏判，以及缩减时消除最后一个可独立推进的名额。进展条件是每个等待最终获准、取消或超时。模型不保证任意外部执行器会唤醒任务。

[Rust 实现](../src/scheduling/waits.rs)仅跟踪同一内核中通过服务队列建立的等待。每个提供方按不同的在途名额计数。自动调节的单实例使用当前执行上限。调节不改变既有等待记录的键。缩减时，底座根据已阻塞的不同调用数保留继续执行的空间。多个子请求共用同一个父名额时只计一次。多副本容量取宿主总上限与单副本上限乘以最大副本数的较小值。等待图从目标服务出发，反复剔除集合内等待名额数不足的服务，直至集合稳定。新增等待形成全部名额互等的集合时返回 `WouldDeadlock`。测试分别用四节点传递闭包和三节点全部子集独立核对。固定条件下的等待图不包含插件内的锁、私有线程、跨进程等待或保序键单独造成的阻塞。弹性配置尚有扩容空间时，仍需宿主处理扩容、超时和取消。

`verification/Assembly.tla` 描述一个作用域的常规装配协议。`Assembly.cfg` 设置两个并发候选、每个候选两个启动阶段、两个调用方和三个提交修订，通知与待回收修订的容量均为一。TLC 检查启动和发布使用当前基准，以及旧句柄、回收与事件顺序。模型允许在准备及就绪阶段取消候选，检查取消后的候选无法继续启动或发布。回调的协作唤醒和清理由 Rust 集成测试验证。

`verification/Availability.tla` 检查故障撤回和按记录重新装配。模型含一个提供者、一个依赖者、一个独立组件和两个并发候选，最多四个可见修订和两次可用性变化。故障报告、恢复、候选准备或失败、提交及在途调用可以交错。TLC 检查独立服务保持可见、新依赖调用只使用可用组件，以及目标提供者发生可用性变化后旧候选无法发布。

`verification/InstanceReuse.tla` 检查常规切换中实例的留用和回收。模型含一个服务位置、两个候选、三个修订以及各一个调用和任务。TLC 检查持有中的实例不会提前回收、任务的取消跟随实例退出、句柄只接纳对当前实例的调用。Rust 集成测试另外覆盖多个组件和传递依赖的组合。

`verification/Notifications.tla` 检查单个作用域内的消息准入与恢复。模型含一个主题、三个可见修订和最多四条消息，队列容量为一。TLC 比较订阅者读到的消息与完整历史，检查保留消息的顺序、缺口标记和失效实例的准入。跨主题、跨作用域及阻塞等待由 Rust 集成测试验证。

`verification/MessageRetention.tla` 检查同一作用域内两个主题共享历史额度。模型最多接纳五条消息，作用域保留上限为两条消息和三个计量单位。TLC 检查三种额度同时成立，逐主题对照完整历史，验证序号、淘汰缺口和恢复位置，覆盖主题历史被全部淘汰后的读取。单条过大拒绝、仅设置条数额度和异步唤醒由 Rust 测试验证。

`verification/ScopeLifetime.tla` 检查作用域创建、关闭、排空与同名再建。模型有三个候选位置、三个作用域名、每个名称最多两个实例和两个全局作用域名额。显式作用域可选择一个或两个并行候选名额。TLC 检查作用域额度在实例存续期间保持固定，并与全局准入一起生效。显式作用域须经关停和清理才释放名额。清理回调与事件游标由 Rust 集成测试覆盖。

`verification/ExclusiveResources.tla` 检查三个实例竞争两个独占资源的过程。其中一个实例必须同时取得两项资源。模型允许启动、退役、在途工作、清理和恢复指令交错，最多产生两次清理故障。TLC 检查实例全程持有所声明的资源、清理失败时资源仍无法分配，以及恢复指令只清除它观察到的故障。

`verification/ComponentRegistry.tla` 检查两个组件、两个装配位置和最多三次批量登记。登记、规划、准备、发布、退役及撤销可以交错。TLC 检查已准备、已发布和退役中的装配始终持有正确的登记身份。待提交的可用性报告和批次契约校验由 Rust 测试覆盖。

`verification/TaskActivation.tla` 含两个作用域的五个候选，每个作用域至多变更两次修订。每个作用域有两个任务名额，内核合计有三个。模型将发布、发出启动信号和任务准入分开，检查各作用域共享内核额度、提交和撤回只影响本作用域、任务只随所属实例生效、任务退出前组件不能回收。模型还检查一个实例的回收独立于其他候选持有的任务名额。

`verification/InstanceCapacity.tla` 有两个作用域、四个实例身份和三个装配视图位置。每个作用域拥有两个名额，内核合计三个。模型允许私有预留、启动、留用、发布、调用、退役和释放交错。TLC 检查各级容量、视图只能访问仍占名额的实例，以及最后一个视图释放后才允许回收名额。失败回调和资源析构由 Rust 用例验证。

`verification/StartupWake.tla` 有两个候选和两个作用域。两个候选可同处一个作用域，也可各处一个作用域。模型区分登记唤醒、初始化 Future 轮询、挂起、投递唤醒与回收，允许至多三次关停、修订推进或目标可用性变化。TLC 检查失效等待必有可投递的唤醒，同时检查无关变化不会唤醒仍有效的候选。在已进入的轮询能返回、唤醒会投递、宿主会调度且清理能完成的假设下，检查启动中失效的候选最终释放占用。Rust 并发测试另外验证唤醒发生在原轮询返回前的资源持有与回收。

`verification/ScopedBindings.tla` 有两个产品作用域，共用同一个服务地址。每个名称最多打开两次，每次最多提交两个修订。模型允许提交时留用或替换服务、从快照取得句柄、接纳调用、关停及同名重建相互交错。TLC 检查快照必须匹配当前作用域身份和修订，句柄只能进入原有绑定，排空前不可回收作用域，以及一个作用域的变更保持另一作用域的绑定。Rust 回归用同一组件 ID 和服务地址，在不同作用域运行各自的实例，并覆盖关停期间的真实异步调用、同名重建后的旧权限及邻居的服务与事件连续性。

`verification/ManagedAssembly.tla` 覆盖主备提供者、一个子作用域、一个在途调用和最多四个请求序号。检查旧候选不能提交、隔离地址不会回退、旧调用保持视图，以及输入稳定后的装配和恢复。

`verification/EffectCleanup.tla` 覆盖新旧两个实例、一个独立实例、每个实例两项清理和至多一次中断。检查处理顺序、错误保留和独立撤销，所有持有者退出后最终结束清理。

`verification/CatalogWake.tla` 覆盖三个相关登记、一个无关登记和最多四次批量变化。检查登记在准备、挂起或发布前改变时，旧候选不能发布，无关登记不会打断当前操作，最终目标与登记一致。

`verification/RetirementWake.tla` 覆盖调用、任务、子级、私有候选四种持有者、三项清理和至多两次取消等待。检查唤醒在轮询前、轮询中或交还清理权时到达，清理都能按序完成。

`verification/FailureRecovery.tla` 覆盖两个候选提供者、三次健康检查和两次关键任务故障。检查失败后屏蔽此前发出的检查，只有新报告可以重新启用故障组件，输入稳定后可用的备用组件能够接管。

`verification/CapacityResume.tla` 覆盖四个健康状态和最多三次额外的容量竞争。检查登记等待时不会漏掉已释放的名额，等待期间收到新状态时会根据最新输入装配，只有容量足够时才能提交。

`verification/ComposedLifecycle.tla` 联合检查四个装配版本、两种服务实现、一个独立插件、父子授权和一个在途调用。检查过时的候选不能发布，恢复继承不会重新启用已撤销的句柄，回收只处理目标实例的登记，输入稳定后旧实例完成清理。

`verification/TreeHandoff.tla` 检查发布前取消不会使候选生效。父级发布后，宿主执行器沿用原任务更新两个子级。没有配置执行器时，模型允许宿主重新提交，也允许子级保持暂停。

`verification/OwnedPlugins.tla` 覆盖五个修订、一个父插件、条件启用的子插件及其后代和一个独立分支。检查请求归属、父插件替换、局部恢复、过期候选回滚和准备结束。

`verification/ScopedCalls.tla` 覆盖三个修订、两个作用域、两个使用方和一个共享服务。检查别名解析、配置隔离、旧调用保持原视图以及失效后禁止再次进入。

`verification/EffectSlots.tla` 覆盖两个调用方、三项登记、提前撤销和自动清理。检查卸载期间完成的登记不会遗漏，撤销只执行一次，清理失败时资源保持隔离。

`verification/CodeUpdate.tla` 检查共享同一文件的工具和 Hook、一个独立服务、三个代码版本、四次修订和一个在途调用。模型允许启动失败、回退、核对版本时发生其他修订和延迟回收。输入为已核验的代码，进展假设是候选最终结束、调用最终返回且回收获得调度。

`verification/NativeUnload.tla` 检查三份库映射、一个在途调用以及每版的后台任务、清理确认和线程退出。只要调用最终返回且回收持续获得调度，退役版本最终进入已释放或隔离状态。模型允许系统保留映射、观测失败，以及超时后映射才消失。隔离状态不会因迟到的释放而解除。

用 `sh verification/check.sh --mutations` 执行[模型清单](../verification/check.sh)。各模型的 `.cfg` 指定规模参数和检查项。[模型反例检查](../verification/model_mutations.py)分别破坏发布、持有、唤醒、调度、故障恢复、容量等待、继承授权和动态库卸载等规则，要求 TLC 给出预期类别的违规结果。[TLC 项目说明](https://github.com/tlaplus/tlaplus)

### 运行时与跨包验证

**作用域与按名称查询**

作用域发现只查询本次调用的已提交绑定。[父作用域导出](../src/runtime/composition.rs)在生成子作用域绑定前排除未就绪、已撤回及被隔离的键。[名称索引](../src/service/imports.rs)从这些绑定构建。[枚举与单键查询](../src/service/client.rs)共用[调用方权限检查](../src/service.rs)，继续检查就绪状态，并沿正常依赖路径进入服务。[父子作用域回归](../tests/ctx.rs)检查继承、按名隔离、兄弟作用域、父级撤回和恢复。

动态库有两条路径。[内联回调](../native/dylib/src/events.rs)的 `Frame` 在调用方视图上执行 `get` 和 `discovery::keys`。[所有者线程](../native/dylib/src/services.rs)的 `Proxy` 用 `visible_service_keys` 生成本次调用的名称快照，描述和调用仍由宿主在同一调用方视图执行 `ctx.get(key)`。[跨库用例](../sdk/interop/tests/discovery.py)分别构建两类调用方，验证相邻命名空间、调用自身、提供方撤回和运行中变更授权等边界。

[宿主发现授权](../src/interception.rs)允许宿主为一种服务显式选择作用域内发现。没有授权时仍关闭发现。作用域授权和显式允许列表可以按任意顺序配置，最终只允许发现当前作用域内命中列表的服务。多次传入非空列表会累加允许项，空列表清空允许项并关闭发现。授权判断后还要经过[当前调用的可见性检查](../src/service/client.rs)。

[增量服务适配器](../sdk/src/discovery.rs)用 `#` 区分同一服务的多个实现。[内核](../src/assembly.rs)在 `Catalog::register` 收到完整清单时，按这个约定保留显式依赖、具名绑定、服务组和自身导出的类型名与服务名。比如，`text#blue` 占用 `text`，不影响 `text2`。普通服务名中的 `#` 保持字面含义。直接使用内核注册的组件和通过 SDK 安装的组件遵守同一套规则。

[装配模型](../verification/extensions.rs)把契约抽象成标识，证明可见集合与允许列表取交集不会扩大范围，导入和导出映射所得的键和类型名不会出现在发现结果中，叠加过滤条件不会扩大可见范围，同一目录接受的两份契约在共同键上一致。模型假设输入已正确编码和筛选。实际授权、作用域和绑定行为分别由[内核测试](../tests/ctx.rs)及[SDK 查询测试](../sdk/tests/lookup.rs)验证。

**宿主授权的动态库强类型查询**

[动态库装配](../native/dylib/src/services.rs)从镜像携带的契约中选出发现策略允许的增量服务，排除显式依赖、具名路由、组、自身导出和宿主内置服务。选中的契约按可选导入规则登记。镜像带有编译契约时，变更发现权限需要重新调用 `resolve_with_discovery`，包括原授权为空的情况。这样收窄范围会移除旧导入，扩大范围也会先校验新增的契约。[装配模型](../verification/extensions.rs)将完整契约抽象成标识，验证省略限制时沿用作用域可见性、显式列表只能缩小范围、空数组关闭发现，以及同一目录接纳的双方契约一致。[激活规则](../src/rules.rs)保证查询不构成启动依赖。实际的 ELF 读取、模式匹配和签名比较由[跨库回归](../native/dylib/tests/services.rs)覆盖。该用例还检查服务缺失、到达、撤回、恢复和启动时的可见性。

[宿主追加授权](../src/assembly.rs)时，`Catalog::grant_lookup` 在写入强类型导入的同时保留它的服务名。仅采用共享名称空间的适配器启用此规则。[局部注入](../src/service/scoped.rs)和[运行中挂载](../src/service/scoped/control.rs)都经过 `Registration::create`。依赖必须来自登记清单或当前隔离标签。`activate` 沿用原所有者清单，分支的依赖只用于选择绑定，不会新增公开授权。私有类型的隔离标签只在该视图中遮蔽同名发现，外层权限不变。

回归 `injected_and_mounted_listeners_respect_a_late_typed_grant` 在 SDK 登记后追加强类型 `memory`，并提供同名增量服务。启动时注入和运行时挂载的监听都能使用强类型绑定，枚举只返回另一个获准名称。撤回和恢复提供方后，两处监听仍然遵循原来的限制。

[局部隔离](../src/service/scoped.rs)也按 `ServiceKey::reserved_names` 解释地址。组件隔离 `other#local` 后，当前作用域的目录、`get_discovered` 和没有显式声明的 `get_named` 都不会返回公开的 `other`。外层仍可访问它。隔离完整地址时，显式具名查询可以取得私有实现。Rust 测试用 `demo.named2` 核对局部与外层各自返回的值。

自定义宿主可能在注册动态库之后、构建内核之前，调用 `KernelBuilder::allow_lookup` 让插件按名称调用一个带编解码器的内置服务。比如，宿主额外允许了 `text`，那么插件在服务就绪后就能通过 `ctx.get("text")` 取得客户端。内联调用直接查询本次调用的上下文，独立线程从宿主收到相同的查询结果。实际读取服务说明和调用方法时，宿主会再次检查绑定。额外授权不会把服务加入发现目录，也不能替代装配时对动态库强类型契约的检查。两条路径的对照见[动态库服务测试](../native/dylib/tests/services.rs)。

**动态库登记和换版**

[宿主](../host/src/runtime.rs)在启动和首次执行 `load` 时都调用 `Plugin::register_async`。[加载器](../native/dylib/src/services.rs)的 `resolve_description` 先把服务、组和导出写入实际清单，再由 `Plugin::factory` 将这份清单交给 SDK 的 `host::register_with_async`。同步入口 `Plugin::register` 走 `host::register_with`。两者最终都通过 [`Catalog::register`](../src/assembly.rs) 安装组件。宿主和适配器的限制取交集，限制本身不能授予访问权。查询时只读已保存的规则，不会执行宿主回调。此时尚未打开动态库，也没有选择内联或所有者线程回调。

换版时，宿主先比对登记的接口和授权。授权变更必须先移除再登记。`Deployment::replace_or_select` 只替换原服务的实现，或使用原工厂生成新的选择，两条路径都沿用已登记清单。[跨库回归](../sdk/interop/tests/discovery.py)在允许列表中显式加入调用者导出的 `demo.browser`，用同一份源文件和新配置替换调用者，分别验证两种回调的枚举、按名调用、自身排除和其他服务的正常访问。测试还验证修改授权不会改变当前实例，移除后重新装载才采用新授权。

如果应用直接用加载器更换动态库，即使新旧插件对外提供的服务完全一样，插件内部调用的服务也可能变了。加载器会从已核对摘要且不可修改的动态库副本中读取契约，按注册时的授权重新检查绑定，再运行插件。比如，读者原来调用 `text@1`，新版本改用 `text@2`，就不能沿用旧的绑定。[换版测试](../native/dylib/tests/services.rs)验证了两种更新方式都会在调用新入口之前拒绝这次更新，原插件仍能服务，之后仍可更新到兼容版本。

调用插件入口前，宿主还会检查插件自己的声明是否与注册时一致。例如，同一份服务契约既可以供插件按需查询，也可以显式列为可选依赖。两种插件的契约记录可能完全相同，声明却不同。宿主在执行同步或异步 `apply` 前拒绝这种变更，避免插件启动失败后留下文件等无法自动撤销的副作用。此检查只覆盖 SDK 的入口，动态库本身仍须来自可信来源。

**宿主如何处理监听快照**

获取快照和实际执行是两个时点。以下链接固定在 `4ca0ca6`，可对照手册中的动态库行为。

| 时点 | 宿主和内核的检查 |
|---|---|
| 枚举 | 动态库的[宿主端口](../native/dylib/src/events.rs)调用 `(d.snapshot)(self.view(), d.topic.id())`。[描述符](../native/dylib/src/events.rs)用 `ctx.events().dispatch_at::<E>(topic)?` 取出回调，逐项包装为 `Route::One`。[内核枚举](../src/service/dispatch.rs)在筛选之后再次要求 `entry.visibility.available() && generation.provider_available(entry.component).is_ok()`。 |
| 执行已保存的通知 | [单条路由](../native/dylib/src/events.rs)执行 `Route::One(f) => f.emit(&p)`。[SDK](../sdk/src/events.rs)转入 [`invoke_notification`](../src/service/dispatch.rs)，只传入 `std::iter::once(self.entry)`。[`deliver`](../src/inline_event.rs)跳过不可见项或无法升级的弱引用，获准后还需 [`slot.claim()`](../src/inline_event.rs) 成功。 |
| 领取单次监听 | [`claim` 与 `remove`](../src/inline_event.rs)在持有回调槽互斥锁时取走登记并执行 `self.visibility.remove()`，随后才释放锁、通知撤销、返回回调。另一份旧快照无法再次领取。类型化回调通过 [`claim_typed`](../src/inline_event.rs) 使用同一移除操作。 |

[动态库用例](../sdk/interop/tests/listeners.rs)断言单次通知前后快照长度从 2 变为 1。[内核并发用例](../tests/inline_events.rs)先保存回调，再让另一个线程进入并暂停单次监听，此时重新枚举得到 0，重放旧项也不会第二次进入回调。两个用例分别验证跨库调用和领取期间的竞争窗口。

**依赖续调如何取得调用视图**

借用执行名额时，[同步续调](../src/service.rs)和[异步续调](../src/service/continuation.rs)都先执行 `self.binding()?`，再把当前依赖成员交给 `binding.invocation::<S>(self.bindings, self.access, self.target, Some(self), request)`。未借用时分别回到 `self.call(run)` 和 `self.call_operation(run).await`。

[`Binding::invocation`](../src/service.rs)在切换到提供者视图前从同一成员读取 `member.map(|m| (m.consumer, m.requested()))` 和 `member.map(|m| &m.layers)`。宿主直接入口没有依赖成员。[局部注入测试](../tests/ctx.rs)核对异步读取、同步调用中撤销前后和延迟清理的配置，四次都得到局部值 2。Verus 在给定声明键快照的前提下证明策略筛选规则，快照的传递与寿命由运行时用例检查。

**启动监听与运行中登记**

内置 SDK 的两个入口分别核对。[`impl Ctx<'_, Setup>`](../sdk/src/events.rs) 中，`on_with_options` 通过 `&mut self` 接收 `options: impl Into<EventOptions>`，把原选项交给 [`on_with_ctx_options`](../sdk/src/events.rs)。[`impl From<bool> for EventOptions`](../sdk/src/events.rs) 只设置 `prepend`，`once` 和 `global` 保持默认值。[启动示例](../sdk/examples/contract_trace.rs)实际向 `c.on_with_options::<Note>` 传入 `true`，与 Cordis 前置监听的调用顺序对照。

[运行中的异步入口](../sdk/src/events.rs)通过 `&self` 接收同一种选项，返回 `Result<crate::Fiber>`。动态库的[布尔转换](../native/dylib/sdk/src/events.rs)和[两个阶段的登记入口](../native/dylib/sdk/src/events.rs)在独立 SDK 中实现。

**隔离实现与重新声明依赖**

[`inject_configuration_precedes_intercepts_and_never_crosses_consumers`](../tests/ctx.rs)为同一个 `Value` 导入同时提供公开实现 7 和隔离实现 11。它在[同一次调用](../tests/ctx.rs)内比较切换前后的值与策略。

```rust
let (public, policy) = read(&branch);
assert_eq!(public, 7);
let (isolated, inherited) = read(&branch.isolate::<Value>(Some(private)));
assert_eq!(isolated, 11);
assert_eq!(inherited, policy);
```

加上作用域和调用方拦截后，[预期结果](../tests/ctx.rs)分别为 `left/scope/direct/branch` 和 `right/scope/branch`。局部重新声明同一服务后，结果分别为 `scope/direct/branch` 和 `scope/branch`。这组断言覆盖 Rust 沿用导入键时的策略。Cordis 隔离标签下查询未命中的用例只检查服务可见性。

[内置 SDK](../sdk/src/ctx.rs)和[动态库 SDK](../native/dylib/sdk/src/scope.rs)都为 `()` 返回空依赖列表，并分别为单个服务和一至八项的元组实现依赖声明。空依赖子插件不会重新声明 `Value`。

**定时任务如何撤销**

[定时任务](../src/effect.rs)获准执行后，回调和手动撤销只有一方能领取一次性句柄。[作用域](../src/scheduling/scope.rs)在任务树锁内同步撤销与新成员准入，已排队的重复回调在获得名额后再次检查登记状态。任务结束会独立注销，避免临时引用延长登记寿命。繁忙重试仍依赖宿主持续调度和服务最终释放名额。[上下文测试](../tests/ctx.rs)和[定时器测试](../sdk/tests/timers.rs)覆盖这些竞争窗口。现有证明和有限模型未覆盖引用计数、析构顺序与资源列表的全部交错。

早期 SDK 多会话示例使用固定的只读脚本和受控模型流。工作流测试检查会话归属、取消回收、队列拒绝及重复装配。调用顺序测试核对窗口复用和结果交付时机。示例说明位于 `sdk/agent-loop/README.md`。这两项测试已随示例移出底座，见修订 `243b4ac6ece0` 中的 `sdk/agent-loop/tests/workflow.rs` 和 `sdk/agent-loop/tests/ordered.rs`。

当前的 [waterfall 反例](../sdk/tests/waterfall_control.rs)区分嵌套的底座调度错误和内容相同的插件错误。检查范围为受管调用，假设宿主执行器能继续调度且本地文件操作可结束。上述集成测试不构成对脚本引擎、操作系统 I/O 或任务时延的形式化证明。

[十一项联合测试](../tests/extension_contract.rs)通过公开接口核对递归挂载、局部失败回滚、调用中换绑与分支撤回，最后将有效服务、归属、使用方配置与另一作用域的直接装配结果进行比较。

早期双架构运行时测试连续提交 256 次配置更新，每次切换都保留一个在途调用。测试逐次检查旧句柄的准入、在途调用的原实例视图、独立服务的连续可用性和逆序清理，并在结束时验证作用域释放。候选和退役额度均设为一，以验证清理后可以继续接受变更。[运行时测试](../tests/runtime.rs)

历史验证另以独立 Rust 包验证空间和时间两个维度的装配。正常切换时，原调用沿接纳时的绑定完成。增强版故障恢复时，先通知撤回，替代来源就绪后再公布新绑定，随后验证关停、回收和注销。标准版与精简版从过渡前到回收后持续服务，其修订与事件游标保持原位。以上验证均通过宿主的公开接口运行。[跨包装配测试](../verification/native-composition/tests/product_profiles.rs)

## 资源基线（历史记录）

早期 Linux x64 与 arm64 复测从交付压缩包中解出标准版、增强版和精简版参考程序。测试验证包内校验值、无动态链接依赖与正常退役，然后对每个程序预热一次并采样 30 次。运行摘要记录包体、就绪耗时、RSS 与 PSS 中位数，以及启动到就绪的最大 RSS。最后一项取各轮 Linux `VmHWM` 和就绪时 RSS 的较大值。精简参考程序的文件及该 RSS 最大值分别要求低于 10,000,000 字节。实际产品的冷启动、工作负载峰值和设备开销继续在目标设备验收。

同一批二进制还通过正常的文件配置入口执行 17 次在线替换。测试验证格式错误、缺少提供者和启动失败都保留当前服务与修订，相同配置再次提交也保持原修订。精简参考程序在本轮替换前后的最大 RSS 同样要求低于 10,000,000 字节。

受管任务样例用同一个可执行文件比较每任务独立线程与宿主主线程共享执行器。两种模式都让 32 个任务读取相同的已声明服务，等待关停。测试在全部任务就绪时采集线程数、RSS 和 PSS，每种模式各测 15 次。每一轮都校验任务排空、无回收失败及作用域释放。结果衡量该空闲负载的调度成本，目标产品还需按真实任务、执行器配置和设备验收。历史样例见修订 `243b4ac6ece0` 中的 `examples/task_scheduling.rs`。
