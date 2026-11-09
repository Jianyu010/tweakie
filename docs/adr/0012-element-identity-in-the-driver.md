# ADR-0012: 元素身份下沉到 driver（可寻址法则）

- Status: Proposed
- Date: 2026-11-09
- 关联：ADR-0011（placement 落档）、ADR-0013（交付事实）
- 前置：ADR-0004 须先转 Accepted

## Context

要让 Tweakie 能"对某个元素做动作"，第一件事是**指认它**。今天的 `UiNode` 做不到：

```rust
pub struct UiNode {                  // crates/tweakie-driver/src/lib.rs:507
    pub role: UiRole,
    pub platform_role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub bounds: Option<Rect>,        // 分数坐标 (0..=1)
    pub focused: bool,
    pub enabled: bool,
    pub children: Vec<UiNode>,
}
```

缺四样，每一样卡死一个能力：

| 缺什么 | 后果 |
|---|---|
| 稳定 id / native id | 两次 snapshot 之间无法指认"同一个元素"，也就无法表达"点这个" |
| 可用动作列表 | 不知道元素支不支持 `Invoke` / `ValuePattern`，只能猜或一律坐标点击 |
| 窗口归属 | 无法校验"目标还在不在同一个窗口/文档" |
| 绝对 vs 相对坐标的区分 | DPI 一变就偏 |

配套的 `InputAction` 只有物理语义（`Click{display,x,y,...}` / `TypeText` / `KeyPress` / `Scroll`），而 `perform` 在 Windows 上返回 `Unsupported`（`driver-windows/src/lib.rs:160`）。

也就是说：**今天只能走全局输入，而全局输入是设计上排在最后、默认关闭的一档。**

坐标不能当身份：同一个元素在 100% 与 150% 缩放下坐标不同；窗口一移动、页面一滚动、字体一换，像素坐标立刻失效。**坐标的 TTL 是一帧。**

备选方案：

- **用坐标当身份**（`ActionTarget::Point`）。现有契约已支持，但它是"一次定位的结果"，不是"身份"，无法做前置校验与过期判定。
- **用 UIA RuntimeId 当身份**。跨进程稳定，但重渲染后会变，且无法跨 snapshot 校验"还是那个元素"。
- **一次 snapshot 一代 ref**（本文）。ref 绑定到一次观测，天然带版本；旧 ref 直接失效并返回明确错误。

## Decision

**1. `UiNode` 增加身份与能力**

- `id: UiNodeId` —— 一次 snapshot 内稳定，由平台 native id（UIA `RuntimeId`/`AutomationId`、AX `AXIdentifier`、DOM selector）派生
- `native_id: NativeId { kind, value }` —— 保留平台原生身份，用于跨 snapshot 重定位
- `actions: Vec<UiAction>` —— 该元素支持的语义动作（`Invoke`、`SetValue`、`Toggle`、`ExpandCollapse`、`Select`、`Scroll`、`SetFocus` …），由平台 pattern 探测得出；探测不到就是空，**不得猜**
- `window: WindowRef` —— 归属窗口（稳定 id + 标题），用于目标身份校验
- `bounds` 保留但明确说明：**分数坐标，仅用于视觉与人机对齐，不得作为动作身份**

**2. 新增 `UiRef` 契约（进 `tweakie-contracts`）**

```rust
pub struct UiRef {
    pub window: WindowRef,
    pub native: NativeId,
    pub generation: u64,     // 与 CapturePolicy revision 对齐；不同代数不可混用
}
```

**不用字符串 ref。** 字符串 ref（如 `@s8x:e3`）是为 CLI 传参设计的；Tweakie 在进程内，需要类型与版本。

**3. driver 新增语义原语，`perform` 保留为物理输入**

```rust
fn ui_snapshot(&self, req: &UiSnapshotRequest) -> Result<UiSnapshot>;   // 含 generation
fn ui_resolve(&self, r: &UiRef) -> Result<ResolvedElement>;             // 过期/歧义/窗口没了
fn ui_invoke(&self, r: &UiRef, action: UiAction) -> Result<Delivery>;   // 语义动作，返回交付事实
fn perform(&self, action: &InputAction) -> Result<()>;                   // 物理输入，Placement::RealInput
```

`ui_invoke` 内部按档链尝试（`Invoke` → `LegacyIAccessible.DoDefaultAction`），每档返回自己的 `Delivery`；`perform` 永远对应 `RealInput`——它是**保留的一等通道**（既不是兜底默认值，也绝不删除），因为自绘控件与游戏只有它。

**4. 失效必须是可表达的错误**

`IssueKind` 新增三个（只增不改）：

- `StaleRef` —— 引用属于上一代观测
- `AmbiguousTarget` —— 定位到多个候选，**不猜**
- `WindowNotFound` —— 目标窗口已不存在

## Consequences

- `tweakie-driver` 的 trait 变更（L1 边界变更）：新方法先带默认 `Unsupported` 实现。Windows 在 P-1 实现 UIA/MSAA；macOS 在 P-1 只补 `Unsupported` 占位，AX 实现留到后续阶段（本 ADR 记录这一例外）。按 `AGENTS.md` §6.2，spec 需在同一 PR 更新。
- `UiRef` / `NativeId` / `UiAction` / `UiSnapshot` 进 `tweakie-contracts`；`IssueKind` 加三态。
- `tweakie-probe` 需要能打印每个元素的 id、native_id、actions、window——这是 P-1 的可验证产物。
- 现有 `ui_tree` 的实现（`driver-windows/src/uia.rs`，631 行）可以复用树遍历，缺的是"给元素加身份 + 调 pattern"，不是"从零写 UIA"。
- `ActionTarget::Point` 是**坐标路径的一等入口**，不是 legacy 兜底：对自绘控件、canvas、游戏，它是唯一通道。但它必须过 Preflight（目标在前台、身份校验、用户未输入），且只能配 `Placement::RealInput`。语义路径（常规路径）必须带 `UiRef`；两者并存，不是二选一。
- 多显示器 / 多 Space：`UiRef` 只对当前 Space 的可见窗口有效；需要切换时转 `Visible` 并提示，不静默切。
- 与外部实现的关系：`agent-desktop` 的 `ref_id` + `native_id{kind,value}` + `available_actions` 是同一模型的字符串版本，其 Windows 实现证明可行。本 ADR 采用结构体形态，理由见 §2。该依赖关系见 ADR-0014。
