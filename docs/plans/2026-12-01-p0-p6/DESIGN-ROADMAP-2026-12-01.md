# 从决策表到有界执行：Tweakie 下一阶段设计路线

- 性质：架构设计与施工路线（只读分析；除本文件外未改动 `tweakie` 仓库）
- 日期：2026-12-01
- 代码基线：`main` @ `07d92c6`；本计划先落文档，不含生产代码
- 输入：`CUA-MODES.md`、`HARNESS-AND-CUA-NEXT.md`、`REFERENCE-PROJECTS.md`、`REANALYSIS-2026-11-30.md`、`ROUTER-FIRST-STEP-2026-11-30.md`、`REVIEW-2026-11-30.md`
- 证据边界：逐文件读代码；**未运行** `cargo test` / `make check` / `make check-mac`；未核对第三方参考实现的现状；构建、测试与真机运行时行为不在本文证据内。
- 施工状态：P0–P6 的**施工细节**以 [`P0-P6-施工清单-2026-12-01.md`](P0-P6-施工清单-2026-12-01.md) 与七份阶段详单为准；本文保留事实、公理与决策背景。两者冲突时以详单为准。
- 2026-12-02 修订：P4（Job 车道）已 Deferred，P5（只读 CUA）提前为下一阶段。本文 P4 的排期、验收和决策段落保留为设计参考，不再作为施工依据；P5 不再依赖 P4 gate。
- 2026-12-02 完成：P5 已合并（#451/PR #454 身份，#452/PR #455 只读工具），出口 gate 满足。
- 2026-12-02 接受：ADR-0004 已接受（后端中立；URL + API key 为主路径，Claude Code MCP 后置）；下一阶段为 P6。

---

## 0. 一页结论

六份文档的**技术判断大部分仍然成立**，真正需要改的是三件事：**排位、接缝和抽象的归宿**。

1. **这一周缺的不是 CUA，也不是 Harness，而是“决策表 → 执行”的一条活缝。** 今天 `ModelRouter::resolve_mode` 有两个生产调用方，但 `plan`/`run` 没有任何可达生产调用方；显式流查完表就直接 `provider.ask`，主动流查完表就直接 `Judge`。`ModelRouter` 是决策，不是执行者。
2. **下一步不是“把整条 Harness 接上”，而是让显式车道先拥有一条流式执行缝。** 用户的“先把对话路径接到 ModelRouter”判断成立，但“接上”指执行面接上：`plan_request` + `open_agent` + 流式 `AgentSessionPort`，不是把 `AskRequest` 过一手。单独做 `plan_request` 是空转。
3. **有界回路是纯状态机，不是第四个编排器。** `AgentLoop` 不是第三条 lane，而是 `Explicit → AgentSession` 这条 lane 上缺失的执行器。它应当由 UI 的 async 任务泵动，`ambient-rt` 只提供确定性的 `AgentRun` 状态机；工具经端口分发；记账仍只有 `Session` 一个所有者。
4. **CUA 最后做，但只读身份要作为“工具”提前有消费者。** `UiNode` 的运行时身份不是“先加一个字段”，而是要先有一个能把 `ref` 解析回节点并读回的只读工具。没有消费者就不做，否则正是文档自己批评的死抽象。
5. **保留 AmbientRT 管线，替换错误形状的适配层。** `Core` / `ThemeRouter` / `WorkerRouter` 已实现、无生产输入，但分别是 P4/P5 的管线与并发底座，保留并标“P4 seed”；`WorkflowManagement::explicit_ask` 阻塞且与 UI 流冲突，替换为 `AgentRun`；`ContextEngine` 与 `probe::assembler` 重复，P4 替换。**不是“不要 Harness”，而是“留零件、换接口”。**

### 路线一览

| 阶段 | 目标 | 用户可见变化 | 关键产出 |
|---|---|---|---|
| **P0** | 拍板与清账 | 无 | D0 决策、ADR 修订、文档修正、issue 树 |
| **P1** | 接缝 | 无（零行为变化） | `plan_request` + `open_agent` + 流式端口；拆 `explicit_ask`/`run_one_shot`；保留 Core/Theme/Worker/ambient seed |
| **P2** | 能力与回路 | 能力先内部/usecase | `AgentRun`、`ToolDispatchPort`、`context.expand`、provider tool use；UI 仍 `SingleTurn` |
| **P3** | 模式面 | 有（按会话选择） | 能力门控的 mode 控件、持久化、`ask-modes` usecase；主动气泡沿用 Expand |
| **P4** | Job（Deferred） | 无 | 设计保留：Job 车道、进度、产物、通知；不进入当前序列 |
| **P5** | 只读 CUA（已完成 2026-12-02） | 有（看得到、点不到） | `UiNode` 身份、snapshot/ref、只读桌面工具 |
| **P6** | act | 有（授权后操作） | Guard、引擎、`ActionReceipt`、M2 quiet 首个写动作 |

> **排期前提**：这是 Commander/CUA 这条弧线的设计路线，不是要求停掉 Observer 工作。若近期优先级仍是 recen­t-activity、隐私、多显示器、#4 compiler 与 evaluation，P0 可以只作为决策与文档工作并行推进，P1 的代码施工等 Observer 里程碑清空后再开始。

---

## 1. 复核基线与五条硬事实

### 1.1 基线

| 项 | 值 |
|---|---|
| HEAD | `07d92c6` `Merge pull request #424 from Jianyu010/fix/423-wps-page-binding` |
| 分支 | `main` |
| 上一周 | `be8d53a`（#418/#421）→ `a5a3d88`（#422 合并）→ `3060724`（#423）→ `07d92c6`（#424） |
| 工作区 | 只有未跟踪的 `crates/`（Tauri 生成物），无未提交源码改动 |
| 六份文档的基线 | 11-23：`2f21e90`；11-30：`0b595c1` / `be8d53a`；本路线按 HEAD 重核 |

### 1.2 已核实的硬事实

