# 现状基线（as-is）：代码事实、成熟度与四个结构性缺口

- Status: 事实基线，2026-11-09
- 基线代码：本仓库 · 分支 `fix/4-injection-marker-mentions`（已合并） · HEAD `e65144d`（2026-11-02 14:38 +0800）
- 方法：读 `Cargo.toml`、每个 crate 的 `src/lib.rs` 与 `api` 模块、`tweakie-contracts` 全部契约、`tweakie-driver` 的 `OsDriver`、Windows 实现，以及 `ambient-annotator` 原型
- 用途：这是后续架构设计的**唯一事实来源**。本文只写事实与偏差，不写建议；建议见 [架构 v2](2026-11-09-02-architecture-v2.md)
- 自洽性：本文不引用任何外部设计草案，所有结论都能由 `crates/` 下的代码复核；每条都带 `文件:行`

---

## 0. 五条结论

| # | 结论 | 影响 |
|---|---|---|
| B1 | **观察与组装是真的，行动是零。** Recorder、Hunter 的 Quick lane、Assembler、evidence cache、inference 都是实装且带测试的；`engines` / `tweaker` / `guard` 三个 crate 合计 190 行，全部返回 `Unsupported` / `NotDone` | ambient 的"通知 → 选项 → **行动**"第三个动词**没有落点**。原 P0–P4 排期缺一个前置阶段 |
| B2 | **元素不可寻址。** `UiNode` 没有稳定 id、没有 native id、没有可用动作列表；`InputAction` 只有坐标点击与键鼠 | 无法表达"对第 3 段的那个按钮做 Invoke"。这是"能不能行动"的第一块地基，且它属于 driver，不属于新 crate |
| B3 | **治理为空但边界已声明。** `Guard::check` 恒拒（这是对的：fail closed），`grants`/`budgets`/`confirm`/`audit` 是 1 行空文件；`ADR-0004` 仍是 Proposed | 任何写入能力上线前必须先有 Guard 实装，否则违反 ADR-0004 与 invariant 7 |
| B4 | **ambient 领域完全不存在。** 没有 episode / signal / opportunity / intervention / proposal / task contract 任何类型；`Tier`/`Evidence`/`Trust`/`Provenance`/`Redaction` 已足够承载 ambient 的证据模型 | 领域层是从零新建，但**证据模型零成本复用** |
| B5 | **一份高价值资产被低估了：`ambient-annotator`。** 3200+ 行 Word 实测代码：COM 读写、段落 hash、quote 锚点、写前三态验证、去重/忽略持久化、LLM 慢通道、评测用例 | P3 的"首个适配器 + 技能"不是从零写，是**移植 + 收编** |

---

## 1. 仓库与技术栈事实

| 项 | 事实 | 证据 |
|---|---|---|
| 语言/版本 | Rust workspace，edition 2024，rust-version 1.88 | `Cargo.toml:6-7` |
| 成员 | `crates/*`，18 个 crate | `Cargo.toml:3` |
| 规模 | `crates/` 下 Rust 约 33,194 行 | 统计 |
| 分层检查 | `scripts/ci_layers.py` 读每张 `Cargo.toml`，逐层校验；`make check` 与 CI 一致 | `AGENTS.md` §6.2、`ARCHITECTURE.md:23-33` |
| Facade 规则 | L1–L4（driver 除外）只允许 `pub mod api;` | `ARCHITECTURE.md:29-31`、`crates/*/src/lib.rs` |
| 唯一完整构建 | `make check-mac` 在 Mac 上（CI 不构建 macOS 的 app） | `AGENTS.md` §8–§9 |

> 注：本机为 Windows，无法执行 macOS 侧验证。凡涉及 macOS 驱动的结论都标注为「按代码推断」。

---

## 2. crate 成熟度总表

![现状 as-is：分层与成熟度](diagrams/01-as-is-today.png)

`LOC` 为该 crate `src/` 下 `.rs` 总行数。成熟度定义：**实装**=有真实实现且带测试；**部分**=主链路实装、其余空；**facade**=只有签名、一律 `Unsupported`；**空**=占位文件。

