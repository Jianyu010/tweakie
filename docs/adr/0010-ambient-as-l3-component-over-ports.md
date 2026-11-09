# ADR-0010: Ambient 作为 L3 组件，通过 ports 编排

- Status: Proposed
- Date: 2026-11-09
- 沿用：`docs/specs/2026-10-22-layered-architecture.md` §6 rule 3 / rule 11（ports，不点名兄弟）
- 关联：ADR-0007（提案）、ADR-0011（不打断）、ADR-0008（观察分级）

## Context

ambient 需要同时碰到：场景观察、工件读取、上下文编译、模型推理、规则检测、通知呈现、动作规划、记忆、治理、时钟、遥测、对话回合。直觉做法是让它直接依赖那些 crate——`tweakie-recorder`、`tweakie-artifacts`、`tweakie-hunter`、`tweakie-inference`、`tweakie-tweaker`、`tweakie-store`。

这会在两个地方立刻出问题：

1. **兄弟互调**。现有规则禁止同层互调（`hunter` 不能调 `engines`，`ambient` 不能调 `tweaker`），因为绕过 Runtime 就等于绕过预算、取消与路由。
2. **测试不可行**。ambient 的核心价值是"判断该不该说"，它的行为必须能在没有真实屏幕、真实模型、真实 COM 的情况下被穷尽测试。

备选方案：

- **ambient 直接依赖具体 crate**。写得快，但 `make layers` 会失败，且核心逻辑无法单测。
- **ambient 放进 runtime**。省一个 crate，但 runtime 会变成领域逻辑的家，违反"runtime 只编排"。
- **L3 组件 + ports**（本文）。多写 12 个 trait，换来可测试性与边界。

## Decision

- `tweakie-ambient` 是 **L3 组件**，依赖白名单只有 `tweakie-contracts` 与 `tweakie-common`。它**不点名任何具体 L2 类型**。
- 它通过 12 个 port 工作，全部由 `tweakie-runtime` 的组合根注入：

| port | 职责 | 今天的实现者 |
|---|---|---|
| `ScenePort` | 前台应用/窗口/URL/display/idle + 事件订阅 | `tweakie-recorder`（实装） |
| `ArtifactPort` | 当前工件、读取、变更流、锚点 | `tweakie-artifacts`（新） |
| `ConversationPort` | 对话回合（只读） | `tweakie-agent-bridge`（部分） |
| `ContextPort` | 按需编译有预算的上下文包 | `tweakie-hunter::hunt`（实装） |
| `ModelPort` | 结构化一次性推理 | `tweakie-inference`（实装） |
| `RulePort` | 确定性检测 | `tweakie-rules`（新） |
| `SurfacePort` | 呈现/撤回干预 | `tweakie-app`（部分：有面板，无通知卡） |
| `ActionPort` | **只产出 `ActionPlan`，不执行** | `tweakie-tweaker` 的 planner（空） |
| `MemoryPort` | episode/task/audit/偏好 | `tweakie-store`（部分） |
| `GuardPort` | 读授权预筛、动作可行性预筛 | `tweakie-guard`（空） |
| `ClockPort` | 时钟与定时 | `tweakie-common`（实装） |
| `TelemetryPort` | 单向 trace | `TraceEvent` + app（部分） |

- **`ActionPort` 只出计划**。执行由 Runtime 调 `Tweaker::act`，Guard 前置。ambient 不直接调用 Tweaker。
- **`GuardPort` 只做预筛**（"这个选项是否可能被允许"），真正的授权在执行时由 Guard 做。预筛失败就不展示该选项，而不是展示后拒绝。
- **`AmbientRuntime` 与 `SessionRuntime` 互不调用**，由 `Router` 路由；ambient 想开面板只返回 `Proposal { surface: Panel }`。
- ambient 的内部组件（`EpisodeTracker`、`TaskModel`、`DriftDetector`、`OpportunityEngine`、`InterventionPlanner`、`ProposalBuilder`、`FeedbackLearner`）之间可以互相调用，但对外只有一个 `api` facade。

## Consequences

- ambient 的全部单测用 fake ports 完成，不需要屏幕、模型或 COM。这是 `AGENTS.md` §6.2 对 L3 组件的既有要求。
- `make layers` 会自动挡住"ambient 依赖了具体 crate"这类错误，不需要 review 时靠人记。
- **一个正面的副作用**：12 个 port 里 10 个今天就有底座或可移植原型（4 实装 + 6 部分，见上表），所以只读 + 通知那一段可以不等行动面；真正空的只有 `ActionPort` 与 `GuardPort`。
- 代价：12 个 trait 的样板代码，以及每个 port 一个适配器实现（适配器在 runtime，很薄）。
- 代价：ambient 不能在需要时"顺手"读一下别的组件——它必须从端口拿，或者由 runtime 在构造时给它。
- 边界细节：port 的 trait 定义在 `tweakie-ambient::ports`，其值类型放 `tweakie-contracts`，这样 Edge / Artifacts / Engines 可以实现或消费这些 port 而不依赖 ambient 的内部类型。