| # | 事实 | 证据（符号而非行号） | 对路线的影响 |
|---|---|---|---|
| F1 | 决策表活着，计划/执行死了 | `ModelRouter::resolve_mode` 被 `ui/commands.rs` 与 `ui/main.rs` 调用；`ModelRouter::plan/run` 只被自身测试与不可达的 `WorkflowManagement` 调用 | P1 把执行缝接上；不是“换一个调用” |
| F2 | 一份未接线管线 | `WorkflowManagement`、`ContextEngine`、`Core`、`ThemeRouter`、`WorkerRouter` 均无生产实例；`api.rs` 仍导出 | 保留 `Core`/`ThemeRouter`/`WorkerRouter` 作 P4 seed；替换 WM `explicit_ask` 与 `ContextEngine`；P1 拆旧显式路 |
| F3 | 显式流自己编排 | `ui/commands.rs::submit` 手写 capture → hunt → tails → session → `provider.ask`；`resolve_mode` 只取 `.issues` | P1 让 `plan_request`/`open_agent` 成为唯一执行缝 |
| F4 | 主动流已经生产可用 | `ui/look_host.rs` 的 `poll`（便宜检查）+ worker 上的阻塞 `Judge` + `settle`；`inference::judge` 是真实调用 | **不要把 look 指向 `plan_ambient`**；保留 `Judge` |
| F5 | 单轮、无工具、无 Job | `AgentProvider::ask` → `AnswerStream`；`AgentOutput` 只有 `Text/Status/Usage`；全仓无 `tool_support`、`ToolCall`、`AgentEvent`、`RunLimits`、`Job` | P2 才加契约与回路 |
| F6 | 流式端口形状是阻塞的 | `AgentSessionPort::ask -> AgentReply` 阻塞；`AnswerStream` 不是 `Stream`，`Drop` 即 abort | P1 必须换端口形状，不能 `plan + run` |
| F7 | 身份与写面缺失 | `UiNode` 只有 `role/platform_role/name/value/bounds/focused/enabled/truncated/children`；`ActionTarget` 只有 `Evidence/AxPath/Point`；`ActionOutcome` 无“已派发但未知”；`perform` 全仓无实现 | P5 身份、P6 动作 |
| F8 | Guard/引擎/工具全是桩 | `guard::check` 一律 `Unsupported`；`engines::invoke`/`tweaker::act` 返回 `Unsupported`；`model-call/src/tools.rs` 仅注释 | P6 之前不暴露 `act` |
| F9 | 像素面已变窄，文本面是主证据 | `FramePolicy::NoFrames` 是默认；正文环 400 字 × 6 段，只在稳定切换时采样；`#417` 删除 deny list 与 `AppClass`，`CapturePolicy` 携带 `app_excluded` | 验证走读回，不走截图；策略接 allowlist 决策布尔 |
| F10 | ADR 状态落后于代码 | ADR-0011 仍 `Proposed`（已有 #415 amendment）；ADR-0004 已于 2026-12-02 接受；ADR-0010 `Accepted` 但仍引用已删除的 `AppClass::Visual` | P0 修 ADR；P1 后接受 0011；P6 前接受 0004（已满足） |

### 1.3 未核实

- 未跑 `cargo test` / `make check` / `make check-mac`；所有“测试绿/构建绿”的说法都不在本文证据内。
- 未打开第三方参考项目；本文只使用六份文档已提炼的原则，不引用其代码、进程边界或仓库结构。
- Windows/macOS 真机上的绑定读、UIA/AX 行为未重新验证；#418 之后的新路径按代码阅读判断。

---

## 2. 六份文档的取舍

### 2.1 必须保留的精华

| # | 判断 | 出处 | 为什么保留 |
|---|---|---|---|
| E1 | 打扰是**每次动作的属性**，不是引擎的标签 | CUA-MODES §0/§8 | 同一个 UIA 有时安静、有时抢焦点；不能用引擎名做策略 |
| E2 | 内部六级 M0–M5，用户只感知三种体验，模型只见一个 `act` | CUA-MODES §2/§10 | 覆盖面与风险分层正确；不向模型暴露 click/type/key 原语 |
| E3 | `delivered ≠ verified`；`Uncertain` 先观察，不盲目重试 | CUA-MODES §4.1/§5.3 | 防止重复输入；回执必须能表达“可能已生效” |
| E4 | 默认不升级；只有更打扰的模式才能满足时返回 `NotDone`/`NeedsConfirmation` | CUA-MODES §5.4 | 产品承诺“安静”只有在默认失败关闭时才可信 |
| E5 | 验证走读回（值、状态、正文），截图只作辅助且绑定身份 | CUA-MODES §6；REANALYSIS §4.3 | `NoFrames` 默认后截图有策略门槛；正文环不能当动作后状态 |
| E6 | 回路住在 Runtime，不住在 `model-call`；Bridge 只抛 `ToolCall` | HARNESS §0/§3.4 | 否则每个后端长出自己的循环与权限模型，Guard 形同虚设 |
| E7 | 只读先行：`context.expand` → 冻结现场 `context.hunt` → 才谈 `act` | HARNESS §0/§3.5 | `context.expand` 已有实现、零生产调用方，是成本最低的真正闭环 |
| E8 | 一个有界 Run 共享预算、取消、过期抑制、工具轨迹 | HARNESS §3.1–§3.4 | 纪律正确；但“一个状态机”应只覆盖**会调用工具**的 Run，不应强迫主动 look 改形 |
| E9 | `tool_support` 必须是**三态**，不是布尔 | REANALYSIS §12.6 | Claude Code 有后端自带工具但接不到 Tweakie 工具；布尔会造出“能选但没用”的回路 |
| E10 | mode 是调用方的静态输入；`Explicit + AgentLoop` 那一行翻转是可验收的门禁 | REANALYSIS §3.4；ADR-0011 | 把不可验收的立场问题变成可验收的行为问题 |
| E11 | 用户选的是“跑几轮”，不是“用哪个组件”；不要用 Quick/Deep/Harness 做界面词 | REANALYSIS §12.3 | Quick/Deep 是上下文预算车道；Harness 是内部模块名 |
| E12 | 先做 D0（谁拥有 ask 生命周期），再谈端口与回路 | REVIEW §6.1 | 没有 D0 会在死 Harness 旁再接一条 UI 直连，留下第三套编排 |

### 2.2 必须修正的判断

| # | 原判断 | 今天的事实 | 修正 |
|---|---|---|---|
| C1 | Windows “只能读前台窗口，连看后台都做不到” | #418 新增“捕获绑定窗口”的读路径：面板在前台时可读回绑定的 HWND；`UiTreeRequest` 已有 `expected_window`/`expected_started_at` | 仍缺的是**任意后台窗口寻址**与**元素身份**，不是“只能读前台”；macOS 的 Bound 读还要求目标仍是该应用的前窗口，跨平台不对称 |
| C2 | `WorkflowManagement` 4,066 行 | WM 1,436 物理行 / 1,334 非空；4,066 是 WM + ContextEngine + Core + ThemeRouter + WorkerRouter 五个模块非空行之和 | 改为“五个模块合计约 4.1k 非空行，其中 WM 1,334”；处置是“留三、拆二、加 AgentRun”，不是按行数一刀切 |
| C3 | 显式流“半经” router | 只有**决策**经了：调用点调了一个纯函数；`plan`/`run` 在生产里一次没跑 | 改为“决策经、计划与执行 0”；P1 的 `open_agent` 才是第一次执行经 |
| C4 | S1（`plan_request`）可以单独做 | UI 在 hunt 之后才 plan，预算无消费者；`AskRequest` 无 budget 通道；单独做只多一次 move 与一句 note | S1 不单独成为里程碑；作为 **P1a** 与 P1b/P1c 同 phase 连发，P1b 让 router 真正执行 |
| C5 | 直接把 `AgentSessionPort` 换成流式 `open` | `ModelRouter::run` 的 AgentSession 分支同步调 `ask`，`WorkflowManagement::explicit_ask` 调 `run`；换端口会一起编译失败 | P1b 换端口；P1c 删 `explicit_ask`、把 `run` 拆成 `run_one_shot`，不要一步同时改端口与删分支 |
| C6 | 身份面是“第一次施工”，可独立先做 | `UiNode` 不跨 Probe IPC，reader 把树渲染成文本后丢结构；`probe-cli` 打印只能证明“读得到”，不能证明“有人用” | 身份必须与**第一个消费者**一起排期：一个只读 snapshot/ref 工具（P5），否则是预埋 |
| C7 | 主动流先经 `plan + run`，让 `run` 活起来 | 主动流已被 `Judge` 完整覆盖；`plan_ambient` 吃 `ObservationEvent` 并要求 `ContextEngine` 重装 prompt，而 look 的输入是 `JudgePrompt { digest, said_recently }` | 不为了给抽象找调用方而改主动流；先接显式车道（关键路径），`Judge` 保持 |
| C8 | provider 上限引用 | Anthropic ask 默认 600 s / 16k；OpenAI 兼容 600 s 但请求体无 `max_tokens`；结构化路径默认 4096 | 结论“并非没有上限”成立，但依据要按后端分开写；不要把 300 s 当成已施加的 router 预算 |

