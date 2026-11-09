# ADR-0014: 不引入外部 computer-use 运行时作为依赖

- Status: Proposed
- Date: 2026-11-09
- 关联：ADR-0004（`act` 是唯一行动入口）、ADR-0012（元素身份）、ADR-0013（交付事实）
- 评估对象：[`vercel-labs/agent-desktop`](https://github.com/vercel-labs/agent-desktop)（Apache-2.0，Rust，19.7k star，2026-11-08 有推送）
- 评估记录：`../specs/2026-11-09-ambient-copilot-v2/2026-11-09-01-agent-desktop-reuse.md`

## Context

Tweakie 缺"手"：元素不可寻址、无语义动作通道、`guard`/`engines`/`tweaker` 三个 facade 合计 226 行且一律返回 `Unsupported`。

与此同时，`agent-desktop` 已经把这件事做成了产品：`snapshot` 给每个元素一个 ref、按 ref 调 UIA pattern、动作后回读、ref 失效重建；Windows 上 11 个 headless ref 动作（`click`/`set-value`/`clear`/`select`/`toggle`/`check`/`uncheck`/`expand`/`collapse`/`scroll`/`scroll-to`），并明确 `type` 与 `focus` 需要 `--headed`。它有三种调用面：C FFI（`agent_desktop_ffi.dll`，ABI major 7）、MCP over stdio（`desktop_*` 工具）、CLI JSON。

看起来"直接接进来"能省掉 P-1 的大部分工作。但有四条硬事实否掉了这条路：

1. **没有发布产物。** `agent-desktop-core` 与 `agent-desktop-ffi` 在 crates.io 都是 404，只以 workspace 内的 path 依赖存在。想当库用只能 git 依赖或 vendoring，且无稳定性承诺（ABI 已到 7）。
2. **ABI 正在收窄。** ABI 7 让 `ad_execute_ref_action_exact_with_policy` 与 `ad_resolve_element_exact` 变成 fail closed（`AD_RESULT_ERR_ACTION_NOT_SUPPORTED`），说明作者正在收回细粒度策略的暴露面。把 Tweakie 的策略建立在别人正在收窄的接口上，是负债。
3. **两套策略引擎必然打架。** 它有交互策略（危险键、`--force`、headless 闸门），Tweakie 有 Guard（grants、确认、预算、审计、租约）。职责重叠但语义不同，裁决规则写不出来。
4. **状态与输入锁会冲突。** 它的 refmap 落在 `AGENT_DESKTOP_HOME`，且与 CLI 共享同一把**跨进程输入锁**；而 Tweakie 的 `Recorder` 也在监听输入（`watch_input`）。三套输入观察 + 一把全局锁，很难调试。

还有一条正面理由：Tweakie 的 Windows driver 已经有可用的 UIA 树读取（`ui_tree`，`uia.rs` 631 行）。缺的是"给元素加身份 + 调 pattern"，不是"从零写 UIA"。

## Decision

- **不把 `agent-desktop`（或同类外部 computer-use 运行时）作为 Tweakie 的运行时依赖**，无论是 FFI、MCP 子进程还是 CLI 调用。
- **移植其设计，不移植其运行时**：
  - 元素身份模型（ref / `native_id` / `available_actions` / 窗口归属）→ ADR-0012
  - 档位模型（`ChainRung { requires_headed }` → `Placement` 四态）→ ADR-0011
  - 交付事实五态 + 失效原因（`STALE_REF` / `AMBIGUOUS_TARGET` / `WINDOW_NOT_FOUND`）→ ADR-0013
- **允许把它用作开发期评测对照**：对同一窗口比较它的 `snapshot` 与 Tweakie 的 `ui_tree`，作为 driver 动作面的回归证据。零集成成本。
- **重新评估的触发条件**（满足任一条则重开本 ADR）：
  1. 自研 UIA 引擎在 ≥3 个目标应用上被实测证明覆盖不足（自绘控件、Canvas、游戏 UI）；
  2. 它发布到 crates.io 并给出 semver 稳定性承诺；
  3. Tweakie 需要支持 Linux（其 AT-SPI 实现比自研便宜得多）；
  4. 需要 shell surfaces（开始菜单 / 任务栏 / 通知中心 / Action Center）而自研成本过高。
- **若将来接入，必须先写新 ADR**，且必须回答：为什么自有引擎不够、Guard 如何覆盖外部调用、两个策略引擎的裁决规则、ABI 版本钉死与 `ad_init` 失败时的降级路径。

## Consequences

- P-1 的成本由 Tweakie 自己承担：元素身份、UIA pattern 引擎、MSAA 回退、Guard 四闸。这是本 ADR 最主要的代价，也是唯一的"不利后果"。
- 换来的是：**单一策略引擎、单一审计日志、单一输入观察者**。ADR-0004 的"Guard 不可绕过"成立，不需要为外部组件开例外。
- 产品上仍可用 `agent-desktop`：如果目标只是"让外部 agent（DSH/PPMA/Claude Code）具备 computer use，而 Tweakie 不参与"，`agent-desktop mcp` 是现成方案。那是"用别人的手"，与 Tweakie 自身架构无关，不违反本 ADR。
- 本 ADR 是一份"决定不做"的记录。它的价值在于：当有人问"为什么不直接用 agent-desktop"时，答案不是"没想过"，而是四条具体理由 + 四个重新评估的条件。
- 若触发条件成立，本 ADR 被新 ADR 取代，标记 `Superseded by ADR-NNNN`。