| 层 | crate | LOC | 成熟度 | 关键事实 |
|---|---|---|---|---|
| L0 | `tweakie-common` | 122 | 实装 | `rfc3339_utc`、`Cancel`（共享取消标志） |
| L0 | `tweakie-contracts` | 1248 | 实装 | 边界值类型全集，见 §4 |
| L1 | `tweakie-driver` | 770 | 实装（trait） | `OsDriver` 24 个方法，见 §5 |
| L1 | `tweakie-driver-windows` | 4776 | 部分 | `ui_tree` ✅、`screenshot`(WGC) ✅、`watch_input`(WH_MOUSE_LL) ✅、`capture_pause` ✅、secret ✅；**`perform` ✗、`request_permission` ✗** |
| L1 | `tweakie-driver-macos` | 1755 | 部分 | 按代码：SCContentFilter 截图、Keychain、CGEventTap；`perform` 同样未实现 |
| L1 | `tweakie-guard` | 52 | **facade** | `check`/`record` 恒 `Err(Issue::unsupported)`；`grants`/`budgets`/`confirm`/`audit` 各 1 行 |
| L1 | `tweakie-store` | 730 | 部分 | `history`（100 条、`history.json`）✅、`evidence_cache`（64 项 / 32 MiB，内存）✅；**`settings` 空** |
| L2 | `tweakie-recorder` | 3752 | **实装** | dense(2fps/10s) + sparse(3min/60帧) + events(10min)；pause、deny list、taint 校验、tails、cursor crop |
| L2 | `tweakie-tools` | 1224 | 部分 | `capture_context` / `capture_context_traced` / `ui_tree_evidence` ✅；`manifest`/`fetchers`/`media`/`adapters` **空** |
| L2 | `tweakie-inference` | 1116 | 实装 | `infer::<T: Schema>(prompt, images, budget, cancel)`，Anthropic / OpenAI 兼容，强制 `answer` tool |
| L2 | `tweakie-engines` | 55 | **facade** | `ActionEngine` trait ✅；`Engines::invoke` 恒 `ActionOutcome::NotDone(Unsupported)`；`manifest`/`primitive`/`delegated` 空 |
| L3 | `tweakie-hunter` | 3875 | **实装（Quick lane）** | `hunt` 走 plan→executor→assembler；`expand` 真实现；attention 有 dwell 选帧 |
| L3 | `tweakie-agent-bridge` | 3094 | 实装 | 3 个 provider（Claude Code / Anthropic / OpenAI 兼容）、SSE 流、fence 渲染；**`tools` 空——没有向模型暴露任何工具** |
| L3 | `tweakie-tweaker` | 119 | **facade** | `act`/`confirm` 恒 `NotDone(Unsupported)`；`ports` 有 `EngineRegistryPort`/`SensorPort` |
| L4 | `tweakie-runtime` | 3360 | 部分 | `Session`/`PanelState`/`TurnView`、`hunt`、`tails`、`diff`、`lanes` ✅；**无 ambient 模块** |
| L5 | `tweakie-app` | 1939 | 实装 | Tauri 托盘 + 热键 + ask 面板 + Settings（allowlist、模型、连接测试） |
| L5 | `tweakie-probe` | 326 | 实装 | 打印驱动抓到的内容 |
| L5 | `tweakie-usecase` | 4881 | 实装 | 用例运行器 + context-quality eval |

**加总三个"动作面"crate：52 + 55 + 119 = 226 行**，其中还有大量 `#[cfg(test)]`。这就是 ambient 的执行底座现状。

---

## 3. 四条链路的真实完成度

### 3.1 ask 流（端到端可用）

```
热键/托盘 → tweakie_app::ask (main.rs:389)
  → tweakie_tools::api::capture_context (main.rs:417，在任何 Tweakie UI 之前)
  → runtime::Session::reset_with_clip
  → 面板显示 → submit
  → runtime::hunt (Hunter::hunt, api.rs:33)
  → AgentProvider 流式回答
  → store 保存（无截图）
```

证据：`crates/tweakie-app/src/main.rs:389,417`；`crates/tweakie-hunter/src/api.rs:33`。

### 3.2 hunt（Quick lane，可用）

- `Hunter::hunt(&self, request: HuntRequest, budget: Budget, cancel: Cancel) -> HuntOutcome` — `tweakie-hunter/src/api.rs:33`
- `Hunter::expand(...)` — 同文件 `:85`，从 evidence cache 取回被预算截断的完整项
- plan → executor → assembler 三段都在；executor 按 tier 阶梯停、记 `Downgraded`/`OverBudget`/`Cancelled`
- assembler 按 `Tier` 排序、去重、按 `Budget::tokens` 裁剪、发 drill-down handle