### 2.3 应当丢弃的做法

| # | 做法 | 为什么丢 |
|---|---|---|
| D1 | “把 UI 切到 Harness”并在 P1 同时接五个模块 | P1 的职责只有显式单轮执行缝；接 `Core`/`ThemeRouter`/`WorkerRouter` 会把 P4 的输入提前拉进生产。它们是 P4 seed，不是 P1 的执行者 |
| D2 | 再加一个 `AgentLoopPort` | #391 明确禁止的死抽象；`AgentLoop` 是同一 lane 的执行器，不是第二个 port |
| D3 | 保留 `WorkflowManagement::explicit_ask` 作为“未来的编排者” | 它阻塞、一次性、与 UI 流冲突；多轮执行器必须是 `AgentRun`。`ambient_analysis` 保留为 P4 seed，`explicit_ask` 删除 |
| D4 | 在工具可用前给用户“单次/多步”开关 | 一个永远降级、且用户要点一下才降级的开关，比没有开关更糟（ADR-0011 non-goal） |
| D5 | 把 `context.hunt` 作为第一个工具 | 语义复杂（冻结现场、reader 阶梯），且提问前已经跑过；先用 `context.expand` 证明回路 |
| D6 | 用前后截图作为动作送达证明 | `NoFrames` 默认；动画/光标造成假阳性；只做读回，截图仅辅助并绑定身份 |
| D7 | 新造第四套策略语言 `ActionPolicy` 作为独立配置源 | `idle_time`、`watch_input`、`capture_pause`、`CapturePolicy.revision`、`BubbleGate`、`Ledger` 已有同一语义；`ActionPolicy` 应是这些原件的**投影**，不是新配置 |
| D8 | 在 `AgentOutput` 之外再造一套 `AgentEvent` | 已有 `Text/Status/Usage`；只加 `ToolCall` 即可，避免两套事件词汇与两处渲染 |
| D9 | 把 `usecase eval` 当作 UI 接缝的回归证明 | `usecase/src/run.rs` 也直接 `provider.ask`，根本不经过 UI 的 plan/open 路径；需要专门的 fake-stream 测试 |
| D10 | 在 Windows 上承诺“任意后台窗口、不抢焦点地操作” | 今天只有绑定窗口读；任意后台窗口寻址与写面都不存在；按平台不对称写承诺 |
| D11 | 多轮与单轮共用一个“每 run 一次”的记账守卫 | `Session.usage_charged` 目前是每 run 一次；多轮会把第二轮的 usage 丢掉；必须每轮/每调用一次 |
| D12 | 把 `Budget` 的 100k/300 s 静默施加到 `provider.ask` | `AskRequest` 没有 budget 通道；provider 有自己的 600 s/16k；预算是否施加是产品决定，要先用 usecase 量 |

---

## 3. 架构主张

### A1 · 一张决策表，两条 origin lane，每条 lane 一个执行者

- `ModelCallOrigin` 决定 lane：`Explicit → AgentSession`，`Proactive → OneShotModel`。
- `ModelMode` 只决定**同一条 lane 内跑几轮**，不是第三条 lane。
- 每条 lane 只能有一个执行者：
  - `AgentSession` 的单轮执行者是 UI 的流式 `open_agent`；
  - `AgentSession` 的多轮执行者是 `AgentRun`（纯状态机，由 UI 泵动）；
  - `OneShotModel` 的执行者是现有 `InferenceJudge`（`look_host`），不是 router 的 `run`。
- 不再让 `ModelRouter::run` 假装同时执行两条 lane。

### A2 · mode ≠ lane ≠ permission

| 轴 | 取值 | 决定 | 今天 |
|---|---|---|---|
| Origin | Explicit / Proactive | 哪条 lane、哪个预算桶、哪个 UI 面 | 活 |
| Mode | SingleTurn / AgentLoop | 同一 lane 内跑几轮 | 恒单轮 |
| Permission | 只读 / 允许操作 | 是否允许 `act` 改用户状态 | 不存在 |

`act` 落地后必须拆成两个决定：**多步** 与 **允许操作**。选了“分步作答”不等于授权改文档：模式只选执行形状，工具能做什么由工具策略决定。

### A3 · 回路是纯状态机，由边缘泵动

- `AgentRun` 在 `ambient-rt` 内，不 spawn、不持有 runtime、不做 I/O。
- 输入：`AgentOutput`、工具结果、剩余预算、时间。
- 输出：`Step::{Continue, Dispatch, Reply, Finalize}`。
- UI 的 async 任务负责：打开会话、读取流、分发工具、回填结果、取消、面板呈现。
- Job 的 worker 将来复用同一状态机；**主动 look 不强行改形**，它是一次判读，不是工具回路。

### A4 · 能力先于控件

- `tool_support` 三态：`Unsupported` / `BackendOnly` / `TweakieTools`。
- 只有 `TweakieTools` 才提供“分步作答”（能力判断，不是权限判断）。
- `BackendOnly` 显示“该后端只能用它自己的工具”，不提供假开关。
- `Unsupported` 显示真实原因。

### A5 · 一个记账所有者

- `Session`（显式）与 Job 状态机（后台）各自拥有自己的账本入口，但**同一条调用链只能有一个记账点**。
- `open_agent`/`AgentRun` 不返回 `ModelRun`；usage 仍由 `Session::apply` 收。
- 多轮需要把 `usage_charged` 从“每 run 一次”改成“每轮/每调用一次”，并保留重复上报去重。

### A6 · 保留 AmbientRT 管线，替换适配层

- **保留** `Core` / `ThemeRouter` / `WorkerRouter`：已实现，是 `ambient_analysis` 的管线与 P4 Job 的并发/串行/取消底座；模块头标“P4 seed”，P1 不接生产。
- **保留** `WorkflowManagement::ambient_analysis` 作为 P4 seed；P4 收缩为 `AmbientFlow`，不新增调用方。
- **替换** `WorkflowManagement::explicit_ask`：阻塞、一次性、与 UI 流冲突；P1c 删除该分支及其端口，P2 由 `AgentRun` 承担多轮。
- **替换** `ContextEngine`：与 `probe::assembler` 重复且围栏已死；P1 标 legacy，P4 用 `probe::assembler` 替换，不搬模块。
- 不“一次删光”：WorkerRouter 的 858 非空行是 P4 的真实底座，删掉会逼 P4 重写。
- 删除 `explicit_ask` 前用 `git grep` 证明生产引用为零；保留模块标“P4 seed，禁止新增调用方”。

### A7 · 工具面先只读，act 最后

