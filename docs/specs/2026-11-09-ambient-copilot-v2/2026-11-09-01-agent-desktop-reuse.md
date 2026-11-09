# `vercel-labs/agent-desktop` 评估：能借用什么、能直接调用什么

- Status: 技术评估，2026-11-09
- 对象：[`vercel-labs/agent-desktop`](https://github.com/vercel-labs/agent-desktop)（Apache-2.0，Rust）
- 官方文档：[agent-browser.dev/desktop](https://agent-browser.dev/desktop)
- 方法：GitHub API（仓库元数据）+ 官方文档直读（Windows 平台、FFI、MCP、snapshots-and-refs）+ 仓库 `Cargo.toml`；**未克隆源码阅读**，凡需读源码才能确认的条目均标注 `[源码未读]`
- 关联：本文结论落到 [架构 v2](2026-11-09-02-architecture-v2.md) 的 §5（动作面）与 §6（P-1 阶段）
- 一句话：**它的价值不在"能替我们行动"，而在"它把 Tweakie 缺的那块地基做成了产品"——元素身份（ref）、档位（rung）、交付事实（delivery）三件套。可移植的价值 >> 可直接调用的价值。**

---

## 0. 四句话结论

| # | 结论 |
|---|---|
| A1 | **它不是一个"能借来用的 ambient 底座"。** 它是"给 AI agent 用的 computer-use CLI"，只有 observe→act→verify 循环，没有持续观察、没有机会判断、没有治理、没有工件适配、没有持久化。ambient 需要的六件事它一件都不做 |
| A2 | **它正好补上 Tweakie 最硬的缺口 G1/G2**：元素身份与语义动作通道。Tweakie 的 `UiNode` 没有 id、没有可用动作列表，`perform` 只接受坐标——而它把"snapshot 给每个元素一个 ref、按 ref 调 UIA pattern、动作后回读、ref 失效就重建"做成了主线 |
| A3 | **可以直接调用，但都不便宜**：三条路——C FFI（`agent_desktop_ffi.dll`，ABI 7，同进程）、MCP over stdio（`agent-desktop mcp`）、CLI JSON（每次一个进程）。**它没有发布到 crates.io**（`agent-desktop-core` / `agent-desktop-ffi` 均 404），所以"`cargo add` 当库用"不成立 |
| A4 | **推荐：先移植设计（P-1 阶段），FFI 作为可选外部档（P3+ 再评估）。** 理由是 Tweakie 的 Guard、审计、租约必须在自己进程内；把行动权交给一个自带策略引擎、自带状态根、自带 refmap 的外部组件，会和 ADR-0004 直接冲突 |

---

## 1. 项目事实（均为一手核实）

| 项 | 事实 | 来源 |
|---|---|---|
| 定位 | "Computer use CLI for AI agents" | GitHub API `description` |
| License | **Apache-2.0**（fork / 移植 / 静态链接均无传染性问题） | GitHub API `license` |
| 活跃度 | 19,671 star / 1,461 fork / 205 open issues；创建 2026-02-19；最近 push **2026-11-08** | GitHub API |
| 语言 | Rust | GitHub API `language` |
| 版本 | workspace version `1.2.0`；ABI major **7** | `Cargo.toml`；FFI 文档 |
| 工具链 | edition **2024**、rust-version **1.89** | `Cargo.toml` |
| 发布形态 | npm 包 `agent-desktop`（CLI 二进制）+ 共享库；**crates.io 上没有 `agent-desktop-core`，也没有 `agent-desktop-ffi`**（两个都 404） | npm / crates.io API |
| Rust 依赖面 | `clap` `serde` `serde_json` `thiserror` `tracing` `base64` `rustc-hash` `libc` `smallvec` —— 很干净，没有重型 GUI 框架 | `Cargo.toml` |

### 1.1 crate 划分（对 Tweakie 最有参考价值的部分）

```toml
members         = ["crates/core", "crates/macos", "crates/windows", "crates/linux", "crates/ffi", "src"]
default-members = ["crates/core", "crates/macos", "crates/windows", "crates/linux", "src"]
```

| crate | 职责 | 对 Tweakie 的含义 |
|---|---|---|
| `agent-desktop-core` | 平台无关的循环：ref 解析、动作链、校验、策略闸门、trace | **结构上等价于** Tweakie 的 `tweaker` + `engines` 的核心 |
| `agent-desktop-windows` | UIA / MSAA / 物理输入适配 | 等价于 `tweakie-driver-windows` 的**动作面**（Tweakie 这块是空的） |
| `agent-desktop-macos` / `-linux` | AX / AT-SPI | 对应 `tweakie-driver-macos` |
| `agent-desktop-ffi` | C ABI 薄壳（`ad_*`） | 一个"对外暴露"的范式：core 不感知调用方 |
| `src` | CLI 二进制；MCP 也在这里 | 对应 Tweakie 的 `tweakie-mcp-server`（尚未创建） |

> 这个划分和 Tweakie 的分层**同构**（core / per-platform adapter / foreign interface / CLI edge）。差异是：它把"动作"做在 platform adapter 里，而 Tweakie 把动作规划放在 L2/L3（`engines`/`tweaker`）、把平台原语放在 L1（`driver`）。**两种都成立，但 Tweakie 的放法让 Guard 能拦住每一次调用；agent-desktop 的放法让 agent 直接拿到 CLI 的全部权限。**

---

## 2. 它最值钱的三样东西（Tweakie 缺的就是这三样）

### 2.1 元素身份：snapshot → ref

一次 snapshot 读一棵无障碍树，给每个可交互元素一个 **ref**，并存一份 refmap：

```json
{
  "version": "2.6", "ok": true, "command": "snapshot",
  "data": {
    "app": "gnome-calculator",
    "complete": true,
    "ref_count": 40,
    "snapshot_id": "s26u7pv9qta5g4",
    "window": { "id": "w-1.11-org-gnome-Calculator-...", "title": "Calculator" },
    "tree": {
      "role": "window", "name": "Calculator",
      "native_id": { "kind": "ax_identifier", "value": "MathWindow" },
      "children": [ {
        "available_actions": ["Click", "SetFocus"],
        "description": "Clear Display [Escape]",
        "name": "C",
        "native_id": { "kind": "ax_identifier", "value": "calc_clear_button" },
        "ref_id": "@s26u7pv9qta5g4:e6"
      } ]
    }
  }
}
```

四个设计决定，每一个都直接对应 Tweakie 的缺口：

| 设计 | 作用 | Tweakie 现状 |
|---|---|---|
| `ref_id = @<snapshot_id>:<element>` | ref **绑定到一次 snapshot**，天然带版本；跨 snapshot 的旧 ref 直接失效 | `UiNode` 无 id |
| `native_id {kind, value}` | 保留平台原生身份（`ax_identifier` / `automation_id` / `runtime_id`），可跨 snapshot 做**重定位** | 只有 `platform_role` 字符串 |
| `available_actions` | 每个元素自报"我能被 Click / SetFocus"，**不用猜 pattern** | 无 |
| `window.id = w-<hwnd>` | 元素归属窗口，可校验"目标还在不在同一个窗口/文档" | 无 |

**ref 的失效语义是显式的**：`STALE_REF`（snapshot 过期）、`AMBIGUOUS_TARGET`（定位到多个）、`WINDOW_NOT_FOUND`。Tweakie 的 `IssueKind` 里目前没有任何一个能表达这三件事——最接近的只有 `Failed`。

### 2.2 档位：`ChainRung { requires_headed }`

以下源码细节来自对上游 `crates/windows/src/actions/`（`chain.rs`、`dispatch.rs`、`value_write.rs`、`focus.rs`）的核对记录；本次未重读源码，统一标注 `[未核实]`：

- 一个动作不是"一次调用"，而是一条**档链**：`click` = `InvokePattern.Invoke` → `LegacyIAccessible.DoDefaultAction`（MSAA 桥）。
- 每一档自带 `requires_headed: bool`；闸门只有一句 `rung_allowed = !requires_headed || is_headed`。
- 所以"能不能后台"是**档级属性**，不是动作级、也不是 API 家族级。
- `SetFocus` 只有 headed 一档，理由写在源码注释里：UIA `SetFocus` 会移动桌面前台窗口 → `POLICY_DENIED`。

**这一条说明 Tweakie 现有的 `ActMode::Inline | Background` 不足以表达档级差异。** 二值枚举表达不了"同一个动作，第一档能后台、第二档不能"；采用结论不是删掉它，而是保留 `ActMode` 作为"用户意图"，另加档级的 `Placement`（架构 D2、ADR-0011）。

### 2.3 交付事实：不是布尔，是五态

它的 `DeliveryOutcome` 按五档分（`NotDelivered` / `SatisfiedNoDelivery` / `DeliveredVerified` / `DeliveredUnverified` / `DeliveredUnobserved`）`[未核实]`。本次直接核实到的相关事实是：动作后有回读验证，ref 动作与 CLI 共享同一套 actionability 检查与交互策略。

Tweakie 的 `ActionOutcome::Done { verified: bool }` 是二值，装不下"改了但没证实"和"改了但不能读（密码框）"。这不是命名问题——把 `Unverified` 并入 `true` 会**谎报**，并入 `false` 会**重复写入**。

---

## 3. 四种接入形态（能不能"直接调用"）

### 3.1 形态对比

| 形态 | 具体接口 | 进程边界 | 集成成本 | 关键约束 |
|---|---|---|---|---|
| **C FFI** | `agent_desktop_ffi.dll`；头文件 `crates/ffi/include/agent_desktop.h`；`ad_init(AD_ABI_VERSION_MAJOR)` 后调 `ad_*` | **同进程** | 中—高：要自己构建 DLL、随包分发、绑定生成、ABI 版本门禁 | ABI major 7；`ad_execute_ref_action_exact_with_policy` 与 `ad_resolve_element_exact` 在 ABI 7 已 **fail closed**（`AD_RESULT_ERR_ACTION_NOT_SUPPORTED`）；ABI 无 window id、无 skeleton、无 `--root` drill-down |
| **MCP / stdio** | `agent-desktop mcp`；工具名 `desktop_<command>`（连字符转下划线），如 `desktop_snapshot` / `desktop_list_windows` / `desktop_session_start` | 子进程 | 低：写一个 MCP client | 最多 8 并发；单条消息 ≤ 4 MiB；工具不能传全局 flag（`--session` / `--headed` 只能在服务端命令行给）；取消发 `SIGTERM` |
| **CLI / JSON** | `agent-desktop snapshot --app X -i` 等；返回统一 JSON envelope | 每调用一个进程 | 最低 | 每次进程启动开销；状态靠 `AGENT_DESKTOP_HOME` + `AGENT_DESKTOP_SESSION` 环境变量 |
| **源码 vendoring** | Apache-2.0 允许 fork / 内联 `crates/core` + `crates/windows` | 同进程 | 高：要跟上游漂移 | edition 2024 / rust 1.89 与 Tweakie 的 1.88 需要对齐；上游 205 个 open issue 会变成自己的 backlog |

### 3.2 为什么"`cargo add` 当库用"不成立

`agent-desktop-core` 与 `agent-desktop-ffi` 在 crates.io 都是 404。它们只以 `path = "crates/core"` 的 workspace 成员存在。所以想当 Rust 库用，只有两条路：

1. `agent-desktop-core = { git = "https://github.com/vercel-labs/agent-desktop" }` —— 能编过，但它是个**内部 crate，无稳定性承诺**（workspace version 1.2.0，ABI 已经到 7，意味着接口改过 7 次大版本）；
2. vendoring 源码到自己仓库。

两条路都会把 Tweakie 的 `make layers` 分层检查变成"多了一个不受自己控制的 L1"。

### 3.3 一个容易忽略的共享状态冲突

FFI 文档明确写了两件事：

- `ad_snapshot` 把 refmap 写到**同一个 state root**，ref 是 qualified 的，`ad_execute_by_ref` **严格解析**；
- ref 动作与 CLI **共享同一把跨进程输入锁**，所以同一个用户的 CLI 调用与库调用会**串行**。

含义：如果 Tweakie 内嵌它的 FFI，同时又允许用户在终端里跑 `agent-desktop`，两者的 ref 与输入锁会互相干扰；而 Tweakie 自己的 `Recorder` 也在监听输入（`watch_input`）。**三套输入观察 + 一套全局输入锁**会形成一个很难调试的耦合。

---

## 4. Windows headless 能力矩阵（一手核实，官方文档）

| 组 | 可 headless | 需 `--headed` | 失败或不可用 |
|---|---|---|---|
| 观察 | `snapshot` `find` `get` `is` `screenshot` `list-surfaces` `list-displays` | — | — |
| ref 动作 | `click` `set-value` `clear` `select` `toggle` `check` `uncheck` `expand` `collapse` `scroll` `scroll-to` | `right-click` `type` `focus` | headless 的 `right-click` / `type` → `POLICY_DENIED`（写文本用 `set-value`） |
| 多击/指针 | — | `double-click` `triple-click` `hover` `drag` `mouse-click` `mouse-move` `mouse-wheel` | headless → `POLICY_DENIED` |
| 键盘 | `press` | 跨应用 scoped `press --app` | 危险快捷键（`alt+f4` `win+l` `ctrl+shift+esc` …）不加 `--force` 拒绝 |
| 应用/窗口 | `launch` `close-app` `list-windows` `list-apps` `focus-window` `resize-window` `move-window` `minimize` `maximize` `restore` | — | 受保护镜像 `close-app` → `INVALID_ARGS` |
| 剪贴板 | `clipboard-get/set/clear` | — | — |
| 通知 | `list-notifications`（Action Center 打开时） | 中心关闭时的列出；所有 dismiss/action | 关闭时 headless → `POLICY_DENIED` |
| Shell 面 | `snapshot --surface KIND`（面已存在） | `open-system-surface`（start-menu / taskbar / system-tray / action-center） | `quick-settings` → `INVALID_ARGS` |

### 4.1 四条对 Tweakie 设计有直接约束的事实

1. **`set-value` 是后台写文本的正解，`type` 必抢前台。** 与 [架构 v2](2026-11-09-02-architecture-v2.md) §5.2 的三条红线完全一致，现在有第二份独立实现作证。
2. **最小化 ≠ 不可读，而是不可定位、不可动作**：元素仍在，但全部报 `offscreen`；解法是 `restore`（属 `Visible`），**不是** `focus-window`（抢前台）。
3. **UIPI 会拦"能读不能写"**：高完整性进程可读不可驱动，返回 `PERM_DENIED` + `E_ACCESSDENIED`。→ placement 探测必须**区分读与写**。
4. **Chromium 138+ 冷启动要 10–25 s 才有完整 UIA 树**，第一次读只拿到很小一部分。→ ambient 若要在浏览器里做工件读取，必须有"树未就绪"的等待与降级，不能把"空树"当成"空页面"。

---

## 5. 它没有做什么（= ambient 必须自己做的）

| 能力 | agent-desktop | Tweakie 现状 | 结论 |
|---|---|---|---|
| 持续观察 / 环缓冲 / 事件轨 | 无（每次 snapshot 是一次性按需） | `Recorder` 已实装 | **Tweakie 更强**，不要换 |
| 隐私分级、allowlist、pause | 无（只有 UIPI 完整性） | `CapturePolicy` + `capture_pause` + deny list | **Tweakie 更强** |
| 机会判断 / 提案 / 注意力预算 | 无 | 无 | 都要新建，它可以忽略 |
| Guard / 授权 / 审计 / 撤销 | 只有"交互策略"与危险键拒绝，无审计、无 undo | `guard` facade 空 | 都要新建；**不能把 Tweakie 的 Guard 让给外部组件** |
| 工件适配（Word/Excel/邮件/DOM） | 无（只有 UIA 通用树 + clipboard） | 无（`ambient-annotator` 有 Word） | 都要新建 |
| 持久化 / 记忆 | 只有 refmap 与 trace 落盘 | history + evidence cache | **Tweakie 更强** |
| 模型 / 推理 | 无（它假设 agent 在外面） | `inference` + `agent-bridge` | **Tweakie 更强** |
| 语义动作覆盖 | **强**：11 个 headless ref 动作 + MSAA 回退 | **零**（`perform` Unsupported） | **它更强** |
| 元素身份 | **强**：ref + native_id + available_actions | 无 | **它更强** |
| 多平台 | Win / macOS AX / Linux AT-SPI | Win / macOS（动作面均空） | 它更全 |

**一句话：它是一个优秀的"手"，但没有"眼睛的记忆"、"判断"和"刹车"。Tweakie 有眼睛的记忆、有刹车的位置（没装）、没有手。**

---

## 6. 三分类结论

### ① 可以直接当依赖复用 —— **没有**

理由：

- 未发布到 crates.io（`agent-desktop-core` / `-ffi` 均 404），只能 git 依赖或 vendoring，无稳定性承诺（ABI 已到 7）；
- 它是**一个完整的 CLI 应用**，不是"零件库"：接入它等于接入它整套状态根、会话、refmap、输入锁与交互策略；
- 与 Tweakie 的分层规则（`make layers` 只认自己表里的 crate）和 ADR-0004（行动必须过 Tweakie 的 Guard）直接冲突。

**特例**：如果你只想让**外部 agent**（DSH/PPMA/Claude Code）具备 computer use，而 Tweakie 不参与，那 `agent-desktop mcp` 是现成方案——但那是"用别人的手"，与 Tweakie 的架构无关。

### ② 可以移植 / fork 其实现 —— **三处值得，但都要改写**

| 移植项 | 移植到哪里 | 为什么值得 | 改写要点 |
|---|---|---|---|
| **元素身份模型**（`ref` + `native_id` + `available_actions` + 窗口归属） | `tweakie-driver` 的 `UiNode` 与新增 `UiRef` | 这是 G1，一切行动的前提 | 不要照抄字符串 ref；用 `(window_id, native_id, generation)` 结构体，generation 跟 `CapturePolicy` 的 revision 对齐；`available_actions` 归一化成 Tweakie 自己的 `UiAction` 枚举，不要把平台名泄进 contracts |
| **档位模型**（`ChainRung{placement, requires_headed}` + 逐档探测） | `tweakie-contracts` 的 `SemanticAction` + `tweakie-engines` 的 UIA engine | 这是"不打断优先"唯一可落地的形状 | 把 `requires_headed: bool` 升级成 `Placement` 四态（Tweakie 已有更细的设计）；探测结果按 `(app, app_version, action, dpi)` 建本地能力表 |
| **交付事实五态 + 失效原因** | `tweakie-contracts` 的 `Delivery` / `ActionOutcome` / `IssueKind` | 保证"已送达不重试"、"不确定就停" | 与现有 `Done{rung,verified}` 做迁移（见架构 v2 §4）；新增 `IssueKind::{StaleRef, AmbiguousTarget, WindowNotFound}` |

**不建议移植**：它的 CLI 结构、MCP server 实现、trace 格式、PowerShell 兼容层——这些是它作为独立产品的壳，Tweakie 有自己的 edge。

### ③ 只能借鉴设计思想 —— **四条**

| 思想 | 出处 | 在 Tweakie 里怎么用 |
|---|---|---|
| **observe → act → verify 是不可分割的一次调用** | 整个产品结构 | 已体现为 [架构 v2](2026-11-09-02-architecture-v2.md) §5.3 的执行管线；要把它写进 `ActionPlan` 的契约，而不是靠调用方自觉 |
| **skeleton + drill-down**：先给浅树（`children_count`），再按 `--root` 钻取 | `/desktop/skeleton-and-drill-down` | **直接对应 Tweakie 的 `context.expand(handle)`**。这是同一个思想在两个产品里的独立收敛——可以作为证据，说明 evidence handle + 按需展开是对的 |
| **shell surfaces 是一等公民**（start-menu / taskbar / system-tray / action-center） | `/desktop/surfaces` | ambient 若要做"系统级知道你在干什么"，托盘/开始菜单也是场景；Tweakie 目前完全没有这个概念 |
| **"把服务当作用户的 shell"的安全声明** | MCP 文档 Security 节 | 这句话应该被 Tweakie 的 `tweakie-mcp-server` 设计直接引用：暴露行动能力 = 暴露一个 shell，必须默认只读 |

---

## 7. 推荐方案

### 7.1 决策

| # | 决策 | 阶段 |
|---|---|---|
| **AD-1** | **移植 G1（元素身份）与 G2（档位 + 语义动作通道）到 Tweakie 自己的 driver/engines，不引入外部进程或 C ABI 依赖。** 这是唯一能让 Guard 拦住每次调用的方案 | P-1（立即） |
| **AD-2** | **不把 agent-desktop 作为 ambient 的观察源。** 观察用 Tweakie 自己的 `Recorder`（有隐私分级、pause、deny list，能力更强） | 长期 |
| **AD-3** | **把 agent-desktop 作为"评测对照"**：用它的 `snapshot` 输出与 Tweakie 的 `ui_tree` 对同一窗口做 diff，作为 driver 动作面的回归证据。零集成成本，只需开发期用它 | P-1 |
| **AD-4** | **FFI 作为可选的"外部动作档"（external rung），推迟到 P3 之后**；前提是出现 Tweakie 自己的 UIA 覆盖不到的 app，且用户显式授权。接入形态选 **FFI**（同进程、低延迟），不选 MCP/CLI（子进程开销 + 状态根冲突） | P3+，条件触发 |
| **AD-5** | 若最终决定接入 FFI，**必须先写 ADR**：说明为什么 Tweakie 自己的 UIA 引擎不够、Guard 如何覆盖外部调用、两个策略引擎冲突如何裁决、ABI 版本升级策略 | 决策时 |

### 7.2 为什么不选"现在就 FFI 接进来"

1. **它没有发布产物**：Windows DLL 需要自己构建（`release-ffi` profile，`panic = "unwind"`），Tweakie 的 CI 是自托管 runner，且 `make check` 刻意不依赖 cargo —— 引入一个"必须先构建的原生二进制"会破坏这个约定。
2. **ABI 7 已经在收缩**：`ad_execute_ref_action_exact_with_policy` 与 `ad_resolve_element_exact` 在 ABI 7 变成 fail closed，说明作者正在收回"细粒度策略"的暴露面。把 Tweakie 的策略建立在别人正在收窄的接口上，是负债。
3. **两套策略引擎必然打架**：它的交互策略（危险键、`--force`、headless 闸门）与 Tweakie 的 Guard（grants、confirm、budget、audit、lease）职责重叠但语义不同。裁决规则写不出来，就不要引入。
4. **G1/G2 的真实工作量被高估了**：Tweakie 的 Windows driver 已经有可用的 UIA 树读取（`ui_tree`，`driver-windows/src/lib.rs:149`，含 `uia.rs` 631 行的树遍历）。缺的是"给元素加身份 + 调 pattern"，不是"从零写 UIA"。移植设计 + 自己实现，比接 ABI 更快也更可控。

### 7.3 什么时候重新评估

满足**任一条**即重新开评估：

- Tweakie 的 UIA engine 在 ≥3 个目标 app 上被实测证明覆盖不足（例如自绘控件、Canvas、游戏 UI）；
- agent-desktop 发布到 crates.io 并给出 semver 稳定性承诺；
- Tweakie 需要支持 Linux（它的 AT-SPI 实现比自研便宜得多）；
- 需要"shell surfaces"（开始菜单/任务栏/通知中心）而自研成本过高。

---

## 8. 风险与成本（如果将来接入）

| 风险 | 说明 | 缓解 |
|---|---|---|
| 状态根冲突 | refmap 落在 `AGENT_DESKTOP_HOME`；Tweakie 的会话切换需要同步它的 session | 每次 Tweakie 会话用一个独立 state root + 独立 session id，会话结束即删 |
| 输入锁串行 | 它与 CLI 共享跨进程输入锁；Tweakie 的 `Recorder` 也在观察输入 | 只在 `RealInput` 档使用；`Background` 档优先走自有 UIA engine |
| 二进制分发 | 未签名 DLL 在 Windows 上可能被 SmartScreen/AV 拦（它自己的二进制也有这个问题） | 随 Tweakie 一起签名；校验 SHA-256 |
| ABI 漂移 | major 已到 7 | 钉死 minor，`ad_init` 校验失败即降级为"无外部档" |
| 两套审计 | 它的 trace 与 Tweakie 的 audit 各记一份 | Tweakie 的 audit 为准；它的 trace 只作调试附件，不入用户可见审计 |
| 权限越界 | MCP 文档自己写："treat the server like a shell for the signed-in user" | 若走 MCP，只能暴露给已授权的外部宿主，且只读优先 |

---

## 9. 参考

- 仓库：<https://github.com/vercel-labs/agent-desktop>
- 文档首页：<https://agent-browser.dev/desktop>
- Windows 平台（headless 矩阵、UIPI、最小化、Chromium）：<https://agent-browser.dev/desktop/platforms/windows>
- Snapshots and refs（ref 与 JSON envelope）：<https://agent-browser.dev/desktop/snapshots-and-refs>
- C library / FFI（`ad_*`、ABI 7）：<https://agent-browser.dev/desktop/ffi>
- MCP（`desktop_*` 工具映射、并发与限额）：<https://agent-browser.dev/desktop/guides/mcp>
- Skeleton and drill-down：<https://agent-browser.dev/desktop/skeleton-and-drill-down>
- Surfaces：<https://agent-browser.dev/desktop/surfaces>
- Errors and recovery：<https://agent-browser.dev/desktop/errors-and-recovery>
- npm：<https://www.npmjs.com/package/agent-desktop>
