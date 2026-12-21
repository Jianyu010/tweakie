# 上下文供给 v2：一份载荷，两种用法

状态：**已接受（Accepted，2026-11-20 maintainer 接受并冻结）**。本文件是实现依据，不是现状记录；"今天"一词一律指下方复核点上的代码。**部分已实施**：S0 用量账本已合并（#299 / PR #300），S1 的三个接缝——`idle_time`、`ReaderReport::content()`、`text_tokens` 合并——已合并（#301 / PR #302）。**D1–D6 已于 2026-11-19 裁决**（见 issue #297；D1/D2 带前置条件）；**§11 的五项待定已于 2026-11-20 全部裁决**（§3.0、§11）。
日期：2026-11-18 初稿（v1）；2026-11-19 复核（v2，更正表）；2026-11-19 全量重写（v3）；**2026-11-20 冻结（v3.1）：裁决正文读取时机（§3.0）与 §11 其余四项**。v2 的更正已并入正文，行号与"今天"全部重订到 commit `f56c6fd`（#306 合并后），并裁决了两份外部评审（§15）
路径约定：本文代码路径全部相对 git 仓库根（`tweakie/`），crate 一律在 `src/*` 下，例 `src/contracts/src/packet.rs:67`
证据级别：全文为**提议**；凡写"今天"的都能回代码核对（§8；行号对应 `f56c6fd`，之后每次合并都可能漂，评审以符号名为准）。11-19 复核的更正**已并入正文**，§15 只保留评审与修订记录；凡出现数字，按 §0.2 分三类标注

---

## 0. 摘要

**一句话**：把"每轮都截图、常驻录屏"换成"读正文为主、像素兜底"，两种模式共用同一套载荷字段（**猫那份是它的压缩版**）。

**三个数**（前 → 后）：

| | 今天 | v2 | 依据 |
|---|---|---|---|
| 一次对话的输入 | ≈7.1k token（**4 图 + 正文 150 字**这一角；同一句式按上界是 ≈8.7k），其中图占 90–92% | ≈2.1k（图 0–1 张） | §8、§3.2 |
| 常驻开销 | 2 fps 抓屏编码（**≈1.4 万次/h 是 Windows 单显示器 + 裁切可用**的上界；macOS 7 200/h，多显示器每多一块 +1 800/h）+ 250 ms 焦点轮询 + 提问后 50/150 ms 的 return-tail 轮询（§6.1）+ 两个鼠标钩子；空闲唤醒 ≈67 次/s | 事件驱动：**忙轮询 0**；计划唤醒删帧后 ≤1.5 次/s（隐私探测 1 次/s + 几何兜底 0.5 次/s，见 §7 分档） | §5、§6.1、§7 |
| 猫主动说话 | 不存在 | ≈1.2–1.7k/次（预算按 1.7k 记）；间隔内有变化就发（活跃 8–10 h **基线 32–40 次/天** ≈ **55–70k token/天**；#417 后无提前触发），多数是沉默 | §4.1.1、§4.2 |

**两个模式**：

- **模式一 用户主动对话**：热键 → 先固定状态 → 面板。四部分全用，图 0–1 张。
- **模式二 猫主动反馈**：定时判读 → 一次很小的调用 → 气泡或沉默。它取同一套字段的**压缩投影**：事件只给计数与情节、正文 400 字、`image` 与 `tail` 恒为空（§4.2 把这份窄投影叫 `Digest`）。

**不动的边界**（安全与礼仪，不是偏好）：allowlist、`capture_pause`、全屏/勿扰静默、车道预算、切片优先级。硬软分界见 §2.6。

### 0.1 怎么读

| 你是 | 读 |
|---|---|
| 想知道要动哪些文件 | **§14 落点**（一页表） |
| 要评审这个设计 | §1–§2，然后 §13 设计思考；修订历史与两份外部评审的裁决在 §15 |
| 要开始实现 | §9 迁移（每步带状态与施工编号）+ `docs/plans/2026-11-19-context-supply-steps.md` + 附录 A 接缝 |
| 只想看还剩什么没做 | **§9 的状态列** + §11 已裁（5 项，均不再留待定） |
| 想知道今天到底是什么样 | §8 现状证据（全带行号，基线 `f56c6fd`） |

### 0.2 数字分三类，别混

| 类别 | 含义 | 例 |
|---|---|---|
| **实测** | 代码里读得到，带 `文件:行号` | `MAX_INLINE_CONTENT_CHARS = 65 536`（`src/protocols/src/readers/report.rs:65`） |
| **估算** | 由实测推算，写明算式 | system 1 876 字符 ÷ 4 ≈ 471 token |
| **提议** | 本文建议值，无代码依据 | 判读间隔 900 s |

**提议值一律进 §2.6 的设置面让用户改**，不要当成既定事实引用。

---

## 1. 三条信息的分工

| 层 | 回答什么 | 来源 | 成本 | 谁用 |
|---|---|---|---|---|
| **事件** | 发生了什么（切到哪、点了什么、滚了没） | OS 钩子 | ~0 | 对话的 referent、判读的调度 |
| **正文** | 内容是什么 | reader（UIA/AX/DOM/PDF/DOCX/字幕） | CPU 几十 ms，**0 token** | 对话主源、判读 |
| **像素** | 看起来什么样 | 1 张截图 / 裁切 | 1 次编码 + 0.6–2k token | 只在正文不足时 |

---

## 2. 载荷的严格定义

```rust
// 类型名建议 ContextPayload：model-call 里已有两个私有的同名 Payload
// （anthropic.rs:268、openai.rs:241），公开类型重名会在 import 时误导。
pub struct ContextPayload {
    pub sensors:  SensorsPart,
    pub recorder: RecorderPart,
    pub reader:   Option<ReaderPart>,
    pub image:    Option<ImagePart>,
    pub tail:     Option<AttentionTail>,   // 本轮的 return tail；提交后才存在，见下
}
```

模式二不另建类型：它取 `sensors` + `recorder` 的摘要 + `reader.body`，`image` 恒为 `None`，`tail` 恒为 `None`。

四个部分在今天的代码里对应什么：

| 部分 | 今天在哪儿 | 今天的内容 | v2 怎么变 |
|---|---|---|---|
| **sensors** | `ContextPacket` 的 `app_name/app_id/window_title/document_path/url/selected_text/cursor_in_screenshot` | 焦点状态，外加**一张截图**（`screenshot_jpeg`） | 截图**提出来**成为独立的 `image`；新增 `idle_ms` |
| **recorder** | `ContextPacket` 的 `recent_activity` / `earlier_frames`，以及 `post_tail` | **录屏帧**（`EarlierFrame` 自带 jpeg）+ 事件时间线 | 帧删除；历史改由「事件环 + 正文环」承担 |
| **reader** | **不在链路**（`hunt.rs:164-196` 只挂 `screenshot`，`:162-163` 的注释明说 "Only the screen exists today"） | —— | 新增：`ReaderReport` 切片出正文 |
| **图** | 混在 sensors 里，每次必拍 | 1 张全屏 | 独立可选：按 `ImageConsent` 决定拍不拍，按正文长度决定发不发（`ImageReason` 记录原因） |

**两处今天的归属错误**（v1 写错了，这里更正）：

- `post_tail` **不是** `attach_attention` 塞的：`attach_attention`（`probe/src/attention_packet.rs:25`，#305 起与注意力启发式同住）只写 `recent_activity` + `earlier_frames`（`:44`、`:46`），`post_tail` 在 `ambient-rt/src/session.rs:255` 才写。
- `ContextPacket.return_tail`（`packet.rs:33`）在四个部分里没有位置——`v0.rs:47-49` 明确说它不是 evidence item。v2 给它一个明确落点（`tail`），否则它会像今天一样在两条装配路径里各走各的。

### 2.1 sensors：焦点状态（不含图）

```rust
pub struct SensorsPart {
    pub captured_at: SystemTime,
    pub app_name: Option<String>,
    pub app_id: Option<String>,
    pub window_title: Option<String>,
    pub document_path: Option<String>,
    pub url: Option<String>,
    pub selected_text: Option<String>,      // ≤2 000 估算 token（8 000 拉丁字符）
    pub cursor: Option<(f64, f64)>,          // 只在与 image 同时发时才有意义
    pub idle_ms: u64,                        // 新增：distance to last input
    pub capture_issues: Vec<String>,
}
```

与今天的差：**去掉 `screenshot_jpeg`**（提成 `image`），**加 `idle_ms`**（`driver.idle_time()`，见 §5.3）。其余字段一一对应，语义不变。

`capture_context` 里那个"读第二次焦点"必须保留（`sensors.rs:92`）：读到一半用户切走了就丢弃文本，这是正确性而不是冗余。

### 2.2 recorder：事件环 + 正文环（帧的替代）

```rust
pub struct RecorderPart {
    pub events: Vec<AttentionEvent>,   // 渲染成 ≤8 行（对话）/ 合成情节（判读，§4.2）
    pub spans:  Vec<TextSpan>,         // 正文环，最近 text-span-keep 份
    pub tail:   Option<AttentionTail>, // 上一轮提交后你去了哪（只剩事件，没有帧）
}

pub struct TextSpan {
    pub at: SystemTime,
    pub target: TargetKey,     // app_id + app_name + (host | document)
    pub text: String,          // ≤ text-span-tokens（默认 400）；只在内存，随下面的清空策略走
    pub total_chars: usize,    // 原文总长，"这里还有更多"
    pub anchor: BodyAnchor,    // 这份正文是按什么锚点切的
    pub hash: u64,             // 去重判据（同 target 未变则不新增）；不是替代正文的存储
}
```

**这是"帧的替代"**，不是新增一个新鲜玩意：

| 今天 `earlier_frames` 回答的 | v2 `spans` 回答的 |
|---|---|
| "切走前那页长什么样" | "切走前那页写了什么" |
| 每帧一张 JPEG，最多 15 MiB（`frames.rs:44`） | 每份 ≤400 字，默认 6 份 ≈ 5 KB |
| 只能给看图模型 | 任何模型都能用 |

**环存正文，隐私靠"只在内存 + 清空"，不靠哈希化。** v2 施工稿曾把 `TextSpan` 画成"只存 `body_hash` + `chars`"，两份外部评审一致指出它与本节（"写了什么"）、§4.2（判读要发 2 段正文）自相矛盾——哈希喂不了模型，"刚才那页写了什么"就永久丢失。已按本形状冻结；`hash` 只用于去重。

**填充时机**（这是唯一新增的读取，要算清楚）：

```
窗口稳定 ≥ text-span-settle-secs（默认 5 s）→ 读一次正文 → 去重后入环
```

- 不是"每次切换都读"：快速 alt-tab 不读，只有真的停下来看才读；
- 按每天 200 次"稳定切换"算 ≈ 10–40 s CPU/天；
- 去重：同 target 且正文 hash 相同则不新增；
- 可关：`text-ring = false` 时退化为"只有事件"，代价是"刚才那页写了什么"丢失。

**采样器（#384，2026-11-26）**：生产写入端落在 `probe::text_sampler`，UI 进程启动一个写自己的 Recorder；Probe daemon 在启动参数允许时（`--remember-text` / `TWEAKIE_PROBE_REMEMBER_TEXT`，默认关——它读不到 `settings.json`）才启动，写 daemon 自己的 Recorder。判定用三条同时成立的静默——前台窗口、事件环（focus/click/scroll）无新事件、`driver.idle_time()` ≥ `text-span-settle-secs`——然后走与捕获相同的 `read_reader_context` + `ReaderRegistry::capture(..., body = text-span-tokens)`；正文取自 `capture.parts` 的结构化记录（`ReaderReport::part()`，同一份 body 账目，不再把渲染块解析回来，也不再在采样器里做第二道从头截断），截断方向跟随 reader 的锚点（tail 从后保留）。`TargetKey` 从 reader 的 locator 取（URL 取 host、文件/未保存文档取 path/名字；kind 为 `url` 但解析不出 host 时两项都留空），并带上 driver 给出的 app 显示名（`app_name`，旧 payload 缺省为空；`app_id` 仍是身份/去重键）。同一段静默只读一次（`SampleGate` 记已处理的最新事件时刻），新的焦点/点击/滚动才开启下一段；环在没有新事件的情况下被清空（切换会话、`remember_text` 开关）时 Recorder 的清空计数前进，采样器据此重读当前页。Tweakie 自己的窗口不读，也不消耗这段静默——录制器不为自己的窗口记焦点事件，关掉面板回到同一页时不会有新事件。读取前后都核对 `capture_policy_revision`，期间变了就丢弃正文；pause 不可读、app 被排除、Tweakie 自己的窗口都不读；`remember_text` 关闭时不读。排除判定跟随 driver 的实时 allowlist（设置页已把 never-captured 并进去），不另存一份快照。循环挂在 Recorder 的 focus source 上（事件立刻唤醒，1 s 兜底只查开关与静默时钟），不做内容轮询。`text-span-settle-secs` 在每次等待前从 Recorder 的原子量读取，设置保存即刻生效。

**消费端派生（#599，2026-12-17；#602 接入提问）**：`probe::ring_text`（`ambient_rt::api` 继续再导出）的 `ring_items` 把 `(since, at]` 内的 span 派生为 `RingItem`（时间、短来源标签：host → document → app 显示名，都不存在时为空、不回落原始 app id；锚点；按锚点方向截断的摘录；仅在摘录短于来源时的 `total_chars`；不含 hash），`RingItem::render` 渲染成一行（`HH:MM (source, anchor): "text" [N chars in all]`，head 锚点省略）。**#602（2026-12-17）**起，提问时 Recorder 给模型的文字（`attention_packet::attach_attention` 写入的 `recent_activity`，经 `v0` 渲染为 `<item tool="recorder">`）在事件时间线之后追加最新的若干份环内正文（`RingItem::render()`，最新在前，份数由 `proactive.text-span-send` 控制，默认 2、范围 0–6 且不超过 `text-span-keep`，每份摘录预算复用 `text-span-tokens` 默认 400；时间线预算仍为 `recent-activity-tokens`）。环内 span 本身已受 keep 与清空规则约束，全部在候选范围内（不按当前页过滤：`attach_attention` 运行在捕获阶段，reader 正文结果尚未产生，而 `TargetKey` 对网页只记 host、同站换页无法区分；最新 span 与 reader 正文可能重复一份当前页内容，这一重复是有意接受的代价）；没有事件但环里有 span 时该 item 仍存在；该文字仍不进 `describe_for_history()`。`attach_attention` 通过 `ActivityLimits { tokens, spans, span_tokens }` 接收三项限制，`LocalSense` / `ProbeSense` 用 `with_activity_limits` 注入（`with_activity_budget` 保留，只改时间线预算），daemon、probe-cli 与 usecase 使用默认值。proactive digest 的摘录与 Recorder 的二次截断也改为按锚点方向（tail 留末尾）。去重仍只比身份字段（`app_id`/`host`/`document` + `hash`）；`set_max_tokens` 改变预算后已有条目视为过期，同一目标和 anchor 的下一次采样直接替换它，`app_name` 只是标签。
- **环的份数要盖住一个判读间隔**：K=3 是按 30 秒级切换写的；判读间隔 900 s 时，一个间隔内可能有 3–6 个不同页面，所以 `text-span-keep` 默认 **6**（§11 已不再待定此项）。

**清空时机**（任一发生即整环清空；D6 在 v2 的 pause/allowlist/策略 revision 之外补全了后两条）：

```
capture_pause 生效 · allowlist 变更 · 策略 revision 变更 · 会话切换/退出 · 进程退出
```

正文永不落盘（§10 风险 4）；环被 dump 也只在内存转储里可见，且随上述任一条件清空。

`recorder.tail` 保留但无帧：它回答**上一轮**提交后切到了哪个窗口、点了什么（`ContextPacket.post_tail`）。**本轮**的 return tail 不在这里，而在载荷顶层 `tail`——freeze 时它还不可能存在，由 Session 在 tail 落定后填入（#406）。两个字段不互相复制。`AttentionTail` 自带的 `frames` 字段（`contracts/src/attention.rs:41`）在灰度期保留但正文路径恒空，S5-6 删帧时一并移除（破坏性变更，见 §9）。

### 2.3 reader：地址、位置、锚点、正文

`ReaderReport`（`src/protocols/src/readers/report.rs:275`）已经把四件事分开了：

| `ReaderReport` 字段 | 是什么 | 进载荷的哪一部分 |
|---|---|---|
| `locator { kind, value, confidence }` | **地址**：文件路径 / URL / 未保存文档的显示名 | `ReaderPart.locator`（摘要） |
| `position[(name, value)]` | **在哪**：key 是自由字符串，各 reader 自定（真实取值见下表，**不是** `scroll`/`caret`/`timecode` 这种统一名） | `ReaderPart.position`（摘要） |
| `attention[(name, value)]` | **注意力锚点**：目前只有 `selection` | `ReaderPart.attention`（摘要） |
| `content` + `content_total_chars` + `content_truncated` | **正文**：按位置取的内容窗口 | `ReaderPart.body`（切片后） |

```rust
pub struct ReaderPart {
    pub tool: String,                      // "webpage_reader" / "pdf_reader" / "screen_text_reader"…
    pub locator: (String, String),         // (kind, value)；要强类型就把 LocatorKind 迁进 contracts
    pub position: Vec<(String, String)>,   // reader 的真实 key（viewport_scroll_pct / page / line…）
    pub attention: Vec<(String, String)>,  // 现只有 selection
    pub freshness: Freshness,              // live / saved / stale / unknown
    pub body: String,                      // ≤ body-tokens；registry 内已切（§2.7③）
    pub total_chars: usize,                // = content_total_chars（report.rs:294），沿用不新造
    pub truncated: bool,                   // = content_truncated 语义
    pub anchor: BodyAnchor,                // 切片实际用的锚点（枚举，见 §2.4）
}
```

三条形状约束（v1 的错误，v2 更正表提出、本稿冻结）：

1. `tool` 用 `String`，不是 `&'static str`——S7 拆进程后载荷要 `Deserialize`，`&'static str` 做不到。
2. `LocatorKind`（`report.rs:130`）与 `Freshness`（`report.rs:192`）今天定义在 **L2 的 `protocols`** 里；`contracts`(L0) 不能反向依赖。二选一：把这两个类型迁进 `contracts`，或载荷里用 `(String, String)` 与自有枚举。**默认后者**（少动别人的 crate），S0-1 可改判。
3. 三源摘要（§3.1）要显示 Tool / Position / Attention / Freshness，所以这四个字段不能省——v1 稿只有 app/host/locator 的版本不够。