**这一层就是 ambient 需要的"按需上下文编译器"。** 它已经有 `ContextBundle`、`Evidence`、handle、budget、cancel，缺的只是"谁在什么时候触发它"。

### 3.3 recorder（可用，且隐私机制扎实）

- `Recorder::{new, start, stop, is_recording, set_allowed_apps, snapshot, tail}` — `tweakie-recorder/src/api.rs:32,60,70`
- 双档帧 + 事件轨；`pause`（Secure Input / 锁屏）清空缓冲；allowlist 变更清空；被排除应用零泄漏；Tweakie 自身窗口不入帧
- 测试极为充分（约 50 个 `#[test]`，覆盖 taint、竞态、暂停、驱逐、tail 语义）

**这就是 ambient 的 `ScenePort` 底座**，不需要新写。

### 3.4 act（0%）

```
Tweaker::act (tweaker/api.rs:19)        → NotDone(Unsupported)
  → Engines::invoke (engines/api.rs:17) → NotDone(Unsupported)
    → Guard::check (guard/api.rs:18)    → Err(Unsupported)
OsDriver::perform (driver/lib.rs:122)   → Windows 实现是 Unsupported (driver-windows/lib.rs:160)
```

四层嵌套全部是空壳。**没有一个字节会改变屏幕。** 这既是风险（不能行动），也是资产（没有历史包袱，可以一次设计对）。

---

## 4. 契约现状（`tweakie-contracts`，1,248 行）

### 4.1 已存在且可直接复用

| 类型 | 形状要点 | 证据 |
|---|---|---|
| `Issue` / `IssueKind` | `{kind, message, handle?}`；kind = `Unsupported / PermissionDenied / Failed / OverBudget / Cancelled / Downgraded / Expired` | `issue.rs:10-40` |
| `Budget` | `{time, tokens, cost_micro_usd, actions}` 全 `Option` | `budget.rs:9-17` |
| `Evidence` | `{handle, tier, content, provenance, trust, redaction, cost, estimate_tokens}` | `evidence.rs:11+` |
| `EvidenceContent` | `Text(String)` \| `Image(Image{jpeg,width,height,display,region,cursor})` | `evidence.rs:130` |
| `Tier` | `Text / UiTree / Ocr / Crop / Screenshot` | `evidence.rs`（`enum Tier`） |
| `Trust` / `Redaction` / `RedactionStatus` | `Trusted/Untrusted`；`None / Applied{rule} / ExcludedApp` | `evidence.rs:115` |
| `Provenance` | `{tool, source, at, method, confidence}`；`CaptureMethod` 含 `Adapter` | `evidence.rs:95,69` |
| `ToolManifest` / `SideEffect` | `{name, description, input_schema, tier, side_effect}`；`Pure/ReadsUserState/MutatesShadowView/Mutates` | `tool.rs:9-31` |
| `HuntRequest` / `HuntPlan` / `HuntStep` / `HuntOutcome` | 含 `seed: Vec<Evidence>`、`stop_rule`、`after: Vec<u32>` | `hunt.rs:10-96` |
| `ContextBundle` | `{evidence, return_tail}` | `hunt.rs:69` |
| `TargetModel` | `{supports_images, image_tokens}` | `hunt.rs:27` |
| `AttentionClip`/`Report`/`Tail`/`Event` | 双档帧 + 事件轨 + tails | `attention.rs`（141 行） |
| `ActionRequest` / `ActionTarget` / `ActMode` / `ActionOutcome` / `ConfirmTicket` | 见 §4.3 | `action.rs:8-47` |
| `ContextPacket` | 今日 ask 上下文（542 行，`describe*` 三套） | `packet.rs` |
| `TraceEvent` | 11 行 | `trace.rs` |

### 4.2 ambient 设计需要、但**当前不存在**的类型

