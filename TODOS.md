# TODOS

## Proxy Engine

### h2 / chunked 上传请求的断点支持 ✅ 已完成（缓冲到上限后暂停或放行）

**What:** 让没有已知总长的上传请求（h2 无 content-length、transfer-encoding: chunked）也能进入断点。
**Why:** 上传接口调试时断点会静默不生效，用户看到「开关开着但这条没停」。
**Context:** v1 只拦截 content-length 已知且不超过 `max_body_bytes` 的请求。需要「读到上限再决定」：先缓冲到 `max_body_bytes`，超出则放行并记日志。起点是 `crates/proxy-engine/src/proxy/http.rs` 的 `forward()` 判定段与新增的 `proxy/intercept.rs`。
**Effort:** M
**Priority:** P2
**Depends on:** 断点改包 v1

### 重放记录的留存与过滤 ✅ 已完成（「只看重放」筛选 + 清空重放记录）

**What:** 为重放记录增加「只看重放」筛选或清理策略。
**Why:** 反复重放同一请求会让历史列表迅速变长，削弱「抓完就能改」的体验。
**Context:** `CapturedRequest.origin` 已在重放 v1 中加入，UI 列表已有按 id upsert 与删除路径。先加 origin 筛选，清理策略等真实使用数据再定。起点：`crates/desktop/src/state/request_list.rs` 与 `crates/desktop-ui/src/ui/table.rs`。
**Effort:** S
**Priority:** P3
**Depends on:** 重放 v1（Origin 字段）

### WebSocket Upgrade 支持 ✅ 已完成（抓帧 + 断点 + 重放，含界面接入）

**What:** 让 MITM 转发保留 Upgrade 语义，使 WebSocket 流量可抓、可断点、可重放。
**Why:** 当前 `filter_headers` 把 `upgrade` 当逐跳首部删除，WebSocket 调试完全缺席。
**Context:** `crates/proxy-engine/src/protocol/http1.rs:36-45` 删除 upgrade 相关首部，`forward()` 也不处理上游 101 与双向字节流。需要同时改 h1 转发、连接池与事件模型，属于独立协议工作。起点：`crates/proxy-engine/src/proxy/http.rs` 与 `protocol/http1.rs`。
**Effort:** L
**Priority:** P3
**Depends on:** None

## 设计与文档

### 补一份 DESIGN.md ✅ 已完成（`DESIGN.md` 已随本次打磨落地）

**What:** 把设计 token、控件与页面骨架写成 `DESIGN.md`：颜色/圆角/高度、按钮与提示条用法、页头 44px、表格与编辑器的复用规则、明暗主题。
**Why:** 设计规则现在只存在于 `theme.rs` 与各页面代码里；每批新 UI 都要重新读代码猜规范，视觉一致性会漂移。
**Pros:** 下一批 UI 工作可直接引用；新加入的人不用翻代码；评审时能对照 token。
**Cons:** 文档不会自动同步，需要有人维护；本次交付不需要它。
**Context:** 起点是 `crates/desktop-ui/src/theme.rs`（token 与尺寸常数）、`crates/desktop-ui/src/ui/widgets.rs`、`crates/desktop-ui/src/ui/inspector.rs`；`docs/designs/replay-and-intercept.md` 的设计系统映射表可直接作为初稿素材。
**Effort:** S
**Priority:** P3
**Depends on:** 断点改包 UI 落地后（届时映射表已按真实控件校准）