- P2：`context.expand`（已在缓存里，安全、可验证）。
- P5：`desktop.snapshot` / `desktop.read`（只读 CUA，给身份一个消费者）。
- P6：`act`（唯一动作工具，不暴露 click/type/key）。
- 每一步都必须有真实消费者与 usecase；没有消费者就不加类型。

### A8 · CUA 的身份与动作共用同一工具缝

- 身份（`NodeId`/`WindowId`/进程代次/snapshot）不是独立工程，而是 `desktop.snapshot` 的 substrate。
- `act` 与只读工具走同一个 `ToolDispatchPort`、同一个围栏、同一个预算与取消。
- 这样 `act` 不会被接成“第四条手工连接的路”。

---

## 4. 目标架构

### 4.1 盒子与责任

```
L5  UI (Tauri)
    ├─ hotkey / panel / bubble
    ├─ explicit ask pump
    │    plan_request → open_agent → for each AgentOutput → AgentRun → tool dispatch → reply
    ├─ tool dispatch port（唯一实现）
    │    context.expand → ambient-rt::hunt::expand
    │    desktop.snapshot/read → probe（P5）
    │    act → tweaker + guard（P6）
    └─ confirmation / permission surface
        │
L4  ambient-rt
    ├─ ModelRouter::resolve_mode（纯决策表）
    ├─ ModelRouter::plan_request（显式 lane，按值）
    ├─ ModelRouter::open_agent（流式执行缝；零预算降级）
    ├─ AgentRun（纯有界状态机）
    ├─ ToolDispatchPort（trait；由 UI 实现）
    ├─ Session（唯一记账点；每轮 usage）
    ├─ look_host + Judge（主动；保持现状）
    └─ PresentationArbiter / Ledger / BubbleGate
        │
L3  model-call
    ├─ AgentProvider::ask → AnswerStream（实现 Stream）
    ├─ AgentProvider::tool_support → ToolSupport（三态）
    ├─ Anthropic / OpenAI 工具通道（P2）
    └─ Claude Code：BackendOnly，不接 Tweakie 工具
        │
L2/L1  probe / protocols / recorder / driver / guard / engines / media-manager
```

### 4.2 关键端口形状

**决策与计划（P1）**

```rust
// 纯函数，四行表不变
ModelRouter::resolve_mode(origin, requested) -> ModeResolution

// 显式 lane 的计划：按值持有 request，避免 clone；Session 仍拥有 return_tail
ModelRouter::plan_request(request: AskRequest, mode: ModelMode) -> LanePlan

// 显式 lane 的执行：零预算返回 stream: None + OverBudget，不打开流
ModelRouter::open_agent(plan: LanePlan, port: &dyn AgentSessionPort)
    -> Result<AgentOpen, Issue>

pub struct AgentOpen {
    pub stream: Option<AnswerStream>,
    pub issues: Vec<Issue>,
}
```

**流式会话（P1 单轮；P2 扩展为工具会话）**

```rust
// P1：直接返回 model-call 的具体流，不引入 futures-core
pub trait AgentSessionPort: Send + Sync {
    fn open(&self, request: AskRequest) -> Result<AnswerStream, Issue>;
}

// P2：同一端口演进，不新增第二个同义端口
pub trait AgentSessionPort: Send + Sync {
    fn open(&self, round: AgentRound) -> Result<AnswerStream, Issue>;
}

pub struct AgentRound {
    pub round: u32,
    pub question: String,
    pub bundle: Option<Arc<ContextBundle>>, // 仅第 0 轮
    pub history: Option<Arc<Vec<ConversationTurn>>>, // 仅第 0 轮
    pub messages: Arc<Vec<AgentMessage>>,
    pub tools: Arc<Vec<AgentToolSpec>>,
    pub target: TargetModel,
}
```

**回路（P2）**

```rust
pub struct RunLimits {
    pub max_rounds: u32,        // 默认 4，放 rules
    pub max_tool_calls: u32,    // 默认 8
    pub max_wall: Duration,     // 默认 90 s
}

pub enum Step {
    Continue,
    Dispatch { id: ToolCallId, call: TweakieTool },
    Reply { id: ToolCallId, result: ToolResult },
    Finalize { reason: FinishReason },
}

impl AgentRun {
    pub fn begin(plan: LanePlan, limits: RunLimits, tools: &[AgentToolSpec]) -> Self;
    pub fn on_output(&mut self, output: AgentOutput, spent: u64, now: Instant) -> Step;
    pub fn on_tool_result(&mut self, id: ToolCallId, result: ToolResult) -> Step;
}
```

**工具分发（P2/P5/P6）**

```rust
pub trait ToolDispatchPort: Send + Sync {
    fn dispatch(&self, call: &TweakieTool, budget: Budget) -> Result<ToolResult, Issue>;
}
```

- `context.expand` 由 UI 用本 run 的 `EvidenceCache` 实现。
- `desktop.snapshot/read` 由 UI 用 `probe` 实现（P5）。
- `act` 由 UI 调 `tweaker::act`，内部先过 `guard::check`（P6）。
- `ToolResult` 携带 `ContextBundle`，让现有渲染器统一围栏。

### 4.3 一次显式 ask（P1 后）

```
UI                         ambient-rt                 model-call
 |  session.request(bundle) -> AskRequest（return_tail 已挂）
 |  plan_request(request, SingleTurn) -> LanePlan（按值）
 |  open_agent(plan, port) -> AgentOpen { stream, issues }
 |------------------------------------------------------> ProviderAgentPort.open(request)
 | <---- Text / Status ---- 逐条 session.apply
 | <---- Usage ------------ session.apply（每轮/每次一次）
 | <---- 结束 ------------- session.finish，保存历史
```

**与今天逐字节一致**：流式、取消（Drop 即 abort）、逐条 usage、面板事件都不变。唯一变化是执行入口从 `provider.ask` 变成 `open_agent`。

### 4.4 一次多步 ask（P2 后）

```
open(request, tools=[context.expand])
loop:
  output = stream.next()
  step = run.on_output(output)
  match step:
    Continue      -> 转发 Text/Status 到面板；Usage -> session.apply
    Dispatch      -> tool_dispatch(call) -> run.on_tool_result -> session.reply(id, result)
    Finalize      -> 关闭工具，要求基于现有证据作答；读完最后一轮 -> session.finish
```

**边界**：`max_rounds` / `max_tool_calls` / `max_wall` / token 任一耗尽 → Finalize；不硬截断，不允许半句话作为终态。取消贯穿流、分发、回填；取消后不再 reply。

---

## 5. 路线图

### P0 · 拍板与清账（不写功能代码）

**目标**：把“谁拥有 ask 生命周期”定死，把文档账清掉，开好 issue 树。

**交付**

1. **D0 决策（ADR/decision issue）**：推荐 **A 方案**——UI 拥有显式 ask 生命周期；`ModelRouter` 是“决策 + 显式 lane 执行缝”；保留 AmbientRT 管线，替换 `explicit_ask`/`ContextEngine`。
   - B 方案（Harness 收编）：要一次接五个无调用方模块，并改流式/阻塞边界，代价最大。
   - C 方案（冻结死代码）：零 diff，但会继续吸引功能走错路，不推荐。
