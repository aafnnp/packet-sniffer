# 抓包器 → 请求工作台：断点改包 + 录制重放

**作者：** pfan
**仓库：** aafnnp/packet-sniffer（master）
**日期：** 2026-12-01
**模式：** Builder（开源项目 / 社区）
**状态：** APPROVED（2026-12-01 批准，进入工程规划）

---

## Problem Statement

移动端开发者调第三方 API 时，抓包工具只能「看」。你抓到一条 `POST /v1/orders`，想改一个字段再发一次看看服务端怎么反应——做不到。你想让 App 停在某个请求上，把响应换成自己造的 JSON——也做不到。

现有规则引擎（`crates/proxy-engine/src/rules.rs`）已经能做 `Block`、`Mock { status, content_type, body }`、`AddRequestHeader`、`AddResponseHeader`。但 Mock 是**预先配置**的一条固定响应：改一次就要回到规则页改一次，而且只对「命中规则」的请求生效。它回答不了两个日常问题：这条**正在发的**请求能不能按住改一下？这条**刚抓到的**请求能不能原样改完再发一次？

`protocol/body.rs` 的 `RecordedBody` / `RecordingBody` 已经能在转发的同时把请求和响应 body 录下来。原料在内存里了，缺的是取出来、改、再发回去的那条路。

后果是复用率上不去：打开、看两眼、关掉。它进不了「抓 → 改 → 发 → 看结果」的日常调试循环，而那个循环才是移动端开发者每天真正在干的事。

## What Makes This Cool

它从「抓包查看器」变成「第三方 API 的请求工作台 + 临时假后端」。

具体场景：后端还没实现 `GET /v2/recommendations`，App 前端要联调。旧流程是等后端、写本地 mock server、改 App 的 baseURL，或者在规则页配一条 Mock 再记得回头删掉。新流程是：开启断点 → 命中该 URL → 编辑器里粘一段假 JSON → 放行。App 一行代码不改，拿到的就是假数据，规则页也不用留垃圾。

再具体一点：线上偶发 bug，日志里只有一条失败的请求。把它录下来，改 header 里的版本号、改 body 里的 ID，重放十次，复现率立刻能测。

这就是那个「whoa」：**你不用再求后端，也不用再写 mock server。**

## Constraints

- **live 转发是流式的，不能变成先缓冲再发。** `forward()`（`proxy/http.rs:39`）把入站 body 包成 `RecordingBody<Incoming>` 直接送给上游，只旁路录一份有上限的副本；响应体先流式返回客户端，再在后台任务里等录制完成入库（`http.rs:205-264`）。任何「先把 body 读成 `Vec<u8>` 再发」的方案都会改变转发语义。
- **上游发送端类型是具体的。** `UpstreamRequestBody = RecordingBody<Incoming>`（`proxy/upstream.rs:22`），`UpstreamSender` 与连接池都绑定这个类型（`upstream.rs:41-44`、`pool.rs:31-33`）。用 `Vec<u8>` 重放无法直接走池化 sender，必须让 body 类型与来源解耦。
- **引擎配置启动时固定。** `desktop/src/main.rs:280` 里 `ProxyEngine::new(settings.engine_config())` 只构造一次；`EngineConfig` 不可变。断点需要一个运行期共享结构，而不是改配置字段。
- **抓取有上限和完成度标志。** `max_body_bytes` 默认 2 MiB；超过时 `body_truncated=true`；流式 / h2 请求在发送时刻可能 `body_complete=false`；Block/Mock 短路记录会显式清空 body 并置 `body_complete=false`（`http.rs:328-329`）。这些不能静默当成完整 body 重放。
- **UI 是 NSH 原生组件，120ms 轮询。** 事件从引擎 broadcast 经 `EventBridge` 到 UI；断点要新增事件变体并让 UI 能回传决定。
- **跨平台。** macOS / Windows / Linux，CI 已覆盖。

## Premises

三条前提，本次会话确认成立：

1. 移动端开发者调第三方 API 时，最大的摩擦是「无法控制对端行为」，不是「看不到流量」。
2. 抓包工具要在日常调试循环里留下来，必须能改、能重发，不能只读。
3. 复用率来自「抓 → 改 → 发」闭环，不是来自更多查看类功能（更漂亮的瀑布图、更强的过滤）。

## Approaches Considered

**A. 只做重放。** 从一条历史记录生成可编辑请求，发出去，结果进历史。成本最低，不动转发路径，不需要运行时控制通道。但它只覆盖「客户端主动再发一次」，覆盖不了「App 正在发的请求被按住改掉」——而后者是移动端调试里更疼的那个场景。

**B. 请求编辑器统一底座（推荐）。** 先抽一条可复用的上游发送路径和统一的 `RequestEdit` 模型，重放和断点共用同一个编辑器。重放是「从历史生成 edit 再发」，断点是「拦截到的请求生成 edit，等 UI 决定后再走同一条路」。一次投入，两个功能，且后续的 mock-from-capture、故障注入、场景导出都能挂在同一条管线上。

**C. 先做完整断点。** 直接上拦截 + 暂停 + 改包。功能最全，但所有复杂度（控制通道、超时、UI 暂停态）一次到位，风险最高，而且没有重放这条更简单的路径来验证「发送函数抽得对不对」。

**选 B 的理由：** 重放是断点的子集，且更容易先上线。先把发送路径和编辑器做对，重放立刻能用；断点在此基础上只加「暂停/恢复」这一层。每一步都能独立发布、独立验证。

## Recommended Approach

### 1. 让 body 类型与来源解耦

把 `UpstreamRequestBody` 从 `RecordingBody<Incoming>` 改成 `ProxyBody`（即 `BoxBody<Bytes, BoxError>`）：

- live 路径：`RecordingBody::new(body, recorder).map_err(...).boxed()`，行为与现在完全一样，仍然流式。
- 重放 / 断点改包：`Full::new(Bytes::from(edit.body)).map_err(...).boxed()`。

`UpstreamSender` 与连接池的代码不变。这是整个方案里唯一必需的底层类型改动，也是「只有一份发送实现」成立的前提。

### 2. 抽出发送函数

```rust
// proxy-engine 内部，pub(crate)
pub(crate) enum BodyMode {
    LiveStream, // 沿用原始首部（含 content-length），body 边转发边录
    Edited,     // 从编辑首部剔除 content-length / transfer-encoding，由 hyper 重新生成
}

pub(crate) struct UpstreamRequestSpec {
    pub method: http::Method,
    /// 唯一权威：scheme / host / port / path 都从这里解析。
    pub url: String,
    pub headers: Vec<common::types::Header>,
    pub body: ProxyBody,
    pub body_mode: BodyMode,
}

pub(crate) struct UpstreamResponse {
    pub response: http::Response<Incoming>,
    pub protocol: UpstreamProtocol,
    /// 必须活到响应体 EOF：h2 下提前丢弃会触发 GOAWAY，h1 没有池化副本。
    pub sender: UpstreamSender,
}

pub(crate) async fn send_upstream(
    ctx: &ProxyContext,
    spec: UpstreamRequestSpec,
) -> Result<UpstreamResponse, EngineError>
```

- 返回句柄持有 `sender`。live 的捕获任务和 replay 的 drain 都必须把它活到 `response_done` / 响应体 EOF；池里的条目可能被 prune 移除，但 `acquire()` 返回的是 `SendRequest` 的 clone，条目移除后 clone 本身仍然有效；不能把连接保活寄托在池条目上，必须持有本次返回的 `sender` 直到响应体 EOF。补一条 h2 慢响应不截断的 e2e。
- 内部用 `http1::resolve_target` 解析 `spec.url`；**池键、TLS SNI、`Host` / `:authority` 全部由解析结果重算**。调用方不再单独传 `target`，避免「URL 改了但连接还指向旧 host」。
- `BodyMode::LiveStream` 保持现状：首部原样过滤逐跳首部，`content-length` 保留。
- `BodyMode::Edited`：过滤逐跳首部后，再删除 `content-length` 与 `transfer-encoding`，让 hyper 按实际 body 重新生成；h1 补 `Host`，h2 用绝对 URL 作为 `:authority`。
- 返回**流式响应**，不返回 `CapturedExchange`。落库时机由调用方决定。

### 3. RequestEdit（放在 `common`）

```rust
pub struct RequestEdit {
    pub method: String,
    pub url: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    pub body_state: BodyState,
    /// 显式允许发送不完整的 body（默认 false）。
    pub allow_incomplete: bool,
}

pub enum BodyState {
    Complete,
    Truncated, // 抓取时超过 max_body_bytes
    Missing,   // 未录完，或 Block/Mock 短路被清空
}
```

放 `common::types`，沿用该 crate 的 `String` / `Header` 风格，不引入 `http` 依赖；`desktop-ui` 与 `proxy-engine` 都能用。从 `CapturedRequest` 预填时：`!body_complete → Missing`，`body_truncated → Truncated`，否则 `Complete`。

**重放规则：** `Truncated` / `Missing` 默认拒绝，返回 `EngineError::IncompleteBody`；用户必须在 UI 里显式勾选「按已抓取的部分发送」，才把 `allow_incomplete = true` 传进来。

### 4. 重放

```rust
impl ProxyEngine {
    pub async fn replay(&self, edit: RequestEdit) -> Result<RequestId, EngineError>
}
```

流程：解析 URL → 先写入一条进行中的记录并发 `RequestStarted`（UI 立即出现，不等到响应读完）→ 用 `BodyMode::Edited` 调 `send_upstream` → **持有 `UpstreamResponse.sender` 直到响应体 EOF** → 响应体套 `RecordingBody`，逐帧读取并丢弃（录制器只保留前 `max_body_bytes`），受 `body_idle_timeout` 约束 → 写入 store（`origin = Replay`）→ 发 `RequestCompleted` → 返回 id。

连接、握手或读 body 失败时，与 live 的 `record_failure` 对齐：写入一条 `origin = Replay` 的失败记录，发 `RequestCompleted`，并返回 `EngineError`。UI 看到的是历史里一条红色记录加一个错误提示，不是静默失败。

**重放不经过规则引擎。** 用户显式点了「重发」，Block 规则静默拦截会让按钮看起来坏了。UI 在编辑器页里用一行字说明这一点。

`CapturedRequest` 增加 `origin: Origin`（`Live | Replay | Intercept`），`RequestSummary` 从请求派生并带上 origin，UI 可筛选。`EngineEvent::RequestStarted` 携带的就是 `CapturedRequest`，所以重放与断点在 emit 之前先设好 `origin`，进行中的记录从第一帧起就能被 `origin` 筛选到，不会先被标成 `Live`。`CapturedRequest::summary()` 用 `self.origin`；`CapturedExchange::summary()` 用 `exchange.request.origin`。`origin` 只影响展示与持久化，不改变转发语义。

**兼容旧历史：** `CapturedRequest.origin` 字段标注 `#[serde(default)]`，并实现 `Default for Origin` 返回 `Live`；默认只作用于缺失字段，不影响新写入。现有 `exchange_json` 没有该字段，升级后旧记录必须仍能反序列化；补一条读取升级前 JSON 的 storage 测试。

### 5. 运行时控制通道

`ProxyContext` 增加一个字段（`forward()` 拿得到，因为它的参数就是 `Arc<ProxyContext>`）：

```rust
pub intercept: Arc<InterceptControl>,
```

`ProxyEngine::new` 里构造默认值（关闭、空过滤器、30s 超时）。`ProxyEngine` 只做转发：

```rust
pub fn set_intercept(&self, enabled: bool, filters: Vec<InterceptFilter>, timeout: Duration);
/// 返回 true 表示决定已送达；false 表示 id 已不在 pending（超时、关闭开关放行或重复提交）。
pub fn resolve_intercept(&self, id: RequestId, decision: InterceptDecision) -> bool;
```

```rust
pub struct InterceptControl {
    enabled: AtomicBool,
    filters: RwLock<Vec<InterceptFilter>>,
    timeout: RwLock<Duration>,
    /// 同时暂停（含正在预读 body）的请求上限，默认 8。
    max_pending: usize,
    slots: Mutex<usize>, // 已占用的槽位；预读前原子预留，PendingGuard 释放
    pending: Mutex<HashMap<RequestId, PendingIntercept>>,
}

struct PendingIntercept {
    /// 暂停时的完整快照；UI 轮询只拿摘要，完整 body 按 id 取一次。
    request: Arc<CapturedRequest>,
    sender: oneshot::Sender<InterceptDecision>,
}

/// 与 Rule::matches 同语义：空串不限制，大小写不敏感。
pub struct InterceptFilter {
    pub method: Option<String>,
    pub url_contains: String,
    pub host_suffix: String,
}

pub enum InterceptDecision {
    Continue(RequestEdit),
    Respond { status: u16, headers: Vec<(String, String)>, body: Vec<u8> },
    Abort,
}
```

空 `filters` 表示匹配全部请求。`timeout` 默认 30 秒；这是起点值，不是「常见客户端超时」的通用结论，UI 应提示它必须小于被调试客户端的请求超时。

另加只读快照，供 UI 轮询补偿丢失的事件。挂在 `ProxyEngine` 上（UI 只持有 `Arc<ProxyEngine>`），不暴露 `InterceptControl`：

```rust
impl ProxyEngine {
    /// 轻量轮询：只返回 id + 摘要 + 剩余时间，不复制 body。120ms 一次也没有内存压力。
    pub fn pending_intercepts(&self) -> Vec<PendingSnapshot>;
    /// UI 首次看到某个 id 时取完整请求；`Arc` 只克隆指针。
    pub fn pending_request(&self, id: RequestId) -> Option<Arc<CapturedRequest>>;
}

pub struct PendingSnapshot {
    pub id: RequestId,
    pub summary: RequestSummary,
    /// 距 30s 超时还剩多久，由引擎按暂停时刻算出。暂停条用它显示倒计时。
    pub remaining: std::time::Duration,
}
```

### 6. 断点：先判断能不能拦，再读 body

暂停之前必须已经拿到完整 body，否则编辑器是空的。但 live 路径不能为了断点把所有 body 都缓冲。

**顺序固定为：** 解析目标并 emit `RequestStarted` → `rules::matching` → terminal 规则（Block/Mock）短路，**命中的请求永远不进断点** → 对剩余请求判断断点开关、过滤器和 body 大小 → 命中则预读 body 并暂停。`AddRequestHeader` 在发送前应用；`Continue` 不重新跑规则，但会应用同一批已匹配的 `AddRequestHeader`（规则匹配仍以原请求为准）。

规则：**只有 body 大小已知且不超过上限的请求才进入断点。**

- 无 body，或 `content-length` 存在且 ≤ `max_body_bytes` → 可拦截。
- `content-length` 存在但 > `max_body_bytes`、`transfer-encoding: chunked`、或 h2 请求没有 `content-length` → 不拦截，按原流式路径转发，并发一条 `EngineEvent::Log` 说明原因。
- 进入预读前必须先**原子预留**一个槽位（同一把 `Mutex` 保护计数器），正在预读的请求也计入 `max_pending`（默认 8）；预留失败 → 同「不拦截」处理并记日志。预留与释放都由 `PendingGuard` 负责，多个并发请求不会同时读到「还没满」再一起缓冲。
- 预留成功后读满 body（≤ `max_body_bytes`），把请求快照与 oneshot 发送端一起写入 `pending`，再发 `InterceptPaused`，其中的 body 是完整的。编辑器看到它，也能改它。

未开启断点、或未命中过滤器的请求，走与现在完全相同的流式路径。

**过滤器语义：** host 后缀、URL 包含、方法三个条件全部满足才暂停；空条件忽略，三个都为空等于不过滤。host 后缀按标签边界匹配（`example.com` 命中 `api.example.com`，不命中 `notexample.com`），三个比较都大小写不敏感，与现有规则匹配一致。

### 7. 三种决定的明确结果

| 决定 | 上游 | 客户端看到 | 记录（origin 见各行） | 事件 |
|------|------|------------|------------------------|------|
| `Continue(edit)` | 发送编辑后的请求（`BodyMode::Edited`） | 上游响应，流式 | **改后的**请求 + 响应，origin=Intercept | 收到决定时 `InterceptResolved`；响应体读完后 `RequestCompleted` |
| `Respond {..}` | 不连上游 | 指定的状态/首部/body | 原请求 + 合成响应，origin=Intercept | 立即 `InterceptResolved` + `RequestCompleted` |
| `Abort` | 不连上游 | `502 Bad Gateway`，带 `x-packet-sniffer-intercept: abort` | 原请求 + 该 502，origin=Intercept | 立即 `InterceptResolved` + `RequestCompleted` |
| 超时（30s） | 用**原请求**继续转发 | 正常响应 | 原请求 + 响应，origin=Live | `Log` + `InterceptResolved`，之后按普通请求 `RequestCompleted` |

超时选择「放行」而不是「中止」：App 不该因为调试工具卡住而看到请求失败。这条已定，不再作为开放问题。

`pending` 条目与预留槽位都用同一个 RAII `PendingGuard` 管理：`Drop` 时从 map 删除自己的 `RequestId` 并归还槽位。这样三条路径都覆盖到：收到决定、超时触发、以及客户端断开导致等待 oneshot 的 future 被丢弃。`resolve_intercept` 先 `remove` 再 `send`，重复调用是空操作；返回 `true` 仅当 `remove` 命中且 oneshot `send` 成功，任一失败即 `false`，编辑页显示「已超时，原请求已转发」，不再按成功处理。补两条 e2e：客户端断开后 `pending_intercepts()` 为空、槽位已归还；并发 16 个命中请求时实际暂停数不超过 `max_pending`。

### 8. 事件与 UI

`EngineEvent` 新增：

- `InterceptPaused { id, summary }` — 只带 id 与摘要，不带 body（与 A1 的内存约束一致）；UI 收到后进入「暂停中」状态，首次看到 id 时用 `pending_request(id)` 取完整请求。
- `InterceptResolved { id }` — 关闭「暂停中」状态。

UI 结构（v1）：