所以回答"正文是地址吗？还是一些描述"：**都不是。**
地址在 `locator`；正文是 reader 按"用户在哪"取的**内容窗口**；对视频/音频，那个窗口就是**当前位置附近的字幕/转写**（描述性文本），URL 在 `locator`。

各类型实际给什么（来自 #205 的落地代码，位置 key 已核对到行）：

| 类型 | 地址（`locator`） | 正文（`content`） | 位置 key（`position`） | 今天上限 |
|---|---|---|---|---|
| 网页 | URL | 正文 + `--- links ---` + `--- viewport ---` 三段（`webpage.rs:399-432`） | `viewport_scroll_pct`（`webpage.rs:505`） | 64 KiB（`webpage.rs:35`） |
| PDF | 路径 / 远程 URL | **当前页**文本 | `page`（`pdf.rs:553`） | 16 KiB（`pdf.rs:40`） |
| 文档 | 路径 | 全文起始窗口（Office/Notepad 另给光标行） | `line` / `column` / `line_text`（`document.rs:679-688`） | 64 KiB（`document.rs:47`） |
| 视频 | 页面 URL / 文件 | **当前位置 ±30 s 的字幕**（无字幕则空） | `observed_s`（`video.rs:1049`）/ `caption.anchor_s`（`video.rs:478`） | 8 KiB（`video.rs:50`） |
| 音频 | 文件 / 流 | **当前位置 ±30 s 的转写** | `transcript.anchor_s`（与 video 同族） | 8 KiB（`audio.rs:50`） |
| 聊天/邮件/终端 | **没有**：`ReaderLocator::none()`，窗口名进了 `position.window`（`accessible.rs:144-145`） | UIA/AX 树渲染出的文本 | `window` | 20 000 字符（`src/protocols/src/ui_tree.rs:19`） |
| 画布/游戏/远程桌面 | 无 | **空** → 落到图 | 无 | — |

关键结论：**"注意力附近的字"不是外面猜的，是 reader 自己按 `position` 里的 `page` / `viewport_scroll_pct` / `line` / `anchor_s` 和 `attention.selection` 取的。** 我们要做的不是重新排序，而是**再切一刀**。

另外这条要更正：`attention` 里出现过的 key **只有 `selection`** 一个（7 处调用全是它），但它有时也会被写进 `position`（`document.rs` 的 live 位置段）。所以切片时两个字段组都要看，不能只看 `attention`。

**多个 reader 之间是 fallback 链，不是并列**（这条决定载荷里的 `reader` 是怎么来的，原稿漏了）：`ReaderRegistry::capture()`（`registry.rs:309`）先跑所有 `applies()` 为真的具体 reader，**只有当它们都没产出正文时**才跑通用的 `AccessibleTextReader`（它在注册表里排最后，`probe-cli/src/main.rs:334-352` 的注册顺序就是这个用意），跳过时写一条 `Downgraded`（`registry.rs:382-388`）。所以"一个 reader"= **跑一串、取第一个有内容的**，不是"先分类再挑一个"——不需要分类器。

### 2.4 正文切片：把 8–64 KiB 切成 N 个估算 token

**真缺口只剩一个**（切片原语），其余今天都有：

| 项 | 现状 | 补法 |
|---|---|---|
| 切片原语 | 只有 `content_window(text, max_chars)`，采集时一次截断 | 加 `ReaderReport::slice_body(anchor, TextBudget) -> (String, BodyAnchor)`，返回**实际使用的锚点**（缺失时退 Head 并留痕）；预算按 `common::tokens` 的估算花，没有按字符切的同类实现 |
| 只读访问器 | **已有**：`ReaderReport::content()`（`report.rs:440`，随 #302 落地），返回的正是 `render()` 在分隔符之后追加的那段窗口，并有 `content_is_the_window_render_appends` 测试锁定 | 不需要再补 |
| 锚点不止选区 | `attention` 的 key 只有 `selection` | 切片时同时读 `position`（key 见 §2.3） |
| 两级上限 | reader 的原始窗口是物理上限，按字符计：PDF 页 32 000、web 正文 64 KiB、transcript/captions 32 000、ui_tree 32 000（均从 `MAX_BODY_BUDGET` = 8 000 估算 token 推出）；载荷层再按用户的 token 预算切 | 原始窗口只保证覆盖最大的配置预算（6000 token ≈ 24 000 Latin 字符），读者仍要服务 `expand` 全文；**语义上限只在载荷层用 token** |

锚点是**枚举**，不是 v1 稿的 struct：

```rust
pub enum BodyAnchor {
    Selection,                      // attention.selection 非空
    Viewport { scroll_pct: f64 },   // position.viewport_scroll_pct
    Page { page: u32 },             // position.page
    Line { line: u64 },             // position.line
    Timecode { anchor_s: f64 },     // position.*_anchor_s（视频/音频窗口已按时间居中）
    Tail,                           // screen-text：正文末尾 N 个估算 token（聊天/日志/编辑器的新内容在底部；窗口必须真的来自文档末尾）
    Head,                           // 以上都无 / 锚点缺失时的退路
}
```

优先级（确定性，无分类器）：

```
1. attention.selection 非空             → Selection（天然就是"注意力"）
2. position.viewport_scroll_pct 存在     → Viewport
3. position.page / line / *_anchor_s 存在 → 该位置往后 N 个估算 token
   （视频/音频的窗口本身已按时间居中，取前 N 个估算 token）
4. screen-text 且窗口来自文档末尾       → Tail，正文末尾 N 个估算 token
   （只能从头部前向读的通道——如 WPS COM——退回 Head，不冒充 tail）
5. 以上都无                             → Head，正文开头 N 个估算 token
6. content 为空                         → reader = None → 走图兜底（§2.4.1②）
```

**长度要分三个数报**：`content_total_chars` 与 `content_included_chars`（`report.rs:294-295`，渲染在 `:509-515`）都是事实，切片后继续沿用，**不要新造字符字段**；#585 另加 `content.tokens`，是切完的正文按 `common::tokens` 估算出的 token 数，给正文下限比较、reader 排序、用量记录和 digest 摘录共用。"reader 只拿到 0 字"和"读到 20 万字只给你 400 token"是两件完全不同的事：前者要落图，后者只要说"这里还有更多"。摘要显示 `正文 400/3.2k`（字符，事实）。

#### 2.4.1 四条实现约束（由现有代码决定，不是可选项）

这四条是复核代码时发现的：不写进设计，实现一定走偏。

**① 载荷里的 `reader` 只能来自一个复合工具，不能给六个 reader 各挂一个 manifest。**

`plan::build`（`probe/src/plan.rs:61-64`）每个 tier **只取第一个**符合条件的 manifest：

```rust
let on_tier: Vec<&ToolManifest> = catalog.iter().filter(|m| m.tier == tier).collect();
let manifest = on_tier.iter().copied().find(|m| m.side_effect <= MutatesShadowView);  // 只取第一个
```

而六个 reader **全部**声明 `Tier::Text`（`webpage.rs:129`、`video.rs:341`、`audio.rs:301`、`pdf.rs:172`、`document.rs:115`、`accessible.rs:55`）。所以按"一 reader 一 manifest"挂进 catalog，阶梯只会调度注册顺序里的第一个（`webpage_reader`），**PDF/文档/音视频永远不跑**——开 PDF 时它 `applies()` 为假，这一层直接空手而去。

正确形态：一个 manifest 名（如 `readers`），`invoke` 内部调 `ReaderRegistry::capture()`（`registry.rs:309`）。这也正好对上 §2.3 的 fallback 链语义。`plan.rs:9` 的注释承认了这一点（"choosing between two tools on one rung needs the Strategist"）——在 #53 之前，一个 tier 就只能有一个工具。

**② 空正文必须显式保证"图兜底"，降 `Confidence::Low` 不够。**

第 5 条优先级有两个静默失效点，v1 只修了第一个：

- **（v1 已修）空正文不出 Low。** `into_evidence`（`report.rs:603-630`）调 `render()`，而 `render()` **永远**输出元数据块 + `---` + 正文窗口，所以即使正文为空，`EvidenceContent::Text` 也非空；`assembler::is_empty`（`assembler.rs:158`）判的是 `text.trim().is_empty()` → **false**；executor 于是走 "answered at the text tier" 分支并 `return`（`executor.rs:214-223`），**截图 rung 不再执行**。
- **（v3 补）Low 只保证"继续"，不保证"到达"。** executor 对 Low 的定义是"保留该项 + 继续下一层"（`executor.rs:202-213`），但**遇到 Medium/High 就直接返回**（`executor.rs:214-223`）——登录墙网页恰恰是 UiTree 容易给出中置信的场景：正文空的页面 + 一棵有文字的 UI 树，阶梯在 UiTree 就停了，**永远走不到 Screenshot**，"地址和图同时在载荷里"不成立。

所以修法必须是**显式保证**，不能只靠置信度：正文 < `text-floor-tokens` 时，executor 在阶梯结束后**强制补跑 Screenshot rung**（无论中间层给过什么置信度；`VisualApp` 场景本来就该出图，不受影响）。落点在 `probe/src/executor.rs`（装配器没有截图能力，`assembler.rs:15-27` 的 imports 里没有任何 capture/media 依赖，改它是改不动的）。**验收断言"最终载荷含图"，而不是只看 `ImagePart.reason`**——这正是 §9 的 D 组要守的。

净效果对照：登录墙网页、JS-only 页面、无文本层 PDF 会从"有图"退化成"只有一行地址"——正好是 §10 风险 1 那类应用；强制兜底把这个退化堵死。

**③ 切片必须复用 `ContentWindow` 的记账，不能另起一套。**

`bound_content`（`report.rs:642`）已经把 `total_chars` / `included_chars` / `truncated` 算好并渲染（`:509-515`）。再切一刀若另存一份数字，就会出现"哪个才是原始长度"的二义性，而 §2.4 的立场恰恰是"不要新造字段"。所以 `slice_body` 必须只改 `included`/`truncated`，`total` 沿用。

**④ `2 s` 是整轮 hunt 的预算，不是 reader 的预算。**

`Lane::Quick` 给的是 `time: Some(2s)` + `tokens: Some(10_000)`（`ambient-rt/src/lanes.rs:25-26`）；`executor::run` 用它算 deadline（`executor.rs:89-91`），`narrowed()` 传给每个工具的是 `deadline - now`（`:318-338`）。所以 reader 拿到的是**剩余量**，而前面截图/种子已经用掉一部分。

两个后果：**(a)** 能进 S1 热路径的 reader 必须是便宜的（文件解析尚可；网页匿名 fetch 大概会经常 `OverBudget`，`registry.rs:260-277` 超时即丢弃结果）——这正是 §2.2 正文环存在的理由：预先读好，热路径只取快照。**(b)** 正文环需要 app 内一个常驻采样循环（"稳定 ≥5 s 读一次"）；它已由 `probe::text_sampler`（#384）在 UI 与 daemon 两个宿主中实现，挂在 Recorder 的焦点源上，不再依赖 UI 的 `sleep` 循环。

### 2.5 image：提出来的一张图

```rust
pub struct ImagePart {
    pub media: MediaRef,                   // 字节走 FetchMedia（ADR-0008）；载荷只带引用
    pub width: u32, pub height: u32,       // 生产端填真实值（今天恒为 0，v0.rs:281-282）
    pub display: u64,
    pub region: ImageRegion,               // FullDisplay | Rect
    pub cursor: Option<(f64, f64)>,
    pub reason: ImageReason,               // TextTooShort | ReaderFailed | VisualApp | UserAsked | Referent
    pub consent: ImageConsent,
}
```

v1 稿的 `jpeg: Vec<u8>` 与 §6"字节走 `FetchMedia`"直接矛盾（内联等于又走一遍 payload），已删。验收也换掉：`size_of::<ImagePart>() < 64` 对含 `Vec` 的结构**恒真**（Vec 的字节在堆上，结构体里只有 24 字节的头），证明不了"没内联"；改为**字段清单里没有任何字节容器 + serde 序列化样本 <1 KB**。

`ImageReason` 冻结为 5 值：`TextTooShort`（含正文为 0）、`ReaderFailed`（reader 报错/降级，issues 留痕）、`VisualApp`（名单/全屏/SMTC）、`UserAsked`（对话里要图）、`Referent`（"指代刚滚过的图"，配合 §9 的关键帧分支）。

三个决定分开，各自有输入：

| 决定 | 时机 | 判据 | 默认 |
|---|---|---|---|
| **拍不拍** | 热键、UI 出现前（不可延后） | 用户图片授权 | `Fallback`：拍 |
| **发不发** | 装配时（已知正文量） | `body` 为空或 < `text-floor-tokens`；或属视觉类应用 | 正文够就不发 |
| **发哪块** | 装配时 | 前台窗口 rect vs 光标区 | 裁切优先 |

**2026-11-26 落地（P0 / #385）**：一次提问最多带一张图，且只带用户此刻所在的屏幕；Recorder 的更早帧与上一轮的 return tail 帧不随提问发送（它们的事件与文字仍在）。决定点以最终 `ContextBundle` 为准（提问由 hunt bundle 构建，`ImagePart` 只是面板载荷的镜像），所以 reader 的最终正文已经知道；预读已经拿到正文时，hunt 在装配前就用它决定，避免先为一张随后要丢弃的图挤掉文字：`never` 一张不发；`fallback` 只在正文缺失、为空、低于 `text-floor-tokens` 或应用属视觉类时发当前屏；`always` 在有图片能力时发当前屏；`supports_images=false` 恒优先。面板的 `ImagePart` 跟随过滤后的请求里**实际保留**的那张图：保留时从 Session 另存的 look `ImagePart` 恢复同一 `MediaRef`（策略清掉镜像后若后续提交改为发图，仍能放回），未保留时清空；最终守卫在放行时也只保留最新一张图（当前屏），用量计数按过滤后的请求统计，因此与实际发送一致。`never` 只承诺"不发"，不承诺"不拍"：UI 出现前的共享抓取路径仍会生成内存快照，把抓取本身也关掉需要 Probe/协议上的开关，另作后续项；界面的选项名也应写成"Never send"，而不是"Never capture"。`dialogue-body-tokens` 现在真正传给 reader，替换了原先硬编码的 1500。这三项在设置 → 模型 →“提问时发送的内容”卡片里，与它们的效果同页；主动页不再显示它们。

判据必须诚实：**driver 没有窗口类名**（`FocusedApp` 只有 name/id/pid/title/document/display/window，`driver/src/lib.rs:361-378`）。所以"视觉类"先用三个现成信号拼：SMTC 正在播放、app_id 名单（放 `rules` 当数据，`AppClass::Visual` 是 v2 要新建的分类，今天 `rules` 里没有）、全屏。注意**全屏不能写成 `VisibleWindow.rect == display`**：`rect` 是 0..=1 的分数矩形（`driver/src/lib.rs:417-418`）、`display` 是 `DisplayId`，两者不可比，要另取显示器尺寸换算。

**计价必须和裁切一起上，否则只涨不省**：

- 今天：`Image.width/height` 恒为 0（`v0.rs:281-282`——旁边 `:280` 是解释性注释 "The capture records bytes, not dimensions; the assembler prices it by the target."，**不是 TODO**），`region` 恒为 `FullDisplay`（`:284`），所以永远走 `TargetModel::image_tokens` 的固定价 1 600（`contracts/src/hunt.rs:38`；计价点在 `src/probe/src/assembler.rs:297-305` 的 `estimate_tokens`，`render.rs` 本身完全不计价）。
- 改成按真实宽高（`w×h/750`）后，全屏 1512×982 要 **1 980**——比今天**贵 24%**。只有裁到 800×600（≈640）才真省。
- 所以这两件事必须同一个 PR：**先让宽高是真的，同时让裁切可用**；分开上，用户只会看到账单涨。

**2026-11-27 落地（#404，属 #388）**：宽高与计价先落地，裁切未随行，这是一次有意的偏差，理由如下。#385 之后提问只带"此刻所在的屏"这一张图，更早帧和 return tail 帧不再随提问发送，所以"计价涨 24%"影响的是这一张全屏图，而不是四张；预算装配仍会按 10k 上限裁文字，不会超支。真实裁切需要 driver 按区域抓取（现有 `ScreenshotRequest` 只有 `max_dimension` 和 cursor crop，没有区域参数），属于另一项改动；`ImagePart.region` 的形状不变，仍是 `FullDisplay`。`#385` 的"一张图"策略、隐私闸门和载荷形状未变，只有估价变了：`common::tokens::image_tokens` 按 `w×h/750` 向上取整（1512×982 → 1980，800×600 → 640），尺寸未知（旧媒体、读不出的头）时依次退到生产端 estimate、`TargetModel::image_tokens`，并追加 `Downgraded` 说明，不再静默 1600。Recorder 的每帧、packet 的当前屏、`v0` 构建器都已填真实宽高；`probe` 装配器、runtime 的 context engine 和评测的 `bundle_tokens` 用同一函数，面板与用量估价因此一致。

**2026-11-27 落地（#406，属 #388）**：两个 tail 字段按本节的设计分家，不再互相复制。`ContextPayload.tail` 是**本轮提问的 return tail**（提交后焦点去了哪，仅事件）；`RecorderPart.tail` 是**上一轮的 post tail**（`ContextPacket.post_tail`）。载荷在 freeze 时装配，那时 return tail 尚不存在，所以装配器把顶层 `tail` 留空，由 `Session::attach_tail(Return)` 在 tail 落定后填入，并按 #385 清掉帧；`attach_tail(Post)` 写 `ContextPacket.post_tail`，并把去掉帧的同一份镜像到 `RecorderPart.tail`（载荷只带元数据），二者始终是同一个 tail；装配器装配时也把 packet 的 post tail 去帧后放进 `RecorderPart.tail`。载荷的 post tail 是 look 的快照，`begin`/面板打开时不清（否则装配好的 tail 在提问前就丢了）；turn 结束时 `clear_tails` 清 packet 与载荷的 return tail，`clear_look_post_tail` 把 packet 和载荷的 post tail 一起清掉——两者同寿，状态行才不可能说"没有"而载荷还留着（F7）。`ProbeSense::look_from_payload` 只把 `recorder.tail` 还原回 `ContextPacket.post_tail`；顶层 `tail` 一概忽略——freeze 回复发生在提交之前，本来就不可能有 return tail，而旧装配器会把 post tail 复制到顶层，若按新含义读就会凭空造出一个用户没做过的 look。`looks_empty` 同样不把顶层 `tail` 算作内容，否则一条只有它的回复会被当成真实 look、绕过拒绝分支。`ContextSummary::from_payload` 的两个 tail 都读 payload（顶层 `tail` 与 `recorder.tail`），不再读 packet 的第二份副本；packet 只提供 earlier screen 数量，以及 S3-5a 仍随请求发送的截图。`reset_*` 在安装新 look 前先 `cancel()` 旧 turn，否则旧 turn 的清理会把刚装上的新 look post tail 清掉（F8）；`set_payload` 整份替换载荷时按 packet 重建两个 tail（去帧），使摘要与请求保持一致（F9）。契约、装配器、跨进程还原和 Session 各有一条测试钉住这个所有权。

