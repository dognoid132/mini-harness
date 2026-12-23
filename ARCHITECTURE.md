# mini-harness 技术框架

mini-harness 由 CLI 和 Core 两个 Rust crate 组成。每个 Session 按 FIFO 调度任务，同一时间只运行一个 Round。模型返回完整响应，CLI 通过独立的事件通道接收进度和结果。使用方法见 [README](README.md)，配置与运行限制见[配置手册](docs/configuration.md)。

## 组件与依赖方向

```text
crates/cli  REPL、配置来源、依赖组装、事件显示
    │
    ▼
Core 的 SessionHandle / 命令与事件
    ├── Session actor ── SessionStore ── 本地持久化 adapter
    │       ├── ContextManager ── 已提交历史、有效摘要
    │       ├── SessionSettings ── 工作区、模型、预算与工具策略
    │       └── 工具装配 ── 有效配置 + Rust handler 与类型化定义 → ToolRegistry
    └── Task / supervisor ── Round ── Step
                                  ├── ContextManager ── 历史快照 → Prompt
                                  ├── Model adapter
                                  └── ToolRouter ── ToolRegistry ── handler
                                                                  └── 工作区 / 受管命令执行
```

| 模块 | 所有权与接口 |
|---|---|
| CLI / 配置 | CLI 读取输入、消费结构化事件、选择配置来源和依赖。Core 的配置入口解析并校验会话设置。新建时解析默认值，恢复时读取该会话已保存的有效设置。`SetToolMode` 由 Session 在空闲时串行处理，复用已授权的 Registry 和工作区句柄，待 SessionStore 提交后更新设置和 ToolSetup，再回执。 |
| Session / SessionHandle | `SessionHandle` 持有 SessionId、共享的 `Arc<Session>`、客户端的 submission 发送端、event 接收端和 worker 句柄。submission loop 持有 `Arc<Session>` 和 submission 接收端，Session 持有 event 发送端。Actor 独占 FIFO，管理活跃槽和会话写入。 |
| SessionStore / History | SessionStore 将创建、加载、查找和删除委托给 StoreBackend。每个打开的会话由一个 StoreWriter 顺序提交状态变更。生产环境使用 SQLite，测试也可使用 MemoryStore。 |
| ContextManager | 读取已提交历史与会话设置，构造模型可用的上下文和预算内的摘要输入。原始记录按 Round 组织。ContextManager 使用有效摘要与其后的完整历史构造模型输入。Session 按轮次顺序提供所有已完成的普通对话供终端回放。 |
| Task / supervisor | Session 的活跃槽持有 `RunningRound`，其中 `RoundState` 记录本轮状态，`RunningTask` 持有执行控制与取消令牌。每轮对应一个任务，普通对话与压缩共用此机制。supervisor 持有执行结果入口，负责资源清理、终态提交和完成通知。 |
| Round / Step | Round 拥有步骤预算、轮内发现集合和继续条件。Step 捕获历史快照、有效配置和工具视图，发起一次采样，处理该响应的工具批次并返回下一步条件。 |
| Model | 普通采样和压缩共用 request_model 处理请求超时与取消。DeepSeek adapter 解析模型名、校验兼容性、编码工具声明并映射供应商错误。预算估算与请求使用同一份请求体构造逻辑。测试模型实现相同的 Model 接口。 |
| 内置工具装配 / ToolRegistry / ToolRouter | Core 用有效配置选择内置 Rust handler，将 Rust 工具定义与 handler 按稳定工具名绑定到内存 ToolRegistry。ToolRouter 按模型能力、会话策略及本轮发现状态生成本步声明，并在授权后交给 Registry 按名派发。 |
| 工作区与命令执行 | 文件工具使用会话工作区边界、输入验证和差异报告。需要子进程的工具交给执行器管理 stdout/stderr、输出限额、超时、退出和回收。 |

## 任务分发与执行

```text
命令 → submission_loop
        ├── RoundInput / Compact → 持久化接受记录 → FIFO → 回执 RoundId
        ├── Cancel(RoundId)  → 当前任务的取消控制
        └── 出队 → 创建任务上下文 → RegularTask / CompactTask
                 RegularTask → run_round → Step 循环
                  ├── 捕获历史和工具视图 → 构造 Prompt → Model 采样
                  ├── 完整工具批次 → 登记并串行派发 → 按 call_id 回填
                  └── 最终文本 / 继续 / 预算耗尽
                 CompactTask → 生成摘要候选
        执行退出 → supervisor 清理与提交 → TaskFinished
                → 核对 RoundId → 等待 supervisor 退出 → 释放活跃槽 → 发送 Finished → 下一项
```