- 新增 `View::Editor` 整页编辑器，重放与断点共用。入口：请求表格右键「重发」、检查器「编辑并重发」；返回后回到 Traffic 且保留列表滚动位置与选中行。
- 发送落点：重放「发送」成功后自动回 Traffic，新记录按 id upsert 到列表并选中，检查器展示响应；同一源请求的编辑内容按 id 保留为内存草稿，下次「重发」预填草稿。发送失败则留在编辑器，红色 `notice_banner` 显示错误，草稿不动。断点三种决定提交后同样回 Traffic 并按 id 选中该记录；队列非空时暂停条继续显示剩余数量。
- 队列切换与代理未运行：每条暂停请求的未提交编辑按 id 保留，切回时预填，不丢草稿。代理未运行时发送按钮禁用并显示「代理未运行」；若通过快捷键触发，按 U6 走 `notice_banner` 提示。
- 编辑器页自上而下：方法输入 + URL 输入（整行、mono）；首部 / 查询 / 正文 三个 `tab_button`；正文用 `nsh_base` editor（JSON、行号、折叠、`json_body_view` 同款配置）；底部动作区 `accent_button("发送")` + `subtle_button("取消")`。首部表支持增删行，重复 key 按行保留顺序；`Host`、`content-length`、`transfer-encoding` 显示为只读行，右侧灰字「由 URL / body 自动生成」；查询 tab 只读，改查询参数统一在 URL 输入框完成。
- 重放入口进入时预填方法 / URL / 首部 / body；不完整 body 显示警告并默认禁用发送。
- 断点命中时进入同一页的暂停态，动作区换成「放行」「直接返回」「中止」。
- 「直接返回」在编辑器页下半部展开响应区：状态码输入（默认 200，非 100-599 时禁用主按钮并就地提示）、首部 key-value 表（可增删行）、正文编辑器。请求区与响应区都可折叠，展开响应区时请求区保持可见；主按钮文案变为「返回此响应」。`content-length` 与 `transfer-encoding` 由引擎按 body 重算，用户不能手填；响应首部为空时占位一行 `content-type: application/json; charset=utf-8`。
- 暂停可见性：Traffic / Rules / Settings 页工具栏下方都显示一条琥珀色暂停条（沿用 `notice_banner` 的可操作条样式），文案「N 个请求暂停中 · 最近一条剩 24s」+「查看」。不自动换页、不抢焦点；「查看」打开最近一条，编辑器页头显示队列计数并可在暂停 id 之间切换（编辑器页不重复显示暂停条）。
- 断点总开关放工具栏（`toggle` + 状态点，关闭时不拦截新请求），过滤器（host 后缀、URL 包含、方法）放设置页并持久化；开关旁一行小字「过滤器在设置页」。v1 超时固定 30s，不做输入。
- UI 每 120ms 轮询一次 `pending_intercepts()`（只取 id + 摘要 + 剩余时间），与 `InterceptPaused` 事件对齐：broadcast 在 `Lagged` 时会丢事件，轮询是兜底，暂停态不会漏；首次看到新 id 时用 `pending_request(id)` 取完整 body。暂停条文案只在整秒变化时重绘，避免每 120ms 闪烁。

**编辑器状态表（v1）：**

| 状态 | 触发 | 界面 | 数据行为 |
|------|------|------|----------|
| 打开即结束 | `pending_request(id)` 返回 None | 整页空态「该请求已结束」+「返回流量」 | 不进编辑态，不提交 |
| body 完整 | `body_state = Complete` | 正常可编辑 | 发送 / 放行可用 |
| body 截断 | `body_state = Truncated` | 琥珀警告条 + 勾选框「仍然发送」 | 未勾选时发送 / 放行禁用 |
| body 缺失 | `body_state = Missing` | 正文 tab 显示「无正文」并禁用 | 只能改方法、URL、首部 |
| 编辑中超时 | `InterceptResolved`、轮询中 id 消失，或提交返回 `false` | 请求区转只读，顶部 notice「已超时，原请求已转发」，动作区只剩「关闭」 | 草稿保留但不可提交；引擎已按原请求放行，origin=Live |
| 提交失败 | 重放 / 放行 / 返回请求返回 Err | 红色 `notice_banner` 显示错误，主按钮恢复可点 | 草稿保留；失败记录按对应 origin 入列表 |
| 输入与轮询共存 | 每 120ms 轮询 | 不重建编辑器、不抢焦点、不覆盖草稿 | 仅 id 集合或整秒倒计时变化时更新暂停条与页头计数 |
| 队列中其他条超时 | 另一 id 消失 | 页头计数与暂停条更新 | 当前编辑页不跳转 |
| 关闭开关且队列非空 | 工具栏开关关闭 | 暂停条消失，短暂提示「已放行 N 条暂停请求」 | 引擎把 pending 全部按原请求放行（复用超时路径），逐条 emit `InterceptResolved`，origin=Live |
| 代理未运行 | 引擎已停止 | 发送 / 放行主按钮禁用，旁边灰字「代理未运行」 | 快捷键触发时按 U6 提示，不发起请求 |

**用户旅程 storyboard：**

重放：

| STEP | USER DOES | USER FEELS | PLAN SPECIFIES? |
|------|-----------|------------|-----------------|
| 1 | 抓到一条失败的请求 | 想验证改一个参数能不能通 | 表格行与检查器完整展示；右键「重发」、检查器「编辑并重发」两个入口 |
| 2 | 打开编辑器 | 想直接改，不要重打一遍 | 方法 / URL / 首部 / body 全部预填，有草稿时优先草稿 |
| 3 | 改 JSON body | 专注，担心格式写错 | `nsh_base` JSON 编辑器带行号与折叠；body 截断时警告并禁用发送 |
| 4 | Cmd+Enter 发送 | 想立刻看到结果 | 主按钮进入 loading；成功后回 Traffic 并选中新记录 |
| 5 | 看响应 | 判断这次通没通 | 检查器展示响应；列表行带蓝色 Replay chip |
| 6 | 再改再发 | 进入快速迭代节奏 | 按源请求保留草稿，入口仍在原位 |

断点：

| STEP | USER DOES | USER FEELS | PLAN SPECIFIES? |
|------|-----------|------------|-----------------|
| 1 | 打开断点开关 | 知道接下来的请求会被拦 | 工具栏 `toggle` + 状态点，开关旁提示过滤器在设置页 |
| 2 | 浏览器发出目标请求 | App 卡住，想知道为什么 | 暂停条在一个轮询周期内出现，带剩余秒数，不抢焦点 |
| 3 | 点「查看」 | 想看到完整请求再决定 | 编辑器暂停态，动作区三选一，剩余时间可见 |
| 4 | 改一个首部后放行 | 期待浏览器立刻继续 | Continue 按编辑后发出，回列表选中该记录，origin=Intercept |
| 5 | 用「直接返回」造 401 | 想验证客户端的鉴权失败分支 | 响应区展开状态 / 首部 / body，返回后回列表 |
| 6 | 忘了关开关 | 担心正常流量被拦 | 关闭开关立即放行 N 条并提示，之后不再暂停 |

时间尺度：5 秒内要看到入口与卡住的原因；5 分钟内编辑、发送、回列表、再编辑的循环不断上下文；5 年后回看能凭 Replay chip 与 origin 分清哪条是重放、哪条被断点改过。

**设计系统映射（v1）：**

| 元素 | 复用 | 规格 |
|------|------|------|
| 编辑器页头 | `rules` / `settings` 页头 | 高 44，返回 `icon_button` + 标题 + 右侧动作 |
| 方法 / URL 输入 | `settings` 的 `field_row` 输入 | 高 28；URL 用 mono |
| 首部 / 查询 / 正文 tabs | `tab_button` | 高 `TAB` 34 |
| 正文编辑器 | `nsh_base` editor，同 `inspector::json_body_view` | 关闭只读，`language("json")`，行号与折叠 |
| 首部表 | `inspector::header_table` | Key 列 150px，行高 26，改为可编辑单元格 |
| 响应状态码 | 输入框 + 行内错误文案 | 高 28，宽 80 |
| Replay / Intercept 标记 | `chip` | 5px 内边距 / 1px 描边，圆角 `CHIP` 4；Replay=`BLUE`，Intercept=`ORANGE` |
| 暂停条 | `notice_banner` 可操作条样式 | 琥珀 `ORANGE`，高 34，右侧「查看」 |
| 截断 / 超时警告 | `notice_banner` 警告变体 | 琥珀单行条，不弹窗 |
| 错误提示 | `notice_banner` 错误变体 | 红色单行条 |
| 过滤器 | `rules::match_row` | label 76px，方法宽 92，URL 包含 / host 后缀输入 |
| 主 / 次 / 图标按钮 | `accent_button` / `subtle_button` / `icon_button` | 高 28；图标按钮 28x28 |
| 断点开关 | `widgets::toggle` + `status_dot` | 34x20；开启时 `GREEN` 点 |
| 颜色 | `theme` token | 不写死色值，暗色模式跟随 |
| 圆角 | `CONTROL` 6 / `CHIP` 4 / `PANEL` 8 | 与现有一致 |

**键盘、焦点与可达性（v1）：**

- 快捷键：Cmd/Ctrl+Enter 执行当前主操作（发送 / 放行 / 返回此响应）；Esc 返回 Traffic 且保留草稿；正文编辑器内 Enter 换行，不提交；暂停条可 Tab 聚焦，Enter 打开最近一条。
- Tab 顺序：方法 → URL → 首部 / 查询 / 正文 tabs → 内容区 → 动作区。
- 焦点：打开编辑器落在 URL 输入；关闭后回到来源表格行；事件与 120ms 轮询都不移动焦点。
- 无障碍：图标按钮带可读 label；Replay / Intercept 不只靠颜色，chip 带文字；暂停条状态有完整文案。
- 窄窗：宽度小于 900px 时请求区与响应区上下排列，首部表横向滚动，动作区始终可见；窗口最小 960x600。
- 字体：`theme::MONO` 按平台回退（macOS `SF Mono` / Windows `Consolas` / Linux `monospace`），修掉现有单字体硬编码。

### 9. 发布顺序

1. `UpstreamRequestBody` 装箱为 `ProxyBody`；抽 `send_upstream`；`forward()` 改用它。补一条**非空且大于 `max_body_bytes`** 的 e2e，证明流式转发未回归。
2. `RequestEdit` + `Origin` 字段 + `replay` + UI 重发 / 编辑器。补重放 e2e：正常 body、截断 body 拒绝、勾选后发送。
3. `InterceptControl` + 暂停 / 决定 / 超时 + 事件 + 断点 e2e。
4. README 更新，发版。

## Open Questions

1. **`origin` 字段的持久化。** v1 只在内存 / 列表里标记，不碰 SQLite 表结构；历史记录的行没有 origin 列，加载时按 `Live` 反序列化默认值处理。加列留到下一次已规划的表结构迁移，不为了这个功能单独做迁移。
2. **断点超时是否暴露到设置 UI。** v1 固定 30s，不开放；稳定后再加设置项。这条已定，不再反复。
3. **h2 无 `content-length` 的上传。** 第一版不拦截，只在日志里说明。要不要在后续版本里做「读到上限再决定」？
4. **重放记录的留存。** 重放也进历史会让列表变长；是否需要单独的「只看重放」过滤器或清理策略？

## Success Criteria

- 任何一条已抓到的请求，能在 UI 里改方法 / URL / 首部 / body 后重发，结果作为新记录出现，`origin=Replay`。
- 抓取不完整的 body 默认不能重放；用户显式勾选后才能发送，且发送的是已抓取部分。
- 开启断点并命中后，请求暂停，编辑器里有完整 body；UI 可改包放行、直接返回自定义响应、或中止。
- 断点超时（默认 30s）后用原请求继续转发，客户端不会永久卡住；关闭断点后转发行为与现在完全一致。
- 现有 `proxy_e2e` 不回归；新增 e2e：
  - 大于 `max_body_bytes` 的非空请求体流式转发（h1 与 h2 各一条），响应不被截断。
  - h2 慢响应 / 大响应：响应体仍在流动时 `sender` 不被提前丢弃，客户端收到完整 body。
  - 重放三条路径：正常 body、截断 body 拒绝、勾选后发送；**重放失败**（上游拒绝 / 连接错误）写入 `origin=Replay` 的失败记录并发出 `RequestCompleted`。
  - 断点三条决定 + 超时 + 客户端断开后 `pending_intercepts()` 清空。
  - Block/Mock 规则与断点同时开启：命中终态规则的请求不暂停，直接短路。
  - 升级兼容：加载升级前写入的 `exchange_json`（无 origin 字段）不丢行，按 `Live` 处理。

## Distribution Plan

不新增分发渠道。现有 GitHub Releases + CI 已经能发 macOS / Windows / Linux 安装包和自更新清单。重放和断点作为普通功能版本发布，README 功能表加两行。

想让移动端开发者真的用起来，关键不是渠道，是**上手成本**：证书安装已经是最大门槛，断点和重放必须复用现有证书流程，不能要求额外配置代理或装插件。

## Next Steps

1. 装箱 body 类型，抽 `send_upstream`，`forward()` 改用它，补大 body 流式 e2e。
2. `RequestEdit` + `Origin` + `ProxyEngine::replay` + store 写入。
3. UI：右键重发 + 编辑器（先只做重放，不带暂停）。
4. `InterceptControl` + 暂停 / 决定 / 超时 + 事件 + `forward()` 接入。
5. UI 暂停态与 resolve + 断点 e2e。
6. README 更新，发版。

## The Assignment

**12 月 8 日前**，在 aafnnp/packet-sniffer 开一条 issue，标题《Replay & Intercept: 把抓包器变成请求工作台》，贴这份设计和 **2 条**你真实想重放的请求样本（脱敏）。两周内拿到 **≥2 条**仓库外移动端开发者的具体回复：他们最想改哪一类请求、愿不愿意自己装证书试。

把 0 回复当成证伪之前，先看分发：issue 浏览量、你直接发给他的人数。如果触达本身不到 10 个目标用户，结论是「还不能判断」，不是「痛点不存在」。触达够了仍然 0 条具体回复，下一轮才回到「只做重放 + 更好的查看」这条更保守的路线。

## What I noticed about how you think

- 你一上来就说「所有可提高应用复用率的功能」，按结果而不是按功能清单想问题。这个起点是对的——大部分人会说「加个搜索」「加个导出」。
- 我问「哪种开发者」，你回「开发者」。你更习惯从整体出发，不愿意把用户切得太细。但这恰恰是功能排序最容易跑偏的地方：移动端调第三方 API 和前端调自家后端，需要的功能优先级完全不同。
- 你点名的「重放 / 断点」，全在「改 → 发」这条闭环里，没有一条是「看得更清楚」。这个直觉很准，说明你自己就在这个循环里。
- 三条前提你没提异议。方向清晰是好事，但也意味着下一步该拿真实用户的抱怨来检验，而不是继续在纸上推演。

<!-- gstack:office-hours:concerns:start -->
## Reviewer Concerns

Disposition: CONCERNS_RECORDED

Stop: MAX_ITERATIONS

### R3-1 — feasibility (blocking)

**Problem**

> §5 把 pending 定义为 Mutex<HashMap<RequestId, oneshot::Sender<InterceptDecision>>>，值里只有发送端，没有 CapturedRequest。新增的 pending_intercepts() 却要返回 Vec<CapturedRequest>，按当前结构无法实现；§8 依赖它做 120ms 轮询兜底，这条兜底因此落空。方法也没有说明挂在 ProxyEngine 还是 InterceptControl 上，而 UI 只持有 Arc<ProxyEngine>。

**Remedy**

> 把 pending 的值改成同时保存请求快照与发送端（例如 PendingIntercept { request: CapturedRequest, sender: oneshot::Sender<InterceptDecision> }），或让快照只返回 RequestId 并明确 UI 从哪里取完整请求；同时把 pending_intercepts() 暴露在 UI 持有的 ProxyEngine 上。补一条从 pending_intercepts() 读到完整暂停请求的测试。

### R3-2 — consistency (blocking)

**Problem**

> §4 规定 CapturedRequest::summary() 固定产出 Live，而 EngineEvent::RequestStarted 只携带 CapturedRequest，没有 origin 字段。重放按新流程先发 RequestStarted，§6 也让被断点命中的请求先发 RequestStarted；desktop 的 App::handle_event 对 RequestStarted 调用 request.summary()（app.rs:109-110）。于是 origin=Replay / Intercept 的进行中记录在 RequestCompleted 之前都会被 UI 标成 Live，§4 的 origin 筛选看不到它们，直到完成才纠正。

**Remedy**

> 让 RequestStarted 携带 origin（或携带带 origin 的 RequestSummary，或给 CapturedRequest 增加默认 Live 的 origin 字段），并在重放与断点路径分别设为 Replay / Intercept；CapturedRequest::summary() 使用该值。补一条重放进行中摘要 origin=Replay 的测试。

### R3-3 — feasibility (blocking)

**Problem**

> max_pending 的门槛在预读 body 之前按「已暂停的条目数」判断，但内存是在预读阶段分配的，pending 条目要到读完 body 后才写入。多个并发请求可以同时读到计数小于 8 并各自预读 max_body_bytes，随后一起暂停，实际缓冲超过 8 × max_body_bytes；这击穿了 §5 注释「防止并发数 × max_body_bytes 撑爆内存」的目标。设计没有要求检查与占用是原子的。

**Remedy**

> 在预读 body 前原子地预留一个 pending 槽位（同一 Mutex 内的计数器或信号量），由 PendingGuard 释放；把正在预读的请求也计入上限；达到上限时按不拦截处理并记日志。补一条并发命中时实际暂停数不超过 max_pending 的测试。

### R3-4 — feasibility (minor)

**Problem**

> pending_intercepts() 返回 Vec<CapturedRequest>，每个请求最多携带 max_body_bytes（默认 2 MiB）body。默认 8 个暂停请求时，每次 120ms 轮询要复制最多 16 MiB，约 133 MiB/s 的分配与拷贝发生在 UI 轮询线程上；请求数或 max_body_bytes 配置更大时更重。

**Remedy**

> 轮询接口返回轻量快照（RequestId + 摘要 + 是否有 body），UI 首次看到某个 id 时再取一次完整 body；或让引擎只返回新增/变化的条目。

### R3-5 — clarity (minor)

**Problem**

> 这句话字面是给 CapturedExchange 与 RequestSummary 两个类型加 #[serde(default)]（容器属性），这要求两个类型实现 Default；设计没有定义它们的 Default，尤其是 CapturedExchange 需要伪造一个 CapturedRequest。实际意图应是给 origin 字段加默认值。

**Remedy**

