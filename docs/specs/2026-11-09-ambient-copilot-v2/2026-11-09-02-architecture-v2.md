# Tweakie 后续架构 v2：从"按需问答"到"两条回路、一个内核"

- Status: 架构方案，2026-11-09
- 事实来源：[现状基线](2026-11-09-00-as-is-baseline.md)（带 `文件:行` 证据）
- 外部评估：[agent-desktop 借用评估](2026-11-09-01-agent-desktop-reuse.md)
- 图：见 [`diagrams/`](diagrams/) 与 [图清单](2026-11-09-04-diagram-plan.md)
- 规范：`docs/specs/2026-10-22-layered-architecture.md`（分层与 crate 规则）
- 一句话：**ambient 不是"再加一个面板"，而是在同一个内核上补第二条回路；但在补第二条回路之前，必须先补上"手"——元素身份、语义动作通道、治理。这三样在今天一行都没有。**

---

## 0. 摘要

### 0.1 三个判断

| # | 判断 |
|---|---|
| **J1** | **现状是"一只眼睛、没有手、没有刹车"。** 观察与组装是真的（Recorder、Hunter、evidence cache、inference），行动是零（`engines`/`tweaker`/`guard` 合计 226 行 facade）。原 P0–P4 排期假设了执行面已存在，因此缺一个前置阶段 |
| **J2** | **最硬的缺口在 L1 的 driver，不在 L3 的 ambient。** 元素不可寻址（`UiNode` 无 id / 无可用动作 / 无窗口归属）+"动作只有坐标点击"（`perform` 在 Windows 是 `Unsupported`）——这两条不解决，ambient 的"通知 → 选项 → **行动**"第三个动词没有落点 |
| **J3** | **ambient 的 12 个 port 里，4 个今天有实装，另外 6 个有部分底座或可直接移植的原型，只有 2 个是空的。** 实装：`ScenePort←Recorder`、`ContextPort←Hunter`、`ModelPort←inference`、`ClockPort←common`；部分/可移植：`ArtifactPort`、`RulePort`、`MemoryPort`、`SurfacePort`、`TelemetryPort`、`ConversationPort`；空：`ActionPort`、`GuardPort`。所以"只读 + 通知 + 影子模式"可以**不等**行动面；只有带副作用的选项必须等 |

### 0.2 七条架构决策

| # | 决策 | 理由 | 影响 |
|---|---|---|---|
| **D1** | **元素身份下沉到 driver**：`UiNode` 加 `id`（会话内稳定）+ `native_id` + `actions` + 窗口归属；新增 `OsDriver::ui_resolve` / `ui_invoke` / `ui_set_value` | "能不能对一个元素做动作"是平台能力，不是领域判断 | 新增 `UiRef`、`UiAction`；`tweakie-driver` 与 Windows 实现扩展 |
| **D2** | **动作 = 档链，不是一次调用**：`SemanticAction { verb, placement, chain: Vec<Rung> }`；每档自带 `Placement` 与 `requires_headed` | 同一个 `click`，`Invoke` 档能后台、物理点击不能；粒度必须落到档 | 新增 `Placement`、`Interruption`、`Rung`；`ActMode` 保留为"用户意图" |
| **D3** | **交付事实五态**：`Delivery::{NotDelivered, SatisfiedNoDelivery, Verified, Unverified, Unobserved}`；`ActionOutcome::Done{ rung, verified: bool }` → `Done{ rung, delivery }`，并把 `Deferred` 加进 `ActionOutcome` | 二值装不下"改了但没证实"与"改了但不能读"；并错就会谎报或重复写入 | 改 `tweakie-contracts::action`（边界变更，同 PR 更新 spec） |
| **D4** | **ambient 是 L3 领域组件，只依赖 contracts + 自己的 ports**；执行一律经 `ActionPort`（只产出计划），**不直连 Tweaker** | 延续现有 ports 规则，保住"兄弟不互调"与"Guard 不可绕过" | 新 crate `tweakie-ambient`；端口 12 个 |
| **D5** | **新增三个 crate、扩四个**：`tweakie-artifacts`(L2，只读)、`tweakie-rules`(L2，纯函数)、`tweakie-ambient`(L3)；扩 `engines`/`tweaker`/`guard`/`store` | 读写分 crate；规则无 I/O；领域与能力分离 | 见 §3 |
| **D6** | **观察与行动共用同一套证据模型**：`Evidence` + `Tier` + `Trust` + `Provenance` + `handle`，ambient 不新造一套 | 已有 1,248 行 contracts 就位，重造会分裂 | ambient 的 `Signal.evidence` 指向 `EvidenceHandle` / `ArtifactAnchor` |
| **D7** | **不引入 agent-desktop 作为运行时依赖**；移植其元素身份与档位设计，FFI 仅作 P3+ 条件触发的"外部动作档"，且必须先写 ADR | 未发布到 crates.io；ABI 7 正在收窄；两套策略引擎会打架 | 见 [评估文档](2026-11-09-01-agent-desktop-reuse.md) §7 |

### 0.3 设计立场（本版不变）

> **不是把 Tweakie 变成监控器，而是把"一次问答"扩展成"一个知道你在做什么、但只在值得时说话的协作层"。**
>
> 四个"不等于"：**观察 ≠ 记忆，记忆 ≠ 判断，判断 ≠ 打扰，打扰 ≠ 行动。**
>
> 一句话记忆：**覆盖来自通用基座，精度来自少量适配器，安全来自 Guard 与验证，安静来自注意力预算。**

---

## 1. 依赖顺序（为什么不能从原 P0 开始）

按「场景 → 能力域 → 模块」推演，很容易把三个空 facade 当成实装，于是起点高估一个阶段。按**依赖**重排，得到一张有向图：