- 提交回执以接受记录提交成功为界。普通用户消息在其任务开始时进入模型历史。待执行项只参与排队和状态展示。
- `TaskContext` 携带共享 Session、RoundId、取消令牌和工具清理范围。`RoundContext` 保存本轮 ID、步骤预算和会话指令。每次 `run_step` 读取最新历史快照并构建 Router。工具声明和调用检查共享同一视图，搜索新增的发现项在下一个 Step 生效。
- 每次模型调用消耗一步。完整响应的调用批次登记后按顺序串行执行。工具输出或拒绝结果与原调用配对，下次采样只能读取配对完整的工具批次。完整最终文本经 supervisor 提交后成为最终回复。
- Session 和 Round 的状态检查与取快照使用短锁。存储、模型网络请求、工具调用和异步清理均在锁外执行。提交与事件通道各有 32 个槽。CLI 等待单次回执时继续消费事件，避免双方同时等待通道空间。

## 持久化与恢复

- 记录包含 Session ID、工作区、实际生效的会话设置、稳定 RoundId、请求及状态、消息、工具调用与结果、有效摘要及覆盖边界。配置引用应能解析到兼容的模型和工具版本。恢复时重新取得凭证与运行时资源。
- 用单一会话写入协调点维护提交顺序。模型完整消息及调用批次可形成中间检查点。带副作用的工具必须先保存调用意图再执行，工具结果在后续采样前提交。摘要候选和覆盖范围一并提交，成功信号在相应持久化提交之后发出。
- Store 对原子提交、最后可靠检查点和记录版本提供明确语义。恢复以持久化 Round 记录和最新已提交的历史为依据。SQLite v4 在升级时为旧库中已取消的普通对话回填历史标记。旧的仅含 ID 的记录缺少可恢复历史，加载时应明确说明。
- 恢复先取得会话锁，加载并校验记录、工作区和依赖，再从同一历史快照生成两个视图。会话锁随写入 worker 关闭或进程退出释放。终端视图按轮次顺序取所有已完成普通对话的用户输入和最终回复。模型视图保留最新已落盘的完整消息及已配对的工具结果，缺少结果的工具消息组从模型视图省略。中断轮次和待执行请求只保留内部状态。
- 普通对话的主动取消在收尾事务中追加 `RoundInterrupted(Cancelled)`，位置在该轮工具结果之后。同一会话和恢复后的模型上下文均沿用这条历史记录，DeepSeek adapter 将它编码为对话中的系统消息。进程意外终止时，恢复将仍为 `running` 的对话轮投影为 `RoundInterrupted(Incomplete)`，表示结果未确认。CLI 按已完成对话回放。压缩将覆盖范围内的中断标记纳入摘要输入。
- 持久化或工具清理失败时，Session 停止接收和启动任务，保留最后可靠的检查点。活跃轮次收尾并报告失败后，Actor 发出一次 `SessionStopped`。SessionHandle 在 worker 退出后读完缓冲事件，CLI 释放失效句柄，保留 REPL 供用户恢复其他会话或重新提问。普通模型超时只结束当前轮次。

## 上下文与压缩

- ContextManager 的快照组装会话指令、有效摘要、未覆盖的历史、当前输入和本步工具声明。`run_step` 通过 Model 估算输入，扣除回复预留与安全余量后检查预算。在首次采样前因超限被拒绝的输入保留原始记录，后续构造 Prompt 和摘要时跳过。
- CompactTask 基于开始时的快照，选择预算内的旧完整对话段，以同一模型接口生成摘要候选。重复压缩从现有摘要和后续完整段继续构建，原始历史始终可回看。
- supervisor 核对 RoundId 和取消状态。先接受取消则沿用旧上下文。先进入提交阶段则完成摘要提交，之后的取消属于迟到操作。存储层校验原摘要边界与候选对应的最新对话轮次，在同一事务中提交摘要、覆盖边界和压缩终态。提交成功后写入 worker 才更新内存快照。

## 工具装配、发现与执行