### 2.6 这些数字归用户：设置面

正文长度、判读间隔、历史深度这类"成本 × 体验"的权衡，进设置由用户调。**本表是 `[proactive]` 的 18 个键**（§7.1 的 `[usage]` 另有 6 键），S0-2 按此冻结、S1-3 按此落地，后面三个 PR 不再改字段名。S6-6 按 #338（2026-11-24 修订）曾把 §4.1 的三个提前触发阈值定名入表（`dwell-first-mins` / `dwell-second-mins` / `idle-return-mins`），扩到 19 键；**#417（2026-11-30）删除全部提前触发，这三个键随之出表，回到 16 键**（旧 `rules.toml` 里的它们由迁移逻辑剥离，不报错）；**#593（2026-12-16）加入 `recent-activity-tokens`，共 17 个键**；**#602（2026-12-17）加入 `text-span-send`，共 18 个键**。

**可调（软请求）**。正文相关的五个键与最近活动时间线键都是**估算 token 数**（`contracts::TextBudget`），用 `common::tokens` 的同一基准计量：Latin 约 4 字符/token，CJK 约 1 字/token，所以同一个数对两种文字携带的信息量相当；字符只用作物理安全上限。

| 项 | 默认 | 范围 | 影响 |
|---|---|---|---|
| 判读总开关 `enabled` | 关 | — | 是否把正文发到云端 |
| 判读间隔 `look-every-secs` | 900 | 60–3600 | 频率、费用 |
| 判读正文 `body-tokens` | 400 | 200–2000 | 每次输入量 |
| 对话正文 `dialogue-body-tokens` | 3000 | 300–6000 | 对话输入量 |
| 正文环 `text-span-tokens` | 400 | 200–800 | 环内每份上限 |
| 正文环 `text-span-keep` | 6 | 3–12 | 环份数（盖住一个判读间隔） |
| 正文环 `text-span-send` | 2 | 0–6（≤ `text-span-keep`） | 提问时附带的环内片段数（#602） |
| 正文环 `text-span-settle-secs` | 5 | 2–30 | 稳定窗口 |
| 判读片段 `digest-span-tokens` | 250 | 100–500 | 每段发的估算 token 数 |
| 判读片段 `digest-spans-per-call` | 2 | 0–4 | 每次发几段 |
| 判读历史 `history-looks` | 6 | 0–12 | "这半小时在干什么"的粒度 |
| 判读节奏 `max-calls-per-hour` | 6 | 0–10 | 成本门 |
| 气泡上限 `max-bubbles-per-day` | 5 | 0–20 | 打扰度 |
| 去重窗口 `dedup-topic-mins` | 10 | 0–60 | 同一话题不重复 |
| token 桶 `max-tokens-per-hour` | 20000 | — | 滚动小时硬上限（典型流量见 §4.2：6 次 ×1.7k ≈ 10k） |
| 发图阈值 `text-floor-tokens` | 200 | 0–600 | 正文低于此值带兜底图（§2.4.1②） |
| 对话发图 `image-consent` | fallback | never / fallback / always | 费用与隐私 |
| 最近活动时间线 `recent-activity-tokens` | 300 | 100–2000 | 提问附带的最近活动时间线估算 token 预算（#593） |

**#417（2026-11-30）**：`Dwell` / `SwitchBurst` / `ContentChanged` / `IdleReturn` 四种提前触发已全部删除，§4.1 只剩固定间隔一种触发；原先与它们一起入表的三个阈值键不再存在，设置面也不再有"提前查看"一组。间隔仍是 60–3600 s 可调，但运行时另有 **600 s 的两次查看最小间隔**（`MIN_LOOK_GAP`），所以"频繁"预设改为 600 s（10 分钟），页面注明这条硬下限。

**#585（2026-12-15）**：五个正文键从字符改成估算 token，默认值与范围数字不变：`body-tokens`(400, 200–2000)、`dialogue-body-tokens`(3000, 300–6000)、`text-span-tokens`(400, 200–800)、`digest-span-tokens`(250, 100–500)、`text-floor-tokens`(200, 0–600)。范围由 `TEXT_LIMITS` 一张表给出。旧键（`body-chars` / `dialogue-body-chars` / `text-span-chars` / `digest-span-chars` / `text-floor`）加入 `REMOVED_KEYS`：加载时剥离并采用新默认值，**不做别名、不做换算**——旧值是字符数，直接搬成 token 会静默改变实际大小。`estimated_tokens_per_call` 不变，因为 §4.2 的估算本来就把这些数当 token。设置卡片的标签写"estimated tokens"。

**#593（2026-12-16）**：提问时送给模型的最近活动时间线（`attention_packet::attach_attention` 写入的 `recent_activity`，经 `v0` 渲染为 `<item tool="recorder">`）改为按窗口切换分组的格式：切换行 `N s ago: switched to <app> — "<title>"` 作锚点，其下的点击缩进为 `N s ago: clicked <元素>`（UIA/AX 标签，例如 `Button "最小化"`；无名容器只留角色；无元素只有 `clicked`）；同一目标的连续点击 2 s 内合并为 `double-clicked`（2 次）或 `clicked N×`（≥3 次，时间取最后一次），与滚动合并同约定；首个切换之前的点击归入 `earlier:` 块；与切换同一时刻的点击归上一个块。不再渲染坐标与滚动（记录器的 clip、事件、正文环、帧和摘要都不变，点击坐标仍本地记录）。多屏时切换行带 `(display N)`，点击只在跨屏时带显示后缀。每个切换块最多 6 条动作行，更早的折叠为 `…and N more clicks (last: <元素>)`。时间线不再按 12 行截断，而按 `common::tokens` 的估算 token 预算（默认 300，设置键 `recent-activity-tokens`，范围 100–2000，归属活动页"最近活动"卡片）从最新块向前填充，放不下的旧块折叠为 `…and N earlier events (M windows)`，不再静默丢弃。提问链路通过 `LocalSense` / `ProbeSense` 的 `with_activity_budget` 接收该预算；daemon、probe-cli 与 usecase 使用默认值。系统提示中"clicks and scrolls"相应改为"clicks made in each window"。

**#602（2026-12-17）**：提问时 Recorder 的 `<item tool="recorder">` 文本在最近活动时间线之后追加最新保留的 `text-span-send` 份正文环片段（`RingItem::render()`，最新在前，每份按 `text-span-tokens` 与其锚点方向截断）；设置项在活动页"页面文本"卡片，标为"发送的页面片段数"（Page spans sent），默认 2、范围 0–6、不得超过"保留的页面片段数"，下一次提问生效。时间线预算 `recent-activity-tokens` 与片段预算互相独立。主动判读的片段选择未改（`digest-spans-per-call` 仍未接入，digest 仍用 `MAX_SPANS = 2`）。

**#625（2026-12-21）**：`look-every-secs` 新保存的范围收紧为 600–3600（与 `MIN_LOOK_GAP` 的 600 s 一致）；加载时旧的 60–599 值会提升到 600，而不是使整个文件失效并重置其他表；`history-looks` 从 `[proactive]` 删除并加入 `REMOVED_KEYS`（旧文件剥离后仍可加载，`[proactive]` 回到 17 个键）；§4.2 估算去掉历史项，默认每次 1460 token、4 次/h ≈ 5840/h、上限 6 次 ≈ 8760/h。`digest-spans-per-call` 与 `digest-span-tokens` 真正控制判读摘要：`Digest::digest` 接收 `DigestLimits`（由 `look_host` 从 `input.rules` 构造），0 段时摘要只含事件时间线；`MAX_SPANS` / `SPAN_TOKENS` 只作默认值。`DebounceRules` 的鼠标/窗口静默窗口与 `PersonaRules.bubble_comments_per_session` 在启动时和每次规则保存/重载后写入运行中的 `CompanionCoordinator`（`BehaviorEngine::set_debounce` / `PresentationArbiter::set_persona_rules`）；其余 debounce 键、`activation.rules` 与会话静默时间仍保留在 `rules.toml` 模式中，但不再出现在设置页。`max-tokens-per-hour = 0` 与 `max-calls-per-hour = 0` 一样表示关闭查看（校验不再报超预算）；设置页同步修正了 0 值、1500 字符正文片段上限、提问专属范围和货币文案，并把 look-refresh 移到 Chat 页的独立 Panel refresh 卡片（自带保存按钮与状态）。

其中 `dialogue-body-tokens`、`text-floor-tokens`、`image-consent` 自 2026-11-26（#385）起真正影响提问链路：正文上限进入 reader，后两者在最终请求上决定是否随图。其余判读项仍只落盘，等宿主循环接入后才生效；设置界面必须把"已保存"和"正在运行"分开说。

**2026-11-27 落地（#396 / #398，属 #383）**：设置面按"值归谁"重排后，不再有一页代存另一页的值：活动页的"页面文本"卡片是 Recorder 内存的唯一入口，模型页的"提问时发送的内容"拥有 `dialogue-body-tokens` / `text-floor-tokens` / `image-consent`，主动页只留频率、判读载荷与限制。每次保存都是本卡片的局部补丁，未显示的键原样保留，`enabled` 仍只由闸门与主动开关写。主动页用 Rust 返回的 `looksActive`（本版本恒为 `false`）把"已保存"和"正在运行"分开：开关开着而未运行时显示"已开启，但尚未运行"，循环接入后这段副本自行消失。每个有界数字下的一行说明默认值、范围与"随本卡片保存"，价格以 USD 标注，最近调用列表注明"显示 X 条，共保留 Y 条"。

**不可调（不变量）**：

| 项 | 为什么 |
|---|---|
| allowlist、`capture_pause`、全屏/勿扰静默 | 安全与礼仪边界，不是偏好 |
| 忽略降温（×2，上限 8×） | 没有它，用户会烦到直接关掉整个功能 |
| 车道预算（Quick 10k） | 设置只是"希望"，装配器裁剪才是"上限" |
| 切片优先级（选区→视口→位置→开头） | 正确性问题，不是口味 |
| 每小时 token 桶 | 费用封顶 |

两条实现约束：

0. **别和既有预算搞混**：`BudgetRules.session_token_budget = 100_000`（`tables.rs:257`，默认 `:269`）是**一次会话**的累计上限；这里说的 20k 是**滚动小时桶**（§7.1）。两者并存，`100k` 不是小时配额。

1. **跨字段校验**（这些值会相乘；公式与 §4.2 的逐项一致，不再另立一套）：

```toml
[proactive]
enabled = false
look-every-secs = 900
body-tokens = 400
history-looks = 6
max-calls-per-hour = 6
max-tokens-per-hour = 20000
```

```
每次 ≈ system(150) + 摘要(40) + 情节(250) + 正文(body-tokens)
       + 片段(digest-spans-per-call × digest-span-tokens)
       + delta(60) + 历史(33 × history-looks) + 已说(60)          ← §4.2 的逐项
每小时 ≤ max-calls-per-hour × 每次 ≤ max-tokens-per-hour
```

N=900、body=400、片段 2×250、history=6 → 每次 ≈1.66k（预算按 1.7k 记），6 次/h → ≤10.2k ≤ 20k。而 N=60、body=2000 → 每次 ≈3.3k，60 次/h ≈ **198k**：`validate()` 直接拒绝并给出建议配对的提示。

2. **界面必须显示推算成本**，否则用户是盲调：

```
判读间隔  [ 15 分钟 ]
正文长度  [ 400 ] 字
──────────────
≈ 7k token/小时（4 次 × 1.7k）· 气泡 2–5 条/天
```

放 `rules` 的 `[proactive]` 表。**加载路径已补（S6-6 / #338）**：启动时读应用配置目录的 `rules.toml`（解析或校验失败时回退到默认值，并在设置里明确标注缺了哪张表，而不是静默放宽），设置页保存时先 `validate()` 再写回文件（临时文件 + rename）并立刻替换内存表的同一份数据，所以"改完设置立刻生效"成立；手改文件后由设置页的 Reload 走同一条校验与替换路径。文件里的其他表（`[apps]`、`[privacy]` 等）走同一条加载与保存路径。界面的数字（每次/每小时/占比）由 Rust 的 `preview_proactive_patch` 返回，错误按字段 key 高亮，不在 JS 里复制 §4.2 公式。总开关的权威是 `BubbleGate`：首次开启先问一次，拒绝后开关不能绕过；保存数值不会回答或绕过这个问句。

`text-span-keep` / `text-span-send` / `text-span-tokens` / `text-span-settle-secs` 与事件窗口只有 `[proactive]` 一个来源：`RecorderConfig` 从 `RuleSet` 派生，不另留一份默认值；保存或 Reload 时把新值直接推给运行中的 Recorder（关小正文上限会立刻截断已存正文；判读间隔变长时事件窗口按 `max(30 分钟, 1.5 × look-every-secs)` 跟着变长）。活动页另有 `remember_text`（`settings.json`，默认开）决定正文环是否记录；关闭时立即清空。这四项只在活动页的“页面文本”卡片有一个入口，也是它们唯一的保存路径（一次卡片保存同时写四项）；主动页不再显示、也不在补丁里携带这些值，因此已保存的值会被保留，不会被重写。活动页的事件保留时长只读，由 Rust 返回派生值。

没有专属页面的表（`[budgets]`、`[debounce]`、`[persona]`、`[activation]` 的开关、`[apps] visual`）集中在设置 → Advanced（S6-6 第 3 片 / #367）：分组折叠，每行显示默认值与范围（改过的行 Reset），每个数值组可整组恢复默认；行、默认值和范围由 Rust 的 `advanced_state` 生成，页面不复制。车道预算、allowlist、`capture_pause`、降温等不变量不出现。`[privacy] denied-apps` 不再属于 Advanced：它归设置 → Access 的“永不捕获”卡片（`save_privacy_rules`），与它所覆盖的应用开关同页，Advanced 只保留 `[apps] visual`。`denied-apps` 不是只落盘的清单：驱动与 Recorder 的实际允许集合是 allowlist 减去它（匹配忽略大小写与空白，Windows 路径分隔符归一），所以命中项无论 allowlist 开关如何都不进画面、焦点事件、点击/滚轮热度、reader 上下文或截图存储；保存或 Reload 后立即重算。设置页打开（以及切到 Advanced）时比对 `rules.toml` 的 mtime：与上次加载或保存不同即在 Access 与 Advanced 提示 Reload；在 Reload 之前，所有会写该文件的保存（主动/用量/模型提问/活动页面文本/Access 永不捕获/Advanced/主动开关）都直接拒绝并说明原因，不再静默覆盖手改。

### 2.7 三条机制硬限制（2026-11-19 复核，会推翻本章的乐观假设）

这三条不是"待实现"，是**现有代码的结构决定了做不到**。S1/S2 开工前必须先解决，否则"读正文替代截图"会落空。

**① reader 只能读前台应用，读不到"刚切走的那个"。**

`ReaderContext` 只有 app / url / document_path / selection / `live`，**没有窗口寻址**（`protocols/src/readers/context.rs:31-40`）；它由 `read_reader_context(driver, …)` 从 `driver.focused_app()` 派生。而 `UiTreeRequest.expected_pid` 一旦发现前台不符就**拒绝读取**（`driver/src/lib.rs:589-593` 的 #240 注释；运行时检查在 `driver-windows/src/process.rs:173`）——这是 #240 刻意的安全设计，不是疏漏。

后果三条：
- 正文环只能在"用户停在哪就读哪"时工作；
- **§3.1 的"面板先开、正文后到"会读到 Tweakie 自己的面板**（面板已是前台）；
- 主动判读那一刻的"前台"可能是任何东西。

修法（择一，都要先定；**§3.0 的读取时序是 S1b 的前置，见 §9**）：**(a)** 把读放在 UI 出现之前同步完成（代价：回到 freeze 里读，破 §7 的 p95）；**(b)** 给 `ReaderContext` 加窗口/进程寻址（要动 `expected_pid` 那道安全门，属边界改动，需 ADR）。

**② `capture_pause` 两平台都只能轮询，所以"空闲 0 忙轮询"与"即时隐私暂停"不可兼得——本稿选定：隐私探测 ≤1 次/s，单列。**

Windows 走 `WTSQuerySessionInformationW(WTSSessionInfoEx)`（`driver-windows/src/pause.rs:28`，`use` 在 `:14`），macOS 走 `IsSecureEventInputEnabled()`（`driver-macos/src/input.rs:347`）。两者都是**同步查询**，没有锁屏/密码框的 OS 通知源；`pause.rs:4-5` 的注释明说 "The state is read on each call because the Recorder already polls it on every tick"——今天 recorder 每个 tick（250 ms）查一次（`recording.rs:706` → `:966`），即 **4 次/s**。

取舍（写死，不再两头都要）：**接受低频隐私探测**。删帧后 recorder tick 的存在理由只剩 pause 探测与事件环维护，周期放宽数量级到 **1 s**——"锁屏 ≤1 s 内停"取代"锁屏立刻停"；其余一切周期工作归零（§7 的分档口径）。macOS 的 Secure Input 本来就没有通知源，这是两平台共用的唯一机制，不单独为 Windows 做 WTS 通知。

**③ 锚点映射不回字符偏移，因而 `slice_body` 只能在 registry 内部调用。**

`position` 里的 `viewport_scroll_pct` / `line` / `page` 是**位置标签**，不是 `content` 的字符索引；而 `ReaderRegistry::invoke` 在返回前就调 `report.into_evidence(handle, elapsed)`（`registry.rs:301`），`ReaderReport` 到调用方手里已经没有可切的结构了。

所以 §2.4 的"载荷层再切"要改成：**registry 内切、载荷层只做取舍**。`invoke` / `capture` 因此**需要**一个 `chars` 参数（普通参数，不进 `contracts`）——这是对 v1 稿"别给 registry 加 chars"判断的**反转**。

---

## 3. 模式一：用户主动对话

**触发**：热键 → 面板出现前把状态固定下来 → 显示面板。正文的读取时机见 §3.0（2026-11-20 已裁）。

今天这条路径已经存在，而且 #305 起顺序有了唯一属主：`ui/src/main.rs:498-504` 在热键里 spawn_blocking 调 `probe::api::capture_scene`（`src/probe/src/sensing.rs:17`；`capture_scene_traced` 在 `:27`），后者依次跑 `Recorder::snapshot` → `protocols::capture_context` → `attach_attention` 并返回 packet + clip；`usecase/src/run.rs:349`、`probe-cli/src/main.rs:180` 走同一入口。`freeze` 目前只是 harness 的抽象端口（`ambient-rt/src/harness/workflow_management.rs:54` 的 `ScenePort::freeze`），`Payload` 类型也不存在。v2 要做的是把这个"先固定、再显示"的既有顺序沉淀成一个返回 `Payload` 的 `freeze()`。