> 改成「origin 字段标注 #[serde(default)]，并实现 Default for Origin 返回 Live」，明确只对缺失的 origin 生效。

### R3-6 — completeness (minor)

**Problem**

> §2 为验证 sender 生命周期承诺「补一条 h2 慢响应不截断的 e2e」，但 Success Criteria 的 h2 用例是「大于 max_body_bytes 的请求体」；上游在该用例里可以立即返回小响应，无法覆盖响应体还在流动时 sender 被丢弃的场景。

**Remedy**

> 在 Success Criteria 增加 h2 慢响应或大响应 e2e：关闭连接池或让池里的 clone 先被 prune，延迟发送响应体，断言客户端收到完整 body。

### Unresolved at the cap

1. R3-1 — feasibility (blocking): §5 把 pending 定义为 Mutex<HashMap<RequestId, oneshot::Sender<InterceptDecision>>>，值里只有发送端，没有 CapturedRequest。新增的 pending_intercepts() 却要返回 Vec<CapturedRequest>，按当前结构无法实现；§8 依赖它做 120ms 轮询兜底，这条兜底因此落空。方法也没有说明挂在 ProxyEngine 还是 InterceptControl 上，而 UI 只持有 Arc<ProxyEngine>。
2. R3-2 — consistency (blocking): §4 规定 CapturedRequest::summary() 固定产出 Live，而 EngineEvent::RequestStarted 只携带 CapturedRequest，没有 origin 字段。重放按新流程先发 RequestStarted，§6 也让被断点命中的请求先发 RequestStarted；desktop 的 App::handle_event 对 RequestStarted 调用 request.summary()（app.rs:109-110）。于是 origin=Replay / Intercept 的进行中记录在 RequestCompleted 之前都会被 UI 标成 Live，§4 的 origin 筛选看不到它们，直到完成才纠正。
3. R3-3 — feasibility (blocking): max_pending 的门槛在预读 body 之前按「已暂停的条目数」判断，但内存是在预读阶段分配的，pending 条目要到读完 body 后才写入。多个并发请求可以同时读到计数小于 8 并各自预读 max_body_bytes，随后一起暂停，实际缓冲超过 8 × max_body_bytes；这击穿了 §5 注释「防止并发数 × max_body_bytes 撑爆内存」的目标。设计没有要求检查与占用是原子的。

issues verified: 3 of 3

Verification is deterministic: a fix counts when its `applied_text` is in the current design and absent from the round-3 snapshot. It confirms applied edits, never a review verdict; no reviewer was launched past the cap.
<!-- gstack:office-hours:concerns:end -->

## 工程评审记录（plan-eng-review）
Target: `docs/designs/replay-and-intercept.md`（固定评审目标，APPROVED 2026-12-01）

### Decision ledger

**plan-eng-review-structure**
- Question: D1
- Header: 结构
- Options: A) Original arrangement（12 个文件；新增 `intercept.rs` 与 `replay.rs` 两个模块） B) Smaller arrangement（11 个文件；只新增 `intercept.rs`，`ProxyEngine::replay` 作为 `lib.rs` 的方法）
- State: approved
- Actual answer: B) Smaller arrangement
- Accepted scope: 功能列表、契约、事件、UI 完全不变；重放实现并入 `ProxyEngine::replay`（`lib.rs`），仅新增 `intercept.rs` 一个模块
- History: —

**Scope record**
- feature answers: 无功能削减提议（重放与断点改包均来自用户明确要求）
- structure: B（`plan-eng-review-structure` / D1）
- accepted scope: 按设计实现录制重放与断点改包；重放实现放在 `lib.rs` 方法中，不新增 `replay.rs`；其余文件、类型、事件、UI 按设计
- pending remedies: none（逐节评审尚未开始）

### R-INTERCEPT-RECORDER: 被断点拦下的请求体是否进入录制

Finding: C1 — [CRITICAL] (confidence: 8/10) — Scope Challenge；`docs/designs/replay-and-intercept.md:223` 与 `crates/proxy-engine/src/proxy/http.rs:63-64`。

Plan baseline: §6 只写「预留成功后读满 body（≤ max_body_bytes），把请求快照与 oneshot 发送端一起写入 pending」（design:223），未说明被拦请求的 body 如何进入录制器；§7 的记录列只写「原请求 + 响应」，未写 body 来源。

Runtime evidence: `crates/proxy-engine/src/proxy/http.rs:63` 先 `BodyRecorder::new(ctx.config.max_body_bytes)`，`:64` 再 `RecordingBody::new(body, request_recorder.clone())`；只有经 `RecordingBody` 读取的字节才被记录。若断点在预读阶段直接消费 `body`，录制器收不到任何字节，`snapshot()`（http.rs:187）得到空 body。`short_circuit` 的先例（http.rs:328-329）会显式 `body.clear(); body_complete = false`，说明录制器为空时设计需要主动声明语义。

Comparison grid:

| 选择 | 当前（设计未写） | A 重放字节给录制器 | B 只记首部 | C 实现时再定 |
|---|---|---|---|---|
| 被拦请求的请求体 | 未定义 | 完整记录（截断时带 flags） | 不记录，body 清空且 body_complete=false | 未定义 |
| Continue 原样 / 超时 | 未定义 | 从缓冲重放，同时录制 | 不录制 | 未定义 |
| Continue 编辑 / Respond / Abort | 未定义 | 记录改后请求，编辑路径同样喂录制器 | 只记录首部 | 未定义 |
| 内存 | 预读一份 | 同一份 Bytes 复用，无第二份拷贝 | 预读一份 | 未定义 |
| 测试 | 无 | e2e：被拦请求完成后 store 中 body 与 flags 正确 | e2e：body 为空且 body_complete=false | 无 |

已批准值保持不变：30s 超时、`max_pending` 8、`origin` 语义、URL 作为唯一权威。

Question D2:
D2 — 被断点拦下的请求，请求体还要不要记录？
Project/branch/task: `master` 的请求工作台设计；§6 预读 body 与现有录制器接线冲突。
ELI10: 抓包器的价值是「事后还能看到请求原文」。现在设计的断点会先把请求体读出来给编辑器，但读完之后，原来负责把请求体存进历史记录的录制器就收不到这些字节了。结果是：被拦下过的请求，在列表里只剩首部和空 body。功能都能跑，但用户最想重放的那条请求恰好没有 body。
Stakes if we pick wrong: 选 B 会让断点改过或放行的请求在历史里丢 body，重放和对照都失效；选 A 只是多写几行接线。
Recommendation: A because 四条决定路径都能复用同一份预读 Bytes，录制器照常工作，成本只有一次记录调用。
Completeness: A=10/10, B=5/10, C=不评分（调查项）。
Pros / cons:
A) 预读字节重新喂给录制器 (recommended)
  ✅ 被拦请求与普通请求的记录完全一致：body、body_truncated、body_complete 都正确
  ✅ 预读的 Bytes 可以直接克隆给转发和录制，不需要第二份内存拷贝
  ❌ 四条路径都要显式接线，漏一条就会出现「有的决定记、有的不记」的不一致
B) 被拦请求只记首部，不记 body
  ✅ 改动最小，预读字节只服务编辑器，不碰录制器
  ❌ 断点的核心用途就是改 body 重发，历史里没有 body 等于把最重要的样本删掉
C) 先不定，实现时再说
  ✅ 设计不再增加细节，评审可以先放行其他部分
  ❌ 这正是最容易实现漏掉的一处，留到实现时大概率以 B 的形态出现
Net: A 用一次 Bytes 复用换「断点请求和普通请求记录一致」，B 省几行接线但丢掉核心数据。

Header: 录制接线
Options:
A) 预读字节重新喂给录制器
✅ 被拦请求与普通请求的记录完全一致：body、body_truncated、body_complete 都正确
✅ 预读的 Bytes 可以直接克隆给转发和录制，不需要第二份内存拷贝
❌ 四条路径都要显式接线，漏一条就会出现「有的决定记、有的不记」的不一致
B) 被拦请求只记首部，不记 body
✅ 改动最小，预读字节只服务编辑器，不碰录制器
❌ 断点的核心用途就是改 body 重发，历史里没有 body 等于把最重要的样本删掉
C) 先不定，实现时再说
✅ 设计不再增加细节，评审可以先放行其他部分
❌ 这正是最容易实现漏掉的一处，留到实现时大概率以 B 的形态出现

State: approved
Actual answer: A) 预读字节重新喂给录制器（D2）
Accepted scope: 预读得到的同一份 `Bytes` 同时用于构造转发 body 与喂给 `request_recorder`；Continue（原样/编辑）、超时、Respond、Abort 四条路径都照常录制，Continue 编辑路径记录改后请求；body/body_truncated/body_complete 与普通请求一致；补一条 e2e 断言被拦请求完成后 store 中的 body 与 flags。
History: —

### C2: 池条目与 sender 生命周期的事实更正
Finding: C2 — [INFORMATIONAL] (confidence: 9/10) — design:100 的池行为描述与 `crates/proxy-engine/src/proxy/pool.rs:57-69` 不符。
Plan baseline: 设计称池里返回的 clone「可能被 prune 或被其它请求取走，不能依赖它」。
Runtime evidence: `acquire()` 取出条目后调用 `entry.sender.reuse()` 返回 clone，条目仍留在池里；`prune()` 只删除池内副本，已返回的 clone 独立存活。不能依赖池条目的真正原因是「池可随时丢弃自己的副本」，而不是「clone 会被别人拿走」。
State: approved
Actual answer: factual correction（按 Decision procedure 的事实更正，不改行为、无需提问）
Accepted scope: 改写 design:100 为「条目可能被 prune 移除，但 `acquire()` 返回的是 `SendRequest` 的 clone，条目移除后 clone 本身仍然有效；不能把连接保活寄托在池条目上，必须持有本次返回的 `sender` 直到响应体 EOF」。`sender` 保活到 EOF 的约束不变。
History: —

### C3: Scope Challenge 结论
Finding: C3 — scope 未削减；D1 的「Smaller arrangement」只调整文件归属（replay 并入 `lib.rs`，只新增 `intercept.rs`），功能面不变。
Plan baseline: 设计 §1-§9 的全部功能、契约、事件与 UI。
State: approved
Actual answer: B) 请求编辑器统一底座 + Smaller arrangement（D1）
Accepted scope: 功能面按设计原文全部保留；结构采用 B；无 pending remedy。MODE = FULL_REVIEW。
History: —

### 架构评审（Section 1）
Scope Challenge: C1 按 D2=A 记录（R-INTERCEPT-RECORDER），C2 是事实更正，C3 为 scope accepted as-is。MODE = FULL_REVIEW。没有功能被削减。

**设计两次。** 计划采用 Shape A：`send_upstream(ctx, UpstreamRequestSpec)` 自由函数 + 独立 `intercept.rs` 控制对象 + `ProxyEngine::replay` 门面。备选 Shape B：一个 `Pipeline` 结构独占发送与控制，拦截通过注入的 `Interceptor` trait 回调，UI 注册 async 闭包。

| 维度 | Shape A | Shape B |
|---|---|---|
| 发送接口宽度 | 1 个函数，3 字段返回 | `Pipeline` 3 个方法 + trait 2 个方法 |
| 拦截队列所有权 | `InterceptControl` 独占，UI 只读快照 | 分散在 engine 与 UI 回调之间 |
| 取消 / 超时 | RAII guard，三条路径统一 | 回调 future 的 drop 语义要自行定义 |
| 可测试性 | 控制对象可直接单测 | 需要构造 async trait 桩 |

`send_upstream` 把池获取、TLS、首部整形、sender 保活藏在一个调用后面；`InterceptControl` 把槽位、超时、oneshot、断开清理藏在四个方法后面。Shape B 的回调更宽，而且仍然需要一份 pending 状态给 UI 列表，等于把状态拆成两处。结论：保持 Shape A。

**数据流。**

```
client ──▶ CONNECT/MITM ──▶ forward()
                              │ parse target, emit RequestStarted
                              │ rules::matching → terminal? → short_circuit
                              ▼
                     intercept enabled & match & body known?
                        │ yes                          │ no
                        ▼                              ▼
                 pre-read body ≤ 2MiB          request_recorder + stream
                        │                              │
                 oneshot wait ≤30s                     │
              ┌─────────┼─────────┐                  │
              ▼         ▼         ▼                  │
          Continue   Respond    Abort/timeout        │
              │         │         │                  │
              └─────────┴─────────┴──────────────────┤
                              ▼                      ▼
                       send_upstream(ctx, spec) ◀────┘
                              │  sender held to EOF
                              ▼
                 RecordingBody tap → client + store + events

UI replay ──▶ ProxyEngine::replay(RequestEdit) ──▶ send_upstream (BodyMode::Edited)
```

**安全边界。** 没有新增网络信任边界：重放与 Continue 使用代理已有的出站能力；目标 URL 由 `resolve_target` 校验 scheme / host / port；首部值经 `http::HeaderValue` 拒绝 CR/LF。新增的是本地任意请求能力，与现有抓包代理等价。断点过滤器只做匹配，不是访问控制。

**Reality rows。**

REALITY: premise-table pass 6 条约束按 Run 2 的 D17–D21 逐条复核；匹配语义冲突由 D17 显式记录；unverified=0 docs/designs/replay-and-intercept.md:31
REALITY: already-done pass origin/master 自 2026-12-01 无相关提交，README 仍标注断点/重发未实现 README.md:404
REALITY: surface-check pass 未新增 CLI 命令或 HTTP 路由，只有 Rust API、一个 UI View 与设置字段 crates/proxy-engine/src/lib.rs:35
REALITY: binding-decisions pass 唯一绑定决策是 D1「单一发送底座」，D17–D21 均在其内 docs/designs/replay-and-intercept.md:472
REALITY: numbers pass 2MiB、120ms、1024、8、30s、90s、4 均按源码重核，新增预读时限 10s crates/proxy-engine/src/config.rs:62
REALITY: deferred-asks pass 无关联 issue，Assignment 的 issue 尚未创建 docs/designs/replay-and-intercept.md:298
REALITY: pr-count pass 无 .gstack/ship-policy.json，默认每波一个 PR docs/designs/replay-and-intercept.md:255

**发现。**

- [CRITICAL] (confidence: 9/10) docs/designs/replay-and-intercept.md:242 — `InterceptPaused` 携带完整 `CapturedRequest`，body 上限 2 MiB，而 broadcast ring 是 1024 条（`crates/proxy-engine/src/lib.rs:28`、`crates/proxy-engine/src/config.rs:62`）。暂停事件会在 ring 里堆积，内存上限从「8 个 pending」变成「最近约 256 次暂停 × 2 MiB」，正常使用就能到数百 MiB。事件只带 `{ id, summary }`；UI 首次看到 id 时调用已经设计的 `pending_request(id)` 取完整 body（design:203）。用户看到的暂停态不变。
  Dispositions: accepted — 改事件契约，不改 UI 行为。