```text
                    ┌──────────────────────────────────────────┐
                    │  G4 ambient 领域                          │
                    │  episode / task / opportunity /           │
                    │  intervention / proposal / feedback       │
                    └───────────────┬──────────────────────────┘
                依赖 ┌───────────────┴───────────────┐ 依赖
        ┌────────────▼──────────┐      ┌─────────────▼────────────┐
        │ G3 治理                │      │ 只读能力                  │
        │ guard: grants/confirm/ │      │ artifacts(Word/DOM) +     │
        │ budget/audit/lease     │      │ rules + tools             │
        │ tweaker: placement/    │      └─────────────┬────────────┘
        │ verify/undo            │                    │
        └────────────┬───────────┘                    │
                     └────────────┬───────────────────┘
                     ┌────────────▼──────────────────────────────┐
                     │ G2 语义动作通道                            │
                     │ UIA pattern → MSAA 桥 → COM/DOM → 全局输入 │
                     └────────────┬──────────────────────────────┘
                     ┌────────────▼──────────────────────────────┐
                     │ G1 元素身份                                │
                     │ UiRef / native_id / actions / window 归属  │
                     └───────────────────────────────────────────┘
```

**关键结论：G1 + G2 在 L1（driver），不在 L2/L3。** 这是最容易漏的一点——直觉会把「执行」整体放在 Action Plane，但第一块砖在平台驱动里。

### 1.1 但 G4 不必等 G1–G3

只读那一路是**独立**的：

| ambient port | 今天的实现者 | 状态 |
|---|---|---|
| `ScenePort` | `tweakie-recorder` | ✅ 实装（双档帧 + 事件轨 + pause + deny list） |
| `ContextPort` | `tweakie-hunter::hunt` | ✅ 实装（Quick lane + budget + handle） |
| `ModelPort` | `tweakie-inference::infer::<T>` | ✅ 实装 |
| `ArtifactPort` | 新 `tweakie-artifacts` | 🟡 需新建，但 Word 读写已在 `ambient-annotator` 验证 |
| `RulePort` | 新 `tweakie-rules` | 🟡 需新建，纯函数，无 I/O |
| `MemoryPort` | `tweakie-store` | 🟡 history + evidence cache 有；episode/task/audit 无 |
| `SurfacePort` | `tweakie-app` | 🟡 有面板，无通知卡 |
| `ClockPort` | `tweakie-common` / driver | ✅ |
| `TelemetryPort` | `TraceEvent` + app 的“看到了什么” | 🟡 有类型，无 sink |
| **`ActionPort`** | `tweakie-tweaker` 的 planner | ❌ 空 |
| **`GuardPort`** | `tweakie-guard` | ❌ 空 |
| `ConversationPort` | `tweakie-agent-bridge` | 🟡 有会话，无对 ambient 的只读视图 |

**10 / 12 个 port 今天就有底座或可移植原型（4 实装 + 6 部分）。** 所以：

- **只读 + 通知 + 影子模式（P0/P1）可以不等行动面**——所有选项只允许"解释 / 忽略 / 给手动步骤"。`ActionPort` 返回 `Unsupported` 时，`ProposalBuilder` 把行动选项降级成"手动步骤卡片"。
- **任何带副作用的选项（P2 起）必须等 G3。**

---

## 2. 目标架构总览

![目标分层](diagrams/02-to-be-layers.png)

### 2.1 六层与两条回路

```text
┌ L5 边缘 Edge ──────────────────────────────────────────────────────────────────┐
│ 主动入口：热键提问 · 热键命令 · 划词 · 面板                                    │
│ 后台入口：托盘 · 可暂停的持续陪伴                                              │
│ 出口：通知卡（发现什么/为什么现在/证据/选项）· 回答 · 执行结果卡               │
│ 回看与设置 · 隐私中心 · 任务契约 · 外部宿主：MCP / JSON-RPC（受 Guard）        │
│                      ↓ commands        ↑ events                                │
├ L4 runtime ────────────────────────────────────────────────────────────────────┤
│ 编排内核：SessionRuntime · AmbientRuntime · Router · Scheduler ·               │
│          PolicyGate · CompositionRoot · TelemetrySink                          │
│ 五动词：感知 → 理解 → 决策 → 执行 → 检查（两条回路共用）                       │
│                      ↓ ports                                                   │
├ L3 组件 components ────────────────────────────────────────────────────────────┤
│ Hunter（只读猎取）  AgentBridge（会话/工具）  Tweaker（动作路由）              │
│ Ambient（episode/任务/机会/干预/提案）                    ← 新增               │
├ L2 能力 capabilities ──────────────────────────────────────────────────────────┤
│ Recorder   Artifacts*  Rules*   Tools    Inference   Engines                   │
│            (只读)      (纯函数)                                                │
├ L1 基础 foundation ────────────────────────────────────────────────────────────┤
│ OsDriver（sense + act 原语）  Guard（授权/确认/预算/审计/租约）  Store         │
├ L0 共享 shared ────────────────────────────────────────────────────────────────┤
│ contracts（边界值类型）  common（无领域工具）                                  │
└────────────────────────────────────────────────────────────────────────────────┘
     横切治理面（穿过每一层，作用于每次读写与动作）：
     Guard · Privacy/Consent · Audit · Budget · Telemetry
                                        * = 新 crate
```

### 2.2 两条回路的关系

![两条回路](diagrams/02b-two-loops.png)

```text
                 ┌──────────────────────────────┐
                 │         Event Router          │
                 └───────┬──────────────┬───────┘
                         │              │
          ┌──────────────▼───┐   ┌──────▼──────────────┐
          │ SessionRuntime   │   │ AmbientRuntime      │
          │ 反应式：用户发起  │   │ 主动式：系统发起     │
          │ 会话/turn/run     │   │ ambient run/调度     │
          └──────────┬───────┘   └──────┬──────────────┘
                     │                  │
                     └────────┬─────────┘
                              ▼
                  共享的 Ports / 能力层
        （同一套 ContextBundle、同一套 Guard、同一套 Engines）
```

**四条不变的关系**：