```
Payload{ sensors(全量) + recorder(事件 ≤8 行 + 正文环) + reader(body ≤3000 字) + image(0–1 张) }
```

### 3.0 正文读取时机（2026-11-20 裁决）

**裁决**（maintainer，issue #297）：**freeze 后并行读，提交时 join 在途读，阶梯只兜底。**

原稿在四个地方给过互斥的答案（freeze 后并行 / freeze 返回时已带 body / freeze 时读 / submit 期由阶梯读）。本裁决固定为下面三条，开工（施工 S3-5a）按此实现：

1. **`freeze()` 只冻结 sensors**，并在**任何 Tweakie UI 出现之前**调用一次 `read_reader_context`，把 `ReaderContext`（app / window title / URL / document path / selection / live handle）采样下来。这次采样必须是前台读：面板一旦 `set_focus()`，`UiTreeRequest.expected_pid` 的 #240 安全门（`driver/src/lib.rs:589-593`、`driver-windows/src/process.rs:173`）就会拒绝读"另一个 app"。
2. **在面板 `show()`/`set_focus()` 之前发起正文读**（`ReaderRegistry::capture(context, …)`），与用户打字并行；读到后经既有的 `panel-state` 二次推送补进载荷。面板先显示 `reading…`（§3.1）。
3. **提交时只 join，不重读**：载荷里已有正文 → reader rung 直接复用；正文还没到 → join 那一次在途读，最多等到 Quick 车道的剩余预算（`ambient-rt/src/lanes.rs:25-26` 的 2 s）。提交时面板已是前台，**另起一次读会被 #240 的前台门拒绝**；阶梯只在这一步兜底，不是主路径。

为什么否掉另外两条：

- **在 freeze 里同步读**：reader 是 50–200 ms，会把 §7 的 freeze p95 ≤150 ms 直接破掉。
- **只放进阶梯（submit 期读）**：提交时前台是 Tweakie，UIA reader 被门拒；能读的只剩 URL/文件类 locator，正文可得率（§12）会明显更低。
- **给 `ReaderContext` 加窗口/进程寻址**（§2.7① 的 (b)）：那是改 #240 的安全门，需要新 ADR；本条先把"前台内并行读"吃满。若实测正文可得率跌破 §12 的 60% 推翻线，再启动 (b)。

**2026-11-30 修订（#418）**：(b) 已采纳。`ReaderContext` 由捕获时已经读到的 `ContextPacket`（app/url/document_path/selection）加捕获同时采到的 `LiveHandle`（pid/window/process_started_at）构造，面板出现前**不再**二次调用 `read_reader_context`；`UiTreeRequest` 增加 `expected_window` 与 `expected_started_at`，前台是 Tweakie 自己且绑定窗口仍有效时允许读该窗口，前台是用户切到的其他应用仍拒绝，被拒绝应用仍拒绝。原因：第二次采样把打开延迟拉回 reader 版本，而且面板已在前台时通用 reader 撞自身排除。§2.7① 的三条后果随之解除；细节见 `docs/updates/2026-11-30-reader-binding.md`。

代价与边界：

- 多一条异步推送路径，三源摘要必须在"正文还没到"时也能显示 `reading…`。
- 前台门语义不变：读到一半用户切走，UIA reader 仍按 #240 失败并留 issue；这是预期降级，不是回归。
- "在途读"最多让提交等 Quick 车道的剩余预算，不新增热路径等待；`freeze()` 的 p95 仍只由 sensors 决定。

### 3.1 轻层：三源摘要（替换现有状态胶囊）

现有的胶囊（`src/ui/ui/panel.js:156` `updateStatus`）只显示 `app · (document || host || title)`。v2 改成按三个源分组，回答"这一轮模型会看到什么"。

**折叠态（一行）**

```
Edge · github.com · 正文 400/3.2k · 事件 8 · 无图
```

**展开态（按源分组）**

| 组 | 行 |
|---|---|
| **Sensors** | App / Window / Page / Document / Selection（N 字符）/ Idle（S0 补上 `idle_time` 之后才有，见 §5.3） |
| **Reader** | Tool / Locator（地址）/ Position（`page`、`viewport_scroll_pct`）/ Attention（`selection`）/ Freshness / 正文 400/3.2k |
| **Recorder** | Events N（focus a / click b / scroll c）/ 跨度 118 s / 正文环 6 份 |
| **Issues** | 降级原因（"Accessibility off"、"canvas app: no accessible text"） |

三个设计点：

1. **由 `Payload` 构造**，不是由 `ContextPacket` 构造——正文不在 packet 里，是 freeze 之后由 reader 补进来的（时序见 §3.0）。
2. **面板先开、正文后到**：打开时显示 `reading…`，读到后由既有 `panel-state` 推送更新，不阻塞输入。
3. **用途是信任与调试**："为什么模型答歪了" → 一眼看到 `Reader: 0 字符（canvas app）`。

`renderSuggestions`（`panel.js:251`，注释在 `:247-250`）不动——注释原文就是 *Suggestions are gated by facts, not by a model conclusion*。

### 3.2 重层：完整配方

| 项 | 来源 | token |
|---|---|---|
| system | 现有 **471**（可裁到 ~300） | 300–471 |
| 事件时间线 | `recorder.events`，≤8 行（今天渲染上限 12 行 `attention_packet.rs:19`，时间窗 120 s 在 `:17`；v2 主动收紧到 8） | ~120 |
| 正文 | `reader.body`（≤3 000 估算 token） | 750–3 000 |
| 元数据 | `sensors` | ~40 |
| 选区 | `sensors.selected_text`，与正文重复则省略 | 0–2 000 |
| 图（0 或 1） | `image` | 0 / 640 / 1 980 |
| 上一轮 diff | 已有 `diff.rs` | 0–300 |
| **典型合计** | 300 + 120 + 3 000 + 40 ≈ **3.5k**（中文正文 3 000 字 = 3 000 token） | **≈3.5k**；带一张 640 token 裁切图 → **≈4.1k** |

三条配套规则：

1. **历史项不带选区正文**。今天 `describe_for_history` 把最多 8 000 字选区写进每轮历史并重发（`packet.rs:173-176`，上限 `:83`），是 O(n²) 放大器。v2 只存"有选区，N 字符"。
2. **开 prompt caching**（system + 工具说明做稳定前缀）。今天全仓 `cache_control` **零匹配**（实测，f56c6fd）。
3. **正文优先于图**：图只在 `body` 不足时才带。

四个数必须说清出处，否则容易被当实测：

- `471` 是**实测**：`BASE` **1 876 字符** ÷ 4 ≈ 471 token（`src/model-call/src/prompt.rs:12-37`；这是 quarter 口径的结果，**1 876 是字符数不是 token 数**）。它只对 `anthropic` / `openai` 成立；`claude_code` 走 `system(true)`（`backends/claude_code.rs:226`），带 web 工具段共 **2 086 字符** ≈ **522**。所以"省 system"对第三个后端高估约 10%。
- `1 500`、`8 行`、`300` 都是**提议**，进 §2.6。
- **2.1k 是载荷大小，不是账单。** 今天的 `hunt` 车道没有可用模型端口：`NoModel::infer` 直接返回 unsupported（`hunt.rs:82`、`:220-231`，`:229` 的 `runtime.hunt.model`），Quick 的 10 000（`lanes.rs:26`）只是裁剪额度。所以"到底省了多少"要等 S0 把 `Usage` 接通才量得出来（§7.1——已随 #299 落地）。

---

## 4. 模式二：猫主动反馈

**只有一条会说话的路径：定时判读。** 本地部分不发言，只决定"什么时候值得花一次调用"。

```
本地调度（0 token）──► 到点 ──► Payload 的窄投影 ──► 模型判读 ──► 气泡 or 沉默
```

### 4.1 本地调度

**基线是"到点就看"，只有"这期间什么都没变"才跳过**（§4.1.1 的裁决）。这不是价值判断，而是空更新过滤：本地的事件计数和正文 hash 足以回答"有没有发生变化"，但不足以回答"值不值得说"——后者归模型。

| 信号 | 条件 | 为什么值得看 |
|---|---|---|
| `Interval` | 距离上次查看达到 `look-every-secs`，且两次查看相隔 ≥600 s（`MIN_LOOK_GAP`） | 唯一触发：固定节奏 |

**#417（2026-11-30）**：原表的四个提前信号 `Dwell` / `SwitchBurst` / `ContentChanged` / `IdleReturn` 已删除。它们对"同一个应用/内容算不算同一处"有四种互不一致的解释，还把"什么时候花一次调用"从一条成本规则变成一组体验猜测；删除后只剩固定间隔，下面的空更新过滤保留。本节后续文字是该裁决的当时原文，凡涉及提前触发之处按本修订失效。

#### 4.1.1 按 maintainer 裁决（2026-11-19）：模型总是拿到信息，本地只过滤"什么都没变"

原稿把两件事混成一件：**什么时候花一次调用**（成本）和**模型一次能看见什么**（信息）。它用"有新证据才发"同时干这两件事，结果是后一件被前一件带坏了——模型多数时候只收到"8 个事件 / 118 秒"这种计数，没有内容可分析，于是"要不要说话"实际上由本地那条规则完成，而不是模型。这与 §4.3 自己的立场（`speak:false` 是常态、模型最重要的职责是闭嘴）直接矛盾：只看到计数的模型没有资格判断该不该闭嘴。

裁决后把两条分开：

| 门 | 类型 | 判据 | 谁负责 |
|---|---|---|---|
| 授权 / allowlist / `capture_pause` / 锁屏 / 全屏独占 / 勿扰时段 / 暂停 | **事实门**（隐私与礼仪） | 客观状态，无需判断 | 本地 |
| ≤6 次/h（`max-calls-per-hour`）、滚动小时桶 20k token | **成本门** | 计数 | 本地 |
| 这段时间到底发生了什么 | **不门控** | 一律交给模型 | — |
| 说不说、说什么 | **判断** | — | **模型** |

本地唯一允许的抑制是**"什么都没变"**：整个间隔内事件为 0、正文 hash 未变——这时发出去就是花钱买一句"没有变化"。**这是空更新过滤，不是价值判断**：只要有任何一件可观察的事发生，就照发，让模型自己决定闭嘴。

§4.1 那张表的信号因此**降级**：它们不再是"发不发"的门，而是摘要里必须出现的条目。（当时还保留 `Dwell` / `SwitchBurst` 作为**提前**触发的理由；#417 已把提前触发一并删除。）

代价（诚实，按 §4.2 的公式重算过）：

- 每次载荷从 ≈1.0k 涨到 **≈1.2–1.7k**（预算按 1.7k 记；§4.2 的区间情节 + 正文片段）。
- 调用次数回到"间隔内有变化就发"：活跃 8–10 h、间隔 900 s 的**基线是 32–40 次/天**（4 次/h × 8–10 h；v1 稿在 §0 写的"40–60 次/天"与这里的算术不符，已改）。#417 删除提前触发后不再有 48–60 次/天的上界项。按 1.7k/次 ≈ **55–70k token/天**——仍比"每轮对话 7.1k"便宜一个数量级。
- 真刹车只剩两道，都是硬上限而不是判断：**≤6 次/h** 与**每小时 20k token 桶**（1.7k × 6 = 10.2k，所以实际是频率那道先咬住）。
- 若实测偏贵，**先动间隔**（900 → 1800 s 直接砍半），不要回头去动"让不让模型看见"。

信息为什么仍然"连续"：**连续的是采集，不是调用**。本地一直在维护事件环 + 情节 + 正文环（0 token），每次调用把**整个间隔**打包交出去——模型看到的是一段完整历史而不是瞬间快照。这也让模型保持无状态：每轮只带"这 15 分钟发生了什么 + 我刚才说过什么"，不需要跨调用记忆。

**以下是原稿的论证，已被本节取代，保留作成本对照**：基线 N=10 分钟就是 144 次/天，×1.7k ≈ **24 万 token/天**，比对话模式还贵，直接违背"主动模式少烧 token"这个主要目的。加上"有新证据才发"之后，安静读 30 分钟会产出 0 次调用（期间没有新事件、正文 hash 没变），真实调用收敛到每天 15–30 次——但这正是被 D3 否决的"本地价值预筛"；成本问题交给频率门与 token 桶，不靠捂住模型的眼睛解决。

四个阈值今天一个都不存在（#417 之后也不再需要）；但**不要另立一套"停留/打转"的度量**：`WorkingSetConfig` 已经有 ping-pong 检测（5 s 内 ≥2 次切换，`ambient-rt/src/working_set.rs:49-51`，默认 `:67-68`）和 λ=1e-4/ms 时间衰减，`is_ping_pong_active`（`:327`）可直接复用。本节的 20/60 分钟、≥8 次比它大两三个数量级——那是"要不要开口"的尺度，与"注意力归属"的尺度不同，**共用一个检测器、用不同阈值**即可。

全部本地：`now - focus_since`、数事件环、比 hash。0 token；忙轮询 0（事件驱动 + 一次性 deadline，见 §6.1；计划唤醒的分档口径见 §7）。

### 4.2 Digest = 载荷的窄投影

这一节是**唯一**的每调用成本公式；§2.6 的 `validate()` 与界面推算都引用它，不另立一套。

| 字段 | 大小 | 来源 |
|---|---|---|
| `system`（判读专用短提示） | ~150 | §4.3，估算 |
| `sensors` 摘要 | ~40 | 焦点、host/文档、`idle_ms` |
| **`episodes`：区间情节时间线**（覆盖**整个间隔**，不是最后 2 分钟） | ~250 | 事件环按 `FocusChanged`（自带 `app` + `window_title`）合成"从–到 / 目标 / 动作计数"；滚动按 `SCROLL_RUN` 5 s 合并（`probe/src/attention_packet.rs:96,108`）。典型 15 min → 3–8 个情节 |
| `body` | ~400 | `reader.body`（`body-tokens`，当前页） |
| **`spans`：正文环 `digest-spans-per-call`(2) 段 × ≤`digest-span-tokens`(250) 字**（各带 `at` 与 anchor） | 0–500 | §2.2 的正文环；**只发与 `body` 不同、且本间隔内新出现的** |
| **`delta`：与上次判读相比新增/变化的条目** | ~60 | 上次的 target 集合 + 正文 hash |
| `history`：最近 `history-looks`(6) 次判读的 `(target, dwell, spoke)` | ~200 | 内存 6 条 |
| `said_recently`：最近 3 句 | ~60 | 内存 |
| **合计** | **≈1.2k（0 段）– 1.7k（2 段）进 / ≤40 出（预算按 1.7k 记）** | |

`history` 是关键：间隔 900 s 时 6 条 ≈ 1.5 小时；它给的是"刚才聊到哪"的粗线，不是精确时间轴。

> 与 v2 更正表的对账：v1/v2 曾并存"1.5k/次、≤9k/h"与 §2.6 公式算出的 1.94k/次（片段按 2×400 计）。错在两处——片段长度该用 `digest-span-tokens`(250) 而不是环存储上限 400，system 该按 §4.3 的 150 而不是 60。统一后就是本表。

### 4.3 输出与抑制

```rust
#[derive(Schema)]
pub struct Verdict {
    pub speak: bool,      // 默认 false
    pub line: String,     // ≤30 字
    pub why: String,      // 内部日志，调阈值用，不出 UI
}
```

提示词是**专用短 system（约 150 token，估算）**，不复用对话那个 471/522 的主提示词。按 `docs/protocols/code-placement.md:43`（"Prompts live with the caller"，:44-45 续行）和 `:27`（带 schema 的一次性调用进 `inference`），这段 prompt 与 `Verdict` 的 schema 应落在 **`src/inference/src/judge.rs`**（`inference` crate 已存在，现有 `api`/`clients`/`schema` 模块）；`Verdict` 本身是跨 crate 值（ambient-rt 读判读结果、UI 显示），进 `contracts`。`ambient-rt` 只管"什么时候调"。

> 下面是用户此刻的状态和可见正文。只有当说出来明显有用时才说话，否则沉默；一句话，不超过 30 字，不要复述已有事实。最近你已经说过：{said_recently}

**`speak: false` 是常态。** 模型在主动模式里最重要的职责是**闭嘴**——模板做不到（模板只能按条件开口），这是它存在的唯一理由。

### 4.4 门

| 门 | 条件 |
|---|---|
| 授权 | 独立开关，默认关（要把正文发到云端） |
| 应用 | `CapturePolicy` allowlist 内（`CapturePolicy` 今天已存在：`driver/src/lib.rs:429`、`src/media-manager/src/media.rs:33`） |
| 暂停 | 锁屏 / Secure Input / `capture_pause`（探测 ≤1 次/s，§2.7②） |
| 不打扰 | 全屏独占、正在输入（要 `idle_ms`，S0 之后才拿得到，见 §5.3）、勿扰时段 |
| 节奏 | ≤6 次/h（`max-calls-per-hour`）；同一话题 `dedup-topic-mins`（默认 10 分钟）内不重复。这是**成本门**（计数），不是判断——见 §4.1.1 |
| 预算 | 滚动桶 20k token/h（新增 `[proactive]` 表；今天 `rules` 里只有 activation/debounce/budgets/persona/privacy 五节，`tables.rs:13-24`） |
| 去重 | **空更新过滤**（不是价值判断）：间隔内零事件 + `body` hash 未变 → 不发。其余一律发 |
| 过期 | 读与判之间 target 变了就丢（`presentation.rs:153-166` 已有场景过期） |

忽略降温的读数（S6-5 落地，`ambient-rt/src/bubble_gate.rs`）：看最近 10 个气泡；至少 2 个结果且忽略数过半时，`dedup-topic-mins` 的安静窗口 ×2，连续忽略继续翻倍，上限 8×（默认 10 × 8 = 80 分钟）。用户参与（气泡的 Expand）不缩短窗口——这是不可调的用户保护，不是调参项。首次引导未回答、用户拒绝、或开关关闭时一律不发；拒绝后可从设置重新发起询问。

### 4.5 决策记录：为什么没有"事实行"

曾设计过 0 token 的"事实行"（猫主动说"你在《X》上 42 分钟了"），已删除：

1. **信息价值为零**——它说的是用户已经知道的事。真正有用的事实（"这 20 分钟你切了 14 次"）需要理解才能判断值不值得说，那正是判读的活。
2. **打扰是纯损失**——0 价值 × N 次 = 噪音。陪伴感靠动作（`avatar` 动画已有），不靠文字。