- [CRITICAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:130 — `replay` 是 async，但 UI 只有同步入口；`ProxyModel` 持有 `Option<Runtime>`（`crates/desktop-ui/src/model.rs:278`），没有调用 async 引擎方法的路径。实现时容易在 UI 线程 `block_on`，或者丢弃返回的 `Err`。加 `ProxyModel::replay`：克隆 `Arc<ProxyEngine>`，在已保存的 runtime 上 spawn，engine 或 runtime 为 None 时禁用按钮；parse / validation 错误没有历史记录，必须把返回的 `Err` 显示成提示。
  Dispositions: accepted。

- [CRITICAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:227 — Continue 改包后必须复用暂停请求的 `id` 与 `started_at`。`forward()` 已经用原 id 发过 `RequestStarted`，UI 列表按 id upsert（`crates/desktop/src/app.rs:110-118`、`crates/desktop/src/state/request_list.rs:80-88`）；如果编辑后的记录拿新 id，原行会永远停在「进行中」，列表多出一行。`RequestEdit` 不带 id，engine 在 Continue 分支从暂停快照继承。补 e2e 断言 store 里只有一条同 id 记录。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:148 — `InterceptFilter` 复制 `Rule::matches` 的三条件语义（`crates/proxy-engine/src/rules.rs:51-80`）。抽一个 `rules::matches_parts(method, url, host, method_filter, url_contains, host_suffix)`，两边都调它；不改 `Rule` 的序列化字段。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:229 — `Respond` 与 `short_circuit`（`crates/proxy-engine/src/proxy/http.rs:306-381`）都在造合成响应，后者已经处理首部过滤、规则响应头、落库与事件。`Respond` 还必须删除用户给的 `content-length` / `transfer-encoding`，否则长度不匹配会让 h1 客户端一直等 body。复用同一个合成响应 + 落库 helper。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:236 — 超时路径说「用原请求继续转发」，但 body 已经预读成内存；`BodyMode` 没写。所有预读后的发送（Continue、超时、重放）统一用 `BodyMode::Edited`，由 hyper 重算 framing；chunked 与未知长度请求本来就不进断点。
  Dispositions: accepted — 计划措辞补全。

- [INFORMATIONAL] (confidence: 9/10) docs/designs/replay-and-intercept.md:240 — MITM 目前不支持 WebSocket Upgrade：`filter_headers` 把 `upgrade` 当逐跳首部删掉（`crates/proxy-engine/src/protocol/http1.rs:36-45`），`forward()` 也不处理上游 101 升级。断点因此碰不到真正的 Upgrade 握手。不是本计划的缺口，列入 NOT in scope。
  Dispositions: no change — 记录为已知边界。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:148 — `InterceptDecision` 是 UI 构造、engine 消费的纯数据。与 `RequestEdit` 一起放 `common::types`，让 UI 与 engine 的契约集中在一个 crate；`InterceptFilter` 留在 `proxy-engine` 即可，UI 已依赖它。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:248 — 断点开关与过滤器放在设置页，就要持久化；`Settings` 已有结构级 `serde(default)`（`crates/desktop/src/state/settings.rs:22`），加 `intercept_enabled` 与 `intercept_filters`，启动后调用 `set_intercept` 推给引擎。否则每次启动都要重开，和「提高复用率」相反。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:106 — `body_complete` / `body_truncated` 到 `BodyState` 的映射会在 UI 预填、重放校验、测试三处出现。在 `common` 提供 `RequestEdit::from_request(&CapturedRequest)`，只写一份映射。
  Dispositions: accepted。

**Section 1 结论：** 边界成立，Shape A 保留；3 条 CRITICAL 修正在计划里改掉即可，无需重开架构选择。本轮没有新的独立选择：上述修正都只有一种正确形态；真正需要你拍板的是 TODOS 候选，放在 Outside Voice 之后单独问。

### 代码质量评审（Section 2）

**组织。** 新代码放三处：`proxy/upstream.rs` 的 `send_upstream`（发送）、新 `proxy/intercept.rs`（控制、槽位、pending、超时）、`lib.rs` 的 `replay` 门面。`intercept.rs` 不碰 HTTP 发送，只返回 `InterceptDecision`，边界干净。

**共享代码准则**（2 个以上调用方，语义相同）：

| 候选 | 现有调用方 | 新调用方 | 结论 |
|---|---|---|---|
| `send_upstream` | forward | replay、Continue | 计划已抽 |
| 合成响应 + 落库 | short_circuit | Respond、Abort | 抽 helper |
| 三条件匹配 | `Rule::matches` | `InterceptFilter` | 抽 `matches_parts` |
| `BodyState` 映射 | 无 | UI 预填、replay 校验 | 放 `from_request` |

**错误处理。** 加 `EngineError::IncompleteBody`；`resolve_target` 已有 `EngineError`；非法 method / header 来自 `http` crate 的 parse error，映射成 `EngineError::HttpBuild` 或 `Other` 并带原文。`resolve_intercept` 对未知 id 保持空操作，但打一条 debug 日志，方便排查 UI 与超时的竞态。`Respond` 的 status 是 `u16`，`StatusCode::from_u16` 失败时未定义；UI 侧校验 100..=599，engine 侧 fallback 到 502 并记录原始值，不允许 panic。

**边界情况。** Continue 会重新应用原请求匹配到的 `AddRequestHeader`；用户在编辑器里删掉同名首部后，规则会再加回来。这是「规则优先」的合理语义，UI 文案要说清。截断 body 被用户整体改写后仍带 `body_state = Truncated`；保留 `allow_incomplete` 显式勾选，不做自动放行，UI 在勾选框旁说明「发送的是当前编辑器里的内容」。`pending_request(id)` 在 resolve 与调用之间返回 None，UI 把它当成「已结束」，不要停在加载态。

**发现。**

- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:229 — `Respond { status }` 没有校验路径。非法状态码会让 `StatusCode::from_u16` 失败，计划没写 fallback。建议 UI 校验 + engine 回 502 并记录。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:166 — `resolve_intercept` 对过期 id 静默返回。补一条 debug 日志，别让 UI 竞态变成无声无息。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:220 — 断点编辑器看不到规则会重新加回的首部。UI 在发送前提示「规则添加的首部会被重新应用」。
  Dispositions: accepted。

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:203 — `pending_request(id)` 的 None 分支没有定义 UI 行为。按「已结束」处理，清掉暂停态。
  Dispositions: accepted。

**Section 2 结论：** 抽两处共享代码（合成响应、匹配器），其余保持现有风格；无新增抽象层。

### 测试评审（Section 3）

**Step 1：框架与现有覆盖。** Cargo 工作区测试。e2e 在 `crates/proxy-engine/tests/proxy_e2e.rs`，12 条，覆盖 h1、h2、h2c、CONNECT 隧道、池复用、规则 Mock。单测：`common` 类型 3 条、`rules` 3 条、`desktop-ui::model` 8 条、`desktop::storage` 1 条。缺口：没有超过 `max_body_bytes` 的请求体，没有截断标志断言，没有 h2 慢响应的 sender 生存期测试，没有 UI 调用 async 引擎的路径测试。

**Step 2：覆盖图。**

```
请求路径
  RequestEdit ──┬── live forward（12 e2e）─────────────── 已覆盖
                ├── replay（0）────────────────────────── 新增 CP4
                └── intercept Continue/Respond/Abort（0）─ 新增 CP3

RecordingBody
  ├── 小 body 流式转发（12 e2e）─────────────────────── 已覆盖
  ├── > 2 MiB 截断（0）─────────────────────────────── 新增 CP1
  └── 重放 drain（0）───────────────────────────────── 新增 CP4

InterceptControl
  ├── 槽位预留（0）─────────────────────────────────── 新增 CP3/EC3
  ├── 超时（0）─────────────────────────────────────── 新增 EC1
  ├── 客户端断开（0）───────────────────────────────── 新增 EC2
  └── resolve 竞态（0）─────────────────────────────── 新增 Q2

UI
  └── ProxyModel::replay / 事件处理（0）─────────────── 新增 CP4
```

**Step 3：缺口。** CP1–CP4、EC1–EC5 见下。现有 12 条 e2e 与新代码共享 `forward()` 前半段，必须继续全绿。

**Step 4：测试价值。**

- **CP1 大 body 转发（装箱回归）** — h1 与 h2 上游各一条，请求体超过 `max_body_bytes`，断言客户端收到完整字节、store 中 `body_truncated = true` 且 `body_complete = false`。Value: protects=所有转发路径共用的 `ProxyBody` 装箱; fails_when=装箱后 framing 或 sender 生存期变化导致大 body 被截断; why_new=现有 e2e 全是小 body，装箱是真正的新代码; seam=none; no_claim=不证明真实浏览器上传。
- **CP2 h2 慢响应 sender 寿命** — 上游 h2 分块延迟响应，客户端读完整个 body 后同一连接池的第二个请求仍成功。Value: protects=`send_upstream` 把 sender 保活到 body EOF 的承诺; fails_when=sender 提前 drop，上游发 GOAWAY; why_new=现有 h2 测试响应立即结束; seam=none; no_claim=不覆盖上游主动 GOAWAY。
- **CP3 断点决策矩阵** — Continue、Respond、Abort、超时各一条，外加 Continue 后 store 里只有一条同 id 记录。Value: protects=用户可见的核心功能; fails_when=任一路径卡住客户端或 UI 行永不结束; why_new=全部新代码; seam=不起真实 UI，只断言事件与 store; no_claim=不测真实鼠标点击。
- **CP4 重放路径** — 正常重放、截断拒绝（`IncompleteBody`）、`allow_incomplete` 放行、发送失败落库。Value: protects=复用率主力功能; fails_when=截断 body 被静默发送或失败无记录; why_new=新 API; seam=UI 只测 model 方法; no_claim=不证明第三方 API 对重放请求的业务反应。
- **EC1 超时** — 注入短超时，paused 请求自动用原请求转发，客户端拿到正常响应。
- **EC2 客户端断开** — paused 时客户端断开，槽位释放，上游没有收到请求。
- **EC3 max_pending** — 8 个 paused，第 9 个直接转发不暂停。
- **EC4 规则共存** — terminal 规则命中的请求不进断点；非 terminal 的 `AddRequestHeader` 在 Continue 后重新生效。
- **EC5 关闭开关** — 有暂停请求时关闭断点开关，所有暂停请求按原请求放行，客户端拿到正常响应，`pending_intercepts()` 清空。

**Step 5：测试计划。**

| 测试 | 层 | 数量 | 断言 |
|---|---|---|---|
| CP1 大 body h1 / h2 | e2e | 2 | 字节完整 + 截断标志 |
| CP2 h2 慢响应 | e2e | 1 | 顺序请求全部成功 |
| CP3 决策矩阵 | e2e | 4 | 响应状态 + 事件 + 单条记录 |
| CP4 重放 | e2e + unit | 4 | 记录 origin=Replay、错误类型 |
| EC1–EC5 | e2e | 5 | 超时转发 / 槽位释放 / 直接转发 / 规则优先 / 关闭开关放行 |
| UI 事件与 replay | unit | 4 | model 状态与错误提示 |
| `RequestEdit::from_request` | unit | 3 | Complete / Truncated / Missing 映射 |
| 旧 `exchange_json` 无 origin | unit | 1 | 反序列化为 Live |

测试产物已写到 `~/.gstack/projects/aafnnp-packet-sniffer/pfan-master-eng-review-test-plan-20261201.md`。

**REGRESSION RULE：** 现有 12 条 e2e 与全部单测必须通过，不放宽断言。body 装箱没有现成的大 body 覆盖，CP1 是必须项；发现回归先补失败测试再修。

**Section 3 结论：** 计划测试 23 条（e2e 15、unit 8），全部针对新路径或新风险，不新增无价值断言。

### 性能评审（Section 4）

- **body 装箱**：每帧一次动态派发，帧大小 8–16 KiB，开销低于网络噪声。[estimated]
- **预读内存**：8 个槽位 × 2 MiB = 16 MiB，UI 编辑器副本翻倍到约 32 MiB，可接受。[measured: `config.rs:62`、design:212]
- **暂停事件 ring**：A1 修正前最坏约 512 MiB 到 2 GiB；修正后每条约 `RequestSummary` 大小，O(1024 × 摘要)。[measured: `lib.rs:28` + `config.rs:62`]
- **轮询**：120 ms 周期，最多 8 条 pending，构造摘要 < 0.1 ms。[estimated: `lib.rs:39` 的 UI 轮询]
- **过滤器**：RwLock 读加 3 次大小写不敏感比较，只在开启断点时执行。[measured: `rules.rs:51-80`]
- **槽位计数**：Mutex 临界区 3 个字段，并发上限 8，无竞争。[measured]
- **非断点请求热路径**：一次 atomic load 后走原路径，无新增分配。[measured: `http.rs:85-95`]
- **重放**：与 live 同路径；录制上限 2 MiB，超限只丢录制帧不影响转发。[measured: `protocol/body.rs`]

**发现。**

- [INFORMATIONAL] (confidence: 9/10) docs/designs/replay-and-intercept.md:242 — 暂停事件携带 body，ring 内存随暂停历史增长。已在 A1 处理，这是性能视角的同一问题。Dispositions: accepted（同 A1）。
- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:212 — 每次暂停复制 2 MiB 给 UI 编辑器。8 个槽位上限下最大 16 MiB，值得接受；不做零拷贝共享。Dispositions: accepted。
- 其余无发现。

**Section 4 结论：** 无新热点；唯一的量级问题是事件 payload，已由 A1 修正。

### 规划决策（TODOS）

### R-T1: h2 / chunked 上传请求的断点支持
Finding: 设计 Open Question 3（design:266）；`transfer-encoding: chunked` 与 h2 无 `content-length` 的请求不进入断点（design:221）。
Plan baseline: v1 不拦截，只记日志说明原因。
Runtime evidence: 拦截资格由首部长度决定（`crates/proxy-engine/src/proxy/http.rs:218-221` 对应设计规则）；这类请求在发送时刻没有已知总长。
Comparison grid:

| 选择 | A 加入 TODOS | B 跳过 | C 本次实现 |
|---|---|---|---|
| 触发条件 | 记录，不实现 | 不记录 | 本次实现 |
| 本次范围 | 不变 | 不变 | 新增「读到上限再决定」缓冲 |
| 用户可见 | 上传接口仍不暂停 | 同左 | 上传接口可暂停 |
| 风险 | 缺口被遗忘 | 缺口被遗忘 | 范围膨胀 |

Question D3:
D3 — h2 / chunked 上传请求要不要进入断点？
Project/branch/task: packet-sniffer master，断点改包 + 录制重放的工程评审。
ELI10: 有些上传请求在发出时不知道总长度，最常见的是 h2 上传和 chunked 编码。当前计划直接放行、不暂停，只在日志里写一句原因。你拿 App 调上传接口时，会看到「断点明明开着，这条却没停」。要不要把这块记进 TODO，这次就补上，还是判定不值得做。
Stakes if we pick wrong: 选 C 会把已经批准的 v1 范围再撑开一轮；选 B 会让下一个接手的人重新踩一遍这个坑。
Recommendation: A because 这是有明确触发条件的真实缺口，但「读到上限再决定」需要新的缓冲机制，不适合塞进 v1。
Completeness: A=10/10, B=2/10, C=10/10
Pros / cons:
A) 加入 TODOS.md（推荐）
  ✅ 把已知缺口写进唯一清单，三个月后接手的人不用重新发现
  ✅ 不扩大本次范围，重放与断点 v1 按计划发布
  ❌ 上传类接口的断点缺口会持续到下一个版本
B) 跳过
  ✅ 保持 TODO 清单最短，只记真正要做的事
  ❌ 下次有人问「为什么 h2 上传不暂停」时要重新翻设计文档
C) 本次就做
  ✅ 断点对上传接口同样生效，缺口一次补完
  ❌ 需要「读到上限再决定」的新缓冲机制，明显超出已批准范围
Net: 记录缺口不花实现成本；现在补会把通过评审的 v1 范围再撑开一轮。

Header: 断点范围
Options:
A) 加入 TODOS.md（推荐）
把已知缺口写进唯一清单，本次范围不变；上传接口的断点缺口留到下一个版本。
B) 跳过
不记录，保持清单最短；下次遇到时重新翻设计文档。
C) 本次就做
需要「读到上限再决定」的新缓冲机制，断点对上传接口同样生效，但范围明显变大。

State: approved
Actual answer: A) 加入 TODOS.md（D3，提问时误标 D2）
Accepted scope: 在 TODOS.md 记录 h2 / chunked 上传请求的断点支持；本次不实现。
History: 编号原为 D2，与 R-INTERCEPT-RECORDER 的 D2 重复，记录时改为 D3；答案不变。

### R-T2: 重放记录的留存与过滤
Finding: 设计 Open Question 4（design:267）。
Plan baseline: 重放记录进入同一历史列表，origin=Replay，不做额外清理。
Runtime evidence: `CapturedRequest.origin` 已在本计划中加入；UI 列表已有按 id upsert 与删除路径（`crates/desktop/src/state/request_list.rs:80-88`）。
Comparison grid:

| 选择 | A 加入 TODOS | B 跳过 | C 本次实现 |
|---|---|---|---|
| origin 过滤器 | 后续 | 无 | 本次 |
| 清理策略 | 有真实数据再定 | 无 | 先猜一个 |
| 列表噪音 | 短期存在 | 持续 | 解决 |
| 成本 | 0 | 0 | 小 UI 改动 |

Question D4:
D4 — 重放记录要不要现在加「只看重放」或清理策略？
Project/branch/task: packet-sniffer master，断点改包 + 录制重放的工程评审。
ELI10: 每次重放都会往历史里加一条记录。反复调同一个接口十次，列表里就多十条几乎一样的行。计划把它留成开放问题。要不要记录成 TODO、跳过，还是这次顺手加一个过滤器。
Stakes if we pick wrong: 列表被重放记录淹没会抵消「抓完就能改」的体验。
Recommendation: A because origin 字段已经存在，过滤器成本很低，但清理策略应该等真实使用数据再定。
Completeness: A=10/10, B=2/10, C=8/10
Pros / cons:
A) 加入 TODOS.md（推荐）
  ✅ 保留 origin 的真实使用场景，避免用猜测决定清理策略
  ✅ 本次不追加 UI 范围，重放先按最小版本上线
  ❌ 重度重放使用者会先经历一段列表变长
B) 跳过
  ✅ 不做任何额外承诺，等功能自己暴露问题
  ❌ 列表噪音是可预期的问题，跳过等于假装它不存在
C) 本次就做
  ✅ 上线即有「只看重放」筛选，调试循环更顺
  ❌ 清理策略还没数据支撑，先做过滤器可能做错方向
Net: 现在做过滤器便宜但策略未定；记录成 TODO 把决定推迟到有数据时。

Header: 重放留存
Options:
A) 加入 TODOS.md（推荐）
保留 origin 的真实使用场景，本次不追加 UI 范围，清理策略等数据。
B) 跳过
不做额外承诺，等列表噪音自己成为问题。
C) 本次就做
上线即有「只看重放」筛选，但清理策略仍未确定。

State: approved
Actual answer: A) 加入 TODOS.md（D4，提问时误标 D3）
Accepted scope: 在 TODOS.md 记录重放记录留存与过滤；本次不实现。
History: 编号原为 D3，记录时改为 D4；答案不变。

### R-T3: WebSocket Upgrade 支持
Finding: A8（design:240）；`crates/proxy-engine/src/protocol/http1.rs:36-45` 把 `upgrade` 当逐跳首部删除，`forward()` 不处理上游 101。
Plan baseline: 既有行为，本计划不改；断点与重放都碰不到真正的 Upgrade 握手。
Runtime evidence: `HOP_BY_HOP` 含 `"upgrade"`，`filter_headers` 在转发前删除它。
Comparison grid:

| 选择 | A 加入 TODOS | B 跳过 | C 本次实现 |
|---|---|---|---|
| WebSocket 调试 | 后续 | 不做承诺 | 本次 |
| 协议改动 | 无 | 无 | 需重构 MITM 升级路径 |
| 与本次管线关系 | 独立 | 独立 | 需先重构 |
| 风险 | 无 | 缺口继续被忽视 | 高风险 |

Question D5:
D5 — WebSocket Upgrade 支持要不要记进 TODO？
Project/branch/task: packet-sniffer master，断点改包 + 录制重放的工程评审。
ELI10: 抓包器现在的 MITM 会把 Upgrade 首部删掉，WebSocket 流量根本走不了断点和重放。这不是这次改动造成的，是既有行为。但它意味着「调试 WebSocket」这个常见需求仍然缺席。要不要把它记录成 TODO、跳过，还是这次做。
Stakes if we pick wrong: 不记录的话，这个缺口会继续只存在于代码里，用户和未来的维护者都会再次撞上。
Recommendation: A because 它影响开发者调试的大目标，但属于独立的协议工作，和本次发送管线无关。
Completeness: A=10/10, B=2/10, C=3/10
Pros / cons:
A) 加入 TODOS.md（推荐）
  ✅ 把既有产品缺口写进清单，不再只存在于代码注释里
  ✅ 本次不动转发协议，重放与断点的风险范围不变
  ❌ TODO 清单会多一条短期内不会做的项
B) 跳过
  ✅ 清单更聚焦，只服务当前路线
  ❌ WebSocket 调试需求会继续被忽视，直到有人再次发现
C) 本次就做
  ✅ 断点与重放能覆盖 WebSocket 场景
  ❌ 需要重构 MITM 升级路径，风险与工作量都远超本次范围
Net: 这是独立的大功能；记录它，别让它混进本次发布。