1. 两条回路**互不调用**。Ambient 想开面板 → 返回 `Proposal { surface: Panel }`，由 Router 交给 Edge。
2. 用户在通知卡里选"继续聊" → Edge 发 `OpenSession` 命令 → Runtime 起 `SessionRuntime`，把提案的证据作为 seed。
3. 用户选具体动作 → Edge 回 `ProposalChoice` → Runtime → `ActionPort.plan` → Guard → Tweaker。
4. 共享 `Budget`/`Guard`/`Memory`/`Model`，但各有独立 run id 与取消域。

---

## 3. 分层与 crate 规划

![crate 依赖](diagrams/03-crate-deps.png)

| 层 | crate | 动作 | 职责 | 迁移自 / 证据 |
|---|---|---|---|---|
| L0 | `tweakie-common` | — | `Cancel`、`rfc3339_utc` | 已建 |
| L0 | `tweakie-contracts` | **扩** | 边界值类型全集；新增 ambient/action 契约（§4） | `contracts/src/*` 只需加模块 |
| L1 | `tweakie-driver` | **扩** | `UiRef`/`UiAction`/`ui_resolve`/`ui_invoke`/`ui_set_value`；`UiNode` 加身份 | 现有 `ui_tree` 是底座 |
| L1 | `tweakie-driver-windows` | **扩** | UIA pattern 引擎 + MSAA 桥；`perform` 保持物理输入语义 | `ambient-annotator/src/com.rs` 的 STA 与回读模式 |
| L1 | `tweakie-driver-macos` | **占位（写阶段）** | P-1 只补 trait 新方法的 `Unsupported` 占位；AX action + AXUIElement 定向调用留到后续阶段（例外记录在 ADR-0012） | 按代码推断，需 Mac 实测 |
| L1 | `tweakie-guard` | **实装** | grants / budgets / confirm / audit / **lease**；`Subject` 扩为四类 | `guard/src/api.rs` 的 fail-closed 语义保留 |
| L1 | `tweakie-store` | **扩** | settings / episode / task / audit / retention；evidence cache 已有 | `store/src/{history,evidence_cache}.rs` |
| L2 | `tweakie-recorder` | — | 双档帧 + 事件轨 + pause + deny list + tails | 已实装，**不动** |
| L2 | `tweakie-inference` | — | `infer::<T>` 结构化一次性调用 | 已实装，**不动** |
| L2 | `tweakie-tools` | **扩** | 传感器与 UI 树证据；补 artifact 证据作为 tier | `tools/src/{sensors,ui_tree}.rs` |
| L2 | **`tweakie-artifacts`** | **新建** | 只读工件（A1–A4）：Word/UIA 文本、DOM、代码；`read`/`changes`/`anchor` | 移植 `ambient-annotator/src/{uia,paragraphs}.rs` |
| L2 | **`tweakie-rules`** | **新建** | 纯函数确定性检测器（算式、CJK-Latin、重复词、术语） | 移植 `ambient-annotator/src/rules.rs` |
| L2 | `tweakie-engines` | **实装** | `ActionEngine` 注册表：UIA / MSAA / COM / DOM / Input；**技能注册表** | 现在只有 trait + `NotDone` |
| L3 | `tweakie-hunter` | **扩** | 只读猎取；新增 artifact 证据源（不改只读性） | 已实装 Quick lane |
| L3 | `tweakie-agent-bridge` | **扩** | 工具暴露：`context.expand` / `context.hunt` / `act` | `tools` 现在为空 |
| L3 | `tweakie-tweaker` | **实装** | normalizer / router / **placement gate** / executor / verifier / undo | 现在只有 facade |
| L3 | **`tweakie-ambient`** | **新建** | episode / task / drift / opportunity / intervention / proposal / feedback | 新领域 |
| L4 | `tweakie-runtime` | **扩** | `AmbientRuntime`、Router、Scheduler、CompositionRoot 注入 12 个 ports | `session/hunt/tails/diff/lanes` 已有 |
| L5 | `tweakie-app` | **扩** | **命令栏**（CommandBar：命令输入/目标约束补全，不执行）、通知卡、回看、隐私中心、任务契约、执行结果卡 | 托盘/面板/Settings 已有 |
| L5 | `tweakie-probe` / `tweakie-usecase` | **扩** | 探针加动作面；用例加 ambient 场景 | 已实装 |
| L5 | **`tweakie-mcp-server`** | **新建（计划）** | 只读能力对外；行动过 Guard | spec 已列出，未创建 |

### 3.1 依赖方向（`make layers` 校验的权威表）

```text
L5  tweakie-app · tweakie-probe · tweakie-usecase · tweakie-mcp-server
L4  tweakie-runtime
L3  tweakie-hunter · tweakie-agent-bridge · tweakie-tweaker · tweakie-ambient
L2  tweakie-recorder · tweakie-tools · tweakie-artifacts · tweakie-rules ·
    tweakie-inference · tweakie-engines
L1  tweakie-driver · tweakie-driver-windows · tweakie-driver-macos ·
    tweakie-guard · tweakie-store
L0  tweakie-contracts · tweakie-common
```

新 crate 的允许/禁止依赖：

| crate | 层 | 允许依赖 | 禁止 |
|---|---|---|---|
| `tweakie-artifacts` | L2 | `contracts`, `common`, `driver` | `ambient`, `hunter`, `tweaker`, `engines`, `app` |
| `tweakie-rules` | L2 | `contracts`, `common` | **任何 I/O、平台、模型、crate** |
| `tweakie-ambient` | L3 | `contracts`, `common` | **任何具体 L2**、`hunter`、`tweaker`、`app` |

> 这三个新 crate 的依赖面刻意极窄。`tweakie-rules` 连 `driver` 都不许依赖——它是纯函数，这是它可被穷尽单测的前提。`tweakie-ambient` 不点名任何具体类型，12 个 port 全部由 runtime 注入。

---

## 4. 契约演进

### 4.1 新增类型（放 `tweakie-contracts`，均为 serde 值、不可变、版本化）

按域分组，共 7 组：