"事实"只留在面板里那一行摘要——它出现得合理，因为是用户自己打开的。

---

## 5. 采集层

### 5.1 recorder：事件环 + 正文环

```rust
// v2 目标形态，今天这些字段一个都不存在（frame_policy 除外的帧字段都要删）
pub struct RecorderConfig {
    pub events: Duration,           // 今天 600 s（recording.rs:60）；v2 ≥ 判读间隔 × 1.5，默认 1 800 s
    pub max_events: usize,          // 2 000（今天同值，但是常量 MAX_EVENTS，events.rs:11）
    pub text_ring: bool,            // 默认 true
    pub text_span_keep: usize,      // 6
    pub text_span_chars: usize,     // 400
    pub text_span_settle_secs: u64, // 5
    // 帧字段（frame_interval / dense / sparse / max_dimension / cursor_crop）删除
}

impl Recorder {
    pub fn record_event(&self, event: AttentionEvent);           // 新增（今天也没有）
    pub fn record_span(&self, span: TextSpan);                   // 新增
    pub fn snapshot(&self, window: Duration) -> AttentionClip;   // 今天有；v2 返回 events + spans
    pub fn tail(&self, kind: TailKind, left_at: SystemTime, length: Duration, cancel: Cancel) -> AttentionTail; // 今天有，签名照抄
}
```

`spans` 字段加在 `contracts/src/attention.rs:11` 的 `AttentionClip` 上（它已经是跨 crate 类型，有 frames/events/displays/tail/issues 多个消费者），recorder 只负责填——v2 稿曾想把它搬进 recorder 私有文件，方向反了。

- **事件环今天盖不住判读间隔**：环保留 `events: 600 s`（`recording.rs:43`，默认 `:60`），提问路径快照 `ATTENTION_WINDOW = 600 s`（`ui/src/main.rs:52`），而渲染的时间线只回看 **120 s**、最多 **12 行**（`probe/src/attention_packet.rs:17,19`）。判读间隔 900 s 时，**1/3 直接落在环外**，而**渲染只给最后 120 s（即 2/15）**——这是 §4.1.1 要修的根。S3 必须同时做两件事：①`events` 保留窗口拉到 **≥ 间隔 × 1.5（默认 1 800 s）**；②区间摘要覆盖**整个间隔**，而不是最后 2 分钟。容量不成问题：`MAX_EVENTS = 2 000`（`events.rs:11`），15 分钟按 20 次/分也只有约 300 条。
- 今天真值（`recording.rs:56-63`）：tick 250 ms、`frame_interval` 500 ms（2 fps）、dense 10 s、sparse 180 s、events 600 s、`max_dimension` 1280、`other_frame_interval` 2 s、`cursor_crop` `Some((800, 600))`。

- **帧轨删除，不是"默认关"**。灰度期留 `frame_policy` 作回退开关（施工 S5-3 装闸、S5-4 翻转默认、S5-5 对照测量；#412 把两态扩成三态：`NoFrames` 成为默认、不跑任何滚动截图，`Keyframes`（原 `Text`）是可显式打开的视觉记忆，`Legacy` 仅供回退；S5-6 删码）；`AttentionTail.frames`（`attention.rs:41`）灰度期保留但正文路径恒空，删码时一并移除（破坏性，升协议版本，见 §6）。#412 之后真实应用不再调用滚动截图，提问瞬间的当前屏仍由 `protocols::capture_context` 拍。
- **正文环由 probe 填**（`recorder` 是 L2，不能调 `protocols`；`recorder/Cargo.toml:10-12` 只有 common/contracts/driver）：probe 判定"稳定 ≥5 s"→ 读一次 → `record_span()`。实现是 `probe::text_sampler`（#384）：`SpanSink` 把 Recorder 的开关/上限/静默时刻与 `record_span` 收成窄接口，两个宿主（UI 进程、Probe daemon）各起一个采样线程；`Recorder` 新增 `text_span_chars` / `text_span_settle_secs` / `last_activity_at` 访问器与运行期 `set_text_span_settle`，规则保存与启动都推送。`record_span` 返回写入 / 重复 / 拒绝三态：环当时不收（pause、清空或恢复时刻不早于本次读取）时静默不算已处理，采样器下一 tick 重读；"稳定"以事件环内时间最大值计，不按入队顺序。
- 隐私语义全部沿用并补全：环随 `capture_pause`、allowlist、策略 revision、**会话切换/退出**（D6 补）、进程退出清空（§2.2）。

### 5.2 sensor：拆成两个

```rust
pub fn capture_state(driver: &dyn OsDriver) -> contracts::SensorsPart;                     // 几 ms，不碰像素
pub fn capture_screen(driver: &dyn OsDriver, req: contracts::ScreenRequest) -> Option<Screenshot>;
```

`capture_context` 保留为"两个都调"的兼容封装；#305 之后统一入口是 `probe::api::capture_scene`（`probe/src/sensing.rs:17`，`capture_scene_traced` `:27`），`ui/src/main.rs:499`、`usecase/src/run.rs:349`、`probe-cli/src/main.rs:180` 都在用——拆分后 `capture_scene` 内部改调上面两个新函数，调用方不动。

### 5.3 接上已有的 seam：`idle_time`（#302 已落地）

```rust
fn idle_time(&self) -> Result<Option<Duration>>;
```

Windows 走 `GetLastInputInfo`，macOS 走 `CGEventSourceSecondsSinceLastEventType`，两平台都已实现（#302；trait 在 `driver/src/lib.rs:100`，实现在 `driver-windows/src/idle.rs:16`、`driver-macos/src/idle.rs:17`），`OsDriver` 上默认 `Ok(None)` 表示"这个驱动答不了"。**现在缺的只是调用点**，而"离开多久""是否在打字"都靠它。

---

## 6. 归属：感官进 probe

| 维度 | 归属 |
|---|---|
| 常驻 + 碰 OS + 易挂（UIA/AX 会卡死） | **probe** |
| 纯计算、可重放、要单测 | **ambient-rt** |
| 热键那一瞬要零延迟 | 同步 RPC + 本地兜底 |

理由：崩溃隔离（`readers/registry.rs:72-79` 已用 `catch_unwind`）；今天真正碰像素的实现散在四处——`protocols::sensors`（`sensors.rs:150`）、`recorder` 帧轨（`recording.rs:792-814`）、`driver-windows/src/screenshot.rs`（每次提问新建 D3D11/WGC 设备，`:701` 调 `create_device`、`:764-792` 硬件→WARP 回退）、`probe` 的 `capture_scene` 聚合（`sensing.rs:17`）——调用方是 `ui`（`main.rs:499`）、`usecase`（`run.rs:349`）、`probe-cli`（`main.rs:180`），而 `ambient-rt` 只读焦点、不碰像素；`ProbeMessage::Heartbeat(…)`（元组变体，`contracts/src/probe.rs:36`；`lease_secs: u32` 在 `:268`）的 lease 语义正好；`probe-cli daemon` 已在跑 recorder。

**去掉帧让消息变小，但不让 freeze 变快**：`AttentionClip` 从 15 MiB 变成几十 KB，一条消息装得下。但 v1 稿那句"freeze 延迟从数十 ms 降到亚毫秒"是**错的**（v2 复核已推翻，本稿删掉）：热路径上**仍然要拍那张兜底截图**（几十 ms 量级），截图才是 freeze 的主要成本，不是帧环。p95 目标维持 ≤150 ms（§7），靠的是 §3.0"正文不在 freeze 里读"。

新增两条消息（类型在 `contracts`，因为是线格式）：

```rust
Freeze(FreezeRequest),           // 带 per-launch bearer + CapturePolicy
Frozen(Box<FreezeResponse>),     // ContextPayload + 可选 ScreenMeta；只回元数据
```

**2026-11-27 落地（#408，属 #388）**：原计划的第三条 `Presence(Box<PresenceSample>)` 已删除。它只有消息定义，没有生产端也没有消费端，服务端收到只会忽略——留着让读代码的人分不清"计划中"与"已死"。删除是既有 schema 的破坏性变更，`PROTOCOL_VERSION` 由 1 升到 2；迁移就是删除本身，因为没有任何构建发过这条消息。若将来要事件驱动地把焦点/暂停状态推给宿主机，应带着真实的消费端与隐私语义另开设计，而不是先挂一条空消息。

**鉴权**：今天常规探测消息（`GetCapabilities`/`Observe`/`Subscribe`/`Cancel`/`Heartbeat`，`probe.rs:27-39`）**没有任何鉴权**，只靠 loopback 绑定；只有 `FetchMedia` 带 per-launch bearer（`probe.rs:43`；投递 `probe/src/server.rs:410`、校验 `:538`、拒绝 `:541`）。两条新消息都碰到正文/焦点，必须沿用 ADR-0008 的 per-launch bearer（`:63-66`），`Freeze` 请求还要带 `CapturePolicy`（今天已存在：`driver/src/lib.rs:429`、`src/media-manager/src/media.rs:33`）；无 token 一律拒绝。`Frozen` 只回元数据（`MediaRef`），图片字节照旧走 `FetchMedia`（ADR-0008，Accepted）。

**协议版本**：按 ADR-0008 的既定规则（`:61-62`）——"附加变更不升 `PROTOCOL_VERSION`，只有既有字段含义变了才升"。`Freeze`/`Frozen` 是附加；但 2026-11-27 删除 `Presence`（#408）是既有 schema 的破坏性变更，`PROTOCOL_VERSION` 升到 2。**2026-11-30 删除 `PrivacyPolicy.denied_apps`（#417）也是删除，升到 3**：该结构不带 `deny_unknown_fields`，不升版本会让旧对端的 deny list 被静默忽略而不是握手失败；应用策略改为 allowlist，随 `CapturePolicySnapshot.allow` 传递。S5-6 删 `earlier_frames` / `AttentionTail.frames` 时再升。

**端口方向**：`SensePort` 的 trait 定义放 **probe**（L3，与 `MediaPort` 同侧——probe 拥有感观采集，端口随实现方走；`contracts` 是 "plain serde data, no logic" 的 L0，不放 trait），ui 只消费。v1 稿"先在 UI 侧定义 `SensePort`"方向反了：ui 是 L5，实现方不能依赖消费方。分阶段：先 `LocalSense`（逻辑进 probe crate 但同进程），S7 换 `ProbeSense`（真拆进程）。

### 6.1 宿主循环：阻塞等待，不是 1 Hz 轮询

```rust
// 不是 loop { sleep(250ms); check() }
loop {
    match wait_for_next() {              // 阻塞：消息循环 / CFRunLoop
        Event(e)    => { recorder.record_event(e); evaluate_local(e); }
        Deadline(d) => { run_due(d); }
    }
}
```

先说实话：今天**没有一处**是这样，而且比 v1 稿数出来的还多一条。全部周期项（`f56c6fd` 实测）：

- recorder 固定周期：主循环 `while !stop`（`recording.rs:701`）每 tick（250 ms，`:56`）跑一遍 pause / 焦点 / 帧 / prune，再由 `sleep_rest` 以 20 ms 步进睡掉剩余时间（调用 `:933`、定义 `:1000`）——空闲 **≈50 次/s** 的唤醒全为了"停止能在 50 ms 内生效"；
- UI `sleep(16 / 60 ms)`（`main.rs:1500`、`:1509`），companion 命中检测 60 ms 一拍（滑行/传送 16 ms）；
- 焦点与几何靠轮询：recorder 每 tick 读 `focused_app()`（`:712`），几何 240/420 ms（`:1664`）搭在 companion 循环里（0 次额外唤醒，但 4.2 次/s OS 窗口查询）；
- **提问之后**还有 return-tail 轮询：`ambient-rt/src/tails.rs` 以 50 ms（前 2 s）/ 150 ms（之后，最长 600 s）轮询焦点（常量 `:19-29`，调用 `:121-122`、`:146-147`）；
- pause 探测每 tick 一次（`:706` → `:966`，4 次/s）。

空闲合计 ≈**67 次/s** 唤醒 + ~8 次/s OS 调用（§7）。所以这一节是"改方向"，不是"补细节"：

- 焦点变化改 **OS 事件**（`SetWinEventHook` / `AXObserver`），**同时覆盖 recorder 的 tick 读焦点与 `tails.rs` 的 50/150 ms 轮询**——施工上为此单列一步（S2-4）；
- 输入改**一个** `WH_MOUSE_LL`：唯一安装点是 `driver-windows/src/input.rs:322`，今天被 `watch_input` 装了两次（`recording.rs:284` 与 `ui/src/main.rs:1420`，各自起线程装一个钩子，`input.rs:141-167`）。**合并两个安装点是跨进程改造，随 S7 的感官归属整合做**；S2 期间 ui 用**自己已装的那个钩子**做指针邻近唤醒即可（它本来就收得到鼠标移动），不必等合并。全仓没有键盘钩子，所以"合并"只是鼠标侧；
- 定时器改**一次性 deadline**（小顶堆），不是周期心跳；
- 隐私探测不进事件源：它是唯一保留的周期项（≤1 次/s，§2.7②），**单列指标**（§7）。

---

## 7. 资源预算（硬门槛）

**口径分三档**（v1 稿把"空闲唤醒 0/秒"写成一行，评审指出删帧前根本到不了）：**忙轮询**（自旋/步进循环）与**计划唤醒**（deadline 到点）与 **OS 查询**分开记。

| 指标 | 今天 | v2 目标 | 类别 |
|---|---|---|---|
| **忙轮询** | recorder `sleep_rest` ≤50 次/s + companion 16.7 次/s（滑行 62.5）≈ **67 次/s** | **0 / 秒** | 目标 |
| **计划唤醒** | recorder tick 4 次/s（帧 + 焦点 + pause 都挂在它身上） | 删帧前 ≤4 次/s；删帧后 = 隐私探测 1 次/s + 几何兜底 0.5 次/s ≈ **1.5 次/s** | 目标 |
| **OS 查询** | 几何 4.2 次/s + recorder 焦点 4 次/s + 提问后 tails 50/150 ms | 事件驱动；仅几何兜底 ≤0.5 次/s | 目标 |
| 常驻 CPU（活跃） | **1.4 万次 JPEG 编码/h**（2 fps × 3 600 s × 2 张：主图 + 光标裁切）+ O(n²) 遮挡 | 事件回调 + 稳定时一次读取 | 目标 |
| 常驻内存 | 15 MiB 帧环（`frames.rs:44`）+ daemon 注入的 256 MiB media 上限（`probe-cli/src/main.rs:516`；`media-manager` 自身默认 32 MiB，`media.rs:25-26`） | 事件环 + 正文环，百 KB 级 | 实测基线 |
| 磁盘 | 0（正文） | 0 | 目标 |
| 网络（判读） | — | 间隔 900 s（4 次/h）+ 提前触发 ≤6 次/h；只在间隔内没有任何变化时跳过 | 提议 |
| 一次 freeze | — | ≤150 ms p95（状态 0.5–2 ms + 兜底截图几十 ms；正文不在 freeze 里读，§3.0） | 提议 |

三处要小心：

1. **"≤6 次/h"和 600 s 间隔是打架的**：间隔 600 s 正好 6 次/h，`Dwell` 一提前触发就超限。所以默认间隔定 **900 s**（4 次/h），给提前触发留余量。
2. **"1.4 万次/h"**的前提是"主图 + 光标裁切各一张"，且是 Windows 单显示器 + 裁切可用的上界：只算主图是 7 200 次/h，macOS 7 200/h，多显示器每多一块 +1 800/h。引用时别省这一步，否则数字对不上。
3. **`#131`（"must hold on a laptop on battery"）本文无法核实**，是外部状态，不要当既有承诺引用。但"电池上的承诺"本身有据：ADR-0003 的后果段已经写了它（`docs/adr/0003-rolling-attention-buffer.md:148-149`），所以本文不是"补一句空话"，而是"给它换一套机制"。

说不清这些数，就没法证明换机制之后 ADR-0003 那条电池承诺仍然成立。

### 7.1 用量记录：留什么、留多久、用户能调什么

主动模式要花模型调用，所以"花了多少"必须可见、可调、可清。**这条已经实现**（ADR-0009 / #299 / PR #300），本节因此由计划改为记录。

**一条记录**——只记计数，不记内容：

| 字段 | 例 | 为什么 |
|---|---|---|
| `at` | 14:32 | 时间桶 |
| `mode` | `proactive` / `dialogue` | 两种模式分开看 |
| `trigger` | `baseline` / `hotkey` | 定时间隔还是热键（#417 后无其他触发） |
| `model` | 模型 id | 换模型后能对比 |
| `input` / `output` / `cached` tokens | 812 / 28 / 640 | 成本与缓存命中率 |
| `images` | 1 | 图是最贵的一项 |
| `body_chars` | 400 | 给了多少字（**不记字本身**） |
| `outcome` | `spoke` / `silent` / `error` / `over-budget` | 沉默率是关键指标 |
| `latency_ms` | 1 240 | 体验 |

**三层存储**：

| 层 | 位置 | 保留 | 用途 |
|---|---|---|---|
| 明细环 | 内存，最近 `detail-keep` 条（默认 200） | 重启即失 | 设置里的"最近调用"、排错 |
| **小时桶** | 内存 + **落盘** `(hour, mode) → {calls, in, out, images, spoke}` | `retain-days` | 让 20k/h 预算**跨重启有效**——否则重启就绕过 |
| 日/周聚合 | 由小时桶求和 | 同上 | "今天 / 本周" |

**只落小时桶**是有意的：30 天 = 720 行、几十 KB；磁盘上没有明细，也就没有可搜索的内容，隐私面最小。

**设置**（`[usage]` 表，与 §2.6 并列，**6 键**）。字段类型已落地（`contracts/src/usage.rs:60` 的 `UsageRecord`、`src/media-manager/src/usage.rs:16` 的 `UsageStore`、`ambient-rt/src/ledger.rs:34` 的 `Ledger`，#299），与代码的差别只剩 `cached_tokens` 仍恒为 0（ADR-0009 自述"等 provider 上报"）。这批键已接到 `Ledger`（S6-6 / #338）：`retain-days` 与 `detail-keep` 保存后立即生效，`persist` 在启动时决定是否落盘（关闭后本次运行只在内存），`show-cost` 与两个价格只影响设置页把 token 换算成金额的显示。

```toml
[usage]
persist = true            # 关掉则只在内存，重启清零
retain-days = 30          # 0 = 只保留今天
detail-keep = 200         # 内存明细条数
show-cost = true          # 界面是否显示金额
price-per-m-input = 3.0   # 用户可填，把 token 换成钱
price-per-m-output = 15.0
```

**界面**（设置 → 用量）：