2. **ADR-0011 amendment**：router 成为显式 lane 的执行者；主动 lane 仍是 `Judge`；Harness 其余模块不是编排者；能力门控在调用方；P1 合入后把 0011 从 `Proposed` 推进到 `Accepted`。
3. **ADR-0010 漂移修正**：删除仍引用 `AppClass::Visual` 的段落，改成当前 `app_excluded` / `visual_app` 入参。
4. **文档修正**：C2/C3/C4/C5/C8；统一“引用按符号，不写‘约第 N 行’”。
5. **current-status 更新**：写清 router“决策活、计划/执行不可达”；死 Harness 的处置；#417/#418/#423 的现状。
6. **issue 树**：一个 tracking issue + 子单；全部 `Part of #210`，相关 `Refs #391`/`Refs #198`/`Refs #205`。

**验收**：决策已记录；文档无自相矛盾；不改任何行为；issue 树可追踪。
**不做什么**：不改端口、不加回路、不做 CUA、不加 UI 开关。

### P1 · 接缝（零行为变化）

**目标**：显式 ask 真正经过 router 的执行面，且用户看不到任何变化。

**改动**

1. **model-call**：**不改** `AnswerStream` 的形状。它已经有 `next().await` 与 `Drop` abort；P1 不引入 `futures-core`，不包 `Stream`，不新增 runtime 依赖（D1.1）。
2. **ambient-rt / ModelRouter**：
   - 保留 `ContextEngine` 字段与 `plan_ambient`（P4 seed）；显式车道不使用它；
   - 新增 `plan_request(request, mode, theme, spent) -> LanePlan`（按值，不 clone）；`plan_explicit` 委托它；
   - 新增 `open_agent(plan, port) -> Result<AgentOpen, Issue>`；零预算返回 `stream: None` + `OverBudget`，不打开流；不返回 `ModelRun`；
   - `AgentSessionPort::open(request) -> Result<AnswerStream, Issue>` 取代 `ask -> AgentReply`；
   - 删除 `run` 的 AgentSession 分支，把剩余 one-shot 分支改名为 `run_one_shot`；
   - 保留 `OneShotModelPort`、`OneShotAnswer`、`ModelTask::Ambient`、`plan_ambient`，供 `ambient_analysis`/P4；
   - 保留 `resolve_mode` 与四行表测试。
3. **ui/commands.rs**：
   - 图片过滤与 policy revision 检查之后，`plan_request` → `open_agent`；
   - 用 `ProviderAgentPort` 适配器把 `provider.ask` 包成 `AgentSessionPort::open`；命令层不再直接调 `provider.ask`；
   - `session.apply` 不变；notes 从 `AgentOpen.issues` 来；
   - 保持 `drop(stream)` 的时点与面板发射顺序。
4. **拆旧显式路（P1c，独立 PR）**：
   - 删除 `WorkflowManagement::explicit_ask` 及其 `scene/focus/engine/history/agent` 字段与端口；
   - 保留 `ambient_analysis`、`Core`、`ThemeRouter`、`WorkerRouter`、`ContextEngine`（标 legacy/P4 seed）；
   - `api.rs` 移除 `AgentReply`/`ScenePort`/`FocusPort`/`HistoryPort`，保留 ambient 管线导出；
   - 迁移只测 `explicit_ask` 的测试；ambient 与 WorkerRouter 测试保留；
   - issue 里贴 `git grep explicit_ask` 零生产引用的证据。
5. **依赖**：`ambient-rt` **不加** `futures-core`、tokio、futures-util；`AnswerStream` 直接作为端口返回类型（D1.6）。

**验收**

- 面板输出、notes、usage、取消行为与今天逐字节一致（用 `PanelState` 序列化与 smoke 日志观测）。
- `plan.request` 与 `session.request` 逐字段相等（question、bundle 含 `return_tail`、history 顺序）。
- fake stream：文本/状态/usage 顺序不变；Drop 后端口侧不再产出；零预算不 open。
- `resolve_mode` 四行测试保留；`make layers` 绿；无 tokio 进入 `ambient-rt`。
- `usecase eval` first-token/answer/usage 不变（它只证明 provider 行为没变，不证明 UI 接缝没变）。
- ADR-0011 amendment 被接受；current-status 更新。

**不做什么**：不加工具、不加回路、不加 mode UI、不施加 100k/300 s、不改主动流。
**回退**：整体 revert 即可；P1 本身零行为变化，不需要 feature flag。

### P2 · 能力、工具与有界回路

**目标**：第一次真正的多步回答，只用一个只读工具，且可测、可计费、可取消。

**严格顺序（不能跳）**

1. **能力契约**：`tool_support` 三态，每个 provider 必须声明（像 `supports_images` 一样 required，不默认）。Claude Code = `BackendOnly`；Anthropic/OpenAI 在工具通道落地前 = `Unsupported`。
2. **契约**：
   - `AgentOutput` 增加 `ToolCall { id, call: TweakieTool }`；**不另造 `AgentEvent`**；
   - 新增 `ToolCallId`、`TweakieTool`（`Expand { handle }`，P5 后加 `DesktopSnapshot/Read`，P6 加 `Act`）；
   - 新增 `ToolResult { id, bundle: ContextBundle, issues, cached }`；
   - 新增 `RunLimits`（默认值放 `rules`，不硬编码在 runtime）；
   - 新增 `AgentToolSpec { name, description, input_schema, side_effect }`——不复用带 `Tier` 的 `ToolManifest`，避免给动作工具编造 hunt 阶梯。
3. **后端工具通道**：Anthropic `tools` + `tool_use` + `tool_result` 续接 + 流式 `input_json_delta`；OpenAI 兼容 `tools` + `tool_calls` + `role:"tool"`；fixture 测试。**Claude Code 不做 MCP shim，保持 `BackendOnly`。**
4. **端口演进**：`open(request, tools) -> AgentSession { stream, reply }`；单轮 `tools=[]`、`reply=None`；取消仍是 Drop。**不要新增第二个 port。**
5. **`AgentRun`**：
   - 状态：`WaitingModel → Dispatching → Finalizing → Done/Failed/Cancelled`；
   - 轮数、工具次数、墙钟、token 上限；
   - 规范化去重（同一 tool + args 返回 cached）、连续失败熔断；
   - 到达上限进入 Finalizing：关闭工具、要求基于现有证据作答；若后端不能中途撤工具，则以最佳部分答案 + 明确 `Issue` 收尾；
   - 时间由调用方注入（保持确定性测试）。
6. **工具分发**：`ToolDispatchPort` 的第一个实现是 `context.expand`，用本 run 的 `EvidenceCache`；句柄跨 run 失效；展开结果按剩余预算裁剪；不新增写能力。
7. **UI 泵**：打开会话 → 读流 → `AgentRun` → 分发/回填 → 面板一行 trace（`expand×2`，不显示正文）→ `session.finish`；trace 不进历史。
8. **记账修正**：`Session.usage_charged: bool` 改成每轮/每调用去重；每轮 `Usage` 只记一次；provider error 按失败轮记；面板显示“本问共 N 次调用”的总量。
9. **能力门控**：`resolve_mode` 保持纯；UI 只有在 `tool_support == TweakieTools` 时才请求 `AgentLoop`，否则降级单轮并带具体 note。**能力判断不进纯表**。
10. **围栏统一**：工具结果与上下文条目用同一套 untrusted-data 语法；`ToolResult.bundle` 走现有渲染器；测试“页面内容不能变成指令”。