Header: WebSocket
Options:
A) 加入 TODOS.md（推荐）
把既有产品缺口写进清单，本次不动转发协议。
B) 跳过
清单更聚焦，缺口继续留在代码层。
C) 本次就做
需要重构 MITM 升级路径，风险和工作量远超本次范围。

State: approved
Actual answer: A) 加入 TODOS.md（D5，提问时误标 D4）
Accepted scope: 在 TODOS.md 记录 WebSocket Upgrade 支持；本次不实现。
History: 编号原为 D4，记录时改为 D5；答案不变。

**Approval readiness: PASS**
- D1（`plan-eng-review-structure`）：B) Smaller arrangement，已批准。
- D2（`R-INTERCEPT-RECORDER`）：A) 预读字节重新喂给录制器，已批准。
- D3（`R-T1`）、D4（`R-T2`）、D5（`R-T3`）：均选择 A) 加入 TODOS.md，已批准。
- C2 是事实更正，`State: approved` 且实际答案为 factual correction，不改行为，无需提问。
- 本轮没有未回答的问题，也没有悬而未决的补救项。

## 评审输出（Required outputs）

### NOT in scope

- WebSocket Upgrade（`upgrade` 首部被当逐跳首部删除，`forward()` 不处理 101）。已记入 `TODOS.md`。
- h2 / chunked / 未知总长上传请求的断点。v1 只在 content-length 已知且不超过 `max_body_bytes` 时拦截。已记入 `TODOS.md`。
- 重放记录的「只看重放」筛选与清理策略。`origin` 字段先落地，筛选和清理后做。已记入 `TODOS.md`。
- 把 `origin` 落成持久化存储的独立列。当前存储仍是内存库，重启不保留历史，本计划不引入新存储格式。
- 断点超时时长的 UI 配置项。v1 固定 30s，避免在设置页增加一个调了也难验证的旋钮。
- 从抓包生成 Mock 规则、故障注入、场景导出。这些是请求工作台之上的下一层功能，本次只做改包与重放。

### 已有能力（What already exists）

| 能力 | 位置 | 本计划怎么用 |
|---|---|---|
| 流式旁路录制 | `crates/proxy-engine/src/protocol/body.rs` 的 `RecordingBody` / `BodyRecorder` | 预读得到的 `Bytes` 重新喂给录制器，四条断点路径共用 |
| 规则匹配与短路 | `crates/proxy-engine/src/rules.rs`、`proxy/http.rs:306-381` 的 `short_circuit` | 抽 `matches_parts` 给过滤器复用；合成响应 + 落库走同一 helper |
| 事件广播与 UI 轮询 | `crates/proxy-engine/src/lib.rs` 的 `subscribe()`、`crates/desktop/src/bridge/event_channel.rs` | 新增两个事件；暂停详情按 id 拉取 |
| 设置持久化 | `crates/desktop/src/state/settings.rs:22` 的结构级 `serde(default)` | 增加 `intercept_enabled` / `intercept_filters`，旧配置自动兼容 |
| 列表按 id upsert | `crates/desktop/src/state/request_list.rs`、`crates/desktop/src/app.rs:110-118` | 断点 Continue 必须沿用原 id，避免重复行 |
| e2e 测试夹具 | `crates/proxy-engine/tests/proxy_e2e.rs` | 扩展现有 12 条，不改旧断言 |

### 失败模式

| 场景 | 处理 | 覆盖 |
|---|---|---|
| 客户端在暂停中断开 | `PendingGuard` 释放槽位与发送端，上游从未被联系 | EC2 |
| 断点 30s 超时 | 原请求原样转发，origin 仍为 Live，UI 收到 Resolved | CP3d |
| 第 9 个并发暂停 | 槽位原子预留失败，该请求直接转发 | EC3 |
| 预读阶段读取错误 | guard 释放，返回 502 并记失败记录 | 新增边界 |
| Continue 的 URL / 首部解析失败 | 返回引擎错误，不联系上游 | CP3a 负例 |
| 重放截断 body 且未允许不完整 | `EngineError::IncompleteBody`，UI 提示，不发请求 | CP4b |
| 重放时上游失败 | 失败记录 origin=Replay，错误进 notice | CP4d |
| Respond 状态码非法 | 兜底 502；删除用户给的 content-length / transfer-encoding 后重算 | Q1 |
| `InterceptPaused` 携带大 body | 事件只带 `{ id, summary }`，body 首次按 id 取一次 | A1 |
| WebSocket Upgrade | 不进入断点，按普通请求转发 | TODOS |

### 并行化

| 任务 | 依赖 | 可并行于 |
|---|---|---|
| T1 发送底座 | 无 | T2、T5 |
| T2 编辑类型与 Origin | 无 | T1、T5 |
| T3 replay 门面 | T1、T2 | T5 |
| T4 UI 异步重放 | T3 | T7、T8 |
| T5 断点控制对象 | T2 | T1、T3 |
| T6 forward 集成 | T1、T5 | T7 |
| T7 共享匹配与合成响应 | T2 | T6、T8 |
| T8 断点 UI 与设置 | T5、T6 | T4、T7 |
| T9 测试矩阵 | 对应功能任务 | 按 CP 分组随功能落地 |

三条 lane：Lane 1「发送底座 + 重放」T1 → T2 → T3 → T4；Lane 2「断点」T5 → T6 → T8，T7 在 T2 后插入；Lane 3「验证」T9 随每条 lane 的功能完成即补测试。可并行的 3 对：T1/T2、T3/T5、T6/T7。必须串行的 5 对：T2→T3、T1→T6、T5→T6、T3→T4、T6→T8。

### Implementation Tasks

Effort assumption: feature 约 30x（human / CC），测试约 50x，集成改造约 20x。

- [ ] **T1 (P1, human: ~3h / CC: ~20min)** — proxy-engine — 统一上游发送入口：`send_upstream(ctx, UpstreamRequestSpec)`，上游 body 统一为 `ProxyBody`
  - Surfaced by: 架构评审 A2/A3 的共同前提；只有发送入口统一，重放和断点才能共用一条路径
  - Files: `crates/proxy-engine/src/proxy/upstream.rs`、`proxy/http.rs`、`proxy/pool.rs`
  - Verify: `cargo test -p proxy-engine`，现有 12 条 e2e 断言不改通过
- [ ] **T2 (P1, human: ~2h / CC: ~12min)** — proxy-engine — 新增 `RequestEdit` / `BodyState` / `Origin`，URL 作为唯一权威重算 Host、`:authority` 与池键
  - Surfaced by: 架构评审 A3；代码质量评审 Q2
  - Files: `crates/common/src/types.rs`、`crates/proxy-engine/src/lib.rs`、`proxy/http.rs`
  - Verify: 单元 U1–U4
- [ ] **T3 (P1, human: ~2h / CC: ~12min)** — proxy-engine — `ProxyEngine::replay` 复用 `send_upstream`，截断体默认拒绝，失败落 Replay 记录
  - Surfaced by: 架构评审；测试评审 CP4
  - Files: `crates/proxy-engine/src/lib.rs`、`proxy/upstream.rs`
  - Verify: CP4a–CP4d
- [ ] **T4 (P1, human: ~1h / CC: ~6min)** — desktop-ui — `ProxyModel::replay` 在已保存的 runtime 上 spawn，禁止 UI 线程 `block_on`，错误进 notice
  - Surfaced by: 架构评审 A2（CRITICAL，`crates/desktop-ui/src/model.rs:278`）
  - Files: `crates/desktop-ui/src/model.rs`、`ui/inspector.rs`
  - Verify: 单元 U6、U7
- [ ] **T5 (P1, human: ~3h / CC: ~20min)** — proxy-engine — `InterceptControl`：开关、过滤器、原子槽位、pending map、30s 超时、`PendingGuard`
  - Surfaced by: 架构评审；性能评审 P1（先预留槽位再预读）
  - Files: `crates/proxy-engine/src/proxy/intercept.rs`（新增）、`crates/proxy-engine/src/lib.rs`、`proxy/mod.rs`
  - Verify: EC2、EC3 单测；并发预留测试
- [ ] **T6 (P1, human: ~3h / CC: ~20min)** — proxy-engine — `forward()` 接入断点：沿用原 id 与 `started_at`，预读 `Bytes` 喂录制器，事件只带 `{ id, summary }`
  - Surfaced by: 架构评审 A1、A3（CRITICAL），D2 的录制接线
  - Files: `crates/proxy-engine/src/proxy/http.rs`、`proxy/intercept.rs`
  - Verify: CP3a、CP3d；store 中只有一条同 id 记录
- [ ] **T7 (P1, human: ~1.5h / CC: ~10min)** — proxy-engine — 抽 `rules::matches_parts` 给过滤器复用；Respond / Abort 复用合成响应 helper，删除冲突首部
  - Surfaced by: 代码质量评审 Q1；架构评审 A5
  - Files: `crates/proxy-engine/src/rules.rs`、`proxy/http.rs`
  - Verify: CP3b、CP3c；现有规则测试通过
- [ ] **T8 (P1, human: ~2h / CC: ~12min)** — desktop / desktop-ui — 断点暂停面板、工具栏开关、设置页过滤器、启动时推给引擎并持久化
  - Surfaced by: 架构评审 A11；代码质量评审 Q3、Q4；设计评审 D6
  - Files: `crates/desktop/src/state/settings.rs`、`crates/desktop-ui/src/ui/settings.rs`、`crates/desktop-ui/src/ui/chrome.rs`、`crates/desktop-ui/src/model.rs`、`crates/desktop/src/main.rs`
  - Verify: 单元 U5；重启后过滤器仍在，开关状态可见
- [ ] **T9 (P1, human: ~4h / CC: ~10min)** — tests — 补齐 CP1–CP4、EC1–EC6 与 U1–U14（含 `remaining`、过滤器边界、4 条状态表模型用例）
  - Surfaced by: 测试评审全部缺口；D19 补 EC5/EC6/`remaining`/U9/状态表
  - Files: `crates/proxy-engine/tests/proxy_e2e.rs`、相关单测模块
  - Verify: `cargo test --workspace`

### Completion summary

- Step 0: Scope Challenge — 范围按原设计接受，未削减
- Reality rows: 7/7 applicable rows emitted（`PLAN_REALITY: phase=eng rows=7/7 missing=none unverified=0 verdict=complete`），0 unverified premises
- Architecture Review: 12 条发现（3 CRITICAL）
- Code Quality Review: 4 条发现
- Test Review: 覆盖图已产出，4 组缺口（CP1–CP4）+ 5 条边界（EC1–EC5）
- Performance Review: 2 条发现（P1 与 A1 同源）
- NOT in scope: written
- What already exists: written
- TODOS.md updates: 3 items proposed to user，3 accepted
- Failure modes: 3 critical gaps flagged，remedies 已进 T1/T5/T6/T9，0 unresolved
- Unresolved decisions: 0 in this review
- Outside voice: provider codex unavailable（不在 PATH），native fallback 超时后按流程终止；outside coverage = none
- Parallelization: 3 lanes，3 parallel pairs / 5 sequential pairs
- Lake Score: 1/1（D2 的 Completeness 为 A=10/10，用户选了 A）

## 设计评审输出（Required outputs）

### NOT in scope（设计评审）

- 视觉稿生成：本机未配置图片 API key（`DESIGN_NOT_AVAILABLE`），本次为纯文本评审，视觉细节按现有 token 推断。
- 外部设计声音：Codex 未安装，用户选择跳过（D2），outside coverage 仍为 none。
- DESIGN.md 设计系统文档：仓库不存在；已按 D14 记入 `TODOS.md`。
- 过滤器 OR 模式：D11 选择三个条件全部满足（AND）。
- 查询参数可视化编辑：D12 选择查询 tab 只读，改查询统一走 URL 输入。
- 响应区内联查看而不离开列表：D8 选择发送后回列表并选中记录。
- 工具栏 popover 过滤器：D6 选择工具栏开关加设置页过滤器。
- 暂停时自动跳到编辑页：D4 选择暂停条加手动查看，避免打断当前操作。
- Respond 响应的 JSON 结构化编辑与断言：只编辑原始正文。
- 多窗口或请求响应并排对比：保持单窗口布局。
- 手动编辑 `content-length` / `transfer-encoding`：派生首部只读，由引擎按 body 重算（D13）。
- 移动端与触控布局：桌面应用，窄窗下限 960x600。

### 已有能力（What already exists，设计评审）

| 能力 | 位置 | 本计划怎么用 |
|---|---|---|
| 主题 token 与尺寸 | `crates/desktop-ui/src/theme.rs`（颜色、CONTROL/CHIP/PANEL 圆角、TOOLBAR/TAB/ROW/SIDEBAR/STATUS_BAR 高度） | 新页面只引用 token，不新增颜色与圆角 |
| 按钮与状态控件 | `ui/widgets.rs` 的 `accent_button`、`subtle_button`、`icon_button`、`chip`、`toggle`、`tab_button`、`status_dot` | 发送、取消、返回、暂停条、开关、Replay/Intercept 标签 |
| 提示条 | `ui/notice_banner.rs` 的 `notice_banner` / `error_banner` | 暂停条复用 amber notice_banner，提交失败复用 error_banner |
| 页头 | `ui/rules_page.rs`、`ui/settings_page.rs` 的 44px 页头 | 编辑页页头沿用同一高度与标题结构 |
| 明细与正文视图 | `ui/inspector.rs` 的 `header_table`（Key 150px）、`json_body_view`（`nsh_base` 只读 JSON 编辑器） | 响应明细与只读正文直接复用 |
| 请求表与行菜单 | `ui/table.rs` 的 `row_menu`（`pub fn request_table`，`table.rs:26`） | 增加「重放」「编辑并重放」入口 |
| 规则过滤行 | `ui/rules_page.rs` 的 `match_row` | 设置页断点过滤器沿用同一行样式 |
| 无 modal/dialog 原语 | 现有 UI 只有 `context_menu` 与页面切换 | 所以 D3 选独立编辑页而不是弹层 |
| 等宽字体 | `theme::MONO`（当前硬编码 `SF Mono`，`theme.rs:83`） | 新页面使用前先做平台回退（T14） |

### TODOS.md updates（设计评审）

1 项提出，1 项接受：

| 项 | Priority | Effort | 处理 |
|---|---|---|---|
| 补 `DESIGN.md`，沉淀 token、控件与页面骨架 | P3 | S | D14 选择 A，已写入 `TODOS.md` |

### 设计决议（D3–D13）

| ID | 决议 | 写入位置 |
|---|---|---|
| D3 | 独立编辑页 `View::Editor`，不做弹层 | §8 编辑面 |
| D4 | 顶部暂停条加队列切换，不自动跳转、不抢焦点 | §8 暂停条 |
| D5 | Respond 在编辑页响应区内联完整响应 | §8 三种决定 |
| D6 | 工具栏开关加设置页过滤器，过滤器持久化，v1 超时固定 30s | §8 开关与过滤器 |
| D7 | 完整状态表，10 个异常态 | §8 状态表 |
| D8 | 发送后回列表并选中 upsert 记录，按来源 id 保留草稿 | §8 发送落点 |
| D9 | 完整设计系统映射表 | §8 映射表 |
| D10 | 完整可达性契约：键盘、焦点、窄窗、字体回退 | §8 可达性 |
| D11 | 过滤器三条件 AND，host 按标签边界，大小写不敏感 | §6 过滤器语义 |
| D12 | 查询 tab 只读，改查询走 URL | §8 请求编辑区 |
| D13 | 派生首部只读并显示灰字说明 | §8 首部表 |

### Implementation Tasks（设计评审）

Effort assumption: 新 UI 页面约 16x，引擎与状态逻辑约 12–20x，测试 50x（human / CC）。

- [ ] **T10 (P1, human: ~1.5d / CC: ~45min)** — desktop-ui — 新增 `View::Editor` 全页：请求表单、URL/首部/正文三 tab、重放预填、发送落点与按来源 id 的草稿
  - Surfaced by: 设计评审 D3、D8 — 编辑面没有落点，发送后去向未定义
  - Files: `crates/desktop-ui/src/lib.rs`、`crates/desktop-ui/src/ui/editor.rs`（新增）、`ui/inspector.rs`、`ui/table.rs`、`model.rs`
  - Verify: 手动：行菜单与 Inspector 两处进入；发送后回 Traffic 并选中新记录；Esc 返回保留草稿
- [ ] **T11 (P1, human: ~1d / CC: ~30min)** — desktop-ui — 暂停条、队列切换与三种决定（Continue / Respond / Abort）
  - Surfaced by: 设计评审 D4、D5 — 暂停态与响应编写没有交互定义
  - Files: `crates/desktop-ui/src/ui/editor.rs`、`ui/widgets.rs`、`lib.rs`、`model.rs`
  - Verify: 手动：任意页面可见暂停条且不抢焦点；队列切换保留草稿；三种决定各自回到正确页面
- [ ] **T12 (P1, human: ~3h / CC: ~15min)** — proxy-engine — 关闭断点开关时放行全部 pending（复用超时路径），`PendingSnapshot.remaining` 供倒计时
  - Surfaced by: 设计评审 D7 / EC5 — 关闭开关的行为此前未定义
  - Files: `crates/proxy-engine/src/proxy/intercept.rs`、`proxy/http.rs`、`lib.rs`
  - Verify: EC5 e2e；`remaining` 单测随时间递减
- [ ] **T13 (P1, human: ~4h / CC: ~18min)** — desktop-ui — 实现状态表：超时只读、提交失败留在编辑页、轮询不抢焦点、代理未运行禁用发送
  - Surfaced by: 设计评审 D7 — 10 个异常态
  - Files: `crates/desktop-ui/src/ui/editor.rs`、`model.rs`、`lib.rs`
  - Verify: 手动覆盖状态表 10 行；U5 扩展为轮询不改变选中
- [ ] **T14 (P1, human: ~4h / CC: ~15min)** — desktop-ui — 设计系统映射与可达性：页头 44px、tab/chip/按钮、明暗主题、键盘与焦点、<900px 堆叠、`theme::MONO` 平台回退
  - Surfaced by: 设计评审 D9、D10 — 无 modal 原语、`MONO` 硬编码
  - Files: `crates/desktop-ui/src/theme.rs`、`ui/widgets.rs`、`ui/editor.rs`、`lib.rs`
  - Verify: 手动明暗两套；仅键盘完成重放与断点；960x600 窗口；macOS/Windows/Linux 字体回退检查
