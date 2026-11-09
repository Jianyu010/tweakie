# ADR-0011: 执行不打断优先

- Status: Proposed
- Date: 2026-11-09
- 澄清：`tweakie-contracts::ActMode` 的语义（`Inline | Background` 是**用户意图**，不是执行位置）
- 关联：ADR-0009（语义动作与通道顺序）、ADR-0012（元素身份）、ADR-0013（交付事实）
- 证据：`agent-desktop` 的 Windows headless 矩阵（独立实现，结论一致）

## Context

执行的第一原则不是"能做"，而是"不打断、可验证、可撤销"。

现有契约用一个二值表达位置：

```rust
pub enum ActMode { Inline, Background }
```

这个二值不够用，因为它把三件事压成一件事：

1. **用户的意图**——"用我自己的窗口做"，还是"你在后台做"（`ActMode` 真正在说的）。
2. **执行所需的位置**——这一步必须能后台，还是必须可见、前台、真实键鼠。
3. **对用户的打断**——`None / Brief / Focus / Blocking`。

反例：同一个"把文字放进输入框"，`ValuePattern.SetValue` 是后台完成（`None`），而键盘合成 `type` 必然抢前台（`Focus`）。**语义相近，位置不同。** 粒度必须落到"档"上。

这不是推测。`agent-desktop` 用 `ChainRung { requires_headed }` 表达同一件事，闸门只有一句 `rung_allowed = !requires_headed || is_headed`；它的 Windows 文档独立确认了 `type` 需 `--headed`、headless 写文本必须用 `set-value`、最小化窗口要 `restore` 而非 `focus-window`。两套实现收敛到同一组结论。

## Decision

**1. `Placement` 四态，标注在 step / rung 上（不是计划上，不是动作上）**

| Placement | 定义 | 谁能做到 | 打断 |
|---|---|---|---|
| `Background` | 不激活、不改焦点、不移动指针；窗口可被遮挡但不最小化 | 进程内 API；多数 UIA pattern / AX action；MSAA 桥 | `None` |
| `Visible` | 需要窗口可见（取消最小化 / 切回 Space），但不抢焦点 | 定向 API + 视觉验证；最小化窗口先 `restore` | `Brief` |
| `Foreground` | 需要应用在前台 | `SetFocus`、需要激活的 provider、菜单/对话框 | `Focus` |
| `RealInput` | 需要真实键鼠事件 | 键盘合成、物理点击/拖拽/hover、自绘控件、游戏 | `Focus` / `Blocking` |

**2. `Interruption` 由 placement + 当前场景推导，执行前重算**

`ActionPlan` 带期望值；执行前按"用户此刻在干什么"重算一次：

- `None` → 立即执行
- `Brief` → 用户空闲才执行，否则 `Deferred`
- `Focus` / `Blocking` → 用户选"现在执行"才执行，否则 `Deferred` 或取消

**3. 未知一律按最坏处理，探测后再降级**

`CapabilityManifest` 写保守的期望值 → 首次在"目标不在前台 + 用户无输入"下做一次**无害探测** → 失败则升级 placement 并写入本地能力表 → 成功 N 次才允许降级 → 应用版本变化后失效重测。

**4. 后台租约：排他靠让路，不靠抢占**

`Lease { app, artifact?, max_placement, no_real_input, yield_on_local_input, expires_at }`，进 `tweakie-contracts`（Guard 与 Engines 都要看它）。

规则：单飞（一个应用同时一份租约）；不抢（不激活窗口、不移动真实指针、不发全局热键）；让路（检测到目标应用内的本地输入或焦点变化立即暂停，空闲后续跑，**不抢回焦点**）；不还原（用户最小化/切走时不主动拉回前台）；可见（托盘显示"正在此应用后台工作"）；有预算；同一工件排他；连续 `Background` 失败要升级必须先问。

**5. 延后的动作必须过期**

`ActionOutcome::Deferred { reason, retry_after }`；队列最多 8 条，按 `retry_after` 排序，**执行前重新校验目标身份**。

**6. 三条不降级的红线**

- 写文本优先 `set-value`，不要用 `type`。
- 需要窗口可见时用 `restore`，不要用 `focus-window`。
- `SetFocus` 永远属于 `Foreground`，不是 `Background` 的备选。

## Consequences

- `tweakie-contracts` 新增 `Placement`、`Interruption`、`Rung`、`Lease`、`DeferReason`；`ActionPlan` 带 `placement` 与 `interruption`；`ActionOutcome` 新增 `Deferred`（见 ADR-0013）。
- `ActMode` 保留，语义收窄为"用户意图"；两者是正交的轴，不是替换关系。`ActMode::Inline` 的计划里仍然可以有 `Placement::Background` 的步骤（例如在用户前台文档里用 COM 写批注）。
- `tweakie-tweaker` 需要一个 `PlacementGate`：判定、延后、租约，都在这一处。
- 本地能力表（app × action × placement）成为可积累的资产；它会进 `tweakie-probe` 的输出，成为 P-1 的可验证产物。
- 默认路径从"激活窗口再做"变成"先试后台，不行再升级"。这会让实现变复杂（每档都要有回读与失败处理），但用户体验从"被抢焦点"变成"没感觉"。
- 反作弊 / 受保护进程默认拒绝注入；这条不因收益而放宽。
- 风险：`Background` 的实际成功率按 app 分布差异很大，必须建基线（P-1 的探测工具），否则"后台优先"会退化成"频繁失败后升级"，反而更慢。