| 组 | 类型 | 关键字段 | 谁产 / 谁消 |
|---|---|---|---|
| **场景** | `SceneSnapshot` | `at, app: Option<AppRef>, window_title, url, display, idle, revision` | SceneTap → EpisodeTracker |
| | `AppRef` | `stable_id, label, pid?` | driver → 全层 |
| | `CaptureGrant` / `ObservationLevel` / `FrameLevel` | `app, observation: O0..O4, frames: F0..F3, expires_at` | PolicyGate → Recorder/Artifacts |
| **工件** | `ArtifactRef` | `kind, stable_id, title, app, revision` | artifacts → episode/task/context |
| | `ArtifactKind` | `Document, MailThread, CodeFile, WebPage, ChatThread, GameConfig` | — |
| | `ArtifactAnchor` | `quote, prefix, suffix, revision, range_hint` | artifacts reader → rules/writer |
| | `ArtifactChange` | `artifact, kind, anchor, before_hash, after_hash, at` | artifacts → episode/rules |
| **信号** | `Signal` | `id, kind, artifact?, anchor?, confidence, evidence: Vec<EvidenceRef>, observed_at` | rules/detectors → opportunity |
| | `SignalKind` | `WritingFinding, WritingStyle, EmailInsight, Drift, ResearchGap, PromptQuality, ContextSwitchStorm, Idle, CommandOpportunity` | — |
| | `EvidenceRef` | `Handle(EvidenceHandle) \| Anchor(ArtifactAnchor)` | 复用现有 handle |
| **活动/任务** | `Episode` | `id, app, artifact, start, end, dwell, switches, confidence` | EpisodeTracker |
| | `TaskContract` | `id, goal, constraints, acceptance, non_goals, decisions, source, confidence, created_at, updated_at` | TaskModel/用户 |
| | `TaskSource` / `Decision` | `Explicit \| Inferred \| Imported` | — |
| **机会/干预** | `Opportunity` | `id, signal, value, urgency, cost, expires_at` | OpportunityEngine |
| | `Intervention` | `id, mode, surface, title, body, options, provenance, why_now, expires_at` | InterventionPlanner |
| | `InterventionMode` / `Surface` | `Silent \| Notify \| Act`；`TrayIndicator \| NotificationCard \| Panel` | — |
| | `Proposal` / `ProposalOption` / `OptionKind` / `Risk` | `option.id/label/kind/action/risk/is_default` | ProposalBuilder → Edge |
| **动作** | `ActionPlan` | `id, steps, preconditions, verification, undo, risk, placement, interruption` | Tweaker planner |
| | `SemanticAction` | **`verb, placement, chain: Vec<Rung>`** | Tweaker |
| | `Rung` | `engine, placement, requires_headed` | engines |
| | `Placement` | `Background \| Visible \| Foreground \| RealInput` | 落 step/rung |
| | `Interruption` | `None \| Brief \| Focus \| Blocking` | 由 placement + 场景推导 |
| | `Verification` / `UndoPlan` / `Precondition` | `verification` 声明回读通道；`undo` 记录逆操作 | Verifier / UndoLog |
| | `Lease` | `app, artifact?, max_placement, no_real_input, yield_on_local_input, expires_at` | PlacementGate |
| **交付** | `Delivery` | `NotDelivered \| SatisfiedNoDelivery \| Verified \| Unverified \| Unobserved` | Executor → 上层 |
| | `DeferReason` | `UserBusy \| TargetGone \| NeedsForeground \| Cancelled` | PlacementGate |

### 4.2 三个现有契约的迁移（都是边界变更，同 PR 更新 spec）

#### (a) `ActionOutcome`：二值 `verified` → 五态 `delivery`

```rust
// 现在（contracts/src/action.rs:36-47）
pub enum ActionOutcome {
    Done { rung: String, verified: bool },
    NeedsConfirmation(ConfirmTicket),
    NotDone(Issue),
}

// 目标
pub enum ActionOutcome {
    /// 执行了；`delivery` 说清楚"证实到什么程度"。
    Done { rung: String, delivery: Delivery },
    /// 不可逆或超出授权：需要用户先确认。
    NeedsConfirmation(ConfirmTicket),
    /// 用户忙 / 目标切走：延后，带过期时间；执行前必须重新校验目标。
    Deferred { reason: DeferReason, retry_after: Option<Duration> },
    /// 什么都没改，附原因。
    NotDone(Issue),
}
```

迁移表：

| 旧 | 新 | 语义 |
|---|---|---|
| `Done { verified: true }` | `Done { delivery: Verified }` | 回读一致 |
| `Done { verified: false }` | `Done { delivery: Unverified }` | 送达但没证实 |
| — | `Done { delivery: NotDelivered }` | 没送达，**可以安全降级或重试** |
| — | `Done { delivery: SatisfiedNoDelivery }` | 本来就在目标状态，无需动作 |
| — | `Done { delivery: Unobserved }` | 送达但不可回读（密码框等），**不得自动重试** |
| — | `Deferred { reason, retry_after }` | 新的第四态 |

> **硬规则：`Unverified` / `Unobserved` 一律不得自动重试。** 只能回读，或交给用户确认。这是"已送达的动作绝不能自动重试"的契约化，见 [ADR-0013](../../adr/0013-delivery-outcomes-and-no-retry-once-delivered.md)。

现有两个 facade 的测试（`engines/src/api.rs`、`tweaker/src/api.rs`）各有一处断言 `NotDone(Unsupported)`，不受影响；`Done` 的构造点目前为零（因为没人真正执行），所以这刀切下去**没有存量迁移成本**——这是"行动面为空"带来的唯一好处。

#### (b) `ActMode` 与 `Placement` 是两个轴，不是替换

```rust
pub enum ActMode { Inline, Background }        // 用户的意图：用我自己的窗口，还是后台
pub enum Placement {                            // 执行时的实际位置需求
    Background, Visible, Foreground, RealInput,
}
```

`ActMode::Inline` 的计划，其中某一步仍可能是 `Placement::Background`（例如在用户前台文档里用 COM 写批注）。**`ActMode` 不改，`Placement` 新增。**