`SceneSnapshot`、`ArtifactRef`、`ArtifactKind`、`ArtifactAnchor`、`ArtifactChange`、`Signal`/`SignalKind`、`Episode`、`TaskContract`、`Opportunity`、`Intervention`/`InterventionMode`、`Surface`、`Proposal`/`ProposalOption`/`OptionKind`、`ActionPlan`、`SemanticAction`、`Placement`、`Interruption`、`Rung`、`Lease`、`Delivery`、`ObservationBundle`、`CaptureGrant`/`ObservationLevel`/`FrameLevel`、`Risk`。

### 4.3 `ActionOutcome` 是最大的形状冲突

现状（`action.rs:36-47`）：

```rust
pub enum ActionOutcome {
    Done { rung: String, verified: bool },
    NeedsConfirmation(ConfirmTicket),
    NotDone(Issue),
}
pub enum ActMode { Inline, Background }
```

`ActionRequest`（`action.rs:8-14`）只有 `verb: String` + `target` + `args: Value`，没有 placement、没有前置条件、没有验证方式、没有撤销计划。

对比 ambient 设计需要的 `ActionPlan{steps, preconditions, verification, undo, placement, interruption}` 与 `ActionOutcome::{Confirmed, Inconclusive, Failed, Deferred}`，**差异不是命名，是表达能力**：

1. `verified: bool` 装不下 `DeliveredUnverified`（改了但没证实）与 `DeliveredUnobserved`（改了但不能读，如密码框）。把这两态并进 `true` 会谎报，并进 `false` 会引发重复写入。
2. `ActMode::Inline | Background` 是**用户意图**，不是**执行位置**。同一个"把文字放进输入框"，`set-value` 是 `Background`、`type` 是 `RealInput`——后者必抢前台。粒度必须落到 step/rung。
3. 没有 `Deferred`，用户正在输入时只能"做"或"不做"，不能"延后并过期"。
4. `Guard::check(subject)` 的 subject 只有 `Tool(&ToolManifest)` 与 `Action(&ActionRequest)`，装不下 `ActionPlan` 与读授权。

---

## 5. 驱动能力面（`OsDriver`，`tweakie-driver/src/lib.rs:37`）

24 个方法，按"观察 / 动作 / 环境"归类：

| 类 | 方法 | Windows 现状 |
|---|---|---|
| 观察 | `permissions`, `focused_app`(:54), `selected_text`(:61), `browser_url`(:64), `cursor`(:67), `screenshot`(:72), `running_apps`(:100), `displays`(:108), **`ui_tree`(:117)** | 均已实现（`screenshot` 走 WGC，自身窗口排除） |
| 动作 | **`perform`(:122)** | **`Unsupported`**（`driver-windows/lib.rs:160`） |
| 时机 | `capture_pause`(:176), `watch_input`(:163) | 已实现 |
| 外壳 | `register_hotkey`(:128), `unregister_hotkey`(:131) | 已实现 |
| 密钥 | `secret_get/set/delete`(:136-142) | Credential Manager |
| 网络 | `system_proxy`(:153) | 已实现 |
| 权限 | `request_permission`(:49) | `Unsupported` |

### 5.1 `UiNode` 为什么不足以支撑行动