**验收**

- fake 脚本后端：两轮、一次 `expand`、顺序正确、最终答案完整。
- 每个上限（rounds/tool_calls/wall/tokens）都产生强制收尾或明确 `Issue`，不出现半句话终态。
- 重复调用返回 cached 且不重复计费；连续失败停用该工具；取消同时停流与分发，取消后无 reply。
- 至少一个**真实 API 后端**完成一次工具往返（不能只在 fake 上验收）。
- usecase：长文被预算裁掉；单次回答不全，AgentLoop 用 `expand` 答全。
- Claude Code 显示 `BackendOnly`，不提供 loop；Anthropic/OpenAI 提供。
- 面板 trace 可见、正文不可见；历史只有问答与描述。
- `make check`/`make layers` 绿；`ambient-rt` 无 tokio。

**不做什么**：`context.hunt` 工具、`act`、mode UI（P3）、Job（P4）、CUA、MCP。
**回退**：每个 provider 必须声明 `ToolSupport`（不默认）；`Unsupported` / `BackendOnly` 时 `open_agent` 不带工具，UI 降级单轮。UI 保持 `ASK_MODE = SingleTurn` 直到 P3。

### P3 · 模式面

**目标**：只在能力可用时，让用户按会话选择“直接回答 / 分步作答”。

**改动**

- `PanelState` 加 `mode`、`mode_available`、`mode_reason`、`rounds`、`tool_calls`（纯展示，Serialize only）。
- `Conversation.mode: Option<ModelMode>`：`None` = 旧会话，按单次回放；**绝不静默续多步**。
- Settings 默认值 + 面板按会话覆盖；切换只影响后续提问，已答轮次不改写。
- 文案：“直接回答 / 分步作答”（描述执行形状，不描述能力）；不用 Quick/Deep/Harness；模式不授予权限，“允许操作”是 P6 的独立控件。
- 成本：显示本问总调用数与总 token，不只显示上一次调用。
- 不可用时：禁用 + 真实原因（无 Tweakie 工具后端 / 后端只有自带工具 / 回路未建）。
- usecase：`usecases/ask-modes/agent-loop`（#391 承诺过、至今没建）。
- 守护测试：不存在“永远降级”的开关；`BackendOnly` 与 `Unsupported` 的 note 不同。

**验收**：同一问题在两种模式下行为可区分；不可用时禁用且原因真实；持久化/resume 语义有测试；用户能看到本问总成本。
**不做什么**：不把 mode 当作 act 授权；不提供“每次都多步”的无能力默认。

### P4 · Job

> **2026-12-02：Deferred。** 用户可见的 Job 车道已撤出当前序列；以下保留为设计分析与参考，不执行。P5 不再依赖 P4 gate。

**目标**：后台跑完、留下产物、温柔通知；复用 `AgentRun`，不写第二个回路。

**改动**

- 契约：`JobId`、`JobState`、`JobProgress`、`Job { goal, budget, state, artifact, progress }`；`RunKind::Job`。
- Runtime：Job 车道；`AgentRun` 加 `RunKind::Job`；wall clock 与预算；取消；进度事件；stale 判定（主题/现场身份）；启动时孤儿标记；部分产物可识别。
- 产物：`media-manager::put_artifact`，安全单段文件名，隐私门禁先于写盘；历史不存像素。
- 通知：`PresentationArbiter` 完成气泡，受配额约束；点击打开产物/回到会话；不抢焦点。
- 可靠性清单：运行中切 provider、key 过期、endpoint 不可达、重启/睡眠/App Nap、时钟跳变、Wi-Fi 断开、磁盘满、部分写入、孤儿执行。v1 至少：内存状态机 + 启动孤儿标记 + 超时 + 取消 + 部分产物识别；DB 队列后置。
- usecase：总结刚看的文档/视频 → Job → 文件 → 通知 → 可取消。
- 可选：MCP server 作为 L5 边，复用 `ToolDispatchPort` 与 `TweakieTool`，不另写工具实现。

**验收**：取消能杀死子进程组；部分产物可识别；不抢焦点；单一记账点；成功/取消/孤儿有指标。
**不做什么**：act Job；DB 队列；云端。
**排期注**：单轮 Job 可以早于 P2 单独拉出；多步 Job 必须等 P2，避免第二套回路。

### P5 · 只读 CUA

**目标**：把“看得到”做成回路里的只读工具，给身份一个真实消费者。

**改动**

1. **身份契约**：
   - `NodeId`、`WindowId` + pid + 进程创建标记 + snapshot id；
   - 平台能力：UIA `RuntimeId`、AX identifier、遍历路径回退、显式“无 id”；
   - 陈旧：窗口关闭、进程重启、pid 复用、快照过期，各自返回什么 `Issue`；
   - 匹配：零匹配 = stale，多匹配 = ambiguous，读不全 = 不解析。
2. **`UiNode` 加身份字段**：`id: Option<NodeId>`，必要时带 window/pid；现有 reader/`ui_tree_evidence` 行为不变。
3. **读取作用域**：`UiTreeRequest` 增加 `Foreground` / `Bound` / `Window`；Windows 的 `Window`（任意后台窗口）在实现前返回 `Unsupported`；macOS 可按 pid 读该应用自己的焦点窗口；策略复用 `app_excluded` allowlist，Tweakie 窗口永远排除。
4. **snapshot/ref**：`desktop.snapshot(scope) -> { snapshot_id, nodes, complete/partial }`；ref 形如 `@s1:e8`；裸 ref 拒绝；跨 snapshot 拒绝；`desktop.read(ref)`。
5. **工具**：`TweakieTool::DesktopSnapshot` / `DesktopRead`，`SideEffect::ReadsUserState`，返回文本/结构化 `ContextBundle`，走同一渲染器与围栏。
6. **usecase**：“看一眼我刚才在的窗口并回答”；stale/ambiguous 各一例；`probe-cli` 可打印快照供验收。

**验收**：同一窗口两次读出的 id 一致；跨窗口/跨进程不复用；stale/ambiguous/裸 ref 被拒；无任何写能力；现有读取行为不变；回路里完成一次 snapshot + read 的真实往返。
**不做什么**：act、click/type、后台写、Windows 任意 Window 作用域（未实现前不承诺）。

### P6 · act（最后）

**目标**：一个 `act`，一个策略，一个回执；默认安静，动作可验证。

**前置（缺一不可）**：ADR-0004 被接受（已满足 2026-12-02）；Guard 已建；`tool_support == TweakieTools`；动作权限与 mode 是两个独立决定。

**改动**

- 契约：`ActionReceipt { delivery, dispatch, effect, observation, foreground_changed, cursor_moved, clipboard_changed, restored, rung }`；`ActionTarget::Ref { snapshot, node }`；`ActionOutcome` 保留兼容。
- Guard：每应用/每能力 grant，默认拒绝，不可逆确认，e-stop，审计；`ActionPolicy` 是从现有原件投影出来的决策，不是新配置源：
  - 用户是否在操作：`idle_time` / `watch_input`；
  - 是否整体暂停：`capture_pause`；
  - 策略是否过期：`CapturePolicy.revision` + allowlist；
  - 是否允许打扰：`BubbleGate`；
  - 预算：`Ledger` / `Budget.actions`。
