# ADR-0013: 交付事实五态与"送达即不可重试"

- Status: Proposed
- Date: 2026-11-09
- 修订：`tweakie-contracts::ActionOutcome`（`Done { verified: bool }` → `Done { delivery: Delivery }`）
- 关联：ADR-0011（placement / `Deferred`）、ADR-0012（元素身份）
- 原型证据：`ambient-annotator` 的 `ApplyResult`（Confirmed / Inconclusive / Failed / Denied / Unsupported）

## Context

现有契约把"执行结果"压成一个二值：

```rust
pub enum ActionOutcome {                       // crates/tweakie-contracts/src/action.rs:36
    Done { rung: String, verified: bool },
    NeedsConfirmation(ConfirmTicket),
    NotDone(Issue),
}
```

`verified: bool` 装不下真实世界的四种"结束了但不一样"：

1. 没送达（可以安全降级或重试）
2. 本来就已是目标状态（无需动作）
3. 送达且回读一致（真的成了）
4. **送达但回读不一致**（可能改了，但没证实）
5. **送达但不能回读**（密码框、canvas、受保护控件）

第 4、5 种并进 `true` 就是**谎报**；并进 `false` 就会**重复写入**。后者比失败更坏：用户看到"失败"，再点一次，文档里就有两条批注。

这不只是理论。`ambient-annotator` 在 Word 上实测出必须分档：`Confirmed / Inconclusive / Failed / Denied / Unsupported`，其中 `Inconclusive` 的处置是"停，不重试"，而不是"再试一次让它看起来成功"。

另一个缺口是"没做"。今天 `NeedsConfirmation` 之后的路径是"用户确认 → 执行"，但用户正在打字、目标窗口被切走这些情况下，正确行为是**延后并过期**，而不是立刻执行或直接失败。

## Decision

**1. `Delivery` 五态（进 `tweakie-contracts`）**

```rust
pub enum Delivery {
    NotDelivered,        // 没送达：可以安全降级或重试
    SatisfiedNoDelivery, // 本来就在目标状态：无需动作
    Verified,            // 送达且回读一致
    Unverified,          // 送达但回读不一致 / 没回读成功
    Unobserved,          // 送达但不可回读（密码字段等）
}
```

**2. `ActionOutcome` 改为四态**

```rust
pub enum ActionOutcome {
    Done { rung: String, delivery: Delivery },
    NeedsConfirmation(ConfirmTicket),
    Deferred { reason: DeferReason, retry_after: Option<Duration> },
    NotDone(Issue),
}
```

**3. 迁移表（一次性、无存量成本）**

| 旧 | 新 |
|---|---|
| `Done { verified: true }` | `Done { delivery: Delivery::Verified }` |
| `Done { verified: false }` | `Done { delivery: Delivery::Unverified }` |
| `NeedsConfirmation(t)` | 不变 |
| `NotDone(issue)` | 不变 |
| —（新增） | `Done { delivery: NotDelivered / SatisfiedNoDelivery / Unobserved }` |
| —（新增） | `Deferred { reason, retry_after }` |

> 现状：`Done` 的构造点为零（`engines` 与 `tweaker` 都只返回 `NotDone(Unsupported)`），所以这次改契约**没有存量迁移成本**。这是"行动面为空"带来的唯一好处，应当现在用掉。

**4. 硬规则：已送达不得自动重试**

`Unverified` 与 `Unobserved` 一律不得自动重试。只能：

- 用不打断的通道再回读一次（COM/DOM 回读、UIA 只读、截图 diff），或
- 交给用户确认（"我改了，但没法确认改对没有——要再试一次吗？"）。

**5. 验证必须用不打断的通道**

`Verification` 声明回读方式；回读通道的 `Placement` 不得高于执行本身的 `Placement`。不允许"为了验证而抢一次前台"。

## Consequences

- `tweakie-contracts/src/action.rs` 变更（边界变更）：同一 PR 更新 `docs/specs/2026-10-22-layered-architecture.md` 与 `ARCHITECTURE.md`。
- 每个 engine 的 `invoke` 必须返回 `Delivery`，不能返回 `bool`；`Verifier` 负责把"回读结果"翻译成五态。
- 审计日志记录 `delivery` 而不只是成功/失败——这决定了用户能不能信任"撤销"按钮。
- `Deferred` 需要延后队列（最多 8 条、按 `retry_after` 排序、执行前重校验目标），归 `PlacementGate` 管（ADR-0011）。
- 结果卡片必须能表达"不确定"：三档文案（成功 / 可能成功但没法确认 / 没做），并给出对应动作（撤销 / 再试 / 手动检查）。
- 反面代价：实现者会觉得"多写三种状态很麻烦"，倾向于在 Verifier 里把 `Unverified` 归并成成功。这是本 ADR 要防的具体退化，应当在 review 清单里点名。
- 与 agent-desktop 的关系：它同样区分"送达但未证实"与"不可观测"；两套独立实现得出同一组状态，说明这不是过度设计。
