# Plan: 上下文供给 v2 施工顺序（#297）

- Status: Proposed（S0-1 的 §3.0 裁决与 §11 默认值已于 2026-11-20 落定；待 PR #298 合并）
- Date: 2026-11-19（v3，按两份外部评审与代码核验重写）
- Spec: [2026-11-18-context-supply.md](../specs/2026-11-18-context-supply.md)（冲突时以 spec 为准）
- Tracking: [#297](https://github.com/Jianyu010/tweakie/issues/297)

> **这份文档是什么。** 设计文档（下称"spec"）回答"做什么、为什么"；这一份只回答**"先做哪一步、每一步做什么、怎么算做完"**。
> 两者冲突时**以 spec 为准**，本文只负责顺序与切分。
>
> **不重复的内容。** 数字、权衡、被否决的方案、ADR 依据都在 spec 里，本文只引用节号。
>
> **基线。** 代码以 `main` @ `f56c6fd`（#306 合并后）为准；行号对应这个 commit，与 spec 一致。

---

## 0. 摘要

spec §9 是一张 9 行的迁移表（含两个"已完成"行），粒度是"阶段"。要施工必须再切一层：

**7 个阶段、29 个可独立合并的步、3 个可发布里程碑**（S7/S8 后置，另计 2 步）。

每一步的定义：

| 约束 | 含义 |
|---|---|
| 一个 PR 能合完 | 不跨 crate 大改，diff 控制在评审得动的大小 |
| 能单独回退 | 有开关或纯新增，`git revert` 不牵连下一步 |
| 有独立验收 | 验收是**可测的数**，不是"看起来对了" |
| 前置明确 | 写清"什么时候可以开始" |

---

## 1. 依赖关系

`S1`（契约）和 `S2`（唤醒）改的文件几乎不重叠，可以两条线并行：

```
S0 冻结规格 ─┬─> S1 立契约 ─┬─> S3 正文进载荷 ─> S4 A/B/C/D 闸门 ─> S5 正文环+删帧 ─> S6 判读 ─> S7 拆进程
              │              │
              └─> S2 把灯关掉 ┘（并行）                        └─> S8 气泡→对话
```

三条精确的顺序规则（v2 稿写得太粗，评审指出后拆开）：

1. **"S5-3 之前必须完成 S4-3"**——闸门不过，不许给帧轨装闸、更不许动默认。S5-1/S5-2（正文环）只依赖 S1-1，可以先行；被闸门挡住的是 S5-3 及以后。
2. **S3-5（装配）依赖 S0-1 的 §3.0 读取时序裁决**——**已于 2026-11-20 裁决**：freeze 时在 UI 出现前采样 `ReaderContext`，面板聚焦前发起正文读，提交时 join 在途读（spec §3.0）。前置解除，S3-5a 可按此开工。
3. **S5-6（删码）依赖 S5-5 连续两个版本达标**——灰度纪律，不是技术判断。

---

## 2. 三个里程碑

| 里程碑 | 包含 | 达成后用户能看到什么 | 达成后我们能量什么 |
|---|---|---|---|
| **M1 不打扰的底座** | S0 + S1 + S2 | 什么都没变 | **忙轮询 67/s → 0**；计划唤醒 ≤4/s（删帧前）；契约就位 |
| **M2 正文优先** | S3 + S4 + S5 | 回答更准、更认"刚才那页" | tokens/轮 中位 ≤2.5k；**帧轨默认已切 Text（S5-4），Legacy 留作回退；删码（S5-6）在 M2 之后** |
| **M3 会看场合的猫** | S6 | 猫开始主动说话，且很少烦人 | 判读 ≤10k/h；沉默率 85–95%（spec §12） |

三条判断：

1. **M1 是唯一能单独发布的**。它不改善体验，只还资源债；但忙轮询不归零，`S3` 的"freeze 后并行读正文"就没有预算可用（spec §7 的 150 ms p95 是拿现有峰值算的，不是拿空转算的）。
2. **M2 是主线**。它同时兑现两条硬要求（少占资源、少花 token），是"主动模式下 token 消耗不那么多"这个目标真正落地的地方。
3. **M3 可以晚，但不能砍**。砍了 M3，"主动模式"就只剩手动对话，产品定位不成立；但 M3 之前用户至少已经拿到 M2 的好处。

---

## 3. 施工前的实测基线（这一节改变工作量）

按要求"尽量少占用电脑资源"，先用代码把现状数清楚。**稳态空闲时**（没有对话、猫静止、无鼠标移动；全部行号在 `f56c6fd` 逐个数过）：

| 位置 | 周期 | 空转频率 | 干什么 |
|---|---|---|---|
| `ui/src/main.rs:1500` companion 循环 | 60 ms | **16.7 次/s** | 猫的位移 + 透明像素点击穿透的命中检测（`sleep_ms` 在 `:1509`，滑行**或传送**时 16 ms → 62.5 次/s） |
| `recorder/src/recording.rs:1000` `sleep_rest` | **20 ms 步进** | **≤50 次/s**（tick 节拍含在内） | 只为了"停止能在 50 ms 内生效"；调用点 `:708/:763/:933` |
| `recorder/src/recording.rs:701` 主循环 | 250 ms | 4 次/s | 每轮 pause（`:706`→`:966`，**4 次/s**）+ 焦点（`:712`）+ 帧 |
| `ambient-rt/src/tails.rs:19-29` return-tail | 50 ms（前 2 s）/ 150 ms | **提问后最长 600 s** | 看你提交后去了哪（`:121-122`、`:146-147`） |
| `ui/src/main.rs:1664` 几何轮询 | 240 / 420 ms | 0 次**额外**唤醒，但 4.2 次/s **OS 窗口查询** | `visible_windows` + O(n²) 遮挡，搭 companion 循环 |

**合计：空闲态约 67 次/s 忙唤醒 + 约 8 次/s 的 OS 调用（窗口列表 + 焦点）。**

两点勘误（相对 v2 稿，均经代码核验）：

- v2 把 `ambient-rt/src/probe_client.rs:769` 的 1 s `recv_timeout` 计入——**那是测试代码**（`mod tests` 在 `:320`），生产 accept 循环本来就是阻塞的（`probe/src/server.rs:429`），此行从基线删除。
- v2 漏了 `tails.rs` 的 50/150 ms 焦点轮询——它不是稳态空闲项（只在提问后 ≤600 s 活跃），但 S2 的"归零"必须覆盖它，否则每次提问后又冒出一条轮询。

spec §12 写"空闲忙轮询 = 0 / 秒"，那是**目标**；分档口径（忙轮询 / 计划唤醒 / OS 查询）见 spec §7。所以 `S2` 不是"顺手优化"，是**归零**，工作量比 spec §9 表里一行"事件驱动宿主循环"大得多——**这是本文相对 spec §9 最重要的一处重新估时。**

> 量法说明：以上是按代码静态数出来的，不是采样。`S2-1` 会往代码里放一个 `WAKEUPS: AtomicU64`，之后 spec §12 那一行才有真实数。

---

## 4. 阶段 S0：把规格变成可施工（2 步，0 行产品代码）

### S0-1 冻结评审

- **issue**：`docs(spec): maintainer freeze of the v3 spec`
- **背景**：v3 spec 已把 11-19 复核的更正并入正文、行号重钉 `f56c6fd`、算术按 §4.2 唯一公式重算，并裁决了两份外部评审（spec §15）——v2 稿这一步里"把更正落回正文"的部分**已经做完**，剩下的只有：
- **做什么**：
  1. maintainer 评审通过 v3.1 spec（合并 PR #298；合并≠冻结，"checklist 未清"要另列，见 issue #297）
  2. ✅ **正文读取时机已裁（2026-11-20）**：freeze 后并行读 + 提交时 join 在途读，阶梯只兜底（spec §3.0）；S3-5 前置解除（D2）
  3. ✅ **ADR-0003 写法已定（2026-11-20）**：新开 ADR-0010 修订 0003（0003 标 `amended by 0010`），保留仍然有效的缓冲/隐私条款；草案按 `Proposed` 另开 PR
- **落点**：`docs/specs/2026-11-18-context-supply.md`、`docs/adr/`
- **验收**：spec 评审通过；§11 只剩已裁项；ADR-0003 草案就位
- **估时**：2 人日
- **为什么不能跳**：§3.0 的读取时机是 S1/S3 最大的架构分歧（比"怎么切片"大），不定则 S3-5 要返工。

### S0-2 冻结设置面字段

- **issue**：`docs(rules): freeze the [proactive] 16-key and [usage] 6-key list before coding`
- **做什么**：把 spec §2.6 的 **16 个 `[proactive]` 键**与 §7.1 的 **6 个 `[usage]` 键** → 一张表：字段名、类型、单位、默认值、`validate()` 规则。贴在 issue 里，作为后面 PR 的共同输入。
- **勘误**：v2 稿写"§2.6 的 13 个键"——数不出来（`[usage]` 在 §7.1，v2 的 S1-3 又列了另一组）；spec v3 已把键数定死为 **16 + 6**，照抄即可。
- **落点**：issue（不动代码）
- **验收**：S1-3 / S6-6 两个 PR 里**不再有人改字段名**
- **估时**：1 人日
- **为什么必须先**：`ContextPayload` 的形状由"要显示什么"倒推，而"要显示什么"由设置面决定。字段名一改，S1-1 和 S6-6 都得重做。

> 顺序：先 S0-1 再 S0-2。§3.0 定时序，§2.6 定名字。

---

## 5. 阶段 S1：立契约（3 步，纯加，零行为变化）

**原则：先定形状，后接线路。** 三个 PR 都不加任何生产调用方，合并后 `git revert` 即可回退。

**形状一律以 spec §2 为准**——v2 稿在这一步自创过四个形状（`tool: &'static str`、`BodyAnchor` struct、`slice_body` 返回 `usize`、`TextSpan` 不存正文），全部与 spec 打架，已废。

### S1-1 `ContextPayload` 进 contracts

- **issue**：`feat(contracts): add ContextPayload and its parts`
- **落点**：`src/contracts/src/payload.rs`（新，约 250–300 行）
- **做什么**：只放类型、构造器、单测，不放进任何生产路径。
  - `ContextPayload { sensors, recorder, reader, image, tail }`（spec §2；`issues` 不在顶层——`SensorsPart.capture_issues` 与 `AttentionClip.issues` 各自携带）
  - `SensorsPart`（spec §2.1，焦点状态，**不含图**）
  - `RecorderPart { events, spans, tail }`（spec §2.2）
  - `ReaderPart { tool: String, locator, position, attention, freshness, body: String, total_chars, truncated, anchor }`（spec §2.3——`tool/position/attention/freshness` 不能省，三源摘要要显示）
  - `TextSpan { at, target, text: String, total_chars, anchor, hash }`（spec §2.2）
  - `BodyAnchor` **enum**（spec §2.4：Selection / Viewport / Page / Line / Timecode / Head）
  - `ImagePart { media: MediaRef, width, height, display, region, cursor, reason, consent }`（spec §2.5）
  - 枚举 `ImageReason`（5 值：TextTooShort / ReaderFailed / VisualApp / UserAsked / Referent）、`ImageConsent`、`Freshness`（contracts 自有）
  - `Verdict` 也放这里（D4：跨 crate 的值进 `contracts`，否则 L2 的 `inference` 收不到 L4 的数据）
- **三条不能自己发挥的决定**（都在 spec §2/§15.2）：
  1. `tool`、`body` 用 `String`——载荷要跨进程 `Deserialize`（S7），`&'static str` 做不到
  2. `ImagePart` 只有 `MediaRef`，**无字节字段**——断言**不再是** `size_of::<ImagePart>() < 64`（对含 Vec 的结构恒真，字节在堆上），改为"字段清单无字节容器 + serde 样本 <1 KB"
  3. `TextSpan.text` **存正文**——隐私靠"只在内存 + 五条清空策略"（spec §2.2：pause / allowlist / 策略 revision / 会话切换退出 / 进程退出），不靠哈希化；`hash` 只做去重
- **验收**：
  - `cargo test -p contracts` 绿；serde round-trip 一个 `ContextPayload` 样本
  - `ImagePart` serde 样本 <1 KB 且不含图片字节
  - `make check` 绿；`scripts/ci_layers.py` 不受影响（`contracts` 是 L0）
- **回退**：删文件 + 删 `lib.rs` 一行 `mod`
- **估时**：3 人日

### S1-2 Probe 三条消息 + 鉴权（不升版本）

- **issue**：`feat(contracts): add Presence/Freeze/Frozen probe messages with bearer auth`
- **落点**：`src/contracts/src/probe.rs`（扩）
- **做什么**：加 `Presence` / `Freeze` / `Frozen` 三条消息，以及 `PresenceSample`、`FreezeRequest`、`FreezeResponse`。**只有消息定义，没有 server 实现、没有 client 调用。**
  - `FreezeRequest` 带 **per-launch bearer + `CapturePolicy`**（ADR-0008:63-66 的投递机制；spec §6）；**无 token 一律拒绝**——常规探测消息今天没有任何鉴权，新消息碰正文，不能裸奔
  - `Frozen` 只回元数据（`MediaRef`），字节照旧走 `FetchMedia`
  - **`PROTOCOL_VERSION` 保持 1**（ADR-0008:61-62：附加变更不升版本；v2 稿"N→N+1"作废）。真正要升版本的是 S5-6 删帧那次破坏性变更
  - 顺手修 `contracts/src/probe.rs:2` 的过时注释（"TCP (protobuf + gRPC)"——代码从未用过，见 ADR-0008:11-12）
- **注意**：`contracts/src/probe.rs` 是契约，真实现今天在 `src/probe/src/server.rs`。改代码时别拿契约文件当实现看。
- **验收**：现有 server 编译通过，`match` 到新消息返回 `Unsupported` 而不是 panic；**无 token 的 `Freeze` 请求被拒**的测试；老消息仍被接受（兼容性测试）
- **风险勘误**：v2 稿说"S1-1 里的 `Presence` 引用会悬空"——S1-1 里没有 `Presence`；真正的前置是 **`FreezeResponse` 包含 `ContextPayload`**（S1-1 已定义），推迟本步会导致 `FreezeResponse` 二次改动。
- **估时**：2 人日

### S1-3 `[proactive]` / `[usage]` 两张表

- **issue**：`feat(rules): add the proactive and usage tables`
- **落点**：`src/rules/src/tables.rs`（`RuleSet` 今天只有 activation / debounce / budgets / persona / privacy 五节，`:13-24`）
- **做什么**：
  - `ProactiveRules`：S0-2 冻结的 16 键（默认值见 spec §2.6）：`enabled=false`、`look-every-secs=900`、`body-chars=400`、`dialogue-body-chars=1500`、`text-span-chars=400`、`text-span-keep=6`、`text-span-settle-secs=5`、`digest-span-chars=250`、`digest-spans-per-call=2`、`history-looks=6`、`max-calls-per-hour=6`、`max-bubbles-per-day=5`、`dedup-topic-mins=10`、`max-tokens-per-hour=20000`、`text-floor=200`、`image-consent=fallback`
  - `UsageRules`：`persist=true`、`retain-days=30`、`detail-keep=200`、`show-cost=true`、`price-per-m-input`、`price-per-m-output`（价格留 `Option`，今天无价格配置）
  - `validate()` 加跨字段规则，**用 spec §4.2 的每调用公式**：`max-calls-per-hour × 每次(150+40+250+body+片段+60+33×history+60) ≤ max-tokens-per-hour`。v2 稿的 `max_calls_per_hour × digest_body_chars` 漏了 system/摘要/情节/历史/输出，不是 token 校验；v2 的 `bubbles_per_day` 与 `max-bubbles-per-hour` 也不是同一个门（spec v3：`max-calls-per-hour` 管判读节奏，`max-bubbles-per-day` 管打扰）。反例沿 spec §2.6：N=60、body=2000 → ≈198k/h，拒绝并建议配对
- **验收**：`rules` 单测——默认值快照、非法组合被 `validate()` 拒；`tweakie.toml` 缺这两节时走默认（向后兼容）
- **估时**：2 人日

---

## 6. 阶段 S2：把灯关掉（4 步，与 S1 并行）

**目标（分档口径，spec §7/§12）**：忙轮询 67/s → **0**；计划唤醒删帧前 ≤4/s（recorder tick）、删帧后 ≤1.5/s（隐私 1 + 兜底 0.5）；OS 查询事件化 + ≤0.5/s 兜底。

| 步 | 一句话 | 落点 | 估时 |
|---|---|---|---|
| S2-1 | companion 循环 60 ms 轮询 → 两档过渡 → 自己的钩子唤醒 | `ui/src/main.rs:1413-1520` | 4 |
| S2-2 | 几何轮询 240/420 ms → OS 事件 + 2 s 兜底 | `ui/src/main.rs:1664` | 3 |
| S2-3 | recorder `sleep_rest` 20 ms 步进 → `Condvar` | `recorder/src/recording.rs:1000`、`:701` | 4 |
| S2-4 | 焦点与 return-tail 轮询 → OS 事件 | `recording.rs:712` + `ambient-rt/src/tails.rs:19-29` | 2 |

### S2-1 唯一有真风险的步

那 60 ms 不是随手写的，代码注释写得很明白：**"transparent-pixel click-through hit-testing responds immediately as the cursor approaches the cat"**。直接删掉，猫就点不中了。

三条路，按推荐顺序：

1. **用 ui 自己已装的 `WH_MOUSE_LL` 钩子唤醒**（终局）。`driver-windows/src/input.rs:322` 是唯一安装点，ui 那次安装（`ui/src/main.rs:1420`）本来就收得到鼠标移动——回调里加一次"指针是否进入猫周围 200 px"的算术，命中才唤醒循环。**不依赖与 recorder 侧钩子的合并**：合并是跨进程改造（两个进程各自装了钩子），随 S7 的感官归属整合做；v2 稿把它写成方案 1 的前置，是错的。
2. **两档轮询**（过渡，1 天能上）：指针在猫周围 200 px 内 → 60 ms；否则 → 500 ms。16.7 → 2 次/s，省 88%，不彻底，但可以先合、先量。
3. 纯 `WindowFromPoint` 兜底：每次唤醒都要问一次 OS，反而更贵，**否决**。

**建议**：先上方案 2 拿数据（证明 88% 的降幅安全），再做方案 1 归零。方案 2 合进去之后 M1 的资源指标就已经"可测地变好"，不必等钩子。

- **验收**：静止 10 分钟，`WAKEUPS` 增量 = 0（方案 2 阶段：**≤2 次/s**——500 ms 就是 2 次/s，v2 稿写 ≤1.2 次/s，数字对不上）；鼠标靠近 200 px 内，命中检测延迟 < 100 ms；点击穿透仍正常（点猫身能打开面板、点猫身外能穿透到下层窗口）
- **回退**：改回 60 ms 常量
- **issue**：`perf(ui): wake the companion loop on pointer proximity instead of 60ms polling`

### S2-2 几何轮询

- **做什么**：`visible_windows` + O(n²) 遮挡改由窗口事件驱动（`SetWinEventHook` 的 `EVENT_OBJECT_LOCATIONCHANGE` / `SHOW` / `HIDE`），保留 2 s 兜底（防事件丢失）。
- **验收**：拖动窗口/切虚拟桌面时面板位置仍正确；静止时该线程 0 次 OS 查询
- **注意**：兜底不能省。事件丢失（尤其远程桌面、显示器热插拔）会导致猫飘到不存在的窗口旁边，这种 bug 事后极难复现。

### S2-3 recorder 循环的坑（改动面按实况）

`sleep_rest` 用 20 ms 步进是为了"停止能在 50 ms 内生效"。换成 `Condvar::wait_timeout(tick)` 同样满足，但 `stop` 必须从 `&AtomicBool` 变成带 `Condvar` 的小结构：

```rust
struct Stop { flag: AtomicBool, cv: Condvar }
```

**真实改动面**（v2 稿写"api.rs 里 6 处 `stop.load`"——不实：`stop.load` 全仓只有 `recording.rs:701`、`:1002` 两处，api.rs 0 处）：`run()` 签名 + `Stop` 小结构 + **3 处 `sleep_rest` 调用点**（`:708` / `:763` / `:933`）+ `stop()` 的 store + api.rs 的类型传递。**这才是本步的工作量所在，不是改那 5 行睡眠代码。**

- **验收**：停止延迟仍 <50 ms（单测用假时钟）；空闲唤醒 50/s → **4/s**（tick，删帧前的地板；帧仍在按 2 fps 采，周期化无法避免）
- **issue**：`perf(recorder): block on a condvar instead of stepping 20ms`

### S2-4 焦点与 return-tail 事件化（v3 新增）

- **为什么有这一步**：v2 稿的 S2-4 是"`probe_client` 1 s `recv_timeout` → 阻塞"——核验发现 `:769` 在 `mod tests`（`:320`）里，生产的 accept 循环本来就阻塞（`probe/src/server.rs:429`），**步骤对象不存在，撤销**。腾出的编号给了真正漏掉的两条轮询：
  - recorder 每 tick 读一次 `focused_app()`（`recording.rs:712`，4 次/s）；
  - `ambient-rt/src/tails.rs` 的 return-tail：提问后前 2 s 每 50 ms、之后每 150 ms 轮询焦点，最长 600 s（常量 `:19-29`，调用 `:121-122`、`:146-147`）——S2 归零不覆盖它的话，每次提问后又冒出一条轮询。
- **做什么**：焦点变化改 `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` / `AXObserver`，recorder 与 tails 共用同一事件源；保留低频兜底（2 s，防事件丢失）。
- **验收**：静止时 0 次焦点 OS 查询；切换窗口的检测延迟 <100 ms；tail 语义不降（提交后切走的窗口仍被捕捉，场景过期检查 `presentation.rs:153-166` 不受影响）
- **issue**：`perf(ambient): drive focus and return-tails from OS events`
- **估时**：2 人日

### S2 共用的验收手段

在 `common` 里放一个只在 debug 下累加、release 下也保留读数的计数器：

```rust
pub static WAKEUPS: AtomicU64   // S2 唤醒总数
pub static OS_QUERIES: AtomicU64 // 窗口列表 / 焦点读取次数
```

**保留到生产代码里**（spec §12 的"空闲忙轮询"要用它），不要写成测试专用。

---

## 7. 阶段 S3：正文进载荷（5 步）

M2 的主体，也是**唯一有质量风险**的阶段。`S4` 是它的守门员。

| 步 | 一句话 | 落点 | 估时 |
|---|---|---|---|
| S3-1 | `slice_body(anchor, chars)` + 锚点优先级 | `protocols/src/readers/report.rs` | 3 |
| S3-2 | `capture`/`invoke` 加 `chars` 参数 | `protocols/src/readers/registry.rs:181`、`:309` | 2 |
| S3-3 | 复合 reader rung（一次 hunt 跑全部 reader） | `probe/src/plan.rs` 阶梯 + `ambient-rt/src/hunt.rs` 注册 | 3 |
| S3-4 | 空正文强制兜底：正文 < `text-floor` → executor 阶梯后补跑截图 | `probe/src/executor.rs` | 2 |
| S3-5 | `ContextPayload` 装配 + `ContextSummary` 改三源 + 面板（拆 a/b 两 PR） | `probe/src/assembler.rs`、`contracts/src/packet.rs:67`、`ui/ui/panel.js:156,189` | 4 |

**前置**：S3-5 依赖 S0-1 的 §3.0 读取时序裁决（D2；spec §2.7①）——没定之前只能做 S3-1..S3-4。

### S3-1 切片

- **做什么**：新增 `slice_body(&self, anchor: BodyAnchor, chars: usize) -> (String, BodyAnchor)`——**回传实际使用的锚点**（v2 稿返回 `(String, usize)`，锚点信息丢了，三源摘要显示不了）；锚点优先级 **selection > viewport > page/line > timecode > head**（spec §2.4 的枚举）；切片要为缺失锚点留 fallback（退 `Head` 且 `issues` 留痕）。
- **不要重写**：`content()` 已在 `report.rs:440`（#302 落地），`content_total_chars` / `content_included_chars` 在 `:294-295` 已存在——直接沿用，别新造。
- **验收**：单测覆盖五个锚点各一例；给定 anchor 与 chars，结果字符数 ≤ chars 且落在锚点附近 ±1 段；锚点缺失时退到 `Head` 且返回值里**带着** `Head`、`issues` 留痕
- **issue**：`feat(readers): slice the body around an anchor instead of from the front`

### S3-2 为什么 `chars` 必须进 registry（这里要写进 PR 描述）

`registry.rs:301` 的 `into_evidence()` 会把 `ReaderReport` **消费掉**，变成定长 `Evidence`。所以"这次要多少字"只能在 `capture()` 内部生效——载荷层拿到的是已经定长的文本，再切就晚了，而且会破坏 `total_chars` / `included_chars` 的语义。

11-18 版曾判断"别给 registry 加 `chars`，那是载荷层的事"，**这句话是错的**，spec §2.7③ 已改。PR 描述里请写一句："这是对 11-18 版结论的反转，理由见 spec §2.7③。"

- **验收**：现有调用点传 `None`（或上限值），全部现有测试不变；新增一个 `Some(400)` 的用例断言 `Evidence` 的文本长度 ≤ 400
- **issue**：`feat(readers): thread the requested char count into capture`

### S3-3 为什么不能"加一个 reader 工具"

`probe/src/plan.rs:61-64` 每层只取**第一个**候选，而六个 reader 全在 `Tier::Text`（`webpage.rs:129` 等，见 spec §2.4.1①）。加单工具 `reader` 的结果是：只跑 `webpage`，浏览器之外的场景全空。

必须加**一个** rung，它内部调 `ReaderRegistry::capture()`（`registry.rs:309`）跑全部。

**这个错误很隐蔽**：Chrome 里一切正常，Word / PDF / 原生 app 全部"正文为空" → 全部走 S3-4 的兜底出图 → **token 反而比今天更高**。而 A/B/C 对照会掩盖它（对照组用同一套装配）。

- **验收**：单测断言 `Tier::Text` 下 `capture()` 调用次数 == 1，且返回 `Evidence` 数 ≥ 1；手工验三个 app：Chrome、Word、记事本
- **issue**：`feat(probe): one composite rung that runs every reader`

### S3-4 空正文强制兜底（机制改写）

- **v2 稿的机制为什么不够**：v2 写"正文短 → 降 `Confidence::Low`，executor 对 Low 会继续下一层"。核验（`executor.rs:202-223`）：Low 确实保留并继续，**但 Medium/High 直接 return**——登录墙网页恰恰是 UiTree 容易给中置信的场景：正文空的页面 + 一棵有文字的 UI 树，阶梯在 UiTree 就停了，**永远走不到 Screenshot**，"地址和图同时在载荷里"不成立。降置信只解决"空正文不出 Low"，不解决"到不了图"。
- **做什么**：正文 < `text-floor` 时，**executor 在阶梯结束后强制补跑 Screenshot rung**（无视中间层给过的置信度；`VisualApp` 场景本来就出图，不受影响）。`ImageReason::TextTooShort`。
- **落点**：`probe/src/executor.rs`。**不能放 assembler**——`assembler.rs:15-27` 的 imports 里没有任何截图/media 能力，它只是裁剪与计价（v2 稿的落点是错的）。
- **验收**：三个 D 组场景（登录墙 / JS-only / 无文本层 PDF）**最终载荷必含图**（断言装配后的 payload，不是只看 `ImagePart.reason`——后者可以"正确地记录了没图"）；`ImageReason` 正确
- **issue**：`feat(probe): force the screenshot rung when the body is below the floor`

### S3-5 装配与显示的顺序陷阱

先改面板、后改装配，会有一段时间面板显示"正文 0/0"。**建议拆两个 PR**：先装配（`ContextPayload` 填对，面板仍读旧字段），再 UI（`panel.js:156` 的 `updateStatus` / `:189` 的 `buildDetails` 改三源折叠一行 + 分组明细；`renderSuggestions:251` 不动）。

- **验收**：折叠态一行形如 `app · host · 正文 400/3.2k · 事件 7 · 有图`；`make check` 绿
- **issue**：`feat(probe): assemble ContextPayload` / `feat(ui): three-source status line`

---

## 8. 阶段 S4：闸门（3 步，S5-3 之前必须完成）

| 步 | 做什么 | 落点 | 估时 |
|---|---|---|---|
| S4-1 | `Arm` 加三档：`screen_only`(B) / `text`(C) / `text_only`(A，诊断) | `src/usecase/src/eval.rs`（`Arm` 在 `:968-972`） | 3 |
| S4-2 | 场景集 20–30 个（含五个硬场景） | `usecases/` + cases | 3 |
| S4-3 | 跑对照 → **新建 `AppClass::Visual` 名单** + 关键帧分支 | eval 报告 + `rules` | 2 |

### S4-1 arm 的定义（v3 重写）

eval 今天只有 `raw / compiled / empty`（CLI `:53`；Raw = `v0_bundle(packet)` 今天全量 `:606-608`，Compiled = 场景 evidence 走 fixture/assembler/real 三模式 `:610-647`，Empty = 无上下文下限 `:602-604`）。对照要加的是：

- **B = `screen_only`**：仅当前截图，**不含 `earlier_frames`**——闸门基线（v2 形态）；
- **C = `text`**：正文 + 兜底图（S3 全管道）；
- **A = `text_only`**：仅正文、无图——诊断 arm，量"正文自己扛了多少"，不进判据；
- **B⁺**：不新增 arm，直接用 **Raw**（今天全量：截图 + 帧 + 事件）量"删帧的代价"；
- **D 不是 arm，是场景组**（登录墙 / JS-only / 无文本层 PDF / 无字幕视频 / Electron 自绘 UI）：跑 **C 管道**，断言**最终载荷必带图**（S3-4 的强制兜底）。v2 稿的 `address` arm（最终只有地址、没有图）**绕过了降级路径，恰好测不到它要测的东西**，已废。

- **issue**：`feat(usecase): screen-only, text and text-only eval arms for the gate`

### S4-2 五个必含场景

缺一个，闸门就没有意义：

1. 普通网页阅读（正文能覆盖）
2. **刚滚过的图，问"那个图"**（ADR-0003 动机④，正文补不回——删帧最可能输的地方）
3. 登录墙 / JS-only / 无文本层 PDF（D 组）
4. 视频 + SMTC（无字幕）
5. Electron / 自绘 UI（AX 差，正文为 0）

### S4-3 判据（原文，不要放水）

> **C 的质量 ≥ B 的 95%，且 C 的 token ≤ B 的 50%。**
> **D 的质量 ≥ B 的 95%。**

D 守的是"S3-4 的强制兜底真的把图带回来了"。最容易跳过这一条。**如果不达标就进 S5，上线后最差的应用会从"有截图"退化成"只有地址"，质量直接掉到底。**

产出**不是"跑过了"，是一张名单**：不达标的 app 标进 `AppClass::Visual`（**v2 要新建的分类**——今天 `rules` 里没有，全仓 0 命中），永远发图。用数据把"正文够不够"变成一个可维护的清单，而不是一个全局阈值。

**关键帧分支（D1 的前置，v3 落进流程）**：场景 2"指代刚滚过的图"**若不过关** → 在 S5-4 之前插一步 `feat(recorder): keep up to four stable keyframes`（≤4 张稳定关键帧，≈0.5–1 MB，覆盖动机④），先落中间态再谈删帧；**过关**才继续 S5-3 之后的翻转与删除。这是 spec §9/§10 的条件分支，不许静默跳过。

**S4-3 实施记录（#326，2026-11-24）**：25 场景 × 4 臂（B⁺=raw、B=screen-only、C=text、A=text-only）共 100 个单元完成评分（`agent`/`judge` 走 OpenAI 兼容协议，judge 为 GLM-5.3，同场景 1 次重复）。闸门用臂自身报告的 bundle token 估计（该协议下 provider 的 `input_tokens` 受缓存未命中污染，不作判据）：C 的质量在全部 24 个可比场景 ≥95% B（`web-news-correction` 的 screen-only 判定返回非 JSON，其可见回答"看不出"按 0 计，C=1.0），C 在 11 个场景严格高于 B；聚合 bundle token C/B=0.29，非 D 场景逐一 ≤0.50；D 组 5 个场景全部保留兜底图且质量等于 B。**`AppClass::Visual` 名单保持为空**：没有任何 app 是"正文自身不够"——`scrolled-figure`/`scrolled-code` 在 B 与 C 同时为 0（更早一帧才是答案），其余 C 均 ≥B，不是 per-app 规则能修的。**关键帧分支已触发**：Raw（带 `earlier_frames`）在两个 scrolled 场景得 1.0，B/C 为 0.0；已开 #371，插在 S5-4 之前（本记录随 #326 的文档 PR 合入）。

- **issue**：`feat(rules): maintain the AppClass::Visual list from the gate results`（v2 稿写 `docs(eval)`——要动 `rules` 的名单，类型错了）

---

## 9. 阶段 S5：正文环 + 删帧（6 步）

| 步 | 做什么 | 落点 | 回退 | 估时 |
|---|---|---|---|---|
| S5-1 | `TextSpan` 环 + `record_span()` / `clear()` | `recorder/src/text_ring.rs`（新） | `text_ring = false` | 4 |
| S5-2 | `RecorderConfig` 新字段（含 events 600→1800 s）+ `AttentionClip{spans}` | `recorder/src/recording.rs` + `contracts/src/attention.rs:11` | 同上 | 4 |
| S5-3 | `frame_policy = Legacy` 灰度闸（默认仍 Legacy） | `recorder/src/frames.rs` | 改回 Legacy | 3 |
| S5-4 | **翻转默认 `frame_policy = Text`** + 发版说明（前置：#371 关键帧） | `recorder/src/recording.rs` | 改回 Legacy | 1 |
| S5-5 | 对照测量：CPU / 内存 / "刚才那页"质量（**以翻转为前提**） | spec §12 指标 | — | 2 |
| S5-6 | 删帧轨 + `AttentionTail.frames`（**下一版**，破坏性 `!`） | `contracts` + `recorder` | 版本回退 | 5 |

### S5-1 层规则（会被 CI 直接拦）

`recorder` 与 `protocols` 同为 **L2**，同层不可依赖（`recorder/Cargo.toml:10-12` 只有 common/contracts/driver，`scripts/ci_layers.py:125-131` 会拦）。所以 **recorder 里不能读正文**。正确姿势：

```
probe (L3) 读正文 → 切成 text-span-chars 的窗口 → recorder::record_span(span)
```

**`TextSpan` 存正文**（spec §2.2）。v2 稿写"环里只有 `body_hash` + `chars`，被 dump 也拿不到正文"——被两份外部评审一致否决，理由：判读要把正文环 2×250 字发给模型（spec §4.2），哈希喂不了模型；"刚才那页写了什么"是这个环存在的唯一理由。隐私边界是**只在内存 + 五条清空策略**（pause / allowlist / 策略 revision / 会话切换退出 / 进程退出），不是哈希化。

两个常量别混（v2 稿没写清）：环容量 `MAX_SPANS`（默认 200 份，对应 `events.rs:11` 的 `MAX_EVENTS=2000` 的思路）是**份数**上限；`text-span-chars`（400）是**每份**字数上限。`events.rs:27-31` 的 `EventTrack`（VecDeque + keep + 上限）是现成的形状参照。

- **issue**：`feat(recorder): a text-span ring beside the event ring`

### S5-2 三件事（v3 补了第二件）

1. `RecorderConfig` 新字段：`text_ring / text_span_keep(6) / text_span_chars(400) / text_span_settle_secs(5)`；
2. **`events` 保留窗口 600 s → 1800 s**（判读间隔 900 × 1.5）——v2 稿漏了这条：环只留 600 s 时，判读间隔 1/3 在环外，S6-2 的"覆盖率 100%"物理上不可能（spec §5.1）；
3. `AttentionClip` 加 `spans` 字段——**加在 `contracts/src/attention.rs:11` 的 `AttentionClip` 上**（跨 crate 类型，frames/events/displays/tail/issues 各有消费者；v2 稿想放 recorder 私有文件，CI 会拦），recorder 只负责填。

- **验收**：events 窗口 ≥1800 s；`AttentionClip` serde round-trip 含 `spans`
- **issue**：`feat(recorder): carry spans in the attention clip and widen the event window`

### S5-3 → S5-6 的纪律

v2 稿从"S5-3 加闸（默认 Legacy）"直接跳到"S5-5 删码"，中间**没有人把默认翻到 Text**，M2 却宣称"帧轨关掉"——评审指出后拆成四步：

- **S5-3** 只装闸，默认 `Legacy`，帧照跑（前置：**S4-3 已过**）；
- **S5-4** 把默认翻到 `Text`，发版说明写清"正文环接管历史，帧轨可一键回退"（前置：**关键帧中间态 #371 已落**——S4-3 触发了 §8 的条件分支）；
- **S5-5** 对照测量，**前提是 S5-4 已翻转**：①CPU/内存（Windows 单显示器 + 裁切口径 14 400 次编码/h → 0；macOS 7 200/h——前提别省，见 spec §7）；②"刚才那页"回答质量（S4-2 场景 2 复测）；③正文环自身成本（每次稳定切换一次 UIA 读，预期 10–40 s CPU/天）；
- **S5-6** 删帧轨（`earlier_frames` + `AttentionTail.frames`）在 S5-5 数据**连续两个版本达标**之后、下一版发；破坏性变更（升 `PROTOCOL_VERSION`），单独写变更记录。**这条是流程纪律，不是技术判断。**

**S5-3 实施记录（#329，2026-11-24）**：`FramePolicy` 落在 `recorder/src/frames.rs`，`RecorderConfig.frame_policy` 默认 `Legacy`；循环每 tick 读一次策略，`Text` 时完全不调用 `driver.screenshot`（主屏、其他屏与 tail 的取帧都在同一闸门后），事件轨、点击/滚动 watch 与正文环不受影响。`Recorder::set_frame_policy` 可运行时切换：切到 `Text` 同一步清空已缓存的帧，`may_buffer` 也拒绝切换前已在途的捕获；切回 `Legacy` 从当刻重新采帧，不恢复被 `Text` 丢掉的旧帧——开关可逆，默认翻转仍留到 S5-4（且等 #371）。（#371 随后给 `Text` 加了慢速稳定关键帧采样，见下一条记录。）

**关键帧实施记录（#371，2026-11-24）**：S4-3 的场景 2"指代刚滚过的图"不过关（raw 1.0、B/C 0.0），按 §9 条件分支落中间态。`Text` 策略按 `keyframe_interval`（默认 1 s，与滚动沉降窗口同长）采样光标所在屏，其他显示器保持 ADR-0003 的 `other_frame_interval`（2 s）节奏——关键帧分支不得把副屏的截图/编码负载提高到 `Legacy` 之上：只有与上一次采样逐字节相同的画面才成为关键帧，环形保留最新 4 张、`KEYFRAME_BUDGET`（1 MiB）再截断，`FrameTier::Keyframe` 为新增变体（协议不变），关键帧不带光标裁切。主屏仍按 1 s 抓图（判定"稳定"需要两次相同采样），所以 S5-5 的口径要按实际抓图数写：主屏约 3 600 次/h、副屏约 1 800 次/h/块，省掉的是光标裁切与 dense/sparse 帧的保留，而不是抓图本身；对照测量以实测为准。关键帧的 `at` 记"最后一次确认它在屏上"的时刻：静止屏每次采样都刷新（并移到环尾），离开后停住——所以标签 "the screen N s ago" 就是"离开多久"，持续阅读的屏不会因窗口过期而消失；超过 30 分钟未再确认的关键帧在 `prune` 里清掉，腾出槽位。变化前后若画面只是小改（任务栏时钟跳分钟、光标闪烁），按 64×64 灰度栅格、格子亮度差 >6 才计为变化、变化格数 ≤1/50 判为"同一画面"，原地更新该显示器最新关键帧；栅格要够细——32×32 会把低对比度的文字/代码页平均成一片浅色，滚动几行也判不出变化。解码只在"变化已经稳定、且不与已存关键帧逐字节相同"时发生，并且移到缓冲区锁外（录制循环先取只读的 `sample_settles`，再解码、再拿锁），快照与 tail 不必等一次 JPEG 解码；每个关键帧的栅格随帧缓存，后续比较不再解码旧图。原地更新同样重跑槽位与字节上限，`KEYFRAME_BUDGET` 在两种路径下都成立。比较覆盖该显示器的**全部**关键帧（最新优先），不只看最新一张：用户滚回看过的页面、期间时钟跳了一分钟时，应刷新原槽位而不是再存一张重复的画面。变化足够大（真的滚到新页）才占新槽位，避免近重复帧挤掉用户真正离开过的画面。`Legacy` 的密集/稀疏轨不受影响；`Text` 下 tail 仍不带帧，也不为 tail 把任何屏提到主屏频率。快照按窗口带出关键帧，probe 把未被访问选中的关键帧补进 `earlier_frames`（多显示器时标签带 "(display N)"），与访问选中的帧按 `(display, at)` 去重——滚动前后的两张稳定屏因此能同时出现在上下文里。默认翻转仍留到 S5-4。

**S5-4 实施记录（#330，2026-11-24）**：`FramePolicy` 的 `#[default]` 从 `Legacy` 改为 `Text`，`RecorderConfig::default()` 因此以 `Text` 启动：正文环接管历史，"刚才那页"由最多 4 张稳定关键帧兜底，密集/稀疏轨、光标裁切与 tail 帧默认关闭。回退是一行——`RecorderConfig { frame_policy: FramePolicy::Legacy, ..default }`，运行时也可 `Recorder::set_frame_policy(FramePolicy::Legacy)`——切回后从当刻重新采密集帧，不恢复 `Text` 期间没有保留的画面。发版说明口径："正文环接管历史，帧轨可一键回退"。事件、点击/滚动、正文环与全部隐私闸门不受影响；原先依赖密集轨的 recorder 测试改为显式使用 `legacy()` 夹具，`Text` 路径由 `text_policy_recorder()` 与默认值断言覆盖。S5-5（#331）随后按翻转后的默认做对照测量。

**S5-1b 实施记录（#384，2026-11-26）**：正文环此前只有环、快照和设置，没有生产写入端；本次补上 `probe::text_sampler`。`SpanSink` 收窄 Recorder 接口（是否录制、`remember_text`、`text-span-chars`、`text-span-settle-secs`、最新事件时刻、`record_span`、焦点源），Recorder 增加 `text_span_chars` / `text_span_settle_secs` / `last_activity_at` 与运行期 `set_text_span_settle`，UI 启动和每次规则保存都推送 settle。采样判定：前台窗口 + 事件环静默 + `driver.idle_time()` 都达到 settle；`SampleGate` 记住已处理的最新事件，同一段静默不重读，新的 focus/click/scroll 才开启下一段。读走 `read_reader_context` + `ReaderRegistry::capture(..., allow_high_cost=false, chars=Some(text-span-chars))`，正文再按字符截断，`TargetKey` 从 reader locator 取 host/document 并带 app id；`total_chars`/`anchor` 沿用 reader 的切片记账。读取前后核对策略 revision，变化即丢弃；pause 不可读、被排除的 app、Tweakie 自己的 pid 都不读；`remember_text` 关闭不读。循环等待 Recorder 的焦点源（事件立刻唤醒，1 s 兜底只查开关/静默），不是每 tick 轮询。宿主：UI 进程启动时建一次，Probe daemon 的 `DaemonService` 在 `--remember-text` / `TWEAKIE_PROBE_REMEMBER_TEXT` 允许时持有句柄；daemon 读不到 `settings.json`，所以页面正文在 daemon 里默认关，与它既有的启动参数 allowlist 一样由操作者显式开启。同一静默只读一次；Tweakie 自己的窗口不读也不消耗静默（录制器不给自己窗口记焦点事件）；环被无事件清空时 Recorder 推进清空计数，采样器重读当前页；`record_span` 返回 `Entered` / `Duplicate` / `Refused`，被拒（pause、清空或恢复时刻不早于本次读取）不标记静默为已处理，下一 tick 重读；settle 用的是事件环内按时间最大的 `at`，不是最后入队的一条（迟到的点击可能带着更早的时间）；排除判定跟随 driver 的实时 allowlist，不另存 deny 快照；`url` 解析不出 host 时 target 两项留空。单测覆盖稳定切换只写一次、同静默不重读、同页新静默去重、正文变化写新 span、pause/denied/自己/旧 revision/`remember_text=false` 不写、被拒后重读、乱序事件时刻、settle 与 char 上限即时生效、文件 target；`usecases/recent-activity` 新增 `page-text` 场景。`#331` 的 text / text-only 两臂仍按正文环非空时复测，本次未跑真实桌面配对。

**S5-5 实施记录（#331，2026-11-25）**：`probe-cli` 新增忽略型实测 `frame_track_cost_evidence`（真实桌面、release 构建、只打印计数）：同一个 recorder 先预热 15 s，再跑 60 s 默认 `Text`、60 s 运行时切 `Legacy`、再 60 s 切回 `Text`——两段 `Text` 夹住 `Legacy`，并断言默认值与两次切换确实生效。两次运行的结果：`Text` 5.4–5.7 s CPU/min（单核 9.0–9.5%）、工作集 33 MiB（切回后 38 MiB）、保留 0 张关键帧（屏幕在测量分钟内始终未静止）；`Legacy` 12.1–12.3 s CPU/min（20.1–20.4%）、50.7–52.5 MiB、56 帧（12.7–14.1 MB，全部带裁切）。工作集在切回 `Text` 后回落大半，剩下的部分不可能是帧保留（`Text` 下 0 帧），说明差值主体属于帧轨而不是进程增长。主屏编码从约 14 400 次/h 降到约 3 600 次/h（不再有光标裁切），但**不是 0**——稳定判定仍需 1 s 一次的抓图；常驻 CPU 大致减半（每核每小时约 12 min → 6 min），副屏两档都保持 2 s/块。场景 2 经本地网关复测（answer `DeepSeek-V4.1-Flash-1017`、judge `GLM-5.3`，各 1 次）：`scrolled-figure` 与 `scrolled-code` 的 raw(B⁺) 均 1.00，screen-only/text/text-only 均 0.00，与翻转前一致——带"刚才那屏"的包仍能答，纯正文仍不能，这正是关键帧中间态要兜住的东西。正文环：绑定前台 pid 的 `ui_tree` 代理读在两个窗口上分别实测——单读数 33 ms wall；20 次一批、整批只取一对前后 CPU 采样（采样器自身的进程启动被摊薄，CPU 也不再是一个时钟滴答）得中位数 266.7 ms wall / 63.3 ms CPU 每次（只计成功读数）。UI 树的规模决定单次代价，按批量口径计划的 10–40 s CPU/天约合 160–630 次稳定切换/天。环本体上限是 `MAX_SPANS`（200 份）×`text-span-chars`（400 字）——约 80 KB ASCII（UTF-8 中文最多约 240 KB）加开销；单次快照带的是最新 `text-span-keep`（默认 6）份，≤2.4k 字。macOS 未测（需在交互桌面上跑同一忽略测试），正文 reader 的真实耗时主要在目标进程，未单独分离。详见 `docs/updates/2026-11-25-frame-track-cost.md`。

---

## 10. 阶段 S6：判读（6 步，M3）

| 步 | 做什么 | 落点 | 估时 |
|---|---|---|---|
| S6-1 | 调度器 + **`Digest` 类型定义** + `Option<Digest>` 签名 | 新 `ambient-rt/src/judge_schedule.rs`；复用 `working_set.rs` 的 ping-pong 检测 | 4 |
| S6-2 | 区间摘要：`episodes` ≤20 行 + 片段 2×250 字 + 覆盖率自检 | 新 `ambient-rt/src/digest.rs` | 4 |
| S6-3 | prompt + `Verdict` schema + 一次调用封装 | 新 `src/inference/src/judge.rs` | 3 |
| S6-4 | 滚动预算裁决（≤6 次/h、20k 桶，超则沉默） | 复用已落地的 `ambient-rt/src/ledger.rs`（#299） | 2 |
| S6-5 | 输出 / 门 / 降温（忽略率 >50% 降温 ×2 上限 8×、同话题 10 min、默认关） | `ambient-rt/src/session.rs`、`lanes.rs` | 3 |
| S6-6 | 设置界面：全量可调键 + **热加载** + 清除确认（第 1+2 片 #338 / PR #366，第 3 片 #367） | `ui/ui/settings.html/js`、`ui/src/settings.rs`、rules 加载路径 | 6 |

### S6-1 签名就是 D3 裁决

本地只过滤**一种**情况：**0 事件 + 正文 hash 未变 + 不是 `IdleReturn`**。其余一律送模型，由模型决定说不说。

所以 `judge_schedule.rs` 的输出**不是 `bool`**（要不要判读），而是 `Option<Digest>`（有没有东西可给）——"要不要说"完全不在本地。

**这个签名本身就是 D3 的执行**：一旦写成 `bool`，后面一定会有人往里加"价值预筛"，然后 spec §4.1.1 的裁决就被悄悄推翻了。

两个 v2 稿的坑（均已修）：

- **`Digest` 类型在本步定义**——v2 稿 S6-1 返回 `Option<Digest>` 而 `Digest` 到 S6-2 才定义，编译顺序不通；
- **基线间隔不叫 `Dwell`**——到点判读的节奏是 `look-every-secs`（900 s）；`Dwell`（20/60 分钟）只是**提前**触发档位之一。v2 稿的 `Dwell(900s)` 把两个概念混在一个名字里。

- **验收**：单测——假时钟推进 24 h，调用次数 ≤ 144（6/h × 24）且相邻间隔 ≥ 600 s；三条"什么都没变"的用例返回 `None`
- **issue**：`feat(ambient): a timer-driven judge schedule that always carries a digest`

### S6-2 `episodes` 是这整个设计的良心

spec §12 写着"区间摘要覆盖率 13%"。为什么低：现有 `probe/src/attention_packet.rs:17` 的 `TIMELINE=120s`、`:19` 的 `MAX_LINES=12`——**只覆盖最后 2 分钟**，而判读间隔是 15 分钟。那么 13 分钟的信息直接丢了，"主动"就退化成"随机时刻看一眼现在"。

- `MAX_LINES` 12 → 20；`TIMELINE` → 覆盖整个间隔
- **前提是 S5-2 已把事件环拉到 ≥1800 s**——环只留 600 s，摘要再好也只有 1/3 的料
- 但要小心：`attention_packet.rs:108` 的 `coalesce` 与 `:129` 的 `line()` 格式（`"{ago} ago: {what}"`，`:174`）是按短窗口写的。扩到 15 分钟后"5 min ago"这类相对时间会重复且没信息量，**要改成段落化 + 绝对时刻**
- **覆盖率自检**：首条 `episodes` 的起点不得晚于上次判读时刻；不足时明确报 `coverage_gap`，**不要静默缩小**

**这是 S6 里唯一需要改现有算法而不是加新代码的地方，按 2 天而不是半天估。**

- **验收**：覆盖率 100%（自检通过）；`coverage_gap` 场景有用例
- **issue**：`feat(ambient): digest the whole interval, not the last two minutes`

### S6-3 / S6-4 / S6-5

- `inference/src/judge.rs`：prompt + schema + 封装放在一起（`code-placement.md:27` + 原则 1 "Prompts live with the caller"（`:43`））。`Verdict` 从 `contracts` 导入（S1-1 已放好）。判读专用短 system ≈150 token，不复用对话主提示词（spec §4.3）。
- `S6-4` 不改 `ledger.rs` 的算法，只加一层"判读专用裁决"，与对话侧的小时桶共用数据、分开限额（判读 6 次/h + 20k 桶）。
- `S6-5` 的规则**以 spec 为准**（v2 稿抄错了三处）：忽略率 >50% 触发降温 ×2、上限 8×（**不是**"点击率 <25%"）；同一话题 `dedup-topic-mins`=10 分钟内不重复（**不是**"同窗口 5 分钟"——那是 §9 S5 行的验证口径，不是规则）；默认**关**（spec §11 已决：开机就把正文发到云端不该是默认行为），首次引导时显式征求。

### S6-6 设置面

§2.6 的 19 键（16 + 2026-11-24 修订新增的 3 个提前触发键）与 §7.1 的 6 键在 S1-3 已经落地，本步只做界面 + 清除按钮。**清除按钮要真的清 `UsageBucket`**，不是只清 UI 缓存——否则"我清过了"是假的。**热加载也要在这一步补**：生产链路今天一律 `RuleSet::default()`，`from_toml` 只在测试里被调（`tables.rs:371`、`model_router.rs:515`，均在 `#[cfg(test)]`）——不补加载路径，设置窗口把值写进文件也不会被读（spec §2.6）。

2026-11-24 修订后拆三片（避免一个巨 diff）：第 1+2 片 = Rust 底座 + Proactive/Activity/Usage 页（#338，PR #366）；第 3 片 = 清除确认、Advanced 页、行级默认与 Reset、打开设置时的 mtime 检查、a11y（#367）。`text-span-*` 与事件窗口只有 `[proactive]` 一个来源：`RecorderConfig` 从 `RuleSet` 派生，保存/Reload 时直接推给运行中的 Recorder。`remember_text` 在 `settings.json`（默认开），活动页另有 `text-span-settle-secs` 的第二入口与只读事件保留。`judge_schedule` 的宿主循环随 #339 接入，本步只把开关交给 `BubbleGate` 并落盘。2026-11-26 补（#385）：`dialogue-body-chars` 已进入 reader（替换硬编码 1500），`image-consent` / `text-floor` 改为在最终请求上决定是否随图；一次提问最多带当前屏一张图，更早帧与 return tail 帧不随提问发送。这些是界面搬迁前的行为修正，Proactive 页其余判读项仍需明确标注"已保存、尚未运行"。

**设置面重排实施记录（#383，P0–P5，2026-11-26～27）**：按"值归谁"分六片落地。P0 先修提问链路（见上）；P1 引入 `settings-ui.js`，把卡片、行、保存统一成 `status` / `form` / `instant` / `violations` / `reload` 一套词汇；P2 改为按卡片局部补丁保存，未显示的组原样保留；P3 把 Recorder 内存搬到活动页、提问内容搬到模型页、永不捕获列表搬到访问页；P4 让主动页用 Rust 的 `looksActive` 区分"已保存"和"正在运行"，节奏预设写真实间隔，规则文件陈旧改由顶部一条横幅负责；P5 补字段默认/范围说明、USD 标注、最近调用计数与中英文案。不重命名或删除任何 `rules.toml` 键，前端与后端同步发布。

---

## 11. 阶段 S7 / S8（后置，不在 M1–M3 里）

| 步 | 内容 | 前置 | 估时 |
|---|---|---|---|
| S7 | `ProbeSense` 拆进程 + 自动降级 + freeze p95 ≤150 ms + **两个 `WH_MOUSE_LL` 安装点合并** | S1-2 的三条消息 | 9 |
| S8 | 气泡 → 对话（观察作 ambient 补充项） | S6-5 | 5 |

**S7 可以先不做**：spec §2.7① 的"reader 只能读前台应用"说明拆进程解决不了那个限制——它解决的是崩溃隔离和 freeze 延迟。没有崩溃数据之前，拆进程是纯成本。钩子合并也归它：两个安装点分属两个进程（`recording.rs:284` 与 `ui/src/main.rs:1420`），合并必然跨进程，只能随感官归属整合一起做（spec §6.1）。

**S7 实施记录（#339）**：`probe` 新增 `SensePort`，同进程实现仍是 `LocalSense`（行为不变），`ProbeSense` 以一次带 bearer 的 `Freeze`（300 ms 死线）拿回元数据、再以 `FetchMedia` 取回兜底图；传输错误、超时、`Unsupported`/`Failed`、取图失败都降级回 `LocalSense`，而暂停与过期 revision 这类**策略拒绝原样上报、绝不本地绕过**。daemon 只在配置了 launch token 时提供服务并先验 token；应用调用方的有效 allowlist 到 Recorder 与 driver，旧 revision 拒绝，`respect_pause` 生效、暂停状态不可读时 fail closed 且按拒绝上报（客户端不会本地绕过）；拒绝时 UI 连正文/选区读取也一并跳过——暂停停掉的是全部感知，不只是像素。载荷仍只含元数据，图像字节是 `MediaRef` 后的临时项，取图与 freeze 一样受一条绝对死线约束。ui 以 `TWEAKIE_PROBE_SENSE_ADDR` + `TWEAKIE_PROBE_MEDIA_TOKEN` 选择性启用，且仅在 Recent Activity 开启时走 Probe（daemon 的 Recorder 始终在跑，否则会把用户关掉的事件带回载荷），默认仍是本地感官。Windows 侧两个 `WH_MOUSE_LL` 安装点合并为一个进程级钩子（点击/滚轮到 Recorder，合并后的移动到指针邻近），最后一个 watch 注销即卸载。实测（release，n=24）：p50 88.5 ms、p95 129.1 ms、max 134.4 ms；该次宿主拒绝截屏（`E_ACCESSDENIED`），因此 0 次带图，截图成本**未**计入这些数字，`freeze_p95_evidence` 可在交互桌面重测。

**S8 实施记录（#340）**：气泡的 Expand 不再把气泡文本预填成用户问题。它把气泡文本作为 **assistant 开场轮**写进 `Session` 与历史（`question` 为空），用户的下一条消息接着同一段会话；展开时在任何 Tweakie UI 出现之前拍的那份快照只作该轮的 ambient 补充上下文（`context_description`，仅描述、不含截图字节），第一条问题仍随请求发送完整抓取。回退开关是 `[proactive] enabled`：关掉后任何气泡都不能升起对话。`Conversation::title()` 跳过这种没有用户问题的开场轮，历史列表仍以第一条真实问题命名。

---

## 12. 排期（数量级，不是承诺）

| 阶段 | 步数 | 人日 |
|---|---|---|
| S0 | 2 | 3 |
| S1 | 3 | 7 |
| S2 | 4 | 13 |
| S3 | 5 | 14 |
| S4 | 3 | 8 |
| S5 | 6 | 19 |
| S6 | 6 | 20 |
| **S0–S6 合计** | **29** | **84** |
| S7 + S8 | 2 | 14 |

- 串行 84 人日（到 M3）
- `S1 ∥ S2` 之后关键路径 = 3 + 13 + 14 + 8 + 19 + 20 ≈ **77 人日**；S3 与 S4 部分重叠后 ≈ 73
- **单人 ≈ 17 周（84 ÷ 5）；两人（一条线专做 S2 的驱动改造）≈ 10 周**（v2 稿"单人 ≈15 周"连它自己的 81 人都除不对，已改）

若只能保一个里程碑，**保 M2**——它同时兑现"少占资源"和"少花 token"两条硬要求；M3 只兑现第二条的一半。

---

## 13. 每一步的定义完成（写进每个 issue 的 checklist）

1. `make check` + `make check-mac` 全绿（`scripts-test` / `layers` / `usecases` / fmt / clippy / test）
2. 新增行为有单测；**改变资源行为的步必须有计数器**（S2 的唤醒计数、S5 的编码计数、S6 的调用计数）
3. 有灰度开关 + 一行回退说明（写进 PR 描述）
4. 更新 `docs/updates/2026-*.md` + `docs/UPDATES.md`
5. 没新增第三方依赖（`Cargo.toml` diff 为空，除非 issue 里先论证）
6. 文件 LF、无 BOM（`.editorconfig`）

---

## 14. 五个最容易返工的地方（提前标出来）

| 陷阱 | 症状 | 怎么避开 |
|---|---|---|
| **`chars` 放错层** | 载荷层切正文，`total_chars` 语义坏掉，图价算错 | 只能在 `registry::capture()` 内部切（S3-2） |
| **加单 reader 工具** | Chrome 好、其他 app 正文全空 → 全部降级出图 → token 反升 | 必须是复合 rung（S3-3），单测断言 `capture()` 调用次数 |
| **只降置信、不做强制兜底** | 登录墙页面在 UiTree 拿到中置信就停，图永远出不来 | executor 阶梯结束后强制补跑 Screenshot（S3-4），验收断言"最终载荷含图" |
| **直接删 60 ms 循环** | 猫点不中（透明像素命中检测失效） | 先两档轮询拿数据，再换自己钩子唤醒（S2-1） |
| **删帧早于闸门** | AX 差的 app 从"有截图"退化成"只有地址" | S5-3 之前必须有 S4-3；S5-6 再等两个版本 |

---

## 15. 与设计文档的对账

**两套编号的映射**（spec §9 用 S0a–S5，本文用 S0–S8；v2 稿缺这张表，跨文档协作时踩过坑）：

| spec §9 的步 | 本文 |
|---|---|
| S0a（已完成，#301/#299） | — |
| S1a（已完成，#302） | — |
| S0b 事件驱动宿主循环 | S2-1..S2-4 |
| S1b 切片 + 复合 rung + 强制兜底 + 装配 | S3-1..S3-5 |
| S1c 正文读取时序 | S0-1 的裁决项 |
| S2 正文环 + 删帧 | S5-1..S5-6 |
| S3 判读 | S6-1..S6-6 |
| S4 拆进程 + 焦点事件 + 钩子合并 | S7 |
| S5 气泡 → 对话 | S8 |

本文每一步兑现 spec 的哪一节：

| 本文 | spec |
|---|---|
| S0-1 | §0、§3.0、§11、§15、附录 B |
| S0-2 | §2.6（16 键）、§7.1（6 键） |
| S1-1 | §2、§14.1 |
| S1-2 | §6、§13.4 |
| S1-3 | §2.6、§4.4 |
| S2-1..4 | §6.1、§7、§12、附录 A |
| S3-1..2 | §2.4、§2.7③ |
| S3-3 | §2.4.1①、附录 A |
| S3-4 | §2.4.1②、§2.5 |
| S3-5 | §2、§3.1、§3.2 |
| S4-1..3 | §9、§12 |
| S5-1..2 | §2.2、§5.1 |
| S5-3..6 | §5.1、§9、附录 B |
| S6-1 | §4.1、§4.1.1 |
| S6-2 | §4.2、§5.1 |
| S6-3..5 | §4.3、§4.4 |
| S6-6 | §2.6、§7.1 |
| S7 | §6、§2.7① |
| S8 | §4.5 |

---

## 16. 附录：issue 一览（可直接开单）

S0–S6 共 **29 步 → 30 个 PR**（S3-5 拆成装配与 UI 两个）；加上后置的 S7/S8，共 **32 个单**。按此表开一个 epic + 32 个子单，前置列直接写进 "Depends on"。若 S4-3 触发关键帧分支（见 §8），再加一单 `feat(recorder): keep up to four stable keyframes`（前置 S4-3、插在 S5-4 之前）——总数 33。

前置列"—"表示只依赖 S0，可与 S1 并行随时开工。

| 步 | issue 标题 | 前置 | 人日 |
|---|---|---|---|
| S0-1 | `docs(spec): maintainer freeze of the v3 spec` | — | 2 |
| S0-2 | `docs(rules): freeze the [proactive] 16-key and [usage] 6-key list before coding` | S0-1 | 1 |
| S1-1 | `feat(contracts): add ContextPayload and its parts` | S0-2 | 3 |
| S1-2 | `feat(contracts): add Presence/Freeze/Frozen probe messages with bearer auth` | S1-1 | 2 |
| S1-3 | `feat(rules): add the proactive and usage tables` | S0-2 | 2 |
| S2-1 | `perf(ui): wake the companion loop on pointer proximity instead of 60ms polling` | — | 4 |
| S2-2 | `perf(ui): drive window geometry from OS events with a 2s fallback` | S2-1 | 3 |
| S2-3 | `perf(recorder): block on a condvar instead of stepping 20ms` | — | 4 |
| S2-4 | `perf(ambient): drive focus and return-tails from OS events` | — | 2 |
| S3-1 | `feat(readers): slice the body around an anchor instead of from the front` | S1-1 | 3 |
| S3-2 | `feat(readers): thread the requested char count into capture` | S3-1 | 2 |
| S3-3 | `feat(probe): one composite rung that runs every reader` | S3-2 | 3 |
| S3-4 | `feat(probe): force the screenshot rung when the body is below the floor` | S3-3 | 2 |
| S3-5a | `feat(probe): assemble ContextPayload` | S3-4、S0-1 的 §3.0 裁决 | 3 |
| S3-5b | `feat(ui): three-source status line` | S3-5a | 1 |
| S4-1 | `feat(usecase): screen-only, text and text-only eval arms for the gate` | S3-5a | 3 |
| S4-2 | `test(usecase): five scenarios that decide whether text replaces pixels` | S4-1 | 3 |
| S4-3 | `feat(rules): maintain the AppClass::Visual list from the gate results` | S4-2 | 2 |
| S5-1 | `feat(recorder): a text-span ring beside the event ring` | S1-1 | 4 |
| S5-2 | `feat(recorder): carry spans in the attention clip and widen the event window` | S5-1 | 4 |
| S5-3 | `feat(recorder): gate the frame track behind frame_policy` | **S4-3**、S5-2 | 3 |
| S5-4 | `feat(recorder): flip the frame policy default to Text` | S5-3、#371（关键帧） | 1 |
| S5-5 | `test(recorder): measure the frame track's cost after the default flip` | S5-4 | 2 |
| S5-6 | `feat(contracts)!: drop earlier_frames and the frame tail` | S5-5（+两个版本） | 5 |
| S6-1 | `feat(ambient): a timer-driven judge schedule that always carries a digest` | S5-2 | 4 |
| S6-2 | `feat(ambient): digest the whole interval, not the last two minutes` | S6-1 | 4 |
| S6-3 | `feat(inference): a judged one-shot call that returns a Verdict` | S6-2、S1-1 | 3 |
| S6-4 | `feat(ambient): cap the judge's hourly spend in the ledger` | S6-3 | 2 |
| S6-5 | `feat(ambient): silence rules for the proactive bubble` | S6-3 | 3 |
| S6-6 | `feat(ui): settings for every tunable — rule hot reload, consent, Proactive/Activity/Usage pages`（第 3 片另见 #367） | S1-3 | 6 |
| S7 | `feat(ambient): run the senses behind a ProbeSense port` | S1-2、S6-5 | 9 |
| S8 | `feat(ui): turn the bubble into a conversation` | S6-5 | 5 |

`S5-6` 带 `!`（破坏性：删公开字段、升 `PROTOCOL_VERSION`），必须在 `S5-5` 连续两个版本达标之后单独发，且单独写变更记录。

---

## 变更记录

- 2026-11-19（v2）：首版。相对 spec §9 的三处实质调整——①把"事件驱动宿主循环"一行拆成 4 步，因为实测空闲唤醒是 68 次/s 而不是"接近 0"；②把 A/B/C/D 闸门从"验证手段"提升为**独立的阶段 S4**，并明确了它禁止 S5 越过它；③新增 S3-3（复合 rung）这一独立步骤，因为它是"Chrome 好、其他 app 全空"这个隐蔽退化的唯一防线。
- 2026-11-19（v3，本稿）：按两份外部评审与代码核验（基线 `f56c6fd`）全量重写——撤销幽灵步 S2-4（`probe_client.rs:769` 是测试代码），编号让给真正漏掉的焦点/return-tail 事件化；`TextSpan` 改回存正文（隐私=内存+清空）；S5-2 补事件环 600→1800 s；S5 拆出"翻转默认"步（4→6 步），M2 定义随之改写；S3-4 机制改为 executor 阶梯后强制兜底（Low 到不了 Screenshot）；arm 定义改为 B/B⁺/C/A + D 场景组（`address` arm 废除）；`Digest` 类型前移到 S6-1；规则名对齐 spec（`dedup-topic-mins`=10、忽略率 >50% 降温）；排期重算为 **29 步 / 84 人日 / 32 单**；行号全部重钉 `f56c6fd`；新增 spec §9↔本文映射表。