#### (c) `Guard::check` 的 subject 从 2 类扩到 4 类

```rust
// 现在（guard/src/api.rs:6-9）
pub enum Subject<'a> { Tool(&'a ToolManifest), Action(&'a ActionRequest) }

// 目标
pub enum Subject<'a> {
    Tool(&'a ToolManifest),      // 只读工具：按 side_effect + tier 放行
    Read(&'a ReadScope),         // 观察授权：O 级别 + 应用 allowlist   ← 新增
    Plan(&'a ActionPlan),        // 计划级：整体风险与可逆性             ← 新增
    Action(&'a ActionRequest),   // 单次动作：租约 + placement + 确认
}
```

`Guard::check` 仍**缺省拒绝**。这一点不要动——它是 ADR-0004 的锚。

#### (d) `IssueKind` 增 3 个（只增不改）

```rust
pub enum IssueKind {
    // … 现有 7 个：Unsupported, PermissionDenied, Failed, OverBudget,
    //              Cancelled, Downgraded, Expired
    StaleRef,          // 元素引用过期（snapshot 换了）        ← 来自 agent-desktop 的 STALE_REF
    AmbiguousTarget,   // 定位到多个候选，不猜               ← AMBIGUOUS_TARGET
    WindowNotFound,    // 目标窗口没了                      ← WINDOW_NOT_FOUND
}
```

### 4.3 一条新的契约纪律

**任何进入 `contracts` 的动作类类型，必须能回答三个问题，答不出就不许进：**

1. 它的 **placement** 是什么（至少声明期望值，未知取最坏 `Foreground`）？
2. 它的 **verification** 是什么（回读通道 + 判定为 `Inconclusive` 的条件）？
3. 它的 **undo** 是什么（逆操作，或明示"不可逆"）？

这条纪律把「执行必须可验证、可撤销」从流程约定变成类型约束。没有它，`ActionRequest` 那种 `{verb: String, target, args: Value}` 的自由形状会不断繁殖。

---

## 5. 动作面（Action Plane）

![动作面](diagrams/04-action-plane.png)

### 5.1 三层执行体系

| 层 | 是什么 | 负责 | 现状 |
|---|---|---|---|
| **通用基座** | 截图、UIA 树、键鼠、剪贴板、窗口、Shell、浏览器 | **覆盖率** | 只读有；动作零 |
| **高价值适配器** | 只做基座做不好的高精度后台操作（Word COM、Excel COM、CDP） | **精度** | 零（`ambient-annotator` 有 Word 原型） |
| **技能 / 宏** | 由基座与适配器组合出的任务 | **复用、可验证** | 零（无注册表） |

### 5.2 阶梯与档位

```text
语义动作（annotate_quote / invoke_element / set_keybinding / draft_reply / …）
   │  Adapter 决定机制，ambient / agent 不能选
   ▼
┌─ 档链 ChainRung ──────────────────────────────────────────────┐
│ ① 进程内 API      COM · AppleScript · DOM/CDP · 配置文件        │  Placement::Background
│ ② 定向可访问性    UIA Invoke / SetValue / Select / Toggle /     │  Background（多数）
│                   ExpandCollapse / Scroll · AX AXPress          │
│ ③ 旧式 MSAA 桥    LegacyIAccessible.DoDefaultAction             │  Background（通常）
│ ④ 可见性          restore（不是 focus-window）                  │  Placement::Visible
│ ⑤ 前台             SetFocus · 需要激活的 provider · 菜单/对话框 │  Placement::Foreground
│ ⑥ 全局输入         SendInput / CGEvent · type · 物理点击/拖拽    │  Placement::RealInput
└───────────────────────────────────────────────────────────────┘
```

**三个不变量：**

1. **能不能后台是档级属性**，不是动作级、也不是 API 家族级。
2. **未知一律按最坏处理**（`Foreground`）；实测成功 N 次才降级；应用版本变化后能力表失效重测。
3. **`set-value` 写文本，不用 `type`；`restore` 恢复窗口，不用 `focus-window`；`SetFocus` 永远是 `Foreground`。**

> 前两条与 agent-desktop 的实现完全一致（它用 `ChainRung{requires_headed}` 表达同一件事，闸门只有一句 `rung_allowed = !requires_headed || is_headed`）。第三条在它的 Windows 文档里也被独立确认：`type` 需 `--headed`、headless 写文本必须用 `set-value`、最小化窗口要 `restore` 而非 `focus-window`。**两套独立实现收敛到同一组结论，这组结论可以当事实用。**

### 5.3 执行流程（含新的两个闸门）

```text
Proposal(动作选项)
   │
   ▼
ActionPlan：语义动作 + 锚点 + 前置条件 + verification + undo + placement + interruption
   │
   ▼  Guard.check(Subject::Plan)
   ├─ 拒绝 → Denied（给出原因，选项卡片显示"为什么不能做"）
   ▼
PlacementGate：逐 step 判 Background / Visible / Foreground / RealInput
   ├─ 需要 RealInput 且用户正在输入 → Deferred { UserBusy, retry_after }
   ├─ 目标不在前台/窗口切走        → Deferred { TargetGone } → 过期丢弃
   └─ 需要租约                     → 申请 Lease（单飞、让路、到期释放）
   ▼
Preflight：目标身份 / 用户未输入 / 热键冲突 / 反作弊 / UIPI 完整性级别
   ▼
EngineRouter：① 进程内 → ② UIA 定向 → ③ MSAA 桥 → ④ 可见 → ⑤ 前台 → ⑥ 全局输入
   ▼
Execute（inline / background）
   ▼
Verify：用**不打断的通道**回读（COM/DOM 回读、UIA 只读、截图 diff）
   ▼
UndoLog + Audit + 结果卡（改了什么 / 验证到什么程度 / 能否撤销）
```

### 5.4 后台租约（不动原则，只补实现点）

