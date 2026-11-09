# ADR-0009: 工件抽象与语义动作；输入注入最后

- Status: Proposed
- Date: 2026-11-09
- 关联：ADR-0011（不打断优先）、ADR-0012（元素身份）、ADR-0004（`act`）
- 原型证据：`ambient-annotator`（Word COM 读写，3,200+ 行实测）

## Context

ambient 的第一个真实场景是"在 Word 里发现一个问题并写批注"。这件事在 `ambient-annotator` 原型里已经跑通并量化过：UIA 读正文、段落 hash 增量、局部规则 + 可选 LLM、用 quote + prefix + suffix 在 COM 里重新定位、`Comments.Add` 写批注、写后回读六项（Scope/正文/批注数/光标/前台/长度）——**全程零前台切换、零光标移动**。

同一条链路上有三个必须现在就定的边界，否则后面会很贵：

1. **读写是不是一个 crate？** 如果读适配器手里有写句柄，它迟早会写。
2. **agent 看到的是机制还是意图？** 如果把 COM/UIA 暴露给模型，等于把运行时、安全与审计的复杂度全部转移给模型，而模型还看不见偏移量的差异。
3. **覆盖怎么办？** 如果为每个 app 的每个功能写适配器，永远写不完；如果什么都不写，就只剩键鼠注入。

## Decision

**1. 读写分 crate，物理上不可能越界**

- `tweakie-artifacts`（L2）：只读工件，实现 A1–A4（结构 / 内容 / 变更流 / 语义锚点）。**没有写句柄，不依赖 `tweakie-engines`**，依赖白名单只有 `contracts`、`common`、`driver`。
- 能力阶梯的另外两档不在这个 crate 里：**A0**（attention 元数据：前台、窗口、URL、停留）由 `tweakie-recorder` 提供；**A5**（写入）属于 `tweakie-engines`。`tweakie-artifacts` 只有 A1–A4 四档，且全是读。
- 写入只在 `tweakie-engines`，由 `tweakie-tweaker` 路由、Guard 授权。
- 两者只共享 `ArtifactRef` / `ArtifactAnchor` 契约，不共享对象。

**2. 只暴露语义动作，agent 与 ambient 都不能选机制**

允许的动词（闭集，扩展要改本文）：`annotate_quote`、`replace_range`、`insert_text`、`draft_reply`、`set_keybinding`、`invoke_element`、`type_text`、`press_key`、`click`。

具体走 COM、UIA、DOM 还是输入注入，由 engine 按档链决定（ADR-0011）。**"模型不应该知道 COM 有什么；它应该知道桌宠能做什么。"**

**3. 通道顺序固定，输入注入是最后一级**

```text
进程内 API（COM / AppleScript / DOM-CDAP / 配置文件）
  → 定向可访问性（UIA Invoke/SetValue/Select/Toggle/ExpandCollapse/Scroll、AXPress）
  → 旧式 MSAA 桥（LegacyIAccessible.DoDefaultAction）
  → 可见性（restore，不是 focus-window）
  → 前台（SetFocus、需要激活的 provider）
  → 全局输入（SendInput / CGEvent / type）
```

输入注入**永远可用，但需按应用显式授权**：未授权的应用走不到它；对游戏、自绘 canvas、无 UIA 的 Electron，它是**唯一**通道，因此它是一条被保留的一等通道，不是"设计上不打算用"的东西。执行时必须同时满足四道门槛：目标在前台且身份校验到位、用户当前没有输入、用户显式确认、存在可停止/可撤销路径。反作弊 / 受保护进程默认拒绝注入，优先改配置文件（带备份）。

**4. 覆盖来自通用基座，精度来自少量适配器**

不为每个 app 的每个功能写适配器。没有专用适配器时降级到通用 UIA / 视觉 / 输入，高风险动作强制确认。"遗漏功能"不靠裸 COM 解决——COM 是精度适配器，不是覆盖层。

**5. 每个适配器与引擎声明 `CapabilityManifest`**

平台、读/写、成本、验证强度（strong/weak）、可撤销性、所需权限、最高观察级别（ADR-0008）、以及 **`only_real_input`**（这个应用/这个动作只有全局输入一条路）。不声明的不注册。

## Consequences

- 四个新契约：`ArtifactKind`、`ArtifactRef`、`ArtifactAnchor`、`ArtifactChange`。锚点唯一性成为写入的前置条件（目标 > 98%）。
- 两个 crate：`tweakie-artifacts`（新，L2）、`tweakie-engines`（从 facade 变实装）。
- `tweakie-hunter` 仍然不能依赖 `engines`——只读性是结构性的，不是约定。
- Word 是首个实现，但 trait 必须先立且平台无关；macOS 用 AppleScript/AX 另行实现，不改 trait。
- COM 必须跑在专用 STA worker 上，每次调用带超时，超时标记 unhealthy 并退避；`catch_unwind` 隔离。原型已验证这一步不能省。
- 代价：没有适配器的 app 只能"看和建议"，不能"做"。这是产品边界，不是技术限制，要在 UI 上说清楚（选项显示为手动步骤）。
- 收益：模型永远看不到偏移量、句柄与坐标，因此**跨层偏移不可复用**这个坑从设计上消失——跨层定位只有内容锚点一条路。