```
今天    对话 3 次 · 5.2k token · ≈ $0.02
        主动 14 次 · 9.8k token · 4 条气泡（1 次点开）· 沉默 10 次
本周    …

最近调用
  14:32  proactive  baseline → 沉默   812 in / 28 out · 1.2 s
  14:22  proactive  baseline → 说话   790 in / 34 out · 0.9 s
[清除用量记录]
```

两条约束：

1. **不存内容**：没有正文、标题、URL、截图；`body_chars` 只是长度。所以不必进 allowlist 擦除路径，但**必须提供"清除"按钮，并在界面写明它留了什么**。清除先弹确认框，写清三件事：重置本小时的预算桶、不清历史/截图/allowlist、不重置今天的气泡上限；清除会真的清空内存与落盘的小时桶，并报告"清除了几个小时桶、几条明细，本小时预算从 0 重新计"，而不是只让数字消失（#367）。
2. **预算以落盘的小时桶为准**：磁盘不可读时降级为内存桶，并在界面标注"本次重启后预算重新计算"。`cached_tokens` 仍恒为 0，界面写明"等 provider 上报"：输入 token 全额计费，缓存价差在账单上体现，这里不伪造成 0 成本。

落地：**这不是"改动既定归属"，而是新增一个归属**——而且它已经发生了（#299）：`docs/protocols/data-ownership.md` 的 `ambient-rt` 行（`:21`）现在写着 "Usage aggregation"，`media-manager` 行（`:17`）写着 `UsageStore`。

- **存储**：`src/media-manager/src/database/schema.rs` 现在有三个域——`History`（`:14`）/ `Media`（`:16`）/ `Usage`（`:18`，`apply_usage` 在 `:124-145`，`usage_hours` 表 `:127-140`，":122-123 的注释就是 'Counts only'"），各自独立 `user_version`（ADR-0007/0009）。**不要塞进 `history`**：那是 FTS5 可全文检索的会话内容，用量记录一旦进去就会被搜到，直接违反"不存内容"。
- **聚合与预算裁决**：`ambient-rt` 的 `ledger`（`ledger.rs`，499 行，`Ledger` `:34`、`charge` `:118`）已随 #299 建成。注意 `ambient-rt/src/budget.rs` 仍是那行注释 "Splits and tracks the session budget across calls. Not built yet (#53)."——**budget 与 ledger 不是同一个东西**：前者是会话级分配（未建），后者是滚动小时桶（已建）。
- **ADR**：`docs/adr/0009-usage-ledger.md` 已随 #299 落地，状态 `Proposed`（等 maintainer 接受）。

---

## 8. 现状证据（压到一行一条；行号对应 `f56c6fd`）

| 叫法 | 代码 | 产出 | 问题 |
|---|---|---|---|
| sensor | `src/protocols/src/sensors.rs:10`（`capture_context_traced` `:17`） | 焦点/标题/文档/URL/选区/光标 + **1 张截图** | 每次 `capture_context` 都截（`:140-151`）；`:141` 有 Screen Recording 权限门，所以准确说法是"有权限就截"，不区分子模型、也不看正文量 |
| reader | `src/protocols/src/readers/`（6 个） | 见 §2.3；单项 8–64 KiB 或 20 000 字符 | **不在提问链路**：`ambient-rt/src/hunt.rs:164-196` 只挂 `screenshot`（`:173`；`:162-163` 的注释就是 "Only the screen exists today"） |
| recorder | `src/recorder/src/{recording,frames,events}.rs` | dense 10 s（2 fps）+ sparse 180 s（≤60 帧）+ 事件轨 600 s | 约 **1.4 万次 JPEG 编码/h**（2 fps × 3 600 × 2 张）；磁盘 0（15 MiB 上限，`frames.rs:44`） |

- `ReaderRegistry::capture` 顺序跑**全部**适用 reader，只有时间预算、**没有字符/token 预算**：`Budget` 有 `tokens` 字段（`contracts/src/budget.rs:10`），但 reader 从不读它。单 reader 上限 65 536 字符 ≈ 中文 65k token = Quick 10k 的 6.5 倍；裁剪发生在装配器，等于先读满再扔掉 **85–90%**。
- 成本（估算）：system 471 + 每项标签 ~26（102 字符，从未计入预算）+ 图 6 400–8 000 + 文本 150–2 300 ≈ **7.1k，图占 90–92%**。
- Quick 的 10 000 里，两张图就吃掉 3 200（`lanes.rs:26` 沿用 `image_tokens = 1 600`，`ambient-rt/src/hunt.rs:71-73` 按它扣预算），文本只剩 ~6.8k。**这就是"按真实宽高计价 + 裁切"是全篇最大省钱杠杆的原因。**
- **没有 prompt caching**（全仓库 `cache_control` 零匹配，f56c6fd 实测），10 轮后单轮可到 20k+。
- **`Usage` 已接通（#299）**：`Session` 把 `Usage` 记进 `Ledger`（`ambient-rt/src/session.rs:352`，provider 错误路径 `:382`），面板显示"上次调用的 in/out + 本小时合计"（`UsageSummary`，`session.rs:92`）。#299 之前 `Usage` 到 UI 就被丢弃（当年那条 "The panel does not show cost" 注释已随 #299 移除）；仍未做的是**金额**与 `cached_tokens`（恒 0）。
- 主动链路全在测试里：`Core::new` 只出现在 `#[cfg(test)]`（`core.rs:248`；定义 `:55`），`ambient_capture_enabled` 默认 false（`tables.rs:305,313`）。UI 里唯一"猫说话"是回答结束后把**答案首行**做成气泡（`main.rs:1210-1245`，取首行 `:1228`、140 字截断 `:1230-1234`）。
- `rules/src/tables.rs:275-293`：每会话 1 条 persona 气泡、persona 不许调模型。注意这是 `#[serde(default, rename_all = "kebab-case")]` 的**可配置默认值**，不是"写死"的常量。
- **`text_tokens` 已合并**（#302）：唯一实现在 `src/common/src/tokens.rs`（`QUARTERS_PER_TOKEN = 4` 在 `:10`，`char_quarters` 在 `:19-21`：ASCII 1 字符 = 1 quarter，非 ASCII 1 字符 = 1 token），`probe/src/assembler.rs:31` 只是 `pub use` 重导出，`harness/context_engine.rs:355` 的截断转用 `char_quarters`。"改口径必须同时改两处"这条约束已经消失（§11 原第 14 项因此下架）。
- **阶梯每层只取一个工具**：`plan::build`（`plan.rs:61-64`）对每个 `Tier` 只 `find` 第一个 read-only 的 manifest；而六个 reader **全部**声明 `Tier::Text`（`webpage.rs:129`、`video.rs:341`、`audio.rs:301`、`pdf.rs:172`、`document.rs:115`、`accessible.rs:55`）。所以"一 reader 一 manifest"挂进 catalog 只会调度 `webpage_reader`，其余永远不跑——这是 §2.4.1① 的直接依据。
- 门禁比想象的多：`scripts/ci_layers.py` 既管依赖方向（`:125-131`），**也强制 L1–L4 只有一个 `api` facade**（`:140-155`）；`make check` 本身不跑 cargo（`Makefile:9-15`），cargo 那套在 `make check-mac` 的 `rust` 目标里（`:16-20`）。
- 架构图上"Action 子系统"（Core / Model Router / Harness）在代码里并不是独立 crate，而是 `src/ambient-rt/src/` 下的 `core.rs`、`model_router.rs`、`harness/`；同一个 crate 里还有 `behavior_engine.rs`、`theme_router.rs`、`worker_router.rs`，与图上三块一一对应。

---

## 9. 迁移

设计稿的编号（本表"步"列）与施工稿（`docs/plans/2026-11-19-context-supply-steps.md`）的编号**不是一套**，映射列已对齐：

| 步 | 内容 | 回退 | 验证 | 施工编号 |
|---|---|---|---|---|
| **S0a** | `idle_time` seam + `Usage` 进 ledger | — | ✅ **已完成**（#301 / #299）；"tokens/轮"从不可测变可测。注意 `idle_time` 仍无人调用 | 已完成 |
| **S0b** | 事件驱动宿主循环（阻塞等待，§6.1；含焦点/tails 事件化） | 开关 | 忙轮询 = 0（分档口径 §7） | **S2** |
| **S1a** | `ReaderReport::content()` + `text_tokens` 合并 | — | ✅ **已完成**（#302） | 已完成 |
| **S1b** | `slice_body` + **复合 reader rung**（§2.4.1①）+ **空正文强制兜底**（§2.4.1②）+ `Payload` + 三源摘要 | `frame_policy = Legacy` | 见下方 A/B/**C**/D；前置 S1c 已于 2026-11-20 裁决（D2） | **S3** |
| **S1c** | 正文读取时序（§3.0） | — | ✅ **已裁（2026-11-20）**：freeze 后并行读 + 提交时 join 在途读，阶梯只兜底 | **S0-1 的裁决项（已落）** |
| **S2** | 正文环 + 删帧轨 | `text_ring = false`、`frame_policy = Keyframes`/`Legacy` | CPU/内存对比；"刚才那页"回答质量。**D1 前置：先有"指代刚滚过的图"闸门场景；不过关则先落"≤4 张稳定关键帧"中间态（≈0.5–1 MB），再删**。#412 已把 `NoFrames` 设为默认，`Keyframes` 成为可选中间态，`Legacy` 退为回退轨 | **S5** |
| **S3** | 判读（调度 + 区间摘要 + judge + 滚动预算） | 关开关 | 每次 ≤1.7k；≤6 次/h → ≤10.2k/h（20k 桶）；沉默率 85–95%（§12） | **S6** |
| **S4** | `ProbeSense` 拆进程；焦点改 OS 事件、两个 `WH_MOUSE_LL` 合并 | 退回 `LocalSense` | 崩溃隔离、freeze p95（✅ **已落地 #339**；实测见施工稿 S7 实施记录） | **S7** |
| **S5** | 气泡 → 对话（观察作 ambient 补充项） | — | `dedup-topic-mins` / 同窗口校验 | **S8** |

**S1 的质量判据要先定**（唯一有质量风险的改动）：

> 用现有 `usecase/src/eval.rs` 的 arm 机制（今天 `Arm` 只有 Raw/Compiled/Empty，`:968-972`；Raw = `v0_bundle(packet)` 的今天全量，`:606-608`；Empty = `ContextBundle::default()` 的无上下限，`:602-604`）加一组对照。同一批 N 个真实场景：
>
> - **B = 仅当前截图**（v2 形态：1 张当前屏，**不含 `earlier_frames`**）——闸门基线；
> - **B⁺ = 今天全量**（即 Raw arm：截图 + 帧 + 事件）——只用来量"删帧的代价"，不进判据；
> - **C = 正文 + 兜底图**（v2 全管道）；
> - **A = 仅正文、无图**——诊断 arm，量"正文自己扛了多少"，不进判据；
> - **D 不是 arm，是场景组**：登录墙 / JS-only / 无文本层 PDF / 无字幕视频 / Electron 自绘 UI，跑 **C 管道**，断言**最终载荷必带图**（§2.4.1② 的强制兜底）。
>
> 通过条件：**C 的质量 ≥ B 的 95%，且 C 的 token ≤ B 的 50%**。**D 的质量也 ≥ B 的 95%**——否则就证明"空正文没把图带回来"，那正是接 reader 最容易踩的退化。
>
> 个别场景不达标就把该 app 标进 `AppClass::Visual` 名单（**v2 要新建的分类**：`AppClass`/`Visual` 今天全仓 0 命中，落点 `rules`）——**用数据把"正文够不够"变成一张名单，而不是一个阈值**。

---

## 10. 风险与反例

1. **AX 差的应用**（Electron/Java/自绘/游戏/远程桌面）→ 正文为 0，退回截图，成本等于今天。
2. **视频**：无字幕/CDP 时 `content` 为空，只有 SMTC 的标题与进度。这时判读该闭嘴。
3. **指代"那个图"**：正文只给当前视口，滚动前的画面丢了；正文环能补一部分（"刚才那页写了什么"），但补不回"那个图长什么样"。**若 §9 的 D 组场景"指代刚滚过的图"不过关，先落"≤4 张稳定关键帧"中间态（≈0.5–1 MB，D1 的前置分支），而不是硬删**。
4. **正文比像素更需要防泄漏**：可搜索、易误存。正文只在内存、不入历史，随 `capture_pause` / allowlist / 策略 revision / **会话切换/退出** / 进程退出清空（§2.2）。
5. **切片切错**：`position` 报的 `line` / `page` 若与实际内容不对齐（`PositionAlignment`、`readers/position.rs` 就是为这个存在的），切出来的字可能不在用户看的地方。**摘要必须显示 anchor**，一旦错位可以整段关掉。
6. **正文环的成本**：每次"稳定切换"一次 UIA 读，约 10–40 s CPU/天。可关。
7. **拆进程的运维成本**：`SensePort` 双实现 + 自动降级 + freeze 硬 deadline。

---

## 11. 已裁问题（2026-11-20）

（正文长度、间隔、历史深度这类"默认值"已全部归入 §2.6 的 16 键；v2 稿这里曾有 15 项。五项已于 2026-11-20 全部裁决，本节不再留待定项。）

| # | 问题 | 裁决 | 落点 |
|---|---|---|---|
| 1 | **正文读取时机**（§3.0） | **freeze 后并行读 + 提交时 join 在途读，阶梯只兜底**；#240 的前台门保持不变。这是 S1b（施工 S3）开工的前置（D2） | §3.0、施工 S3-5a |
| 2 | `Dwell` 提前触发档位 | **20 / 60 分钟两档**（`SwitchBurst` / `IdleReturn` 的阈值在 S6-1 落地时定名入表）；**#417 已删除全部提前触发，本项作废** | 施工 S6-1 |
| 3 | `text-floor-tokens` 默认 | **200 估算 token** | §2.6、施工 S1-3 |
| 4 | 三源摘要折叠态 | **`app · host · 正文 N/total · 事件数 · 有无图`** | §3.1 |
| 5 | ADR-0003 第三次修订的写法 | **新 ADR-0010 修订 0003**：0003 标 `amended by 0010`，保留滚动缓冲/内存/pause/默认拒绝等仍然有效的条款，只把证据载体从"帧"换成"事件环 + 正文环" | `docs/adr/0010-*.md`（施工 S0-1） |

---

## 12. 度量

> 分两半看。**已经能量**：对话侧的 tokens/轮（`ledger` + `PanelState.usage`，随 #299 落地）、每小时的调用与 token 合计。**仍然量不出来**：主动侧全部（功能不存在）、载荷侧（`Payload` / `ReaderPart.anchor` 未实现）、缓存命中率（`cached_tokens` 恒 0）。所以这张表是 **S0–S3 的验收条件**，其中头两行现在可以当现状基线读。

**口径约定**（v2 曾有"气泡 ≤5/天"与"沉默率 >70%"两套对不上的说法，本表统一，不再各说各的）：判读 = 一次模型调用；气泡 = 判读产出 `speak:true` 并展示；**沉默率 = 1 − 气泡/判读**。目标 = 验收线；健康区 = 正常波动带；推翻线 = 可证伪条件（触发即回滚或关停，对应 §13.6）。

| 指标 | 目标 | 健康区 | 推翻线 / 备注 | 采集 |
|---|---|---|---|---|
| 空闲忙轮询 | **0 / 秒** | — | 有自旋/步进循环即视为 §6.1 未完成 | `WAKEUPS` 计数（S2） |
| 空闲计划唤醒 | 删帧后 **≤1.5 / 秒** | — | 删帧前 ≤4/s（recorder tick，§7）；#412 起默认 `NoFrames` 不再有截图唤醒，唤醒只剩 tick 与 focus 回读 | 同上 |
| tokens/轮（对话） | 中位 ≤2.5k | 2.0–3.5k | P95 ≤4.5k | ledger + `Usage` |
| tokens/h（判读） | **≤10k**（≤6 次/h × 1.7k） | 6–10k | 硬上限 20k 桶（§7.1） | 同上 |
| 区间摘要覆盖率 | **100%** | — | 今天只有 **13%**（§5.1：渲染 120 s / 间隔 900 s） | 摘要自检：首条 `episodes` 起点不得晚于上次判读 |
| 判读次数/天 | 基线 **32–40** | 25–40 | 频率门 6 次/h 封顶 | ledger |
| 气泡/天 | **≤5** | 2–5 | 连续三天 >5 → 提高 `look-every-secs` | ledger |
| **沉默率** | **≥85%**（5 气泡 / 40 判读） | 85–95% | <70% 太吵（提间隔/收紧降温）；>97% 太哑（查空更新过滤是否误杀） | `UsageRecord.outcome` |
| 正文可得率（`reader.body` 非空的占比） | ≥80% | 60–80% 为调参区 | **<60% → 图常开（§13.6）** | `Payload` 计数 |
| 点击率（气泡被点开） | ≥25% | 10–25% 为调参区 | **<10% 且判读 ≥30 次/天 → 关停（§13.6）** | ledger |
| freeze 延迟 p95 | ≤150 ms | — | §3.0 选错时序即破 | `Freeze` 计时 |
| 答案质量（相对 B） | C ≥ 95% 且 C token ≤ B 的 50%；D ≥ 95% | — | 判据原文见 §9 | §9 的 A/B/C/D |
| 成本/天 | 观测项 | — | token 已可算，金额等 `price-per-m-*` 落地 | `UsageBucket` 汇总 |
| 缓存命中率 | **暂不可观测** | — | `cached_tokens` 恒 0（ADR-0009：等 provider 上报） | — |
| 切片锚点分布（selection / viewport / page / line / tail / head） | 可观测 | — | — | `ReaderPart.anchor` |

> 目标与推翻线之间的空档（正文可得率 60–80%、点击率 10–25%）是**刻意的**：落在空档里先调参（间隔、`text-floor-tokens`、降温阈值），只有跌破推翻线才动结构。

---

## 13. 设计思考

前面是"是什么"，这一节是"为什么"，以及"什么时候我错了"。

### 13.1 约束怎么排序

这份方案里每个取舍都按同一个顺序判：**不占资源 → 质量下限 → token → 陪伴感**。

- **不占资源**排第一不是偏好，是项目既定要求，也是 ADR-0003 的原始动机。
- **质量下限**排第二：省钱不能省到答错。所以 §9 把 A/B/C 对照做成了闸门，而不是上线后再看。
- **token** 排第三：它是主要目的，但它服从上面两条。
- **陪伴感**最后，而且**不靠文字**——靠 avatar 动作。这条决定直接导致删掉"事实行"（§4.5）。

### 13.2 五个被否决的方案