```rust
pub struct UiNode {                  // driver/lib.rs:507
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

缺四样东西，每一样都卡死一个动作：

| 缺什么 | 导致的后果 |
|---|---|
| **没有稳定 id / native id** | 无法在两次 snapshot 之间指认"同一个元素"，也就无法表达"点这个" |
| **没有可用动作列表** | 无法知道这个元素支不支持 `Invoke` / `ValuePattern`，只能猜或一律用坐标点击 |
| **bounds 是分数** | 无法区分"窗口内相对坐标"与"屏幕绝对坐标"，DPI 一变就偏 |
| **没有 window id** | 无法绑定"这个元素属于哪个窗口"，也无法校验"目标还在不在同一个文档" |

`InputAction`（`driver/lib.rs:549`）同样只有物理语义：

```rust
pub enum InputAction {
    Click { display, x: f64, y: f64, button, count },  // 分数坐标
    TypeText(String),
    KeyPress { key, modifiers },
    Scroll { dx, dy },
}
```

**这是"只能走全局输入"的形状**——而全局输入是 ambient 设计里明确排在最后、默认关闭的一档。

---

## 6. 十处容易误判的地方（假设 vs 现实）

结论先说：**这套设计最容易踩的坑，是把「边界已声明」当成「能力已实现」。** 下面每条都是一个具体假设、它的现实，以及可以复核的位置。

| # | 常见假设 | 现实 | 证据 |
|---|---|---|---|
| M1 | 行动面已实装，能改屏幕 | `tweaker` / `engines` / `guard` 三个都是 facade，合计 226 行，一律返回 `Unsupported` / `NotDone` | `tweaker/api.rs:19,25`；`engines/api.rs:17`；`guard/api.rs:18` |
| M2 | `OsDriver` 只差 UIA / COM / 输入几块 | 观察面已建；**动作面 `perform` 是 `Unsupported`**，COM / DOM 完全没有 | `driver-windows/lib.rs:160` |
| M3 | 记忆层部分可用 | history + evidence cache 实装；**settings / episode / task / audit 都不存在** | `store/api.rs:3-4` |
| M4 | Agent Bridge 只缺「工具暴露」 | provider 齐全；**`tools` 是空目录**，模型拿不到任何 Tweakie 工具 | `agent-bridge/src` |
| M5 | UIA 语义动作能后台（判断正确） | 判断对，但**代码里没有任何 UIA 动作**：`UiNode` 不可寻址、`perform` 只接受坐标 | §5.1 |
| M6 | 有技能 / 宏注册表 | 不存在；`SkillRegistry` 目前只是文档里的名字 | `engines` 无 skills 模块 |
| M7 | 「P0 只差能力注册表与通知卡」 | 只读基座基本具备（recorder + ui_tree + screenshot），但**能力注册表与通知卡不存在** | hunter 内部的 `ToolRegistryPort` 不是对外能力注册表 |
| M8 | 只读猎取已通 | **成立**，不用重做 | `hunter/api.rs:33,85` |
| M9 | Recorder 已建 | **成立**，不用重做 | `recorder/api.rs:32,60,70` |
| M10 | 结构化一次性推理可用 | **成立**（`infer::<T>`） | `inference/api.rs` |

### 6.1 偏差的根因

**按场景往下推演，容易高估代码已经建到哪一步。** 「8 个场景 → 8 个能力域 → 模块」这条路能推出「该有什么」，推不出「已经有了什么」。于是「边界已声明、方法返回 `Unsupported`」的空 facade 会被当成实装，起点整体高估一个阶段。

校正办法只有一个：**先逐 crate 核对 `api.rs` 的真实返回，再谈排期。**

### 6.2 仍然成立、本版不改的设计判断

- 两条回路、一个内核；ambient 与 SessionRuntime 互不调用（ADR-0010）
- 主动输出永远是 `Proposal`（ADR-0007）
- 观察分级 O0–O4 / 帧分级 F0–F3，默认 O1+F1，未知应用 fail closed（ADR-0008）
- 打断等级 + placement 四态 + 后台租约「让路不抢占」（ADR-0011）
- 读写分 crate：`artifacts` 只读、写入在 `engines`（ADR-0009）
- 覆盖来自通用基座、精度来自少量适配器、安全来自 Guard 与验证（ADR-0009）
- 主动输出用通知卡承载（选项 + 行动），不做屏幕内联标注（ADR-0007）
- 十个边界法则（[架构 v2](2026-11-09-02-architecture-v2.md) §7）

**要改的不是这些结论，是基线、优先级与契约形状。**

---

## 7. 可复用资产清单

### 7.1 零改动直接复用

| 资产 | 给 ambient 提供什么 | 位置 |
|---|---|---|
| `Recorder` | `ScenePort` 的底座：帧双档、事件轨、pause、allowlist、tails | `tweakie-recorder` |
| `Hunter::hunt` / `expand` | `ContextPort`：按需编译有预算的上下文包 | `tweakie-hunter` |
| `Evidence` 家族 | ambient 证据模型（Trust/Provenance/Redaction/Tier/handle） | `tweakie-contracts/src/evidence.rs` |
| `Inference::infer::<T>` | episode 摘要、drift 判断、prompt 评估的慢通道 | `tweakie-inference` |
| `EvidenceCache` | drill-down handle 的存储与过期 | `tweakie-store/src/evidence_cache.rs` |
| `Budget` / `Cancel` / `Issue` | 预算、取消、部分失败语义 | `tweakie-contracts` |
| `capture_context` / `ui_tree_evidence` | 只读传感器与 UI 树证据 | `tweakie-tools` |

### 7.2 需要扩展

| 资产 | 缺什么 |
|---|---|
| `OsDriver::ui_tree` | 元素身份、可用动作、window id、绝对/相对坐标区分 |
| `OsDriver::perform` | 语义动作通道（UIA pattern / MSAA / COM），不只是坐标注入 |
| `tweakie-contracts` | §4.2 全部 ambient 类型 + `Placement`/`Interruption`/`Lease`/`Delivery` |
| `tweakie-store` | settings、episode、task、audit、retention |
| `tweakie-agent-bridge` | 工具暴露（`context.expand` / `context.hunt` / `act`） |
| `tweakie-runtime` | `AmbientRuntime`、路由、调度、组合根注入新 ports |
| `tweakie-app` | 通知卡、回看、隐私中心、任务契约面板 |

### 7.3 仓库外原型 `ambient-annotator`（被低估的资产）

> 注意：这个原型的代码**不在本仓库**，它在同级的 `ambient-annotator/` 目录里。这里列出它，是因为 P3 要从它移植 Word COM 的读写实现，而不是因为它已经属于 Tweakie。

仓库外的 `ambient-annotator` 原型，独立 Rust bin（Windows only），3200+ 行：

| 文件 | 行数 | 内容 |
|---|---|---|
| `src/com.rs` | 873 | Word COM：STA worker、`Find` 定位 quote、`Comments.Add`、写后回读（Scope/正文/批注数/光标/前台/长度） |
| `src/main.rs` | 1663 | 扫描循环、运行时控制（pause/mute/observe/write）、评测模式 |
| `src/llm.rs` | 549 | 慢通道：只发变化段 ±1、每段上限、"结果必须带唯一 quote" |
| `src/uia.rs` | 485 | UIA 读 Word 正文、当前区域、选区 |
| `src/dismiss.rs` | 430 | 忽略/已写记录（只存 hash，无文档名/路径/正文） |
| `src/rules.rs` | 376 | 确定性规则（算式、CJK-Latin、重复词、术语） |
| `src/paragraphs.rs` | 211 | 分段、段落 hash、增量 diff |
| `src/queue.rs` / `contracts.rs` / `foreground.rs` | 124 / 97 / 141 | 去重冷却队列、`ApplyResult` 五态、前台判定 |

它的设计结论（仓库外的 `ambient-annotator/docs/`）与本设计高度一致：通用基座 + 应用适配器 + 技能 + 宿主/Guard，以及「模型只见语义能力、不见 COM/UIA 机制」。

**它已经验证的东西，正是 ambient 最贵的部分**：

1. Word 正文可以后台读（UIA），批注可以后台写（COM），**零前台切换、零光标移动**；
2. quote + prefix + suffix 是跨层唯一可靠的定位方式（UIA/COM/视觉的偏移不互通）；
3. 写入必须"写前重新定位 + 写后回读"，且要有 `Inconclusive` 这一态；
4. 去重/忽略必须持久化到 hash，否则重启就重复打扰；
5. `Unsupported` 是正常结果，不是异常。

---

## 8. 四个结构性缺口（后续架构必须按此排序）

依赖是**自下而上**的，不是按场景并行的：

```text
缺口 G1  元素不可寻址        driver: UiNode + UiRef + window id + actions
   ↓
缺口 G2  语义动作通道缺失    driver: invoke/set_value/read_attr（UIA → MSAA → COM/DOM）
   ↓                          engines: 首个真引擎
缺口 G3  治理为空            guard: grants / confirm / budget / audit / lease
   ↓                          tweaker: normalizer / router / placement / verifier / undo
缺口 G4  ambient 领域为空    contracts + tweakie-ambient + runtime 的 AmbientRuntime
                              + app 的通知卡
```

**G1 与 G2 属于 driver（L1）**，这是最容易漏的一点：直觉会把「执行」整体放在 Action Plane（L2/L3），但**第一块砖在 L1 的 driver 里**——「元素是什么、能不能对它 invoke」是平台能力，不是领域判断。

因此后续架构的第一阶段不是"P0 观察"，而是**"P-1 地基"**：把 G1 + G2 + G3 的最小闭环做出来（一个 headless invoke + 回读验证 + 审计）。详见 [架构 v2](2026-11-09-02-architecture-v2.md) §6。