- 引擎：注册表；每个引擎声明 delivery/focus/cursor/global/可验证性；任何引擎不得绕过 Guard。
- Tweaker：normalize → route → execute → verify；`act` 是唯一动作工具；不可逆返回 `NeedsConfirmation(ticket)`；读回验证；有 undo 的地方记 undo。
- 首个写动作：**M2 quiet**（AX/UIA set-value/toggle），在测试应用里；需要前台准备时失败关闭，返回 `NotDone`/`NeedsConfirmation`，不悄悄升级；usecase 断言前台与指针不变。
- 之后按风险等级：M1 单应用对象 → M3 前台键盘/剪贴板（确认 + 保存/恢复）→ M4 物理注入（显式 opt-in + 倒计时 + 急停 + 每会话上限）→ M5 委托引擎（同一 Guard，取消杀进程组）。
- 回执进工具结果；`dispatched ≠ verified`；`Uncertain` 先观察；不自动重试；应用自激活后标记 activation-prone；每应用/每窗口动作锁；compare-and-set。
- 验证：读回树/值/正文；截图只作辅助并绑定窗口/进程身份。

**验收**：Quiet 策略枚举不到任何 focus/cursor/global 候选；M2 在前台不变、指针不动下成功并有读回；回执三态正确；e-stop/审计可用；usecases `cua-m2-quiet`、`cua-m1-com`、`cua-m3-inline`、`cua-act-receipt`、`cua-ref-stale`。
**不做什么**：M4 默认不可达；M2/M3 之前不做 delegated；不给模型原始 OS/文件/命令工具；不用截图当证明；不恢复“列表减法”而用 allowlist 决策。

---

## 6. Issue 拆单（建议）

| # | 标题 | 阶段 | 标签 | 依赖 |
|---|---|---|---|---|
| 1 | `[decision] Who owns the ask lifecycle: UI, router seam, or Harness?` | P0 | `type/docs` `source/planned` | — |
| 2 | `docs(adr): amend 0011 — the router is the explicit lane's executor` | P0 | `type/docs` | 1 |
| 3 | `docs: correct the 4,066-line attribution, the #418 baseline and the S1 no-op` | P0 | `type/docs` | 1 |
| 4 | `refactor(ambient-rt): plan and open the explicit ask through the router` | P1 | `type/refactor` | 1 |
| 5 | `feat(ambient-rt): a streaming AgentSessionPort` | P1 | `type/feature` | 4 |
| 6 | `refactor(ambient-rt): retire the explicit WorkflowManagement path (keep the ambient seed)` | P1 | `type/refactor` | 1 |
| 7 | `feat(contracts): tool calls, tool results, run limits and capability states` | P2 | `type/feature` | 5 |
| 8 | `feat(model-call): Anthropic tool use with streamed tool_use` | P2 | `type/feature` | 7 |
| 9 | `feat(model-call): OpenAI-compatible tool calls` | P2 | `type/feature` | 7 |
| 10 | `feat(ambient-rt): a bounded agent run with context.expand` | P2 | `type/feature` | 7,8/9 |
| 11 | `feat(ui): pump the agent run and show a tool trace` | P2 | `type/feature` | 10 |
| 12 | `feat(ui): per-conversation ask mode, capability-gated` | P3 | `type/feature` | 10 |
| 13 | `test(usecases): add ask-modes/agent-loop` | P3 | `type/test` | 12 |
| 14 | `feat(ambient-rt): the Job lane` | P4 | `type/feature` | 10 |
| 15 | `feat(ui): job progress, artifact and completion bubble` | P4 | `type/feature` | 14 |
| 16 | `feat(probe): UiNode runtime identity with a staleness contract` | P5 | `type/feature` | 10 |
| 17 | `feat(probe): a read-only snapshot/ref surface` | P5 | `type/feature` | 16 |
| 18 | `feat(contracts): ActionReceipt, snapshot refs and action policy projection` | P6 | `type/feature` | 17, ADR-0004 |
| 19 | `feat(guard): grants, confirmation, e-stop and audit` | P6 | `type/security` | 18 |
| 20 | `feat(engines): quiet accessibility write in a test app` | P6 | `type/feature` | 19 |

全部 `Part of #210`；router 相关 `Refs #391`；CUA 相关 `Refs #205`；`tool_support`/loop 单要写 `Refs #391 follow-up 1/2`。

---

## 7. 反模式与风险

| 风险 | 触发条件 | 影响 | 规避 |
|---|---|---|---|
| 第四套编排 | P1 只接 UI，死 Harness 不处置，未来 loop 又新写驱动 | 三套生命周期并存，行为难验 | D0 + P1 删除 |
| 空转的 plan | 单独发 `plan_request`，不发生 `open_agent` | 多一层无消费者计划；误以为预算已生效 | P1 合并；零行为变化验收 |
| 端口替换打断死代码 | 直接把 `AgentSessionPort` 换 `open` | `run`/WM 编译失败；被迫留两个同义端口 | 先删死编排，再换端口 |
| 双计费 | 同时消费 `ModelRun.tokens_spent` 与 `Session.apply(Usage)` | 用量重复 | 流式路径不返回 `ModelRun`；Session 唯一记账 |
| 多轮丢账 | `usage_charged` 仍是每 run 一次 | 第二轮 usage 被丢弃 | 每轮/每调用去重 |
| 预算静默生效 | 把 100k/300 s 塞进 `provider.ask` | 长答案被截断/超时 | 先用 usecase 量；provider 自己的 600 s/16k 照旧 |
| 能力误判 | `tool_support` 用布尔 | Claude Code 被当成“能调 Tweakie 工具”，回路空转 | 三态 + 具体 note |
| 身份过度设计 | 先加 `UiNode` id，没有消费者 | macOS id 常为空；ref 无法判 stale | 与 P5 只读工具一起排期 |
| 回执过早 | Guard/ADR-0004 未建就加 `ActionReceipt` | 死类型 | P6 与第一个引擎一起加 |
| 截图当验证 | 用动作前后截图证明送达 | 动画/光标假阳性 | 只做读回；截图辅助且绑定身份 |
| 把 look 指向 `plan_ambient` | 为了给 `run` 找调用方 | digest 丢失、Core/Theme/Worker 被拉回、闸门两套 | 保留 `Judge`；显式先行 |
| 上限硬截断 | 到达 max_rounds 直接停流 | 用户看到半句话 | Finalizing：关工具、要求基于现有证据作答 |
| 取消只停 HTTP | 工具/子进程还在跑，回填到死 run | 状态污染 | `Cancel` 贯穿流、分发、子进程；reply 前查 run 存活 |
| 不确定重试 | `Uncertain` 直接重放 | 重复输入/重复提交 | 先观察；确认未生效才允许一次受控重试 |
| 自动升级 | 默认安静不满足时悄悄抢焦点 | 用户文档被误改 | 返回 `NotDone`/`NeedsConfirmation`；显式授权 |
| 窗口身份错配 | 键盘事件打到用户文档 | 数据损坏 | 动作前 pid/窗口身份；动作后读回；不符即停 |
| 应用自激活 | M2 动作把应用前置 | 用户正在打字被打断 | 回执 `foreground_changed`；标记 activation-prone |
| 剪贴板泄密 | 把剪贴板写进日志/历史 | 隐私事故 | 不记录内容；保存/恢复；按动作授权 |
| 工具正文进历史 | 把 trace 全文落盘 | 历史膨胀、隐私面扩大 | 历史只存问答与描述 |
| Quick/Deep/Harness 上界面 | 把内部轴当用户选项 | 术语冲突、误导 | 用“直接回答/分步作答”（执行形状，不承诺读写） |