| 方案 | 看起来的好处 | 为什么否决 | 留下的教训 |
|---|---|---|---|
| **只留截图，不做 reader** | 实现最省事，行为与今天一致 | 图是最贵的一项：全屏 1 980、裁切 640，而中文正文 1 token/字；Quick 10k 里两张图就吃掉 3.2k | 先算"每 token 买到多少信息"，再谈实现成本 |
| **保留录屏帧，只抽稀** | 改动最小，`earlier_frames` 逻辑不动 | 抽稀只是把 1.4 万次/h 降到几千次/h，仍是"每帧一张 JPEG"，15 MiB 内存也下不来 | "优化参数"经常掩盖"机制错了" |
| **纯事件，完全不要像素** | token 最省，CPU 最省 | canvas / 游戏 / DRM / 远程桌面彻底瞎；ADR-0003 的反对项（`:43-44`）早就指出这一点 | 兜底不是浪费，是可用性下限 |
| **本地规则引擎决定说什么** | 0 token，可预测 | 模板只能"按条件开口"，判断不了"这句话现在说有没有用"。而**闭嘴**恰恰是主动模式的主要工作 | 模型在这里的价值是"选择不说"，不是"生成句子" |
| **常驻一个小模型做判断** | 不用联网、不看隐私 | 常驻推理要吃内存/CPU/电，直接违反第一条约束；与"少占资源"正面冲突 | 能用规则省的，不要用模型省 |

第 4 条和第 5 条是一对：**要么花一次很小的云端调用，要么完全不说话**——中间那条"本地小模型"看着最优雅，其实两头不占。

第六条中间路**没有**被否决，只是不进主线："只留 ≤4 张稳定关键帧"（§15.5 提出的中间态）作为 D1 的条件分支保留在 §9/§10——闸门场景不过关就先落它，再谈彻底删帧。

### 13.3 三个"看起来能省、但这次没省"的地方

1. **没有重写 system prompt。** 471（另两个后端 522）看着大，裁到 300 只省 170 token/次；但 prompt 是行为契约，改它要重跑全部质量用例。放进 §9 的 S0 当独立实验，不和本方案绑定。
2. **没有删 `selected_text`。** 最多 2 000 估算 token（8 000 拉丁字符），看着是浪费；但它是"用户显式选中"的最强信号，且与正文重叠时会被去重成 0。删了省不了多少，还会丢掉最准的注意力锚点。
3. **没有先动计价就动结构。** 当年两份 `text_tokens` 说明这层没收敛——**这条已经做完**（#302 合并到 `common::tokens`）。但"改口径"这一步（真实宽高计价，§2.5）仍未动，所以"省了 30%"这句话今天依然只能靠 §9 的 A/B/C 来说。

### 13.4 和架构图对账

`架构图.jpg` 与代码仓**不完全一致**。按"以代码和仓库文档为准"的原则，逐块对账：

| 架构图上 | 代码里 | 本文 |
|---|---|---|
| Probe：Loopback TCP **(protobuf + gRPC)**，`GetCapabilities/Observe/Subscribe/Cancel/Heartbeat` | 长度前缀 **JSON**（`src/probe/src/server.rs:2`；`contracts/src/probe.rs` 只是契约，不含传输；`probe.rs:2` 那句过时注释——"TCP (protobuf + gRPC)"——随 S1-2 顺手修）；媒体走 `FetchMedia`（ADR-0008 已接受并落地 #242） | 沿用 JSON。**`Subscribe/Cancel` 不是"待补"**：消息与服务端都已存在（`probe.rs:27-39`），本文要的"事件订阅 + 一次性取消"直接复用，不用等 S7 |
| Probe：上下文获取 = 结构化事实 + `MediaRef` | `ContextPacket` + `MediaRef` | 就是本文的 sensors + reader + image |
| Probe：注意力获取 = 焦点/选点/暂停位置/朗读进度 | `attention_packet.rs`、`attention_extractor.rs`、`readers/position.rs` | 对应 `reader.position` / `reader.attention` |
| Action：Core（读 Rules，做预算/黑名单/冷却） | `ambient-rt/src/core.rs` | 判读的预算裁决放这里 |
| Action：Model Router（轻量分析走小模型） | `model_router.rs` | 判读 = 小模型调用 |
| Action：Harness = Context Engine + Workflow Mgmt | `harness/context_engine.rs`、`harness/workflow_management.rs` | 装配与裁剪；**注意有两份实现**（§8 末） |
| AmbientRT：BehaviorEngine「零模型调用 · 不阻塞等 Probe」 | `behavior_engine.rs` | **完全一致**：拟真行为零模型；判读的模型调用走 Core → Model Call，不动 BehaviorEngine |
| AmbientRT：Presentation Arbiter `Silent<Animation<Bubble<Chatbox` | `presentation.rs` | 气泡等级沿用 |
| AmbientRT：Theme Router / Worker Router | `theme_router.rs` / `worker_router.rs` | **本文不涉及**（多轮主题归属）；只复用 `working_set` 的 ping-pong 检测（§4.1） |
| 底座：MediaManager `put_ephemeral/put_artifact/append_metadata/Lease/TTL/GC` | `media-manager`：`EvidenceCache`（内存）/ 三个 SQLite 域 / 内容寻址对象库 | 用量走"新增一域"的 `append_metadata` 式路径（§7.1） |
| 底座：Memory（环形帧/临时截图，不落盘） | 帧环 + `EvidenceCache` | **帧删除后，Memory 只剩临时截图** |
| 横切：Contracts 统一定义 Protocol 与 Rust 结构体（`video_enabled` vs `enabled_video`） | `contracts/src/probe.rs:1-4` 的注释就是这个教训的产物 | 新增 Probe 消息必须**一次改、一个拼写**；版本号按 ADR-0008——**附加不升，破坏才升** |
| 横切：`Test: Use-Cases`（模拟数据场景测试） | `usecases/` + `src/usecase` | A/B/C 对照放这里 |
| **图上没有**：`guard`、`tweaker`、`engines` | 有 | 本文不涉及（动作执行面） |

最实质的一处差异：**图上把 Action 画成 AmbientRT 之外的独立子系统，代码里它们是同一个 crate（`src/ambient-rt/`）的不同文件。** 本文按代码落点（§14），不按图的框。

### 13.5 这个设计的代价（诚实清单）

- **正文可得率不可能 100%**：canvas、游戏、DRM 视频、远程桌面拿不到字，这些场景要退回今天的成本。
- **多一层切片就有切错的可能**：`PositionAlignment` 就是为"报的位置和实际内容不对齐"存在的；因此 §12 把"锚点分布"列为观测项，且摘要必须显示 anchor 供一键关掉。
- **"那个图长什么样"永久丢失**：正文环能补"写了什么"，补不回像素；关键帧中间态（§10 风险 3）只是条件分支，不是承诺。
- **正文环在内存里留最近 6 份 ×400 字的正文**：这是隐私面的一部分——靠"只在内存 + 五条清空策略"（§2.2）约束，不靠哈希化（哈希喂不了模型）。
- **拆进程带来双实现**：`LocalSense` / `ProbeSense` 两条路径 + 自动降级 + freeze 硬 deadline。
- **两个新表面**：`[proactive]` / `[usage]` 两张配置表，还要补热加载（今天没有）。
- **判读前期的误开口是必然的**：沉默率要靠数据调，前两周体验会偏吵或偏哑。

### 13.6 什么情况下应该推翻它

写成可证伪的条件，而不是"看情况"（指标口径与 §12 对齐）：

| 观察到 | 说明 | 该怎么办 |
|---|---|---|
| S1 的 A/B/C 里，C 的质量 < B 的 95% | "正文主源"不成立 | 回到图文并列，本方案的 token 收益大半作废，只保留"删帧 + 事件驱动" |
| 空闲忙轮询实测 ≠ 0/秒 | 还有隐藏定时器没找出来 | 先修宿主循环，再谈任何新功能 |
| 正文可得率 < 60%（连续两周） | 目标应用大多拿不到字 | 图必须常开，单轮成本回到 ~7k，需重新谈预算 |
| 判读 ≥30 次/天、点击率 < 10% | 说明判读本身没价值 | **关掉这个功能**，而不是继续调参 |
| S1 若只能在 freeze 期读，且 p95 > 150 ms | 时序选错了（§3.0） | 回到"freeze 后并行 + 阶梯兜底"；或把正文降为后台预读（正文环），热路径永不读 |
| D 组（登录墙等）质量显著低于 B | 空正文没把图带回来（§2.4.1②） | 先修强制兜底；修不好就把 reader 从热路径撤出，只留正文环 |
| 用户把判读间隔调到最大值仍嫌吵 | 打扰度问题不在频率 | 保持静默/关闭主动模式（提前触发已在 #417 删除，不能再作为缓解手段） |

---

## 14. 落点：哪个目录写什么

规则来自 `docs/protocols/code-placement.md`（现行 accepted，56 行）。下面每条都标了依据，路径相对 git 仓库根。

### 14.1 代码

