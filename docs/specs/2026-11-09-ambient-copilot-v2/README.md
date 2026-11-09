# Tweakie Ambient Copilot · 架构 v2（2026-11-09）

> 这一版不是"再写一遍架构"，而是**先把地基校正，再往上设计**。
> 校正的意思是：先逐 crate 核对代码实际建到哪一步，再谈模块、契约与排期。核对后发现的问题只有一类——**对"现有代码已有什么"的系统性高估**，它把整个起点推后了一个阶段。其余设计判断大体成立，只需要重新排序并改契约形状。

---

## 0. 六条结论（先看这个）

| # | 结论 |
|---|---|
| **1** | **现状是"一只眼睛、没有手、没有刹车"。** 观察与组装是真的（`recorder` 3,752 行、`hunter` 3,875 行、`inference` 1,116 行，都有测试）；行动是零（`engines` 55 + `tweaker` 119 + `guard` 52 = 226 行 facade，全部返回 `Unsupported`） |
| **2** | **最硬的缺口不在 ambient，在 L1 的 driver。** `UiNode` 没有稳定 id、没有可用动作列表、没有窗口归属；`InputAction` 只有坐标点击；`perform` 在 Windows 是 `Unsupported`。不解决这两条，"通知 → 选项 → **行动**"的第三个动词没有落点 |
| **3** | **原排期缺一个前置阶段。** P0 被当成起点，但它假设执行面已存在。正确顺序是 **P-1 地基（元素身份 + 语义动作 + Guard）→ P2 执行骨架 → P3 适配器**；P0/P1（只读 + 通知 + 影子）是独立支线，可以并行 |
| **4** | **ambient 的 12 个 port 里 10 个今天就有底座或可移植原型（4 实装 + 6 部分）。** 所以"只读 + 通知 + 影子模式"**不必**等行动面——只要把"行动选项"降级成"手动步骤卡片"这条路径实现掉 |
| **5** | **agent-desktop 可移植的价值远大于可直接调用的价值。** 它正好补上缺口 2（元素身份 + 档位），但**没有发布到 crates.io**，且自带策略引擎与状态根，与 ADR-0004 冲突。结论：先移植设计，FFI 留作 P3+ 的条件触发项 |
| **6** | **行动有三条来路，一条管线。** 主动提案（系统发起）、直接命令（用户发起）、agent `act`（模型发起）——三者只在"意图由谁授权"上不同，**都要过同一道 Guard**。命令不绕过任何闸，键鼠注入作为第 ⑥ 档始终保留 |

---

## 1. 文档地图

| 文件 | 是什么 | 什么时候读 |
|---|---|---|
| 本文件 | 索引 + 结论 + 修订对照 | 现在 |
| [`2026-11-09-00-as-is-baseline.md`](2026-11-09-00-as-is-baseline.md) | **现状基线**：每个 crate 的真实成熟度、契约全集、驱动能力面、四条链路的完成度，全部带 `文件:行` 证据 | 做任何判断之前 |
| [`2026-11-09-01-agent-desktop-reuse.md`](2026-11-09-01-agent-desktop-reuse.md) | **`vercel-labs/agent-desktop` 评估**：四种接入形态对比、Windows headless 矩阵、三分类结论（可依赖 / 可移植 / 只借鉴） | 讨论"能不能直接用它"时 |
| [`2026-11-09-02-architecture-v2.md`](2026-11-09-02-architecture-v2.md) | **后续架构**：七条决策、分层与 crate 规划、契约演进与迁移表、动作面设计、P-1→P4 阶段、十条边界法则、ADR 清单 | 设计评审、排期 |
| [`2026-11-09-03-adr-review.md`](2026-11-09-03-adr-review.md) | **ADR 复核与落库建议**：原 6 份（0001–0006）的复核、新增 9 份的依赖顺序与接受批次 | 决策评审、落库 |
| [`2026-11-09-04-diagram-plan.md`](2026-11-09-04-diagram-plan.md) | **图清单**：每张图回答什么问题、给谁看、依据是什么、多少元素、校验结果 | 看图之前/之后 |
| [`diagrams/`](diagrams/) | 7 张图，`.drawio`（可编辑）+ `.png`（预览）成对 | 汇报、评审 |
| [`2026-11-09-05-plan.md`](2026-11-09-05-plan.md) | **详细后续计划**：P-1→P4 逐任务拆解、出口 use case、风险登记表、度量看板、第一个两周的日程 | 排期、开工 |
| [`2026-11-09-06-vision.md`](2026-11-09-06-vision.md) | **畅想**：设计完成后能干什么，10 个场景族 + 3 个标志性体验 + 反场景 + 12 个更远的想象 | 对外讲、找方向 |
| [`docs/adr/`](../../adr/) | **新增 ADR（0007–0015，Proposed）**：已按仓库格式落在 `docs/adr/`，与本文档集同批提交 | 决策评审 |

> 本包是 ambient copilot 设计的 v2；v1 草案没有随本 PR 引入。与本仓库其他文档冲突时，先按本包的设计判断评审，是否落地由 ADR 流程决定（对照见 §3）。

---

## 2. 图

### 2.1 现状：观察是真的，行动是零

![现状 as-is](diagrams/01-as-is-today.png)

红色 = 边界已声明但方法一律返回 `Unsupported`。三个红色 crate 加起来 226 行。

### 2.2 目标：六层、两条回路、一个内核

![目标 to-be](diagrams/02-to-be-layers.png)

### 2.3 关键路径：P-1 在 P0 前面

![路线图](diagrams/05-roadmap.png)

### 2.4 其余四张