---

## 8. 验收与指标

### P1

- 零行为变化：面板逐字节一致；流顺序/取消测试；`plan.request` 字段相等；零预算不 open。
- `make check`（CI）/`make layers` 绿；`ambient-rt` 无 tokio、无新依赖（直接 `AnswerStream`）。
- `usecase eval` first-token/answer/usage 不变（provider 回归，不是 UI 回归）。

### P2

- 一个真实后端工具往返；fake 脚本两轮；每个上限都有强制收尾。
- 工具调用/轮、轮/次、撞上限率、重复调用率、取消延迟、过期抑制、每轮 token 增量。
- 每轮工具开销目标 ≤ 1.5k token（按 `TargetModel` 估算）；取消延迟 < 500 ms（流）+ < 2 s（子进程）。
- 无正文进历史；trace 仅内存。

### P3

- 两种模式行为可区分；不可用时禁用且原因真实；持久化/resume 测试；本问总成本可见。
- 无“永远降级”的开关。

### P4

- Job 成功/取消/孤儿率；产物存在率；time-to-notify；不抢焦点；部分产物可识别。

### P5

- 身份稳定率；stale/ambiguous 分类正确率；读回延迟；无写能力。
- 同一窗口两次读 id 一致；跨窗口/进程不复用。

### P6

- 每 100 次动作的抢焦点次数、指针移动次数、全局输入占比；
- 模式升级率（默认应接近 0）；验证率；`Uncertain` 重试次数（目标 0）；
- 各模式延迟与失败原因分布（权限/身份/准备/超时）。

---

## 9. 需要拍板的决策

| # | 决策 | 推荐 | 备选 | 影响 |
|---|---|---|---|---|
| D0 | 谁拥有显式 ask 生命周期 | UI 拥有 Session；Router 是决策+显式执行缝；保留 ambient seed，替换 explicit_ask/ContextEngine | Harness 收编（代价大）；原样接生产（阻塞冲突） | P1 的全部形状 |
| D1 | 流式端口与运行时所有权 | `AgentSessionPort::open -> AnswerStream`；`ambient-rt` 不持有 runtime；UI 泵动 | 在 `ambient-rt` 引 tokio（不推荐） | P1/P2 |
| D2 | 回路归属与上限 | `AgentRun` 纯状态机；4/8/90 s 默认放 rules；Finalizing 不硬截断 | 在 `model-call` 写循环（不推荐） | P2 |
| D3 | 能力与模式 | `tool_support` 三态；mode 按会话、能力门控；mode ≠ permission | 布尔；全局默认；把 mode 当授权 | P3/P6 |
| D4 | 记账 | Session 唯一；流式路径不返回 `ModelRun`；每轮去重 | 双记账（必须避免） | P1/P2 |
| D5 | 未接线管线处置 | 留 Core/ThemeRouter/WorkerRouter 作 P4 seed；替换 WM `explicit_ask` 与 ContextEngine；新建 `AgentRun` | 一次删光五个；原样接生产 | P1/P2 |
| D6 | CUA 身份与策略 | 身份与只读工具一起排期；`ActionPolicy` 是现有原件的投影 | 先加 id；新造策略语言 | P5/P6 |
| D7 | act 的接受门 | ADR-0004 先接受；Guard 先建；M2 quiet 先做 | 先做界面/先做 M4 | P6 |

---

## 10. 对六份文档的逐条修正

| 文档 | 原判断 | 修正 |
|---|---|---|
| CUA-MODES | M2a 在当前驱动上可以后台、不抢焦点 | 今天做不到：Windows 只有前台/绑定窗口读；`UiNode` 无身份；写面不存在。先补 P5，再谈 M2 |
| CUA-MODES | 用 `ActionPolicy` 作为新策略 | 映射到现有 `idle_time`/`watch_input`/`capture_pause`/`revision`/`BubbleGate`/`Ledger`；它是投影，不是新配置源 |
| CUA-MODES | M4 用前后截图 + 窗口身份验证 | `NoFrames` 默认；截图有策略门槛；只做读回，截图辅助 |
| CUA-MODES | C0–C9 从 ADR/Guard 开始 | 先做执行缝（P1）与只读工具（P2/P5）；`act` 最后（P6） |
| HARNESS | H1 → H2 → H3 直排 | `tool_support` 与流式/阻塞边界先于契约/回路；真实后端工具通道先于纯 fake 回路 |
| HARNESS | H7 把 UI 切到 Harness | 不接五个死模块；UI 只接 router 的显式执行缝 |
| HARNESS | H10 排在 H5 之后 | 身份可独立实现，但必须有消费者；与 P5 只读工具一起 |
| HARNESS | 三条流收敛成一个 Run 状态机 | 会调用工具的 Run（显式/Job）共用 `AgentRun`；主动 look 是一次判读，保持 `Judge` |
| REANALYSIS | Windows 只能读前台 | #418 后绑定窗口可读；仍缺任意后台窗口寻址与身份 |
| REANALYSIS | `WorkflowManagement` 4,066 行 | 五个模块合计约 4.1k 非空行；WM 1,334 |
| REANALYSIS | 显式流“半经” | 只有决策经；P1 的 `open_agent` 才是执行经 |
| REANALYSIS | 身份面第一施工 | 先有消费者（只读 snapshot/ref）再施工 |
| ROUTER-FIRST | S1 可以单独做 | S1 是请求过手；并进 P1 的 `open_agent` |
| ROUTER-FIRST | S2 换端口即可 | 换端口会打断 `run`/WM；先删死编排，再换 |
| ROUTER-FIRST | `usecase eval` 可覆盖 UI 接缝 | 它直连 `provider.ask`；需要 fake-stream 与 UI 集成钩子 |
| REVIEW | 简化 `run` 为 `run_one_shot`/`open_agent` | 若删死编排，`run` 无调用方；推荐直接删 `run`，保留主动 `Judge`；`run_one_shot` 等主动 lane 真需要时再加 |
| REVIEW | 显式先行 | 同意；但 P1 必须包含回收死编排，否则“UI 直连 + 死代码”会长期并存 |

---

## 11. 三句话

1. **下一步不是 CUA，也不是把 Harness 接上，而是给显式 ask 一条活的执行缝**：`plan_request` + `open_agent` + 流式 `AgentSessionPort`，零行为变化。
2. **回路是纯状态机，不是第四个编排器**：`AgentRun` 由 UI 泵动，工具经端口分发，`Session` 唯一记账；主动 look 保持 `Judge`，不为抽象造调用方。
3. **只读先行、身份有消费者、act 最后**：`context.expand` 证明回路，`desktop.snapshot/read` 证明身份，`act` 在 Guard/ADR-0004/回执齐备后才出现；保留 AmbientRT 管线，替换错误适配层，不冻结。