`Lease` 的八条规则：单飞 / 不抢 / 让路 / 不还原 / 可见 / 有预算 / 排他 / 升级要问。

实现落点：**租约由 `PlacementGate` 持有，但 `Lease` 类型进 `contracts`**，因为 `Guard` 与 `Engines` 都要看它。若把租约完全封在 gate 内部，Guard 就无法在「同一工件已有租约」时拒绝第二次请求。

### 5.5 Guard 的最小可用语义

Guard 实装的第一版不需要复杂策略，只要把**四道闸**做成结构性的：

| 闸 | 输入 | 拒绝条件 |
|---|---|---|
| 授权闸 | `app stable_id` + 动作类别 + O/F 级别 | 未授权应用 / 未授权动作类别 / 观察级别不足 |
| 确认闸 | `Risk` + `Verification` 强度 | `High` 风险且无 `ConfirmTicket`；`weak` 验证且无确认 |
| 预算闸 | `Budget.actions` + 每小时上限 + 单飞 | 超预算 / 并发冲突 / 同工件已有租约 |
| 输入闸 | `Placement::RealInput` | 目标不在前台 / 用户正在输入 / Secure Input / 反作弊进程 |

**每一次 `Engines::invoke` 内部必须调 Guard**，而不是靠调用方自觉。这是 spec §3 L1 的原话（"The L2 registries call it on every invoke, so no caller can skip it"），现在只是把它实装。

### 5.6 目标解析三级（能结构不语义，能语义不视觉）

动作的目标不是坐标，是一个可重解析的身份。解析按三级降级：

| 级 | 身份来源 | 稳定性 | 何时失效 |
|---|---|---|---|
| **L1 结构** | UIA `RuntimeId` / `AutomationId` + 角色 + 祖先路径；AX `AXIdentifier` + role；DOM selector；COM Range / 段落号 | 高 | 重渲染、文档重开、页面跳转 |
| **L2 语义** | quote + prefix/suffix；元素 `Name` / `title`；表格行列标题 | 中 | 文本被改、内容重复 |
| **L3 视觉** | 归一化 bbox + 帧指纹（frame hash + scale + 窗口 rect + revision） | 低 | 滚动、缩放、主题、动画、多屏 |

规则：

1. **能 L1 就不 L2，能 L2 就不 L3。** 多数"视觉不准"其实是没先读树。
2. **模型只做候选（recall），结构与 OCR 做判别（precision）**：模型给的框要 snap 到最近的元素或 OCR 框，坐标取元素 rect。
3. **闭环验证**：动作后回读焦点、选区、URL、文本、元素存在性、截图 diff；不过就停，绝不连点。
4. **按应用 + 按 DPI 校准**：分桶统计 top-1 命中率；低于阈值就关掉该应用的视觉动作，改成"让用户指一下"（高亮候选 + 确认）。

设计目标：结构定位 top-1 > 99%，语义锚点唯一率 > 98%，视觉降级率 < 5%，**误点率 0（硬指标）**。

## 6. 阶段计划

原 P0–P4 保留语义，插入 **P-1**，并把 P0 的"通知卡"与"行动"解耦。

![路线图](diagrams/05-roadmap.png)

### P-1 地基：让"手"存在（1–2 周）

> 前置：无。**这是唯一可以挡住其他所有阶段的阶段。**

| 交付 | crate | 出口条件（可运行、可验证） |
|---|---|---|
| `UiNode` 加身份：`id`、`native_id`、`actions`、`window` | `tweakie-driver` + windows | `tweakie-probe` 能打印出每个元素的稳定 id 与可用动作 |
| `OsDriver::{ui_resolve, ui_invoke, ui_set_value}` | 同上 | 记事本/计算器上 headless `Invoke` 一个按钮 |
| UIA engine（Invoke → MSAA 回退）+ 回读验证 | `tweakie-engines` | `Delivery::Verified`，**0 次前台切换、0 次指针移动** |
| Guard 四闸最小版 + 审计 | `tweakie-guard` | 未授权应用一律 `PermissionDenied`；审计有记录 |
| Placement 探测工具 | `tweakie-probe` | 产出 `(app, action, placement)` 基线表 |

**用例**：`action/headless-invoke` —— 在记事本里对一个菜单项 headless invoke，回读验证，全程零前台切换、零指针移动。

**为什么它是 P-1 而不是 P2**：原 P2 是"执行骨架"，但它假设引擎已存在。骨架可以搭在空气上，引擎不能；而引擎的前置是元素身份。把这两步合成 P-1，是为了让"第一个 headless 动作"尽早成为可验证的事实。

### P0 只读观察 + 通知 + 影子模式（2 周，可与 P-1 并行）

| 交付 | crate | 出口条件 |
|---|---|---|
| `tweakie-artifacts`：Word 读（UIA 正文、段落、选区）+ `anchor` | 新 L2 | 能读当前段、算段落 hash、产出唯一 quote |
| `tweakie-rules`：算式 / CJK-Latin / 重复词 / 术语 | 新 L2 | 纯函数，穷尽单测 |
| `tweakie-ambient`：EpisodeTracker + OpportunityEngine + InterventionPlanner + ProposalBuilder | 新 L3 | 能产出 `Intervention`，**不展示** |
| 通知卡（非模态、不抢焦点、可 Esc、可 snooze、2–4 个具体选项） | `tweakie-app` | 不移动光标、不抢键盘焦点 |
| 影子模式：只记录"如果是我会提什么" | ambient + store | 与用户事后标注对比，可统计 |
| `CaptureGrant` / 观察分级 O0–O4 / 帧分级 F0–F3 | contracts + guard | 未授权应用零泄漏 |

**用例**：`ambient/observe-timeline`、`writing/suggest-readonly`。

**注意**：P0 的所有选项只允许 **[查看详情] [忽略] [snooze] [给我手动步骤]**。`ActionPort` 返回 `Unsupported` 时，`ProposalBuilder` 把行动选项自动降级成"手动步骤卡片"——**这条降级路径必须实现，否则 P0 会被 P-1 阻塞。**

