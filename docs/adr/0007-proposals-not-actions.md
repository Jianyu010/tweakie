# ADR-0007: Ambient 提案优先，不自主行动

- Status: Proposed
- Date: 2026-11-09
- 前置：ADR-0004（agents act only through `act`）须先转 Accepted
- 关联：ADR-0009（语义动作）、ADR-0013（交付事实）
- Spec：`docs/specs/2026-10-22-layered-architecture.md`

## Context

Tweakie 今天只在用户按热键后说话。ambient 回路要在用户没有提问时说话，这引入了新的失败模式：**说错话的成本低于做错事的成本，但两者的授权要求常常被混为一谈。**

三条必须分开的事：

1. **观察 ≠ 记忆**。看到屏幕不等于要把像素留下来。
2. **判断 ≠ 打扰**。发现一个问题不等于此刻值得说话。
3. **打扰 ≠ 行动**。用户点了一张卡片，不等于授权修改他的文档。

第三条是本文的重点。反例很具体：通知卡上写「写批注 / 忽略」，用户习惯性回车——如果默认焦点在危险项上，回车就等于静默修改了文档。文档、邮件、代码是用户的工件，错误成本高于打扰成本；模型置信度也不等于用户意图。

备选方案：

- **自主执行**（达到阈值就改）。省一次点击，但把"模型判断"直接变成"用户文档上的副作用"，且无法归因、无法解释"为什么改我的东西"。
- **只在用户提问后执行**（今天的 `act`）。安全，但 ambient 的"选项"就没有意义——卡片只能"看"，不能"做"。
- **提案优先**：ambient 只产出提案，执行需要一次明确的用户选择（或预先授权的低风险策略，或 agent 经 Guard 的 `act` 调用）。

## Decision

- **ambient 的主动输出永远是 `Proposal`，不是 `Action`。** `Intervention` 与 `Proposal` 可以包含"行动选项"，但选项本身是数据，执行是另一条路。
- **只有三种情况可以执行**：
  1. 用户在**当前提案**上明确选择了一个选项；
  2. 用户在设置里**预先授权**的低风险策略（例如"本会话内，写批注不再逐次确认"），且仍受 Guard 的授权闸与预算闸约束；
  3. agent 通过 `act` 工具发起，且 Guard 通过（ADR-0004）。
- **每个提案必须带四件事**：`why_now`（为什么是现在）、`provenance`（证据引用）、`options`（2–4 个具体选项）、`expires_at`（过期时间）。缺一项就降级为静默。
- **选项标签必须具体、可预期、可验证**：写「写批注」「重写提示词」「改配置文件」，不写「让 agent 处理」。每个选项对应一个 `ActionPlan`，**由 Guard 决定能不能执行，而不是由提案决定**。
- **危险选项不得是默认项，也不得是回车默认项。** 默认焦点永远在「忽略 / 查看详情」。
- 用户可以选择「忽略本次」「30 分钟内不再提」「此类不再提示」；三种反馈分别进入 `Feedback`，只影响排序与阈值，**不改变权限**。

### 附：注意力预算的默认参数

`admit(opportunity, now)` 的判定顺序，任一不通过即静默：

```text
if paused or focus_mode:                       return Silent
if opportunity.value < threshold(app, mode):   return Silent
if recent_same_kind(opportunity, window=10m):  return Silent
if now < cooldown(app, kind):                  return Silent
if cards_in_last(hour) >= max_cards_per_hour:  return Silent
if current_episode.interventions >= 1:         return Silent
if user_is_typing or fullscreen or meeting:    return TrayIndicator
return token_bucket.try_take(cost(surface))
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `max_cards_per_hour` | 3 | 全局上限 |
| `max_cards_per_episode` | 1 | 同一活动段 |
| `same_kind_cooldown` | 10 min | 同类问题 |
| `app_cooldown` | 5 min | 同应用 |
| `min_value` | 0.55 | 机会价值 |
| `min_confidence` | 0.7 | 证据置信度 |
| `opportunity_ttl` | 120 s | 过期丢弃 |
| `snooze_default` | 30 min | 用户 snooze |

这些是**起点**，必须按应用校准。反馈学习只改排序与阈值，不改权限、不改目标。

## Consequences

- ambient 不可能"静默修改用户的文档"——这从契约上被排除，而不是靠代码自觉。
- 需要新增 `Proposal` / `ProposalOption` / `OptionKind` / `Risk` 契约，以及 `SurfacePort`（Edge 实现通知卡）。
- 卡片不是弹窗：不阻塞、不抢键盘焦点、可 Esc、可 snooze。这条会成为 `tweakie-app` 的测试项。
- **降级路径是必需的**：`ActionPort` 未实装时（今天就是），`ProposalBuilder` 必须把行动选项降级为「手动步骤卡片」。没有这条，P0 会被 P-1 阻塞。
- 提案的价值依赖证据质量：没有唯一锚点的建议只能"解释"，不能"执行"。这会把 `tweakie-artifacts` 的锚点唯一率变成硬指标（目标 > 98%）。
- ambient 的"沉默"成为默认值，因此每次说话都要在 `TelemetryPort` 留下可解释的记录：trigger、score、why_now、用户选择。