- [ ] **T15 (P1, human: ~2h / CC: ~6min)** — proxy-engine — 过滤器 AND 语义与 host 标签边界匹配
  - Surfaced by: 设计评审 D11 — 过滤器组合规则未定义
  - Files: `crates/proxy-engine/src/proxy/intercept.rs`、`rules.rs`
  - Verify: 单测 U9：三条件 AND、空条件忽略、`example.com` 命中 `api.example.com` 但不命中 `notexample.com`
- [ ] **T16 (P1, human: ~3h / CC: ~9min)** — desktop-ui — 查询 tab 只读；`Host` / `content-length` / `transfer-encoding` 只读派生行；首部增删与重复 key 保序
  - Surfaced by: 设计评审 D12、D13 — 编辑面会与 URL 权威冲突
  - Files: `crates/desktop-ui/src/ui/editor.rs`
  - Verify: 手动：改 URL 后 Host 跟随；无法手改 content-length；重复首部保序

依赖：T10 先于 T11、T13、T14、T16；T12 先于 T13；T15 独立。

## Design Review Completion Summary

```
  +====================================================================+
  |         DESIGN PLAN REVIEW — COMPLETION SUMMARY                    |
  +====================================================================+
  | System Audit         | 无 DESIGN.md；新 UI 面＝编辑页、暂停条、开关、 |
  |                      | 过滤器、响应编辑区                             |
  | Step 0               | 初评 3/10；焦点：编辑面落点、暂停态、异常态   |
  | Pass 1  (Info Arch)  | 3/10 → 9/10 after fixes                       |
  | Pass 2  (States)     | 3/10 → 9/10 after fixes                       |
  | Pass 3  (Journey)    | 5/10 → 9/10 after fixes                       |
  | Pass 4  (AI Slop)    | 6/10 → 9/10 after fixes                       |
  | Pass 5  (Design Sys) | 3/10 → 9/10 after fixes                       |
  | Pass 6  (Responsive) | 2/10 → 9/10 after fixes                       |
  | Pass 7  (Decisions)  | 11 resolved, 0 deferred                       |
  +--------------------------------------------------------------------+
  | NOT in scope         | written (12 items)                            |
  | What already exists  | written                                       |
  | TODOS.md updates     | 1 item proposed                               |
  | Approved Mockups     | 0 generated, 0 approved                       |
  | Decisions made       | 11 added to plan                              |
  | Decisions deferred   | 0 (listed below)                              |
  | Overall design score | 2/10 → 9/10                                   |
  +====================================================================+
```

所有六个计分维度都在 8 分以上，整体分取最低项 2 → 9。Plan is design-complete. Run `/design-review` after implementation for visual QA.

### Deferred Decisions

None. 设计评审没有推迟任何决议。

### Unresolved Decisions

None. D3–D13 共 11 项均逐项批准并写入计划。

## 工程评审记录（plan-eng-review，Run 2）

### D16 — 实现结构

| 字段 | 值 |
|------|-----|
| question_id | `plan-eng-review-structure` |
| 问题 | 设计评审补全 UI 面后，实现结构选原样 20 文件还是更小的 19 文件 |
| 选项 | A) Original arrangement（20 文件、2 个新模块）；B) Smaller arrangement（19 文件、1 个新模块，编辑页并入 `ui/inspector.rs`） |
| 回答 | **A) Original arrangement（20 文件）** |
| 理由 | 编辑器是独立页面、有自己的状态机，独立文件让 T10/T11/T13/T16 的改动互不交叉 |
| History | D1（上一轮）选的是 11 文件、只新增 `proxy/intercept.rs`。重开理由：设计评审新增 `View::Editor` 页面与 9 个 UI 文件，D1 的前提不再成立。D1 的引擎侧结构保留。 |
| 记录 | feature answers: D3–D13（设计评审决议，均已答）；structure: A（20 文件）；accepted scope: 设计评审批准的功能清单 + D1 的引擎 11 文件结构 + 新增 `ui/editor.rs`；remedies: F1–F6 全部处置（F3/F5 事实更正，F1/F2/F4/F6 由 D17/D18/D19/D20 决议） |

D 编号从 D16 起续编：文档内已有 D1–D15（上一轮工程评审 + 设计评审），续编避免覆盖。此选择不批准任何工程补救。

### Scope Challenge 发现（Run 2）

| ID | 发现 | 严重度 | 置信度 | 来源 | 处置 |
|---|---|---|---|---|---|
| F1 | 过滤器 host 匹配与 `rules.rs:77-81` 冲突 | High | High | §6 语义 + 代码 | D17=A 两份实现，规则不变 |
| F2 | EC5 关闭开关与正在预读的请求竞态 | High | High | 设计评审新增行为 | 已决议（D18） |
| F3 | T10–T16 缺跨清单依赖 | Medium | High | Required outputs | 事实更正，并入平表 |
| F4 | 测试计划缺 EC5/`remaining`/U9/状态表（超时已由 CP3d 覆盖） | Medium | High | 测试工件 | 已决议（D19） |
| F5 | T8/T10 引用不存在的 `ui/toolbar.rs`、`ui/request_table.rs` | Medium | High | 目录实查 | 事实更正 |
| F6 | 慢速上传占满槽位，预读无时限 | Medium | Medium | 架构评审 P1 残留 | 已决议（D20） |

F3 更正：T10 依赖 T2/T3/T4；T11 依赖 T5/T6 与 T10；T12 依赖 T5；T13 依赖 T11/T12；T14 依赖 T10；T15 依赖 T7 的共享匹配函数（见 D17）；T16 依赖 T10。输出并成一张 T1–T16 平表。
F5 更正：T8 的 `ui/toolbar.rs` 改为 `ui/chrome.rs`（`pub fn toolbar`，`chrome.rs:18`）；T10 的 `ui/request_table.rs` 改为 `ui/table.rs`（`pub fn request_table`，`table.rs:26`）。

### Decision ledger

#### R-F1: 过滤器与规则共用的 host 后缀匹配语义

- Finding: F1 — High / High / `rules.rs:77-81` / Scope Challenge
- Plan baseline: D11「全部满足（AND）」+ §6「host 后缀按标签边界匹配…与现有规则匹配一致」，即一套共享的标签边界匹配
- Runtime evidence: `rules.rs:77-81` 用 `request.host.to_lowercase().ends_with(&self.host_suffix.trim().to_lowercase())`，纯后缀比较；`notexample.com` 会命中 `example.com`。计划里「与现有规则一致」在当前代码下为假
- Comparison grid:

| 项 | Current（计划基线） | A 两个匹配器 | B 一个匹配器（改 rules） | C 两边都用纯后缀 |
|---|---|---|---|---|
| InterceptFilter host | 标签边界 | 标签边界 | 标签边界 | 纯后缀 |
| Rule::matches host | 现状纯后缀 | 纯后缀（不变） | 标签边界（变化） | 纯后缀（不变） |
| 共享 `matches_parts`（T7） | 声明共享 | 不共享，两份逻辑 | 共享，一份 | 共享，一份 |
| 现有规则结果 | 不变 | 不变 | `notexample.com` 不再命中 `example.com` | 不变 |
| D11 承诺 | 满足 | 满足 | 满足 | 不满足 |
| 验证 | U9 | U9 + 2 条规则回归 | U9 + 2 条规则回归 | U9（纯后缀） |

Question D17:
D17 — 过滤器与规则的 host 后缀匹配：共用一套还是各用一套？
Project/branch: packet-sniffer / master —— 重跑工程评审，F1 是过滤器语义与现有规则冲突。
ELI10: 计划说断点过滤器的 host 后缀按「域名标签边界」匹配，`example.com` 命中 `api.example.com`，不命中 `notexample.com`，并且说这和现有规则一致。但现有规则用的是普通后缀比较，`notexample.com` 会命中 `example.com`。所以「共享一个匹配函数」和「保持规则行为不变」这两件事现在不能同时成立，必须选一个。
Stakes if we pick wrong: 选错要么让现有拦截规则的匹配结果悄悄变化，要么留下两套 host 匹配逻辑，以后改一处忘一处，过滤器和规则给出不同答案。
Recommendation: B because 一处逻辑同时服务规则与过滤器，顺带修掉 `notexample.com` 命中 `example.com` 的既有缺陷。
Completeness: A=6/10, B=10/10, C=7/10
Net: 把 host 匹配收敛成一个按标签边界的函数，代价是现有规则行为变化一次并要写进发布说明。

Header: host 匹配
Options:
A) 两个匹配器（过滤器独立）
✅ 现有规则行为完全不变，零回归风险
✅ 过滤器可以按设计稿立刻实现标签边界，不用等规则改造
❌ 两份 host 匹配逻辑会漂移，T7 的 `matches_parts` 复用承诺落空
❌ U9 只能证明过滤器，证明不了规则；以后改规则不会提醒改过滤器
Effort: human ~2h / CC ~6min，加 2 条规则回归测试另计
B) 一个匹配器（规则改成标签边界）
✅ 一处逻辑同时服务规则与过滤器，T7 的复用成立
✅ 修掉 `notexample.com` 命中 `example.com` 的既有缺陷
❌ 现有规则的匹配结果会变，需要 2 条回归测试并写进发布说明
Effort: human ~2.5h / CC ~8min
C) 两边都用纯后缀
✅ 改动最小，只动 `intercept.rs` 一处
✅ 与现有规则完全一致，没有任何行为变化
❌ D11 明确要求标签边界，这条要改口；`notexample.com` 仍会命中 `example.com`
Effort: human ~1h / CC ~3min

State: approved
Actual answer: A) 两个匹配器（过滤器独立）（D17）
Accepted scope: `InterceptFilter` 在 `proxy/intercept.rs` 内自带标签边界 host 匹配（`example.com` 命中 `api.example.com`，不命中 `notexample.com`）；`rules.rs:77-81` 保持纯 `ends_with` 不变；T7 的共享函数只覆盖 method 与 url_contains，host 两份实现并在 `rules.rs` 加注释说明差异是有意为之；U9 只验证过滤器语义；2 条规则回归测试不在本次范围（另计）。
History: 推荐项是 B（一个匹配器），用户选 A，理由是现有规则行为零回归。

#### R-F2: 关闭断点开关与正在预读请求的竞态

- Finding: F2 — High / High / §6 顺序 + §8 状态表 / Scope Challenge
- Plan baseline: §8 状态表「关闭开关且队列非空 … 引擎把 pending 全部按原请求放行（复用超时路径），逐条 emit `InterceptResolved`」；关闭后不在途请求里再暂停
- Runtime evidence: 代码尚未实现。计划 §6 的固定顺序是「判断开关 → 原子预留 → 预读 → 写入 pending → emit `InterceptPaused`」，写入 pending 之后没有再读一次开关，所以「已通过开关检查、尚未写入 pending」的请求会躲过 drain，然后暂停满 30s
- Comparison grid:

| 项 | Current（计划基线） | A 插入后复查 | B epoch 计数 | C 接受卡顿 |
|---|---|---|---|---|
| 关闭时正在预读的请求 | 等 30s（与状态表矛盾） | 立即按原请求放行 | 立即按原请求放行 | 等 30s |
| 过滤器热更新（未定义，保持 pending） | pending | pending | pending | pending |
| 新增共享状态 | 无 | 无 | 一个 epoch 原子量 | 无 |
| 事件 | 每条 `InterceptResolved` | 同左 | 同左 | 只有 `Log` |
| 验证 | 无 | EC5 e2e | EC5 + epoch 单测 | EC5 断言「≤30s 内放行」 |
| D7 承诺 | 部分满足 | 满足 | 满足 | 不满足 |

Question D18:
D18 — 关闭断点开关时，正在预读 body 的请求怎么办？
Project/branch: packet-sniffer / master —— 重跑工程评审，F2 是设计评审新增的 EC5 放行行为。
ELI10: 用户关掉断点开关，界面承诺「队列里的请求立即放行」。但一条请求从「看到开关是开的」到「真正进入等待队列」中间要读 body，读完可能已经过了几十毫秒。如果开关恰好在这段时间被关掉，清理逻辑已经扫过队列，这条请求随后自己挤进去，然后一个人等满 30 秒。用户看到的是开关关了、暂停条还在。
Stakes if we pick wrong: 关开关后仍有请求挂在暂停条上，用户会认为开关失灵；反过来如果清理和插入互相踩，可能出现同一条请求被放行两次或丢事件。
Recommendation: A because 插入后复查一次开关就能闭合窗口，不需要新增共享状态。
Completeness: A=9/10, B=10/10, C=4/10
Net: 用一次插入后的开关复查兑现「关闭立即放行」，代价是逻辑上依赖 remove-then-send 的幂等语义兜底。

Header: 关开关竞态
Options:
A) 插入 pending 后复查 enabled
✅ 闭合 D7 的窗口，不新增任何共享状态
✅ 复查与 drain 同时命中时，`resolve_intercept` 的 remove-then-send 让第二次成为空操作
❌ 逻辑不是一次性的：以后加第二个开关或过滤器热更新，同样的复查要复制一遍
Effort: human ~30min / CC ~3min，外加 EC5 e2e
B) 用 epoch 计数
✅ 一处比对覆盖所有「配置在预读期间变化」的情况：开关、过滤器、超时
✅ 不需要在插入后额外读一次开关
❌ 新增一个共享原子量，测试要证明递增与比对，复杂一层
Effort: human ~1h / CC ~5min
C) 接受卡顿，只记录日志
✅ 零代码改动
✅ 超时兜底仍在，不会永久卡住
❌ 直接违背 D7 状态表的「关闭开关立即放行 N 条」
❌ 用户关掉开关后仍看到暂停条，会以为功能坏了
Effort: human ~10min / CC ~2min，只改文档

State: approved
Actual answer: A) 插入 pending 后复查 enabled（D18）
Accepted scope: `InterceptControl` 在写入 pending 与 emit `InterceptPaused` 之间复查 `enabled`；若已关闭，立即以原请求 `Continue` 放行、不出现在 `pending_intercepts()`、不 emit `InterceptPaused`；依赖 `resolve_intercept` 的 remove-then-send 幂等语义处理与 drain 的并发；EC5 的 e2e 必须断言「关闭后 `pending_intercepts()` 为空且被拦请求已转发到上游」，覆盖本竞态。
History: 无

#### R-F4: 设计评审新增决议的测试覆盖

- Finding: F4 — Medium / High / `.gstack/projects/aafnnp-packet-sniffer/pfan-master-eng-review-test-plan-20261201.md` / Scope Challenge
- Plan baseline: 现有测试工件覆盖 CP1a/b、CP2、CP3a–d、CP4a–d、EC2–EC4、U1–U8；超时由 CP3d 覆盖
- Runtime evidence: 工件中没有 EC5（关闭开关放行）、没有 `PendingSnapshot.remaining`、没有 U9（过滤器 AND 与 host 标签边界）、没有状态表的 UI 级验证。D18 的插入后复查也需要一条断言
- Comparison grid:

| 项 | Current | A 全补 | B 只补引擎侧 | C 只补 EC5 |
|---|---|---|---|---|
| EC5 关闭放行 | 缺 | e2e | e2e | e2e |
| D18 插入后复查 | 缺 | EC5 内断言暂停数=0 且已转发 | 同左 | 缺 |
| `remaining` 倒计时 | 缺 | 单测递减 | 同左 | 缺 |
| U9 过滤器语义 | 缺 | 单测（标签边界 + AND） | 同左 | 缺 |
| 状态表 4 行 | 缺 | 模型级测试 | 手动 | 手动 |
| CP1–CP4 / EC2–EC4 / U1–U8 | 已有 | 不变 | 不变 | 不变 |

Question D19:
D19 — 设计评审新增的决议要补多少自动化测试？
Project/branch: packet-sniffer / master —— 重跑工程评审，F4 是测试工件与三条新决议之间的缺口。
ELI10: 设计评审加了三件行为：关开关立即放行、暂停条倒计时、过滤器按标签边界做 AND。测试工件还是上一轮的清单，这三件都没有对应测试；状态表里的异常态也没有模型级验证。补齐的成本是二十分钟的 CC 时间，不补的成本是以后改 UI 时静默破坏。
Stakes if we pick wrong: 漏测的三个行为恰好是用户最容易碰到又最难手动复现的（关开关、倒计时、域名后缀误匹配），出错时表现为「开关失灵」或「暂停条卡住」，排查成本远高于补测试。
Recommendation: A because 三条新决议各有一条测试，成本约 CC 20min，且状态表的 4 行只能在模型层固定下来。
Completeness: A=10/10, B=7/10, C=4/10
Net: 用二十分钟的测试换三条决议的回归保护，代价是状态表仍无法覆盖真实点击。

Header: 测试缺口
Options:
A) 全补四组
✅ 每条新决议都有对应测试：EC5、`remaining`、U9、状态表 4 行
✅ 状态表的「提交失败留在编辑页」「轮询不抢焦点」有回归保护
❌ 状态表只能测到模型层，真实点击仍需手动验一次
Effort: human ~3h / CC ~20min
B) 只补引擎侧
✅ 引擎行为全部自动化：EC5、`remaining`、U9
✅ 少写 4 条模型级测试，T13 仍按设计评审的手动清单验
❌ 状态表没有回归保护，以后改 UI 容易静默破坏
Effort: human ~2h / CC ~12min
C) 只补 EC5
✅ 只覆盖最严重的放行语义，成本最低
❌ D17 的过滤器语义与倒计时完全没测
❌ 状态表 10 行没有任何自动化
Effort: human ~1h / CC ~6min

State: approved
Actual answer: A) 全补四组（D19）
Accepted scope: 测试工件补四组：EC5（关闭开关放行，e2e，断言 `pending_intercepts()` 为空、被拦请求已转发上游、且 D18 的插入后复查生效）、`PendingSnapshot.remaining` 单测（单调递减直到超时）、U9 单测（过滤器 AND 语义 + host 标签边界，按 D17 只测过滤器自己的匹配器）、状态表 4 条异常行的模型级测试（提交失败留在编辑页、轮询不抢焦点等）；CP1–CP4、EC2–EC4、U1–U8 保持不变。真实点击仍靠 T13 的手动清单，不进自动化。
History: 无

#### R-F6: 预读阶段的时限与槽位占用