### P1 建议质量（2–3 周，仍然只读）

- Word / 邮件 / 浏览器的只读判断；artifact 证据进 Hunter 的 tier 阶梯
- 每个建议必须带：证据（`EvidenceRef`）、锚点（`ArtifactAnchor`）、"为什么现在"（`why_now`）
- 注意力预算算法（`admit()`）与反馈学习（阈值只影响排序，不改权限）
- **用例**：`writing/finding-quality`（黄金集 precision/recall）

### P2 执行骨架（2–3 周，终于有副作用）

- `tweakie-tweaker` 实装：normalizer / router / PlacementGate / Executor / Verifier / UndoLog
- `Lease` 租约 + `Deferred` 延后队列（最多 8 条，按 `retry_after` 排序，执行前重校验目标）
- 结果卡：改了什么 / 验证到什么程度 / 能否撤销
- **用例**：`action/guard-defer` —— 用户输入中动作被 `Deferred`，空闲后重校验目标再执行；撤销可用。

### P3 首批适配器 + 技能（2–3 周）

- **Word `annotate_quote`**：移植 `ambient-annotator` 的 `com.rs`（STA worker + `Find` 定位 + `Comments.Add` + 六项回读）。这是**风险最低、验证最充分**的首个副作用
- 技能注册表：技能声明所需能力、风险、**placement 上限**、验证方式，只编排不新增底层能力
- 第二个适配器按价值选：游戏配置（文件 + 备份，零打断）或 Outlook 草稿（COM，不发信）
- **用例**：`writing/word-comment`（0 光标移动、0 重复批注、锚点歧义丢弃）、`command/game-binding`

![Word 写批注端到端](diagrams/06-sequence-word-comment.png)

### P4 编码教练（3–4 周）

- `TaskContract` + `DriftDetector`（目标漂移、约束违背、决策反复、验收缺失、范围膨胀）
- `PromptRecipe`（目标/工件/复现/证据/约束/已尝试/验收/输出格式）
- ChatArtifact：Tweakie 自己的会话走 `ConversationPort`；外部 AI 聊天走 DOM/UIA（`Untrusted`）
- **用例**：`coding/drift`、`coding/research-prompt`

### 后续：生态（持续）

- `tweakie-mcp-server`：只读能力对外；行动过 Guard。**设计时直接引用 agent-desktop MCP 文档的自我警告——"把服务当作用户的 shell"**
- 跨平台：macOS AX 动作面；Linux 若要做，优先评估 AT-SPI
- 评测集：回放 clip + 黄金集 + 消融

### 6.1 阶段依赖图

```text
P-1 地基 ──────────────────────────┐
  (UI 身份/动作/Guard/审计)         │
                                   ├──▶ P2 执行骨架 ──▶ P3 适配器+技能 ──▶ P4 编码教练
P0 只读+通知+影子 ──▶ P1 建议质量 ──┘
  (可与 P-1 并行)
```

**关键路径是 P-1 → P2 → P3。** P0/P1 是另一条独立支线，可以在 P-1 进行时并行推进。

---

## 7. 边界法则

### 7.1 七条共性法则（任何 box 都要守）

| # | 法则 | 一句话 | 具体禁止 |
|---|---|---|---|
| 1 | **包含法则** | 父 box 可以调子 box 的 facade；子 box 不能反向调用父 box | 兄弟直调；子持有父引用（如 `AppHandle`）；一个 box 多个 facade |
| 2 | **方向法则** | 依赖只向下；控制向下（command），数据向上（value / event） | 向上返回可变引用；父把自己的闭包塞进子的长期状态（回调地狱） |
| 3 | **状态法则** | 每份状态只有一个所有者；跨边界只传快照或事件 | 共享可变状态（两个 box 同时写）；变更不带 revision，过期结果无法丢弃 |
| 4 | **效果法则** | 读与写是两种能力、两个 manifest、两条代码路径；所有副作用经 Guard | 读适配器持有写句柄；在输入引擎里判断"该不该提醒" |
| 5 | **预算法则** | 每次跨 box 调用带 `Budget` + `Cancel`；被调用方不得超支 | 无预算的模型调用；取消后仍产生 UI 或副作用 |
| 6 | **隐私法则** | 观察分级 O0–O4 / 帧分级 F0–F3，默认 O1+F1，未识别一律 fail closed | 原始像素或正文进日志/历史/DB；被排除应用出现名称 |
| 7 | **提案法则** | ambient 的主动输出永远是 `Proposal`，不是 `Action`；执行需用户选择或预授权 | 通知卡默认选中危险项；把"忽略"做成会改文档的按钮 |

### 7.2 新增三条（由本次基线核对逼出来的）

| # | 法则 | 为什么需要 | 违反的例子 |
|---|---|---|---|
| **法则 8** | **可寻址法则**：任何对元素的动作，必须引用一个带 generation 的 `UiRef`；坐标不是身份，只是一次定位的结果 | `UiNode` 无 id 导致"点这个"无法表达；坐标 TTL 只有一帧 | `ActionRequest { verb: "click", target: Point{x,y} }` 当成常规路径 |
| **法则 9** | **档位法则**：`placement` 标在 **step/rung** 上，不标在计划或动作上；未知取最坏 | 同一个 `click` 两档都能后台，同一个"写文字"两档一个后台一个抢前台 | `ActMode::Background` 被当成"一定能后台" |
| **法则 10** | **送达即不可重试法则**：`Delivery::Unverified` / `Unobserved` 不得自动重试，只能回读或交用户确认 | 重复写入是比失败更坏的错误 | 验证失败 → 重试三次 |

### 7.3 一条实现纪律（不是法则，是工程约束）

**新 crate 的 `ports` 必须能在没有真实依赖的情况下用 fake 跑通完整单测。** 这是 `AGENTS.md` §6.2 "an L3 component is tested through fake ports" 的延伸；`tweakie-ambient` 若做不到，说明它的端口切得不对。

---