1. 创建或恢复 Session 时，Core 按有效配置用显式条件选择内置 Rust handler。每个内置 handler 提供一份 Rust 工具定义，包含稳定工具名、描述和类型化的参数 `JsonSchema`。Schema 先覆盖内置工具实际使用的参数结构。注册时检查名称唯一及声明中的约束是否一致，handler 校验实际调用参数。
2. ToolRegistry 在内存中按稳定工具名保存定义和 handler。ToolRouter 每步根据模型能力和会话策略生成稳定顺序的工具声明。调用先通过同一步的可见性检查，再由 ToolRegistry 按名称精确派发。
3. 直接模式声明策略允许的工具，纯文本模式只发送文本请求。按需模式先声明直接工具，并在存在符合策略的延迟候选项时声明 `tool_search`。搜索只匹配当步候选项，按原 `call_id` 回填限量结果。整批提交后将命中项加入当前 Round 的发现集合，同批调用继续使用原视图。DeepSeek Chat Completions 在下一请求发送更新后的完整工具列表。新 Round 从空集合开始，包括恢复会话后的首轮。
4. 默认只启用 `echo`。工作区工具由会话配置显式启用。`exec_command` 仅在 macOS 运行，校验相对工作目录后，以最小环境经 Seatbelt 启动非交互 zsh，默认限于检查工具，Build 允许离线开发命令，两者都禁止 Shell 写入仓库和联网。`apply_patch` 逐级打开目录并拒绝符号链接，仅对已有 UTF-8 文件做一次唯一匹配的精确替换。写前登记意图，应用后将实际 diff 随结果提交并显示。结果未落盘的修改在恢复时需要人工核实，恢复不会主动执行旧请求。
5. 命令执行器在启动前登记清理入口，独立持有进程组和输出读端。stdout 和 stderr 分别限量收集并继续排空。正常退出、超时或取消都在回收组长前终止其进程组，并等待管道关闭。执行任务被强停后，supervisor 仍能等待清理。清理或终态提交失败时停止调度。

### macOS 执行路径

- Session 初始化时根据已保存的权限版本解析有效 Profile。旧 Build 必须由用户按 ID 授权升级。工具和模型组装成功后才提交新版本，保存失败不切换会话。CLI 仅传递选择。
- `ExecPolicy` 校验命令和相对目录，生成读写根、排除路径、程序与网络策略。`SandboxManager` 以参数传递路径，Seatbelt 在系统调用层限制资源。隔离失败不回退。工具声明同步反映有效权限。
- Build 会话从本机选取 Rust、Git、SDK 和链接工具。独立工作目录存放缓存、临时 HOME 和编译产物。首条命令执行前在阻塞线程按根 Cargo.lock 导入可用的 crates.io 依赖，此后宿主不再向该缓存写入。恢复时重新创建运行环境。
- `ExecRuntime` 组装进程，Sampling 统一控制超时。Build 每次调用附带独立的 Seatbelt 文件访问标记。进程组收尾后检查本用户的新进程，核验标记、对照文件与进程出生时间，再清理已脱组的子进程。超时或取消后，清理完成才能提交终态。

## 终态与退出

- 活跃轮次从 Running 或 Cancelling 进入 Finishing。supervisor 观察任务正常返回、失败、panic 或 abort，完成清理、工具配对和状态提交。只有匹配当前 RoundId 的完成通知能释放活跃槽。
- 明确区分已接受、执行中、已结束三类事件。工具事件带 RoundId 和 call_id。取消请求走控制入口，已完成的结果保留，批次中未开始的工具也收到终止结果。
- `/quit` 和 EOF 进入同一关闭路径。停止接受新任务后，Actor 继续处理已接受的 FIFO，CLI 消费事件直到 worker 退出，再读完缓冲区。持久化和资源清理完成的状态可用于重启恢复。

## 扩展入口

- **新增工具**时，实现 [Tool](crates/core/src/tools.rs) 的 `definition` 和 `execute`，在 `ToolRegistry::builtins` 按配置注册，选择直接或延迟声明。参考 [echo](crates/core/src/tools/echo.rs) 的类型化参数定义。无需在 Round 或 Sampling 中按工具名分支。
- **接入模型**时，实现 [Model](crates/core/src/model.rs) 的生成、能力与输入估算接口，在 adapter 内解析已保存的设置。通过 [CLI 的 session_model](crates/cli/src/main.rs) 组装实例。普通对话与压缩都通过 [request_model](crates/core/src/model/request.rs) 调用。
- **替换存储**时，在 [session/store](crates/core/src/session/store.rs) 内实现 `StoreBackend` 和 `StoreWriter`，复用[契约测试](crates/core/src/session/store/contract_tests.rs) 检查写入顺序、原子性和恢复结果。

## 后续架构边界（规划中）

当前实现止于 C3。以下扩展沿用 Session、Round、Sampling 和工具路由的现有分工。