| 图 | 一句话 |
|---|---|
| [`02b-two-loops`](diagrams/02b-two-loops.png) | 两条回路共用一个内核，**互不调用**；Proposal 只向上返回，由 Router 路由 |
| [`03-crate-deps`](diagrams/03-crate-deps.png) | 三个新 crate 的依赖面压到最窄；12 个 port 今天谁实现了 |
| [`04-action-plane`](diagrams/04-action-plane.png) | 六道闸 + 六档链；**能不能后台是档级属性** |
| [`06-sequence-word-comment`](diagrams/06-sequence-word-comment.png) | Word 写批注端到端：后台、可验证、可撤销 |

---

## 3. 七处实质判断

这几条与"直觉做法"分歧最大，也是评审最该盯的地方：

| # | 判断 | 为什么 |
|---|---|---|
| 1 | **P-1 前插到 P0 之前** | `engines`/`tweaker`/`guard` 都是 facade，行动面为 0；P0 的前提是"手"已经存在 |
| 2 | **`ActionOutcome` 改五态 `Delivery`** | 二值装不下"送达但未证实"与"送达但不可读"；并进 `true` 会谎报，并进 `false` 会重复写入 |
| 3 | **`Placement` 落到 step/rung，`ActMode` 收窄为「用户意图」** | 同一个"把文字放进输入框"，`set-value` 能后台、`type` 必抢前台 |
| 4 | **元素身份下沉到 driver** | `UiNode` 无 id / 无可用动作 / 无窗口归属；坐标 TTL 只有一帧，动作无法表达 |
| 5 | **键鼠注入保留为一等通道** | 自绘控件、canvas、游戏只有它；`only_real_input` 是合法能力状态，不是降级失败 |
| 6 | **命令是第三类行动来源** | 只有"提案 → 选择"时，用户无法表达"我现在就要做"；但命令不绕过任何闸 |
| 7 | **不引入外部 computer-use 运行时** | 未发布到 crates.io、ABI 正在收窄、两套策略引擎会打架 |

---

## 4. 三个新 crate（一句话各一条）

| crate | 层 | 一句话 | 依赖白名单 |
|---|---|---|---|
| `tweakie-artifacts` | L2 | 只读工件（A1–A4）：Word/UIA 文本、DOM、代码；**没有写句柄** | `contracts` `common` `driver` |
| `tweakie-rules` | L2 | 确定性检测器，**纯函数**，可穷尽单测 | `contracts` `common` |
| `tweakie-ambient` | L3 | episode / 任务 / drift / 机会 / 干预 / 提案 / 反馈；**只依赖 trait** | `contracts` `common` |

---

## 5. 如何验证这些结论

```bash
# 在仓库根目录运行
cargo tree -p tweakie-tweaker            # 依赖面
make layers                              # 分层与 facade 规则
cargo run -p tweakie-probe               # 驱动实际抓到了什么
```

- 统计口径：`crates/*/src/**/*.rs` 行数（含测试），2026-11-09
- 三个 facade 的空壳可以直接打开看：`crates/tweakie-guard/src/api.rs`、`crates/tweakie-engines/src/api.rs`、`crates/tweakie-tweaker/src/api.rs`
- 图可重建：`cd docs/specs/2026-11-09-ambient-copilot-v2/diagrams && python build.py`（依赖 Python 3 + Pillow）

---

## 6. 待拍板（按紧急度）

| # | 问题 | 建议 |
|---|---|---|
| Q1 | 先把 ADR-0004 从 Proposed 转 Accepted？ | **是**。它约束的代码下周就要开始写。操作步骤见 [`2026-11-09-03-adr-review.md`](2026-11-09-03-adr-review.md) §4 |
| Q2 | P-1 与 P0 并行，还是串行？ | 并行（两条支线只通过 contracts 耦合） |
| Q3 | `UiRef` 用结构体还是字符串？ | 结构体 `{window, native_id, generation}`；字符串是 CLI 传参的产物 |
| Q4 | Word 读写一起提前，还是先只读？ | 读进 P0，写进 P3（写要有 Guard） |
| Q5 | 要不要现在接 agent-desktop？ | 不接；先移植设计，FFI 留作条件触发 |
| Q6 | `tweakie-mcp-server` 暴露到哪一层？ | 只读优先；行动必须过 Guard 且每次确认 |

---

## 7. 文件说明

```
docs/specs/2026-11-09-ambient-copilot-v2/
├── README.md                             本文件
├── 2026-11-09-00-as-is-baseline.md       现状基线（证据密集）
├── 2026-11-09-01-agent-desktop-reuse.md  agent-desktop 评估
├── 2026-11-09-02-architecture-v2.md      后续架构（主文档）
├── 2026-11-09-03-adr-review.md           ADR 复核与落库建议
├── 2026-11-09-04-diagram-plan.md         图清单与视觉约定
├── 2026-11-09-05-plan.md                 详细后续计划（P-1→P4）
├── 2026-11-09-06-vision.md               畅想与场景
└── diagrams/
    ├── build.py                          布局数据 → drawio + png（同一份数据）
    ├── 01-as-is-today.{drawio,png}
    ├── 02-to-be-layers.{drawio,png}
    ├── 02b-two-loops.{drawio,png}
    ├── 03-crate-deps.{drawio,png}
    ├── 04-action-plane.{drawio,png}
    ├── 05-roadmap.{drawio,png}
    └── 06-sequence-word-comment.{drawio,png}

docs/adr/
├── README.md                             ADR 索引（已加 0007–0015）
└── 0007…0015-*.md                        新增 9 份，Status: Proposed
```

所有 `.drawio` 已通过生成侧的结构校验（7/7；`validate-drawio.py` 未随本包纳入仓库）。