## 8. 与 agent-desktop 的关系（摘要，详见评估文档）

| 问题 | 结论 |
|---|---|
| 能当 Rust 库依赖吗 | **不能**。`agent-desktop-core` / `-ffi` 未发布到 crates.io（均 404），只能 git 依赖或 vendoring |
| 能直接调用吗 | **能，三种形态**：C FFI（`agent_desktop_ffi.dll`，ABI 7，同进程）／MCP stdio（`desktop_*` 工具）／CLI JSON。但都有状态根冲突与成本 |
| 现在该接吗 | **不该**。它的 ABI 正在收窄，两套策略引擎会打架，而 Tweakie 已有可用的 UIA 树读取（`ui_tree`，`uia.rs` 631 行），缺的是"加身份 + 调 pattern" |
| 该借什么 | ① 元素身份模型（ref + native_id + available_actions + 窗口归属）→ 法则 8；② 档位模型（`ChainRung{requires_headed}`）→ 法则 9；③ 交付事实五态 + 失效原因 → 法则 10 |
| 什么时候重新评估 | ① 自研 UIA 在 ≥3 个 app 上实测覆盖不足；② 它发布到 crates.io 并给 semver 承诺；③ 需要 Linux AT-SPI；④ 需要 shell surfaces（开始菜单/任务栏/通知中心） |

---

## 9. 风险与开放问题

### 9.1 风险

| 风险 | 说明 | 缓解 |
|---|---|---|
| **P-1 被低估** | 元素身份 + UIA pattern + Guard 的最小闭环，容易在实现中发现"还要再加一层" | 出口条件钉死在"一个 headless invoke + 回读 + 审计"，不达标不进 P2 |
| **Word 适配器把平台绑死** | `ambient-annotator` 是 Windows-only + COM | `tweakie-artifacts` 的 trait 先立（平台无关），Word 只是首个实现；macOS 用 AppleScript/AX 另写，不改 trait |
| **通知卡扰民** | ambient 最大的产品风险 | P0 强制影子模式 2 周 + 按应用达标才开；默认阈值保守（3 张/小时、每 episode 1 张） |
| **两套输入观察打架** | Recorder 有 `watch_input`；若再引入外部输入锁会冲突 | 不引入外部动作运行时（D7）；自有 engine 共享同一个 `watch_input` |
| **COM 会挂** | Word 弹模态框会阻塞所有 COM 调用 | 专用 STA worker + 每次超时 + 失败标记 unhealthy 并退避；`catch_unwind` 隔离 |
| **macOS 无法验证** | 本机只有 Windows | 所有 macOS 动作面结论标注"按代码推断"；里程碑按 `docs/plans` 的平台注记处理 |
| **契约变更成本** | `ActionOutcome` / `Guard::Subject` 都是边界 | 现有构造点极少（行动面为空），迁移成本近乎零；趁现在改 |

### 9.2 需要拍板

| # | 问题 | 建议 |
|---|---|---|
| Q1 | P-1 与 P0 是否并行？ | **并行**。两条支线只通过 contracts 耦合，可以在 P2 汇合 |
| Q2 | `tweakie-ambient` 是否独立进程？ | 先逻辑独立；P3 后再评估。逻辑边界先立住 |
| Q3 | Word 适配器放 P3 还是提前到 P0？ | **读放 P0，写放 P3**。读是只读，风险低；写要有 Guard |
| Q4 | `UiRef` 用字符串还是结构体？ | **结构体** `{window, native_id, generation}`。字符串 ref 是 agent-desktop 为 CLI 传参设计的，Tweakie 在进程内不需要 |
| Q5 | 观察分级默认值 | O1 + F1，未识别应用 fail closed。沿用 |
| Q6 | 是否做 shell surfaces（开始菜单/任务栏/通知中心） | 暂不做；P4 后再看是否有场景需要 |
| Q7 | `tweakie-mcp-server` 的暴露面 | 只读优先；行动必须过 Guard 且每次确认 |

---

## 10. 建议的 ADR

| ADR | 标题 | 文件 |
|---|---|---|
| ADR-0007 | Ambient 是提案优先，不自主行动 | [`adr/0007-proposals-not-actions.md`](../../adr/0007-proposals-not-actions.md) |
| ADR-0008 | 观察分级与默认拒绝 | [`adr/0008-observation-levels-and-default-deny.md`](../../adr/0008-observation-levels-and-default-deny.md) |
| ADR-0009 | 工件抽象与语义动作；输入注入最后 | [`adr/0009-artifacts-semantic-actions-injection-last.md`](../../adr/0009-artifacts-semantic-actions-injection-last.md) |
| ADR-0010 | Ambient 作为 L3 组件，通过 ports 编排 | [`adr/0010-ambient-as-l3-component-over-ports.md`](../../adr/0010-ambient-as-l3-component-over-ports.md) |
| ADR-0011 | 执行不打断优先 | [`adr/0011-non-interrupting-execution.md`](../../adr/0011-non-interrupting-execution.md) |
| ADR-0012 | 元素身份下沉到 driver（可寻址法则） | [`adr/0012-element-identity-in-the-driver.md`](../../adr/0012-element-identity-in-the-driver.md) |
| ADR-0013 | 交付事实五态与「送达即不可重试」 | [`adr/0013-delivery-outcomes-and-no-retry-once-delivered.md`](../../adr/0013-delivery-outcomes-and-no-retry-once-delivered.md) |
| ADR-0014 | 不引入外部 computer-use 运行时作为依赖 | [`adr/0014-no-external-computer-use-runtime.md`](../../adr/0014-no-external-computer-use-runtime.md) |
| ADR-0015 | 命令是第三类行动来源 | [`adr/0015-commands-as-a-third-action-origin.md`](../../adr/0015-commands-as-a-third-action-origin.md) |

> ADR-0004（agents act only through `act`）仍是行动面的基础。**P-1 的第一件事应当是把它从 Proposed 转成 Accepted**——它现在还是 Proposed，而它约束的代码即将开始写。