- Finding: F6 — Medium / Medium / §6 顺序 + 架构评审 P1 / Scope Challenge
- Plan baseline: §6 固定顺序「原子预留 → 预读 → 写入 pending → emit `InterceptPaused`」；30 秒超时只从请求进入 pending 之后开始计时；`max_pending` 8
- Runtime evidence: 断点尚未实现。`http.rs:63-64` 现在用 `RecordingBody` 把请求体直接流给上游，没有预读；计划中的预读发生在预留之后、写入 pending 之前，这一段没有任何时限。客户端中途断开能让读取报错并释放槽位（EC2），但「慢而不断」的客户端可以让读取一直挂住
- Comparison grid:

| 项 | Current（计划基线） | A 独立预读时限 | B 复用 30s 从预留计时 | C 接受并记录 |
|---|---|---|---|---|
| 预读耗时上限 | 无 | 10s | 30s（含预读） | 无 |
| 用户编辑窗口 | 30s | 30s（独立） | 30s 减去预读耗时 | 30s |
| 超时后行为 | 一直等 | 释放槽位，已读前缀链剩余流按原请求转发 | 同左 | 一直等 |
| 新增常数 | 无 | 一个预读时限 | 无 | 无 |
| 槽位占用上限 | 直到上传结束或断开 | 最多 10s | 最多 30s | 直到上传结束或断开 |
| 验证 | 无 | 慢速上传 e2e | 同左 | 无，只写文档 |

Question D20:
D20 — 慢速上传在预读阶段要不要设时限？
Project/branch: packet-sniffer / master —— 重跑工程评审，F6 是断点预读对槽位占用没有上限。
ELI10: 断点开启后，代理要先把请求体读完才能把请求放进暂停队列。设计里这个「读完」没有时限，而 30 秒超时只从请求进入队列之后才开始算。一个发得很慢的客户端（2MB 上限，但可能发几分钟）会占住 8 个槽位中的一个；八个这样的请求就让断点对所有新请求静默失效，开关还亮着。
Stakes if we pick wrong: 没有上限时，用户看到开关开着却不再暂停，只能重启应用；上限太紧时，慢但正常的请求永远不进入暂停，用户以为过滤器写错了。
Recommendation: A because 独立的预读时限既不偷走 30 秒编辑窗口，又能把槽位占用压到有界。
Completeness: A=9/10, B=7/10, C=4/10
Net: 用一个预读时限换掉「慢客户端可以无限占槽」，代价是多一条常数与一条慢速上传测试。

Header: 预读时限
Options:
A) 预读独立时限（10s，超时释放并按原请求转发）
✅ 槽位占用有界，编辑窗口仍是完整 30 秒
✅ 超时后把已读前缀与剩余流链接起来转发，请求不丢字节
❌ 新增一个常数与「前缀 + 剩余流」的转发路径，多一条测试
Effort: human ~2h / CC ~10min，含慢速上传 e2e
B) 复用 30 秒超时，从预留开始计时
✅ 不新增常数，只有一个时间参数
✅ 预读与等待共用一条超时与转发路径
❌ 慢上传会吃掉用户的编辑时间，剩几秒时暂停等于没暂停
Effort: human ~1.5h / CC ~8min，含 e2e
C) 接受，写入 TODOS
✅ 零代码，v1 只拦截已知长度且不超过 2MB 的请求，影响面有限
✅ 客户端断开已能释放槽位，EC3 已定义溢出时静默放行
❌ 开关开着却不再暂停是无提示的失败，用户只能重启应用
Effort: human ~10min / CC ~2min，只改文档与 TODOS

State: approved
Actual answer: A) 预读独立时限（D20）
Accepted scope: 断点预读增加独立常数 `intercept_pre_read_timeout`（10s），从槽位预留开始计时；超时即丢弃 `PendingGuard` 释放槽位、emit 一条 `Log`，并把已读前缀与剩余请求体流链接成 `ProxyBody` 按原请求转发，不进入 pending、不 emit `InterceptPaused`/`InterceptResolved`，不丢字节。30 秒用户决策窗口保持不变。测试工件新增 EC6（慢速上传超过 10s：槽位在约 10s 内释放、上游收到完整请求体、无暂停事件）。常数与其余断点常数同放 `proxy/intercept.rs`；接线落在预读所在的 `forward()` 集成任务 T6（T3 是重放，不涉及预读）。
History: 无

#### R-F7: 提交时 id 已消失的静默丢失

- Finding: N5 — Critical / High / §5 `resolve_intercept` + §7 + §8 状态表 / Run 2 架构评审
- Plan baseline: `resolve_intercept(&self, id, decision)` 返回 `()`；编辑页把提交当作必定成功
- Runtime evidence: 超时与关闭开关的 drain 都通过 `PendingGuard` 从 `pending` 移除 id；UI 每 120ms 轮询一次，最多有 120ms 的窗口看到「仍在暂停」而实际已超时。提交落在窗口内时 `remove` 未命中，用户改好的内容被丢弃，界面既不报错也不提示。`crates/desktop-ui/src/ui/editor.rs` 尚未实现，§8 状态表只定义了「轮询中 id 消失」，没有定义「提交瞬间消失」
- Comparison grid:

| 项 | Current（返回 `()`） | A 返回 bool | B UI 提交前再查一次 | C 接受静默丢弃 |
|---|---|---|---|---|
| 决定被丢弃时 UI 知道吗 | 不知道 | 知道 | 大多数情况知道 | 不知道 |
| 竞态窗口 | 120ms | 0 | 查询与提交之间仍有窗口 | 120ms |
| 新增共享状态 | 无 | 无，只改返回值 | 无 | 无 |
| 改动点 | 无 | engine API 与全部调用点 | UI 提交路径 | 无 |
| 验证 | 无 | U15 | 难稳定复现 | 无 |

Question D21:
D21 — 编辑页提交时请求已被超时放行，UI 怎么知道？
Project/branch: packet-sniffer / master —— 重跑工程评审，N5 是提交与超时之间的竞态。
ELI10: 一条请求在编辑器里等你 30 秒，超时后引擎会自动把它按原样发出去。你如果在超时后的那一下点「发送」，引擎的队列里已经没有这个 id，你的修改被丢掉，但界面看起来像发送成功了。要么让提交返回成功或失败，要么接受这种极窄窗口里的静默丢失。
Stakes if we pick wrong: 丢掉的是用户刚改完的内容，而且没有任何提示；排查时只能看到「发送了但上游没变化」。
Recommendation: A because 一个返回值就能闭合窗口，不需要 UI 再查一次队列。
Completeness: A=9/10, B=6/10, C=3/10
Net: 用一次签名变更换掉静默丢失，代价是所有调用点都要处理 `false`。

Header: 提交竞态
Options:
A) `resolve_intercept` 返回 bool（推荐）
✅ `remove` 与 `send` 的结果直接告诉 UI 决定是否送达
✅ 复用状态表里已有的「已超时，原请求已转发」表现，不新增界面状态
❌ 改签名，engine 与 UI 的调用点都要处理返回值
Effort: human ~40min / CC ~5min，外加 U15
B) UI 提交前再查 `pending_request`
✅ 不动 engine API，改动只在 UI
✅ 大多数情况下能提前发现过期
❌ 查询与提交之间仍有窗口，只能缩小不能闭合
Effort: human ~20min / CC ~3min
C) 接受静默丢弃
✅ 零改动
❌ 用户丢失已编辑内容且无提示，恰好发生在最焦虑的超时时刻
Effort: human 0 / CC 0

State: approved
Actual answer: A) `resolve_intercept` 返回 bool（D21）
Accepted scope: `resolve_intercept` 返回 `bool`，语义是「决定已送达」，实现为 `remove` 命中且 oneshot `send` 成功；UI 收到 `false` 按状态表「编辑中超时」处理，请求区只读、顶部提示「已超时，原请求已转发」、动作区只剩「关闭」，草稿保留；补单测 U15（首次 true，超时或 drain 后 false，重复提交 false）。§5、§7、§8 已同步。
History: 推荐项即 A。

**Approval readiness: PASS** — checked: D1（B 单一发送底座）、D16（A 20 文件）、D17（A 两个匹配器）、D18（A 插入后复查）、D19（A 全补四组）、D20（A 预读独立时限）、D21（A 返回 bool），每项都有实际回答记录。Run 1 的 A1–A3 CRITICAL 处置保持不变：A1 已在计划中闭合，A2 落 T4，A3 落 T6。没有未批准的补救。

### 架构评审（Section 1，Run 2）

Run 1 的完成摘要写「22 条」，按 Section 计为架构 12、代码质量 4、性能 2、测试组 4。正文可逐条追溯的架构发现是 10 条（3 条 CRITICAL），差额 2 条无法从文档定位。本轮以正文条目为准重数，不再沿用那个总数。

**重新验证。** Run 1 的 10 条架构发现、4 条代码质量发现与 2 条性能发现逐条复核：

| ID | Run 1 发现 | Run 2 状态 | 落点 |
|---|---|---|---|
| A1 | `InterceptPaused` 携带完整 body，ring 内存无界 | 已闭合：事件只带 `{ id, summary }` | §5、§8；T6 |
| A2 | `replay` 异步但 UI 只有同步入口 | 成立 | T4；U6、U7 |
| A3 | Continue 必须沿用原 `id` 与 `started_at` | 成立 | T6；CP3a |
| A4 | 三条件匹配抽共享函数 | 措辞更正：D17 后只共享 method 与 url_contains | T7、T15 |
| A5 | Respond 复用合成响应 + 落库 helper | 成立 | T7；CP3b |
| A6 | 预读后的发送统一 `BodyMode::Edited` | 成立，§7 已写 | T6 |
| A7 | WebSocket Upgrade 不支持 | 成立，范围外 | TODOS.md |
| A8 | `InterceptDecision` 放 `common` | 成立 | T2 |
| A9 | 开关与过滤器持久化 | 成立 | T8 |
| A10 | `RequestEdit::from_request` 单点映射 | 成立 | T2；U1–U3 |
| Q1 | Respond 状态码校验与 engine 兜底 | 成立 | T7 |
| Q2 | 过期 id 的 `resolve` 静默返回 | 被 D21 取代：有返回值，debug 日志降为可选 | T5；U15 |
| Q3 | 规则会重新加回首部的提示 | 成立 | T11 |
| Q4 | `pending_request(id)` 为 None 的 UI 行为 | 成立 | T13；U11 |
| P1 | 暂停事件 payload 随历史增长 | 同 A1，已闭合 | T6 |
| P2 | 每次暂停复制最多 2 MiB 给编辑器 | 接受，8 槽位上界 16 MiB | T10 |

3 条 CRITICAL 的处置不变：A1 已在计划中闭合，A2 落 T4，A3 落 T6。本轮新增的 N5 由 D21 闭合。计划层面没有遗留 CRITICAL 缺口。

**设计两次（UI 边界）。** D16 选了 Shape A：独立 `View::Editor`，编辑态放在 `Model`。备选 Shape B：编辑器做成 overlay，草稿放在组件局部。

| 维度 | Shape A（独立 View，Model 持有草稿） | Shape B（overlay，组件局部状态） |
|---|---|---|
| 120ms 轮询 | 轮询只更新快照，草稿在 Model 里不受影响 | 组件重建时草稿容易丢，要提升状态才能保住 |
| 按来源 id 的草稿 | `Model` 里一张映射表 | 仍要提升到 `Model`，等于回到 A |
| 可测试性 | 状态表 10 行能在 model 层单测 | 需要 UI harness，仓库里没有 |
| 改动隔离 | `ui/editor.rs` 一个文件，T10–T16 互不交叉 | `ui/inspector.rs` 已有 939 行，继续长 |

代码证据：`Model::poll` 只在收到事件或数据更新时返回 `true`（`crates/desktop-ui/src/model.rs:409`），120ms 定时器只在 `true` 时递增 `revision`（`crates/desktop-ui/src/lib.rs:39`）。草稿必须活在轮询之外，否则每次刷新都可能被重建。结论：Shape A 成立，D16 不变。

**数据流（Run 2 修订，含 D18、D20、D21）。**

```
client ──▶ CONNECT/MITM ──▶ forward()
                              ├ parse target, emit RequestStarted
                              ├ rules::matching → terminal → short_circuit
                              ├ intercept on? filter AND? body known ≤ cap? slot reserved?
                              │    ├ no  → record + stream（与现在相同）
                              │    └ yes → pre-read（10s 时限从预留起算，每帧复查 enabled）
                              │         ├ 完整 → 写入 pending → 复查 enabled
                              │         │      ├ 仍开 → emit InterceptPaused → 等 30s
                              │         │      │    ├ 决定送达 → remove + send，emit Resolved
                              │         │      │    ├ 30s 超时 → remove，记 Log，按原请求转发
                              │         │      │    └ 客户端断开 → guard drop，归还槽位
                              │         │      └ 已关 → 立即按原请求转发，无 Paused
                              │         └ 超时/读错 → 归还槽位，前缀 + 剩余流链接后转发（读错走 502）
                              └ 关闭开关 → drain 全部 pending：逐条按原请求转发，逐条 emit Resolved

UI replay ──▶ ProxyEngine::replay(RequestEdit) ──▶ send_upstream(BodyMode::Edited)
```

D20 的「前缀 + 剩余流」要求预读逐帧 poll `Incoming` 并保留流的所有权；`BodyExt::collect()` 会把剩余流读空，超时后无法再链接回原请求（N4）。D18 的复查发生在写入 pending 之后、emit `InterceptPaused` 之前；与 drain 同时命中时靠 remove-then-send 幂等兜底。

**安全边界。** 没有新增网络信任边界：重放与 Continue 走代理已有的出站能力，目标 URL 仍由 `resolve_target` 校验 scheme / host / port，首部值经 `http::HeaderValue` 拒绝 CR/LF。新增的是本地任意请求能力，与现有抓包代理等价。断点过滤器只做匹配，不是访问控制。预读时限同时限制了本地内存与槽位占用。

**红旗筛查（8 条）。**

| 红旗 | 是否存在 | 结论 |
|---|---|---|
| 浅模块 | `pending_intercepts` 很薄 | 它藏了锁、deadline 与 `remaining` 计算，保留 |
| 信息泄漏 | 两份 host 匹配（D17） | 知情接受，`rules.rs` 与 `intercept.rs` 都加注释说明差异 |
| 按时间顺序拆分 | 发送与决定按阶段拆 | 拆分按状态而非时序，不需要改 |
| 纯转发层 | `ProxyEngine::set_intercept` | 它是 UI 与引擎的唯一边界，保留 |
| 状态分裂 | pending 只在引擎 | UI 只拿快照，没有第二份可变状态 |
| 两种发送方式 | `send_upstream` 与 `short_circuit` | 后者不连上游，不是同一种发送 |
| 重复 host 匹配 | 同第 2 条 | 接受一次，有注释与 U9 |
| 手抄字段列表 | `InterceptFilter` 同时用于设置与引擎 | 两个 desktop crate 都依赖 `proxy-engine`，直接存同一类型，无 DTO |

**发现（Run 2）。**

- [INFORMATIONAL] (confidence: 9/10) docs/designs/replay-and-intercept.md:175 — `PendingIntercept` 没有 `deadline: Instant`。`PendingSnapshot.remaining` 与 30s 超时若各算各的，会出现倒计时到 0 但请求还在、或请求已放行但 UI 还剩几秒。加一个字段，`remaining` 用 `deadline.saturating_duration_since(Instant::now())`，超时也用同一个 `deadline` 驱动。落 T5、T12。
  Dispositions: accepted。
- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:156 — 关闭开关要 drain 全部 pending 并逐条 emit `InterceptResolved`，但 `InterceptControl` 没有事件通道，`ProxyEngine::set_intercept` 目前只做转发。加 `InterceptControl::disable_and_drain() -> Vec<RequestId>`，由引擎逐条发事件；UI 侧拿返回长度显示「已放行 N 条」。落 T12。
  Dispositions: accepted。
- [INFORMATIONAL] (confidence: 8/10) crates/desktop-ui/src/model.rs:409 — `poll()` 只在事件或数据更新时返回 `true`，`lib.rs:39` 只在 `true` 时递增 `revision`。暂停条的整秒倒计时不会触发重绘，界面会停在第一次显示的秒数。`poll()` 需要缓存 `(id 集合, remaining.as_secs())`，每 120ms 比较一次，变化时置 `changed`，但不要重建编辑器或覆盖草稿。落 T11、T13。
  Dispositions: accepted。
- [INFORMATIONAL] (confidence: 8/10) crates/proxy-engine/src/proxy/http.rs:63 — 预读必须是逐帧 `frame()` 循环，不能用 `BodyExt::collect()`。`collect` 消费 `Incoming`，D20 的「已读前缀 + 剩余流」在超时后无法重建，EC6 会直接暴露。循环里每帧复查 `enabled`，关闭后不再等满 10s。落 T6。
  Dispositions: accepted。