| 要写的东西 | 放这里 | 依据 |
|---|---|---|
| `ContextPayload`、`SensorsPart`、`RecorderPart`、`ReaderPart`、`ImagePart`、`TextSpan`、`BodyAnchor`、`ImageReason`、`ImageConsent`、`Verdict` | `src/contracts/src/payload.rs`（新） | `code-placement.md:17`；AGENTS.md「跨 crate 的值进 `contracts`」 |
| `Freeze` / `Frozen` 两条 Probe 消息 + `FreezeRequest`、`FreezeResponse`；**per-launch bearer + `CapturePolicy` 随请求**。`Presence` 已于 2026-11-27 删除（#408），`PROTOCOL_VERSION` 升到 2 | `src/contracts/src/probe.rs`（扩） | 同上；`probe.rs:1-4` 的"字段名只定一次"教训；追加消息按 ADR-0008:61-62 不升版本，删除才升；顺手修 `:2` 的 "protobuf + gRPC" 过时注释 |
| 载荷层的 `chars`（"这次要多少字"）与空正文强制兜底 | `probe` 侧：`registry` 的 `invoke`/`capture` 参数 + `src/probe/src/executor.rs`（阶梯后强制补跑 Screenshot）；**不进 `contracts`** | §2.7③、§2.4.1②。只有 S7 拆进程、预算要过 loopback 时才需要考虑线格式 |
| `ReaderReport::slice_body`、锚点优先级 | `src/protocols/src/readers/report.rs`；优先级表超 30 行就拆 `readers/anchor.rs` | `code-placement.md:26`。`content()` **已有**（`:440`），不用再写 |
| `idle_time()`（**已落地，#302**） | trait `src/driver/src/lib.rs:100`；实现 `src/driver-windows/src/idle.rs:16`、`src/driver-macos/src/idle.rs:17` | `code-placement.md:20-22`；原则 3「No secret OS side-doors」。仍未解决的是"谁调用它"——归 §6.1 的宿主循环 |
| OS 事件焦点（`SetWinEventHook` / `AXObserver`，含 tails.rs 的轮询替换）、合并单个 `WH_MOUSE_LL`（随 S7） | `src/driver-windows/src/input.rs`（安装点仍唯一在 `:322`）、`src/driver-macos/src/` | 同上 |
| `RecorderConfig` 新字段、`record_event`、`record_span`、`AttentionClip{spans}` | `src/recorder/src/recording.rs`（配置）、`events.rs`（`MAX_EVENTS`）、新 `text_ring.rs`；**`spans` 字段加在 `contracts/src/attention.rs:11` 的 `AttentionClip` 上，recorder 只负责填** | `code-placement.md:25`（该行文字也要改，见 14.2） |
| 帧轨删除 + `frame_policy = Legacy` 回退 | `src/recorder/src/frames.rs` | 同上 |
| `UsageRecord`、`usage.sqlite3` 第三域、`UsageStore`（**已落地，#299**） | 类型在 `src/contracts/src/usage.rs:60`；存储在 `src/media-manager/src/database/schema.rs:18`（`apply_usage` `:124-145`）+ `src/media-manager/src/usage.rs:16` | `code-placement.md:24`；ADR-0007「一域一文件、独立 `user_version`」。**v1 稿把 `UsageRecord` 画进 media-manager 是错的——它是跨 crate 值，本就在 `contracts`** |
| `ledger`（小时桶 + 预算裁决，**已落地** #299）；判读调度（固定 `Interval` + 一次性 deadline + `Digest` 类型，**已落地**；#417 删除四种提前触发） | `src/ambient-rt/src/ledger.rs`、`src/ambient-rt/src/judge_schedule.rs` | `code-placement.md:32` |
| 判读 prompt + `Verdict` schema + 一次调用封装 | `src/inference/src/judge.rs`（新；crate 已存在，现有 api/clients/schema 模块） | `code-placement.md:27` + 原则 1「Prompts live with the caller」（`:43`） |
| 载荷装配（正文/图裁剪、`ImageReason`、`text-floor-tokens` 兜底断言） | `src/probe/src/assembler.rs` + `executor.rs`；`harness/context_engine.rs` 的重复实现择一转调 | `code-placement.md:29` |
| `[proactive]`、`[usage]` 两张表 + 跨字段 `validate()` + 热加载 | `src/rules/src/tables.rs` | `code-placement.md:18` |
| 三源摘要（折叠一行 + 分组明细） | `src/ui/ui/panel.js`（`updateStatus:156`、`buildDetails:189`）、`panel.html`；推送走既有 `panel-state` | `code-placement.md:33` |
| 用量界面（今天/本周/最近调用/清除按钮） | `src/ui/ui/settings.html` + `settings.js`（都已存在）、后端 `src/ui/src/settings.rs` | 同上 |
| A/B/C/**D** 对照（B=仅当前截图、B⁺=今天全量、C=正文+兜底图、A=仅正文；D 是场景组） | `usecases/`（新 scenario + cases）+ `src/usecase/src/eval.rs`（arm 机制已有，`Arm` `:968-972`） | `code-placement.md:35` |
| `text_tokens` 合并（**已落地，#302**） | `src/common/src/tokens.rs:10`；`probe/assembler.rs:31` 重导出，`context_engine.rs:355` 转调 | AGENTS.md「domain-free utility 在有两个 crate 需要时进 `common`」 |

### 14.2 文档

| 要写的东西 | 放这里 | 说明 |
|---|---|---|
| 本文 | `docs/specs/2026-11-18-context-supply.md` | **已在 PR #298 里**（v1 稿"现在放在仓库外"已过时）；与 `docs/specs/2026-10-30-context-item-schema.md` 同级 |
| 施工步骤 | `docs/plans/2026-11-19-context-supply-steps.md` + `docs/plans/README.md` 索引行 | 与本文同一个 PR，免得两份各自漂 |
| reader 切片契约（§2.3 / §2.4） | `docs/protocols/multimedia-readers.md`（改） | 该文件已是 #205 的边界文档 |
| 用量归属 + 为什么单独一域 | `docs/protocols/data-ownership.md`（**已改**：ambient-rt 行 `:21`、media-manager 行 `:17`）+ `docs/adr/0009-usage-ledger.md`（**已落地**，状态 `Proposed`） | 随 #299 完成 |
| 帧 → 事件环 + 正文环 | `docs/adr/0003-rolling-attention-buffer.md`（第三次修订；**先读 `docs/adr/README.md` 的 supersede 规则再定 amend 还是 supersede**） | 前两次见 `:3-6`（#164 / #177） |
| recorder 职责一句话 | `docs/protocols/code-placement.md:25`（改） | 现写 "Rolling attention buffer (dense 10 s, sparse 3 min)"，应改为"事件环 + 正文环" |
| 变更记录 | `docs/updates/2026-11-18-*.md` + `docs/UPDATES.md` | 按 `docs/UPDATES.md` 流程 |
| `idle_time` 这个新 seam 的说明 | `docs/protocols/packages-and-processes.md` 或 `internal-boundaries.md`（择一） | 属"进程边界/驱动职责"话题 |
| `data-ownership.md` 的 **recorder 行** | `docs/protocols/data-ownership.md`（改） | 删帧后必须同步（现在还写着 dense/sparse 帧层） |
| `invariants-and-privacy.md` | `docs/protocols/invariants-and-privacy.md`（改） | "frame rings" 在 **§4（`:33`，"Recorder frame rings are memory-only…"）**，删帧 + 新增正文环都要改；§6（Pre-UI capture）顺带核对 |
| **ADR-0007 amend** | `docs/adr/0007-media-manager-sqlite-store.md`（改） | 它字面写 "two database files"（history / media）；`usage.sqlite3` 已经是第三域，**ADR-0009 只记录了用量，没改 0007 的字面**，要么 amend 0007，要么在 0009 里显式声明覆盖 |
| 新 ADR 的编号 | 从 `0010` 开始 | **`0009` 已被用量账本占用**（#299），不要再写"新增 0009" |

### 14.3 六个容易放错的地方

1. **`Payload` 不能放 `protocols`**：它跨 crate、S7 后还跨进程要序列化 → `contracts`。
2. **判读 prompt 不能放 `ambient-rt`**：带 schema 的一次性调用属 `inference`，prompt 跟调用方走。
3. **`recorder` 里不能读正文**：`recorder` 与 `protocols` 同为 L2，同层不可依赖（`recorder/Cargo.toml:10-12` 只有 common/contracts/driver），`scripts/ci_layers.py:125-131` 会拦。正文环由 probe（L3）读好后 `record_span()` 送进去。
4. **用量表不能塞进 `history.sqlite3`**：那是 FTS5 全文检索库，用量进去就会被搜到，违反"不存内容"。
5. **UI 里不算 token**：算在 `common` / `contracts`，UI 只显示。
6. **`ImagePart` 不带字节**：内联 `jpeg` 与 ADR-0008 直接矛盾；字节走 `FetchMedia`，载荷只带 `MediaRef`。防内联别用 `size_of::<ImagePart>() < 64`（对含 Vec 的结构恒真），用"无字节字段 + serde 样本 <1 KB"断言。

---

## 15. 评审与修订记录（2026-11-19）

本节不再更正正文（v3 已把更正并入正文），只回答三个问题：这一稿改了什么、两份外部评审的意见怎么处置的、v2 更正表去哪了。

### 15.1 修订历史

| 版 | 日期 | 内容 |
|---|---|---|
| v1 | 2026-11-18 | 初稿：载荷四分、正文环替代帧、判读 + 用量账本，行号钉 `4d9fe23` |
| v2 | 2026-11-19 | 复核：正文外挂"复核更正"表（时称附录 C/§15，八条形状更正 + 三条机制限制 + 数字更正）；**正文未动，冲突时以更正表为准** |
| **v3（本稿）** | 2026-11-19 | 全量重写：**更正并入正文**、行号重钉 `f56c6fd`、算术按 §4.2 唯一公式重算、裁决两份外部评审、施工步骤进仓库（`docs/plans/2026-11-19-context-supply-steps.md`） |
| **v3.1（冻结）** | 2026-11-20 | 裁决原文读取时机：freeze 后并行 + 提交时 join 在途读（§3.0）；§11 五项全部转已裁；ADR-0003 定为新开 ADR-0010 修订。 |

### 15.2 两份外部评审的裁决

评审来源：`claude-review-2026-11-19.md` 与 `REVIEW-2026-11-19-ISSUE297-PR298-STEPS.md`，两位评审独立完成、针对 v2，结论互有出入。按"不能都信，仅作参考"的原则，**裁决一律回到代码**：下表每一条都在 `f56c6fd` 上核验过。

**甲. 两份一致且核验成立 → 采纳**（落点=本稿章节）：

| # | 意见 | 落点 |
|---|---|---|
| 1 | `TextSpan` 存正文而非哈希（两份各自指出施工稿与 §2.2/§4.2 自相矛盾） | §2.2 |
| 2 | `probe_client.rs:769` 是测试代码，生产无 1 s 轮询；"幽灵步骤"撤销；基线 68→**67 次/s** | 施工稿 S2 |
| 3 | 事件环 600 s→≥1800 s 要有显式步骤 | §5.1、施工 S5-2 |
| 4 | `max_tokens_per_hour` 默认 **20000**（桶上限），9000 只是观测典型值 | §2.6、施工 S1-3 |
| 5 | `PROTOCOL_VERSION`：附加不升版本（ADR-0008:61-62） | §6、施工 S1-2 |
| 6 | `ImagePart` 不内联字节；`size_of::<…> < 64` 恒真，防内联要靠"无字节字段"断言 | §2.5、§14.3 |
| 7 | "M2 帧轨关掉"与 S5-3 默认 Legacy 矛盾 → 补"翻转默认"步 | 施工 S5-4..S5-6、§9 |
| 8 | Medium/High 即停，"降 Low"到不了 Screenshot → 强制兜底 | §2.4.1② |
| 9 | 沉默率/点击率/正文可得率口径空档 → 三档口径 | §12 |
| 10 | 关键帧中间态被静默丢弃 → 作为 D1 条件分支 | §9/§10、施工 S4-3 |
| 11 | 设计 §9 与施工稿编号两套，缺映射 | §9"施工编号"列 |
| 12 | 行号基线分裂（v2 钉 4d9fe23 还引用了 #305 之后的符号） | 全文重钉 `f56c6fd` |
| 13 | "40–60 次/天"与 §4.1.1 的"32–40"自相矛盾 | §0、§4.1.1 |
| 14 | "1.5k/9k"与 §2.6 公式打架（片段该 250 非 400、system 该 150 非 60） | §4.2 唯一公式 |
| 15 | N=60/body=2000 ≈156k 错 | §2.6（≈198k/h） |
| 16 | §0.2 的"1 882/472"、§8 的"472"未随 §3.2 改 | 全文统一 471/522 |
| 17 | "freeze 亚毫秒"与 v2 复核自相矛盾 | §6（删） |
| 18 | "0 唤醒"与 pause 轮询未取舍 | §2.7②、§7（隐私探测 ≤1 次/s，单列） |
| 19 | issue 里"PR 仍是 11-18 初稿"、§14.2"放在仓库外"过时 | issue #297、§14.2 |
| 20 | 施工 S1-3 的 `max_calls × digest_body_chars` 不是 token 校验（漏 system/摘要/情节/历史/输出） | 施工 S1-3 引 §4.2 公式 |
| 21 | 施工 S6 的 `Dwell(900s)` 混名、"5 min/点击率降温"与设计规则不一致 | §2.6（`dedup-topic-mins`=10、忽略率降温）、施工 S6 |
| 22 | `Option<Digest>` 先于 `Digest` 类型定义，编译不通 | 施工 S6-1 定义类型 |
| 23 | "Prompts live with the caller" 在 `:43` 非 `:44`；文件在 `docs/protocols/` | §4.3、§14.1 |
| 24 | §0.1 的"14 项"数不对 | §11 重列为 5 项 |
| 25 | "api.rs 里 6 处 `stop.load`"不实（api.rs 0 处；真实改动面=run 签名 + Stop 结构 + 3 处 `sleep_rest`（:708/:763/:933）+ `stop()` store） | 施工 S2-3 |
| 26 | `main.rs:1367` 旧 pin（f56c6fd 为 `:1420`）；方案 2 的 500 ms 是 2 次/s，验收却写 ≤1.2 | 施工 S2-1 |
| 27 | §5.1 草图注释"// 10 min"与正文 ≥1800 s 打架 | §5.1 |
| 28 | §3.2 引 `attention.rs:14,16` 与 §5.1 引 `attention_packet.rs:17,19` 打架 | §3.2 统一 |
| 29 | `ImageReason` 3 值 vs 5 值 | §2.5（冻结 5 值） |
| 30 | "单人 ≈15 周"与 81 人日对不上 | 施工稿排期表重算 |
| 31 | D1/D2/D6 前置未接进迁移表 | §9、§2.2 |

**乙. 采纳但修正**（评审说 X，代码说 Y）：

- 评审二把 `session.rs:333` 标为"`ledger.charge` 逐行吻合"——`:333` 是 `AgentOutput::Usage` 的匹配分支，`charge` 在 `:352`/`:382`；且 `session.rs` 在 **ambient-rt**，不在 usecase。本稿用后者。
- 评审一量出"N=60 → 194–212k"——量级对；按 §4.2 公式精确算是 **≈198k**，本稿用带算式的 198k。
- "S2-1 方案 1 依赖两个 `WH_MOUSE_LL` 合并"（评审一）——不成立：ui 自己的钩子（`ui/src/main.rs:1420` 那次安装）本来就收得到鼠标移动，方案 1 不等合并；合并是跨进程改造，随 S7（§6.1）。
- "顺手修 `probe.rs` 的 protobuf 注释 / 把 `crates/` 加进 `.gitignore`"（评审二）——方向采纳，但**本 PR 保持纯文档**：注释修正划进施工 S1-2，`.gitignore` 走独立小改动；本 PR 只清理主工作区那份过时的未跟踪 updates 副本。

**丙. 不采纳**：

- **`address` 作为 eval arm**（评审二/施工稿：最终只有地址、没有图）——那会**绕过 S3-4 的降级路径**，恰好测不到它要测的东西；D 定义为**场景组跑 C 管道、断言载荷必带图**（§9）。
- "spec 尽快合并、行号漂移按声明容错即可"（评审二总评的倾向）——不采纳其"先合再说"：合并≠冻结，更正先并入正文（本稿），issue 里把"已合并"与"checklist 未清"分开列。

**丁. 两份评审都没发现、本轮核验新增**：

1. **`ambient-rt/src/tails.rs:19-29`**：提问后以 50 ms（前 2 s）/ 150 ms（之后，最长 600 s）轮询焦点——空闲基线与"归零"都必须覆盖它；施工稿为此新增 S2-4（§6.1、§7）。
2. **pause 探测今天是 4 次/s**（recorder 每 tick 一次，`pause.rs:4-5` 注释自证"Recorder already polls it on every tick"）——"≤1 次/s"不只是取舍，还是 4× 改善（§2.7②）。
3. **256 MiB media 上限是 probe-cli daemon 注入的**（`probe-cli/src/main.rs:516`），media-manager 自身默认 32 MiB（`media.rs:25-26`）——§7 内存行的前提写清了。
4. `working_set.rs` 的 ping-pong 检测在 **ambient-rt**（`ambient-rt/src/working_set.rs:49-51`、`:327`），不在 recorder——v1 稿没给路径，两份评审都没抓到 crate 归属。
5. ui 热键路径 #305 后统一走 `probe::api::capture_scene`（`sensing.rs:17`，调用 `ui/src/main.rs:499` 等）——v1 稿"main.rs:492-503 依次三步"已过时（§3、§5.2）。
6. `Downgraded` 留痕的位置从 probe-cli 挪到了 `protocols/src/readers/registry.rs:382-388`（§2.3）。
7. eval 三 arm 的确切语义（Raw=`v0_bundle` 今天全量 `:606-608`、Compiled 三模式 `:610-647`、Empty=无上下限 `:602-604`）——§9 的 B⁺ 直接复用 Raw，不用新造。

### 15.3 v2 更正表的去向

v2 的"复核更正"（时称附录 C，后为 §15.1–15.7）在本稿全部并入正文：

| v2 条目 | v3 落点 |
|---|---|
| C.1#1 `ReaderPart` 形状（`String`/`LocatorKind`/`Freshness`） | §2.3 |
| C.1#2 `AttentionClip` 归属 | §5.1、§14.1（字段加在 `contracts/src/attention.rs:11`） |
| C.1#3 `AttentionTail.frames` | §2.2、§5.1（灰度期恒空；S5-6 移除并升协议版本） |
| C.1#4 `ImagePart` 字节 | §2.5（`MediaRef` + 无字节断言） |
| C.1#5 消息鉴权 | §6（per-launch bearer + `CapturePolicy`，无 token 拒绝） |
| C.1#6 `SensePort` 方向 | §6（trait 在 probe，ui 只消费） |
| C.1#7 `UsageRecord`/`Verdict` 落点 | §14.1（都在 `contracts`；`UsageRecord` 本就在，#299） |
| C.1#8 `PROTOCOL_VERSION` | §6、§13.4（附加不升，ADR-0008:61-62） |
| C.2 "freeze 亚毫秒" | §6（删；改为"消息变小、不变快"） |
| C.3 数字更正 | 全文；v3 又修正三处（32–40、≈198k、1.7k/10k） |
| C.4 A/B/C 缺口 | §9（B 不含帧、B⁺ 量删帧代价、D 是场景组） |
| C.5 关键帧中间态 | §9、§10、§13.2（D1 条件分支） |
| C.6 落点/流程 | §14.2（ADR-0007 amend、新 ADR 从 0010 起、supersede 规则、文档清单） |
| C.7 一句话 | §15.4 |

### 15.4 一句话

**判断**（正文为主源、事件驱动、用量独立域）经 v2 复核与两份外部评审一致成立；**形状**（类型放哪层、消息怎么鉴权、端口方向、字节走哪条线）v1 错了八处，v2 更正、v3 并入正文；**数字** v2 修了三处又漏了三处（40–60 次/天、156k、1.5k/9k），v3 按 §4.2 的唯一公式全部重算——每处都能回代码或算式核对。

---

## 附录 A：与现有代码的接缝

| 现有 | v2 |
|---|---|
| `ContextPacket.screenshot_jpeg` | 提成独立 `image`，按 `ImageConsent` 决定拍/发/裁 |
| `ContextPacket.recent_activity / earlier_frames` | 改成 `RecorderPart{ events, spans, tail }`；帧删除，正文环替代 |
| `ContextPacket.return_tail`（`packet.rs:33`） | 进载荷独立 `tail` 字段（今天两条装配路径各走各的） |
| `ContextPacket.post_tail`（写在 `ambient-rt/src/session.rs:255`，不是 `attach_attention`） | 归入 `RecorderPart.tail` |
| `ReaderReport::content_window` / `content()` | 只需新增 `slice_body(anchor, chars)`；`content()` 已随 #302 落地（`report.rs:440`），`render()` 现位于 `:445` |
| `ReaderReport.attention` | 只有 `selection`；切片时还要读 `position` 的 `page` / `viewport_scroll_pct` / `line` / `*_anchor_s` |
| `content_total_chars` / `content_included_chars`（`report.rs:294-295`） | 已存在，直接沿用，别新造 |
| `ReaderRegistry::invoke` / `capture` | `capture` **已经**是"跑全部适用 reader + 通用兜底"的正确原语（`registry.rs:309`）。**要加一个 `chars` 参数**：`ReaderReport` 在 `into_evidence` 之前就被消费掉（`registry.rs:301`），所以 `slice_body` 只能在这里切，载荷层拿到的是已经定长的 `Evidence`——详见 §2.7③。`chars` 是普通参数，**不进 `contracts`** |
| `ContextSummary`（`packet.rs:67`，构造器 `:88`） | 改成三源（sensors / reader / recorder / issues），由 `ContextPayload` 构造 |
| `panel.js` `updateStatus`（`:156`）/ `buildDetails`（`:189`） | 折叠态一行 + 分组明细；`renderSuggestions`（`:251`，注释 `:247-250`）不动 |
| `sensors::capture_context` | 拆 `capture_state` + `capture_screen`；保留兼容封装。#305 后统一入口是 `probe::api::capture_scene`（`sensing.rs:17`；`capture_scene_traced` `:27`），`ui`（`main.rs:499`）、`usecase`（`run.rs:349`）、`probe-cli`（`main.rs:180`）都在用——拆分后 `capture_scene` 内部改调两个新函数，调用方不动 |
| recorder 帧轨（`recording.rs:37/39/41/45/47/50`） | 删除；灰度期留 `frame_policy = Legacy` |
| recorder 焦点轮询（`recording.rs:701` 的 `while` + `:712` 的 `focused_app()`，周期是 `:56` 的 `tick` = 250 ms） | 改 OS 事件。注意 `:744` 是写 focus 事件，不是轮询点 |
| `ambient-rt/src/tails.rs` 的 return-tail 轮询（常量 `:19-29`，50/150 ms，最长 600 s） | 与 recorder 焦点一并改 OS 事件（施工 S2-4）；这条是 v3 核验新增的接缝 |
| 两个 `WH_MOUSE_LL`（安装点唯一：`driver-windows/src/input.rs:322`；两个调用是 `recording.rs:284`、`ui/src/main.rs:1420`，各自起线程 `input.rs:141-167`） | 合并成一个（跨进程，随 S7）；S2 期间 ui 用自己的钩子做邻近唤醒 |
| `visible_windows` 240/420 ms + O(n²) 遮挡 | 几何也走事件；渲染循环只画不读 OS |
| `AttentionClip`（`contracts/src/attention.rs:11`） | `events + spans`（无帧）；`spans` 字段加在它身上，recorder 只负责填 |
| `context_extractor` | 帧分支保留但无帧即跳过；正文来自 freeze 之后的补读（§3.0），阶梯只兜底 |
| `v0::bundle_from_packet`（含当前屏，供 `fallback` / eval）/ `v0::seed_from_packet`（不含当前屏，供阶梯） | 加"事件时间线"项；删 `earlier_frames`；**这不是 bug，别去挪那一行**——`packet.rs:27-29` 的字段契约明写 `earlier_frames` 是 "sent before the current screenshot"，而且这条路径（`fallback`）根本不经过 `fit`（`v0_bundle` 的生产消费者是 `ambient-rt/src/hunt.rs:147` 的 fallback 与 `usecase/src/eval.rs:607/:611` 的两个 eval arm，`Session::request` 只接收已构建的 bundle），所以"先丢当前屏"不可达。真正要区分的是**阅读顺序**与**丢弃顺序**：后者归 `fit`/`rank`（可按 `provenance.at` 排），不归构图。S2 删掉 `earlier_frames` 之后这条自然消失 |
| `hunt::PacketTools` | `screenshot` **已经**是条件注册（`hunt.rs:169-183`；`:162-163` 注释明说 catalog 只有 screenshot）。新增的**不是** `reader` 单工具：六个 reader 全在 `Tier::Text`，而 `plan::build` 每层只取第一个（`plan.rs:61-64`），单工具形态只会跑 `webpage`。要加的是**一个复合 rung**，`invoke` 内部调 `ReaderRegistry::capture()`（`registry.rs:309`），见 §2.4.1① |
| `model-call` | `render.rs` 本身不计价；计价在 `src/probe/src/assembler.rs:297-305` 的 `estimate_tokens`，改那里并按真实宽高 |
| `session.rs` 的 `Usage`（**已修**，#299） | 现在 `ambient-rt/src/session.rs:352`（成功）/`:382`（provider 错误）调 `ledger.charge(UsageRecord)`；`media-manager` 的 `Usage` 域（`schema.rs:18`）与 ADR-0009 一并落地 |
| `src/ambient-rt/src/budget.rs`（仍是一行注释，`#53` 未建） | **不是** `ledger` 的位置——`ledger` 已在 `ambient-rt/src/ledger.rs:34`（#299）。`budget.rs` 那个"会话级分配"仍未建，与滚动小时桶是两件事 |
| 两份 `text_tokens`（**已合并**） | 唯一实现在 `src/common/src/tokens.rs:10`；`probe/assembler.rs:31` 是 `pub use`，`context_engine.rs:355` 用 `char_quarters` |

## 附录 B：ADR-0003 第三次修订要点

先看清处境：ADR-0003 **已经被 amend 两次**（`docs/adr/0003-rolling-attention-buffer.md:3-6`，2026-10-29 #164、2026-10-30 #177）。本文要做的是**第三次**。**2026-11-20 已裁：新开 ADR-0010 修订 0003**（0003 标 `amended by 0010`），保留 0003 里仍然有效的滚动缓冲/内存/pause/默认拒绝条款，只把证据载体从"帧"换成"事件环 + 正文环"——理由见 §11 第 5 项与 `docs/adr/README.md` 的规则。

四条动机的原文（`:16-22`，逐条）：

1. "The last click may have been incidental, so the frontmost window is not the one they were reading."
2. "With several windows of the same app open (five Safari windows), the frontmost one is a guess."
3. "The user may have been moving between **displays**, windows or pages, and one frame shows only where they stopped."
4. "What the user did just before asking (scrolled to a figure, paused a video, selected and then deselected text) is lost."

| 动机 | 帧 | 事件 + 正文 |
|---|---|---|
| ① 最后一次点击可能是误点 | ✅ | ✅ 点击带 AX 元素名，更准 |
| ② 同一 app 多个窗口 | ✅ | ✅ focus 事件带标题 |
| ③ 在**显示器**/窗口/页面间移动 | ✅ | ✅ 时间线给出"从哪到哪"；多显示器部分靠 `VisibleWindow.display` |
| ④ 滚到某图 / 暂停视频 / 选了又取消 | ✅ | ⚠️ 部分：`position` 给滚动百分比、页码、播放位置；正文环补"写了什么"，补不回"长什么样" |

两点必须写明，否则这份修订站不住：

- **"四条里三条不靠像素"是本文的推断，不是 ADR 原文。** 而且 ADR 自己在反对项里写过：纯事件"cannot resolve the referent in canvas apps, video or anything with poor accessibility"（`:43-44`）。所以本文的立场不是"事件够用"，而是"**事件 + 正文**够用，**像素降级为兜底**"——第 ④ 条正是靠兜底截图覆盖的。
- 所以 recorder 的**组件**（滚动、内存、策略清空）全部留下，只把**载荷**从像素换成「事件 + 正文」。