- **C4–C6** 执行层负责输出限额和失败分类。工具路由核对可见性，审批层在实际副作用前检查授权。CLI 通过 Event 接收审批请求，通过 ClientOp 回传决定。Session actor 等待期间仍能处理取消与退出。补丁模块负责生成、校验和应用变更计划。
- **D1–D3** 模型 adapter 解码增量，Sampling 组装完整响应并维持工具批次的提交边界。ContextManager 判断预算与可压缩历史，Round 在步骤间协调压缩和补充指令，避免把内部操作排到自身后面。已提交历史仍是恢复依据。
- **E1–E3** MCP adapter 将外部工具接入现有 Registry、Router 和审批流程。诊断记录按 Session、Round 和调用 ID 关联，避免记录凭证与原始项目内容。端到端验收复用真实 REPL 与可控测试夹具。

## 开发命令

在仓库根目录运行以下命令。默认测试使用本地夹具和脚本模型。

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
```

在允许启动 Seatbelt 的 macOS 终端，可单独运行进程隔离与回收测试。

```sh
cargo test -p core --locked macos_ -- --ignored --test-threads=1
```

下面的测试还需要 `DEEPSEEK_API_KEY`，会产生真实 API 费用。直接声明、按需发现和离线构建均在临时工作区中验证。手动演示见[示例工作区](examples/README.md)。

```sh
cargo test -p core --locked live_deepseek_workspace -- --ignored --test-threads=1
cargo test -p core --locked c3_live_deepseek_build -- --ignored --nocapture
```

## 源码对照

表中 mini-harness 路径用来定位当前入口。Codex 参考提交固定为 [75fc67e8](https://github.com/openai/codex/tree/75fc67e8f4284a669eebd90ab6bc9ef7697e876e)，用于对照状态归属、组件边界和运行机制。

| 本项目模块（相对 crates/core/src） | Codex 主要参考（固定版本，路径相对 codex-rs/core/src） |
|---|---|
| protocol.rs、session_handle.rs、session/handler.rs | [SessionIo：session/mod.rs L459–L472](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/mod.rs#L459-L472)、[submission_loop：session/handlers.rs L520–L528](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/handlers.rs#L520-L528) |
| session.rs、round.rs、task.rs | [SessionState L74–L123](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/state/session.rs#L74-L123)、[SessionServices L52–L109](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/state/service.rs#L52-L109)、[ActiveTurn / RunningTask / TurnState L37–L116](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/state/turn.rs#L37-L116) |
| task.rs、task/regular.rs、task/compact.rs | [任务启动：tasks/mod.rs L295–L367](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tasks/mod.rs#L295-L367)、[完成入口 L738–L784](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tasks/mod.rs#L738-L784)、[取消 L1114–L1181](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tasks/mod.rs#L1114-L1181)、[CompactTask L17–L47](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tasks/compact.rs#L17-L47) |
| round.rs、sampling.rs | [run_turn L641–L662](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/turn.rs#L641-L662)、[捕获步骤与锁顺序：session/mod.rs L4338–L4367](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/mod.rs#L4338-L4367)、[TurnContext L346–L410](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/turn_context.rs#L346-L410)、[StepContext L28–L59](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/step_context.rs#L28-L59) |
| context_manager/、model/、tools/ | [ContextManager L105–L155](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/context_manager/history.rs#L105-L155)、[ToolCallRuntime L48–L55](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/parallel.rs#L48-L55)、[ToolRouter 分发 L397–L435](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/router.rs#L397-L435) |

内置工具按配置注册见 [spec_plan.rs L1352–L1359](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/spec_plan.rs#L1352-L1359)。类型化参数参考 [JsonSchema L39–L76](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/tools/src/json_schema/types.rs#L39-L76) 与 [update_plan 的声明 L22–L56](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/handlers/plan_spec.rs#L22-L56)。工具声明与发现可参考 [spec_plan.rs L424–L452](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/spec_plan.rs#L424-L452) 及 [handlers/tool_search.rs L66–L86](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/tools/handlers/tool_search.rs#L66-L86)。

恢复流程参考 [rollout/src/recorder.rs L1160–L1187](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/rollout/src/recorder.rs#L1160-L1187) 和 [session/rollout_reconstruction.rs L191–L217](https://github.com/openai/codex/blob/75fc67e8f4284a669eebd90ab6bc9ef7697e876e/codex-rs/core/src/session/rollout_reconstruction.rs#L191-L217)。