- [CRITICAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:161 — 提交与超时的竞态会静默丢弃用户修改。D21=A 已闭合：`resolve_intercept` 返回 bool，UI 按「编辑中超时」处理，U15 覆盖。
  Dispositions: accepted（R-F7）。
- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:243 — §7 原先写「返回值表示 `remove` 是否命中」，§5 注释写「决定已送达」。客户端断开时 `remove` 可能命中但 `send` 失败，两者不一致。已统一为「`remove` 命中且 `send` 成功」。落 T5。
  Dispositions: accepted。

**Section 1 结论：** 边界与 Shape A 仍成立；D18、D20、D21 的数据流闭合了 Run 1 的三处竞态。新增发现全部是接线级的，不需要重开架构选择。

### 代码质量评审（Section 2，Run 2）

**共享代码准则（D17 后更新）。**

| 候选 | 现有调用方 | 新调用方 | 结论 |
|---|---|---|---|
| `send_upstream` | `forward()` | replay、Continue | 已抽 |
| 合成响应 + 落库 | `short_circuit`（`http.rs:306-381`） | Respond、Abort | 抽 helper；状态码先校验 |
| `matches_parts` | `Rule::matches`（生产调用点只有 `rules::matching`，`http.rs:85`） | 过滤器 | 只共享 method 与 url_contains；host 两份（D17） |
| 标签边界 host 匹配 | 无 | `InterceptFilter` | 放 `intercept.rs`，不进 `rules.rs` |
| `BodyState` 映射 | 无 | UI 预填、replay 校验 | 放 `from_request` |

`crates/desktop/src/state/request_list.rs:128` 的 `filter.matches(summary)` 是另一个 `ListFilter` 类型，不与请求匹配共享，不纳入本表。

**错误处理。** `EngineError::IncompleteBody` 已有；非法 method / header 映射到 `EngineError` 并保留原文；Respond 状态码在 UI 校验 100..=599，engine 侧兜底 502 并记录原值。`resolve_intercept` 的返回值语义按 R-F7 统一。预读的「超时」与「读取错误」分开：超时按原请求转发，读错返回 502 并记失败记录，两条路径都不丢槽位。

**边界情况。** 重复提交第二次返回 `false`，UI 只显示一次超时提示；关闭开关与预读同时发生时，插入后的复查负责放行；过滤器在运行中热更新不影响已暂停的请求（D18 的对比表已记录，保持 pending）；`AddRequestHeader` 在 Continue 时重新应用，UI 需提示「规则添加的首部会被重新应用」。

**发现。**

- [INFORMATIONAL] (confidence: 8/10) docs/designs/replay-and-intercept.md:262 — 过滤器放在设置页，但 T8 只承诺「启动时推给引擎并持久化」。运行中改过滤器若不调用 `set_intercept`，用户会以为生效了，实际要重启。设置页保存过滤器时同步推给引擎；`set_intercept` 是全量替换，开关切换时要带上当前过滤器，避免把过滤器清空。落 T8。
  Dispositions: accepted。
- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:262 — `Settings.intercept_enabled` 与 `InterceptControl.enabled` 是两份状态。运行时以引擎为准，设置是持久化镜像；切换开关时同时写两处，启动时单向推送。写进 T8 的 verify，避免以后从错误的源读状态。
  Dispositions: accepted（并入 T8）。

**Section 2 结论：** 共享面在 D17 后收窄到 method 与 url_contains，其余保持现有风格；新增两条接线级发现。

### 测试评审（Section 3，Run 2）

**覆盖图（Run 2）。** 原有覆盖不变，新增缺口如下：

```
InterceptControl
  ├ 关闭开关 drain + 插入后复查（D18）── EC5
  ├ 预读 10s 时限与前缀链接（D20）──── EC6
  ├ resolve 返回值（D21）───────────── U15
  ├ remaining 单调递减 ──────────────── U10
  ├ 过滤器 AND 与 host 标签边界（D17）─ U9
  └ 状态表 4 条异常行 ──────────────── U11–U14
```

**测试价值（新增项）。**

- **EC5 关闭开关放行** — 有 pending 时关闭开关，断言 `pending_intercepts()` 为空、每条请求都已到达上游、每条都有 `InterceptResolved`。Value: protects=D18 的 drain 与插入后复查; fails_when=drain 漏掉正在预读的请求或同一请求被放行两次; why_new=Run 1 没有关闭路径的测试; seam=none; no_claim=不模拟真实点击开关。
- **EC6 预读超时** — 慢速上传超过 10s，断言槽位在时限内归还、上游收到完整请求体、没有 `InterceptPaused`。Value: protects=D20 的槽位上界与零丢字节; fails_when=`collect()` 消费流、前缀无法链接，或槽位泄漏; why_new=新增的预读时限; seam=注入短时限; no_claim=不覆盖真实公网慢链路。
- **U9 过滤器语义** — 三条件 AND、空条件忽略、`example.com` 命中 `api.example.com` 但不命中 `notexample.com`。Value: protects=D17 的标签边界; fails_when=退回纯 `ends_with` 或把 AND 写成 OR; why_new=过滤器是新匹配器; seam=none; no_claim=不验证规则匹配（规则保持现状）。
- **U10 `remaining`** — 注入短超时，断言快照剩余时间单调递减、到 0 后请求被放行。Value: protects=N1 的单一时钟; fails_when=`remaining` 与超时各用一套时间源; why_new=新增字段; seam=none; no_claim=不测界面倒计时刷新（N3 由 U14 的模型用例覆盖）。
- **U11–U14 状态表** — 打开即结束、编辑中超时（含提交返回 false）、提交失败留在编辑页、轮询不抢焦点且不覆盖草稿。Value: protects=D7 的 4 条异常行; fails_when=轮询重建编辑器或超时后还能提交; why_new=Run 1 只测事件增删; seam=模型层; no_claim=不覆盖真实点击。
- **U15 `resolve_intercept` 返回值** — 首次提交 true，超时或 drain 后 false，重复提交 false。Value: protects=D21; fails_when=false 被当成成功，界面卡在加载态; why_new=新返回值; seam=none; no_claim=不证明 UI 一定会显示提示（U12 覆盖）。

**测试计划工件。** `~/.gstack/projects/aafnnp-packet-sniffer/pfan-master-eng-review-test-plan-20261201.md` 已更新：增加 EC5、EC6、U9–U15 与状态表 4 行；全量重数为 e2e 16、unit 16，共 32 条。原 CP1–CP4、EC2–EC4、U1–U8 断言不变。

**REGRESSION RULE：** 现有 12 条 e2e 与全部单测必须通过，不放宽断言。body 装箱没有现成的大 body 覆盖，CP1 仍是必须项；EC6 是 D20 的唯一自动化证据，不降级为手动。

**Section 3 结论：** 新增 9 条测试（e2e 2、unit 7），全部对应本轮新决议；没有为已覆盖路径补重复断言。

### 性能评审（Section 4，Run 2）

- **deadline**：每个 pending 多一个 `Instant`，8 条上限，`remaining` 计算 O(1)。可忽略。[measured: §5、`config.rs:62`]
- **预读前缀**：总字节不超过 2 MiB，逐帧收集为 `Vec<Bytes>`，超时链接是零拷贝。[estimated: `http.rs:63` 的 `Incoming`]
- **drain**：O(N)，N ≤ 8，一次 oneshot send 加一条事件；ring 1024 条足够。[measured: `lib.rs:28`]
- **倒计时重绘**：只在整秒变化时重绘，一条暂停请求最多 30 次；不修 N3 则要么完全不刷新，要么每 120ms 刷新 8.3 次/秒。[estimated: `model.rs:409`、`lib.rs:39`]
- **草稿内存**：按来源 id 保留，单个最多 2 MiB。若用户重放很多不同请求，草稿没有上界，最坏可到数百 MiB。按列表容量或固定上限（32 条）淘汰最旧，与 store 的内存量级一致。[measured: §8、`config.rs:62`]
- **过滤器**：RwLock 读加三次比较，只在断点开启时执行。[measured: `rules.rs:51-80`]
- **非断点热路径**：一次 atomic load 后走原路径，无新增分配。[measured: `http.rs:85-95`]

**发现。**

- [INFORMATIONAL] (confidence: 7/10) docs/designs/replay-and-intercept.md:255 — 按来源 id 保留的编辑草稿没有容量上限。每个最多 2 MiB，反复重放不同请求会让 UI 内存无界增长。加一个固定上限（32 条）并按最旧淘汰，或跟随列表容量清理。落 T10。
  Dispositions: accepted。

**Section 4 结论：** 没有新增热路径；两处内存上界（deadline 与草稿容量）已补进任务。

### Outside Voice（Run 2）

- Preflight: `CODEX_MODE: not_installed`（reviews 仍启用，`codex` 不在 PATH）。
- Native fallback: Plan agent 在 5 分钟上限内没有返回完整报告；timer 先到，agent 被 `TaskStop` 终止。没有可辨认的完整最终报告，因此不采用任何结论。
- Outside voice unavailable: no complete report within five minutes. Fix: 安装 Codex（装完后 `codex login`）再跑，或给原生回退更长的窗口。Continuing to planning decisions and Approval readiness. (OUTSIDE_VOICE_UNAVAILABLE)
- 覆盖：none。本轮不声称拿到外部清洁评审。

### Implementation Tasks（Run 2 平表）

依赖：T2→T3、T1→T6、T5→T6、T3→T4、T6→T8 必须串行；T1/T2、T3/T5、T6/T7 可并行。T10 依赖 T2/T3/T4；T11 依赖 T5/T6/T10；T12 依赖 T5；T13 依赖 T11/T12；T14 依赖 T10；T15 依赖 T7；T16 依赖 T10。

- [ ] **T1 (P1, human: ~3h / CC: ~20min)** — proxy-engine — 统一上游发送入口 `send_upstream(ctx, UpstreamRequestSpec)`，上游 body 统一为 `ProxyBody`。Carried: `20261201T091641Z-11625/T1`.
  - Files: `proxy/upstream.rs`、`proxy/http.rs`、`proxy/pool.rs`
  - Verify: `cargo test -p proxy-engine`，现有 12 条 e2e 断言不改通过
- [ ] **T2 (P1, human: ~2h / CC: ~12min)** — proxy-engine — `RequestEdit` / `BodyState` / `Origin`，URL 作为唯一权威重算 Host、`:authority` 与池键。Carried: `20261201T091641Z-11625/T2`.
  - Files: `crates/common/src/types.rs`、`lib.rs`、`proxy/http.rs`
  - Verify: U1–U4
- [ ] **T3 (P1, human: ~2h / CC: ~12min)** — proxy-engine — `ProxyEngine::replay` 复用 `send_upstream`，截断体默认拒绝，失败落 Replay 记录。Carried: `20261201T091641Z-11625/T3`.
  - Files: `lib.rs`、`proxy/upstream.rs`
  - Verify: CP4a–CP4d
- [ ] **T4 (P1, human: ~1h / CC: ~6min)** — desktop-ui — `ProxyModel::replay` 在已保存的 runtime 上 spawn，禁止 UI 线程 `block_on`，错误进 notice。Carried: `20261201T091641Z-11625/T4`.
  - Files: `model.rs`、`ui/inspector.rs`
  - Verify: U6、U7
- [ ] **T5 (P1, human: ~3h / CC: ~20min)** — proxy-engine — `InterceptControl`：开关、过滤器、原子槽位、pending map、30s 超时、`PendingGuard`。`PendingIntercept` 加 `deadline: Instant`，`remaining` 与超时共用它（N1）；`resolve_intercept` 返回 `bool`，仅当 `remove` 命中且 oneshot `send` 成功为 `true`（N6 / D21）。Carried: `20261201T091641Z-11625/T5`.
  - Files: `proxy/intercept.rs`（新增）、`lib.rs`、`proxy/mod.rs`
  - Verify: EC2、EC3 单测；U15
- [ ] **T6 (P1, human: ~3h / CC: ~20min)** — proxy-engine — `forward()` 接入断点：沿用原 id 与 `started_at`；预读逐帧 `frame()` 保留 `Incoming` 所有权，不能用 `BodyExt::collect()`（N4），10s 时限从槽位预留起算，超时后前缀 + 剩余流链接转发，每帧复查 `enabled`；写入 pending 后复查 `enabled`（D18）。Carried: `20261201T091641Z-11625/T6`.
  - Files: `proxy/http.rs`、`proxy/intercept.rs`
  - Verify: CP3a、CP3d、EC6；store 中只有一条同 id 记录
- [ ] **T7 (P1, human: ~1.5h / CC: ~10min)** — proxy-engine — 抽 `rules::matches_parts` 给过滤器复用，只覆盖 method 与 url_contains；Respond / Abort 复用合成响应 helper。D17 下 host 匹配留在 `intercept.rs`，`rules.rs` 的 `ends_with` 不改。Carried: `20261201T091641Z-11625/T7`.
  - Files: `rules.rs`、`proxy/http.rs`
  - Verify: CP3b、CP3c；现有规则测试通过
- [ ] **T8 (P1, human: ~2h / CC: ~12min)** — desktop / desktop-ui — 工具栏开关、设置页过滤器、启动时推给引擎、运行中保存过滤器立即 `set_intercept`，并持久化。`set_intercept` 是全量替换，切换开关时带上当前过滤器；`Settings.intercept_enabled` 是持久化镜像，运行时以 `InterceptControl.enabled` 为准（N7）。暂停面板不在本任务，归 T11。Carried: `20261201T091641Z-11625/T8`.
  - Files: `crates/desktop/src/state/settings.rs`、`ui/settings.rs`、`ui/chrome.rs`、`model.rs`、`crates/desktop/src/main.rs`
  - Verify: 重启后过滤器仍在；改过滤器无需重启即生效；开关状态可见
- [ ] **T9 (P1, human: ~4h / CC: ~10min)** — tests — 补齐 CP1–CP4、EC1–EC6 与 U1–U15（含 `remaining`、过滤器边界、4 条状态表模型用例、`resolve` 返回值）。Carried: `20261201T091641Z-11625/T9`.
  - Files: `crates/proxy-engine/tests/proxy_e2e.rs`、相关单测模块
  - Verify: `cargo test --workspace`
- [ ] **T10 (P1, human: ~1.5d / CC: ~45min)** — desktop-ui — `View::Editor` 全页：请求表单、URL/首部/正文三 tab、重放预填、发送落点与按来源 id 的草稿；草稿上限 32 条按最旧淘汰（N8）。
  - Files: `crates/desktop-ui/src/lib.rs`、`ui/editor.rs`（新增）、`ui/inspector.rs`、`ui/table.rs`、`model.rs`
  - Verify: 手动：两处进入；发送后回 Traffic 并选中新记录；Esc 返回保留草稿；第 33 个来源淘汰最旧草稿
- [ ] **T11 (P1, human: ~1d / CC: ~30min)** — desktop-ui — 暂停条、队列切换、三种决定；`poll()` 缓存 `(id 集合, remaining.as_secs())`，整秒变化才重绘，不重建编辑器、不抢焦点（N3）。
  - Files: `ui/editor.rs`、`ui/widgets.rs`、`lib.rs`、`model.rs`
  - Verify: 任意页面可见暂停条；队列切换保留草稿；倒计时每秒走字；输入时不失焦
- [ ] **T12 (P1, human: ~3h / CC: ~15min)** — proxy-engine — 关闭开关 drain：`InterceptControl::disable_and_drain() -> Vec<RequestId>`，引擎逐条放行并 emit `InterceptResolved`；`remaining` 与超时共用 `deadline`。
  - Files: `proxy/intercept.rs`、`proxy/http.rs`、`lib.rs`
  - Verify: EC5；U10 随时间递减并在 0 时放行
- [ ] **T13 (P1, human: ~4h / CC: ~18min)** — desktop-ui — 状态表：超时只读（含提交返回 false）、提交失败留在编辑页、轮询不抢焦点、代理未运行禁用发送、关闭开关的「已放行 N 条」提示。
  - Files: `ui/editor.rs`、`model.rs`、`lib.rs`
  - Verify: U11–U14；手动覆盖状态表 10 行
- [ ] **T14 (P1, human: ~4h / CC: ~15min)** — desktop-ui — 设计系统映射与可达性：页头 44px、tab/chip/按钮、明暗主题、键盘与焦点、<900px 堆叠、`theme::MONO` 平台回退。
  - Files: `theme.rs`、`ui/widgets.rs`、`ui/editor.rs`、`lib.rs`
  - Verify: 明暗两套；仅键盘完成重放与断点；960x600；三平台字体回退
- [ ] **T15 (P1, human: ~2h / CC: ~6min)** — proxy-engine — 过滤器 AND 语义与 host 标签边界匹配；host 匹配只放 `intercept.rs`，`rules.rs` 不动（D17）。
  - Files: `proxy/intercept.rs`
  - Verify: U9：三条件 AND、空条件忽略、`example.com` 命中 `api.example.com` 不命中 `notexample.com`
- [ ] **T16 (P1, human: ~3h / CC: ~9min)** — desktop-ui — 查询 tab 只读；`Host` / `content-length` / `transfer-encoding` 只读派生行；首部增删与重复 key 保序。
  - Files: `ui/editor.rs`
  - Verify: 改 URL 后 Host 跟随；不能手改 content-length；重复首部保序

### Completion summary（Run 2）

- Step 0: Scope Challenge — 范围按原设计接受；F1–F6 全部处置，无功能削减
- Reality rows: 7/7（`PLAN_REALITY: phase=eng rows=7/7 missing=none unverified=0 verdict=complete`），0 unverified
- Architecture Review: Run 1 的 10 条逐条复核；新增 6 条（N1–N6，1 条 CRITICAL 由 D21 闭合），0 unresolved
- Code Quality Review: Run 1 的 4 条逐条复核；新增 1 条（N7）
- Test Review: Run 1 的 4 组缺口闭合；新增 EC5、EC6、U9–U15；工件重数 e2e 16 + unit 16 = 32
- Performance Review: Run 1 的 2 条复核；新增 1 条（N8）
- Critical gaps: Run 1 的 3 条处置不变（A1 计划闭合、A2→T4、A3→T6）；本轮无遗留 CRITICAL
- TODOS.md: Run 1 的 3 项与设计评审的 1 项均已接受；本轮无新增提议
- Unresolved decisions: 0
- Outside voice: unavailable（Codex 未安装；原生回退 5 分钟内无完整报告），outside coverage = none
- Parallelization: 3 lanes，3 组可并行 / 5 组必须串行
- Accepted shortcut: D17 两个 host 匹配器（6/10），实现时加 `gstack-shortcut(dec-D17)` 标记；升级触发条件见决策日志

## GSTACK REVIEW REPORT

| Review | Trigger | Why | Runs | Status | Findings |
|--------|---------|-----|------|--------|----------|
| CEO Review | `/plan-ceo-review` | Scope & strategy | 0 | — | — |
| Outside Review | codex (plan-review) | Independent 2nd opinion | 0 | unavailable | — |
| Eng Review | `/plan-eng-review` | Architecture & tests (required) | 2 | ISSUES OPEN | 8 issues, 0 critical gaps |
| Design Review | `/plan-design-review` | UI/UX gaps | 1 | CLEAN | score: 2/10 → 9/10, 11 decisions |
| DX Review | `/plan-devex-review` | Developer experience gaps | 0 | — | — |

- **OUTSIDE COVERAGE:** codex — eng plan-review: unavailable（未安装；原生回退 5 分钟内无完整报告）；design: skipped（用户 D2 跳过）。Completed outside reviews: 0，findings: none。
- **VERDICT:** Design Review CLEARED（9/10，0 unresolved）；Eng Review ISSUES OPEN（8 条发现全部映射到 T1–T16，0 unresolved，0 critical gaps；含 D17 一条知情接受的捷径），eng review required。

NO UNRESOLVED DECISIONS


