//! 请求 / 响应结构体与引擎事件枚举。
//!
//! 所有跨层数据结构都定义在此，避免引擎、系统适配层与 UI 之间重复定义与转换。

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 单次请求的全局唯一标识，同时用于列表索引与详情查询。
pub type RequestId = Uuid;

/// 请求使用的传输协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    pub const fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 首部字段的保序表示，序列化友好，可直接透传给 UI。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

impl Header {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

impl fmt::Display for Header {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.value)
    }
}

/// 记录来源：实时抓包、用户重放，或断点改包后放行。
///
/// 只影响展示与持久化，不改变转发语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    #[default]
    Live,
    Replay,
    Intercept,
}

impl Origin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Origin::Live => "live",
            Origin::Replay => "replay",
            Origin::Intercept => "intercept",
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 抓取到的请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedRequest {
    pub id: RequestId,
    pub scheme: Scheme,
    /// 旧历史 JSON 没有该字段，按 `Live` 反序列化。
    #[serde(default)]
    pub origin: Origin,
    pub method: String,
    /// 完整 URL（已补全 scheme 与端口）。
    pub url: String,
    pub host: String,
    pub port: u16,
    /// 路径 + 查询串，不含 scheme 与 authority。
    pub path: String,
    pub version: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    /// 体积超过抓取上限，body 只是前缀。
    pub body_truncated: bool,
    /// body 是否已经读完（流式请求体可能未读完就收到响应）。
    pub body_complete: bool,
    pub started_at: DateTime<Utc>,
}

impl CapturedRequest {
    /// 大小写不敏感地查询首部字段。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    /// 生成列表页使用的轻量摘要（用于请求刚到达、响应尚未返回时）。
    pub fn summary(&self) -> RequestSummary {
        RequestSummary {
            id: self.id,
            origin: self.origin,
            scheme: self.scheme,
            method: self.method.clone(),
            host: self.host.clone(),
            path: self.path.clone(),
            url: self.url.clone(),
            status: None,
            duration_ms: 0,
            request_bytes: self.body.len() as u64,
            response_bytes: 0,
            started_at: self.started_at,
            completed: false,
            error: None,
        }
    }
}

/// 抓取到的响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedResponse {
    pub status: u16,
    pub status_text: String,
    pub version: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    pub body_truncated: bool,
    pub body_complete: bool,
    /// 响应尾部首部（HTTP/2 与 gRPC 用它承载 `grpc-status` 等元数据）。
    #[serde(default)]
    pub trailers: Vec<Header>,
    pub received_at: DateTime<Utc>,
}

impl CapturedResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    pub fn is_success(&self) -> bool {
        (200..400).contains(&self.status)
    }
}

/// 一次完整的请求-响应往返。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedExchange {
    pub request: CapturedRequest,
    /// 尚未收到响应时为 `None`（例如连接失败或请求仍在进行中）。
    pub response: Option<CapturedResponse>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub completed_at: Option<DateTime<Utc>>,
    /// WebSocket 连接抓取到的帧（普通 HTTP 交换为空）。
    #[serde(default)]
    pub websocket_frames: Vec<WebSocketFrame>,
}

impl CapturedExchange {
    pub fn id(&self) -> RequestId {
        self.request.id
    }

    pub fn is_completed(&self) -> bool {
        self.response.is_some() || self.error.is_some()
    }

    pub fn status(&self) -> Option<u16> {
        self.response.as_ref().map(|r| r.status)
    }

    /// 生成列表页使用的轻量摘要，避免 UI 列表持有完整 body。
    pub fn summary(&self) -> RequestSummary {
        RequestSummary {
            status: self.status(),
            duration_ms: self.duration_ms,
            response_bytes: self.response.as_ref().map_or(0, |r| r.body.len() as u64),
            completed: self.is_completed(),
            error: self.error.clone(),
            ..self.request.summary()
        }
    }
}

/// 列表页展示用的请求摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSummary {
    pub id: RequestId,
    /// 旧摘要 JSON 没有该字段，按 `Live` 反序列化。
    #[serde(default)]
    pub origin: Origin,
    pub scheme: Scheme,
    pub method: String,
    pub host: String,
    pub path: String,
    pub url: String,
    pub status: Option<u16>,
    pub duration_ms: u64,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub started_at: DateTime<Utc>,
    pub completed: bool,
    pub error: Option<String>,
}

/// 可编辑的请求模型：重放从历史生成，断点从拦截到的请求生成。
///
/// 只带 URL，不带 scheme / host / port：目标由 `url` 唯一决定，避免改 URL 后连接还指向旧 host。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEdit {
    pub method: String,
    pub url: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    pub body_state: BodyState,
    /// 显式允许发送不完整的 body（默认 false）。
    #[serde(default)]
    pub allow_incomplete: bool,
}

/// 抓取到的 body 完整程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BodyState {
    Complete,
    /// 超过 `max_body_bytes`，body 只是前缀。
    Truncated,
    /// 未录完，或被 Block / Mock 短路清空。
    Missing,
}

/// 断点暂停后由 UI 交回来的决定。
#[derive(Debug, Clone)]
pub enum InterceptDecision {
    /// 发送编辑后的请求（不重跑规则）。
    Continue(RequestEdit),
    /// 不连上游，直接返回指定响应。
    Respond {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// 不连上游，返回 502。
    Abort,
}

/// WebSocket 帧方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WsDirection {
    /// 客户端 → 服务端。
    Client,
    /// 服务端 → 客户端。
    Server,
}

impl fmt::Display for WsDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WsDirection::Client => "client",
            WsDirection::Server => "server",
        })
    }
}

/// 抓取到的一条 WebSocket 帧（帧级，不做消息重组）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSocketFrame {
    pub direction: WsDirection,
    /// RFC 6455 opcode：1=text 2=binary 8=close 9=ping 10=pong。
    pub opcode: u8,
    /// 是否为消息最后一帧。
    pub fin: bool,
    pub payload: Vec<u8>,
    pub at: DateTime<Utc>,
}

/// WebSocket 断点决定：作用于一条待转发的客户端→服务端消息。
#[derive(Debug, Clone)]
pub enum WsInterceptDecision {
    /// 原样转发。
    Forward,
    /// 用新负载重帧后转发（客户端帧会重新掩码）。
    Edit { payload: Vec<u8> },
    /// 丢弃该消息，不转发。
    Drop,
    /// 回一条 close 帧给客户端并断开隧道。
    Close { code: u16, reason: String },
}

/// WebSocket 断点暂停的轻量快照（UI 轮询用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsPendingSnapshot {
    pub message_id: RequestId,
    pub connection_id: RequestId,
    pub frame: WebSocketFrame,
    /// 距超时放行还剩的毫秒数，过期后饱和为 0。
    #[serde(default)]
    pub remaining_ms: u64,
}

impl RequestEdit {
    /// 从历史记录预填；`BodyState` 映射只写在这一处。
    pub fn from_request(request: &CapturedRequest) -> Self {
        let body_state = if !request.body_complete {
            BodyState::Missing
        } else if request.body_truncated {
            BodyState::Truncated
        } else {
            BodyState::Complete
        };
        Self {
            method: request.method.clone(),
            url: request.url.clone(),
            // 这三个首部由引擎按最终 URL 与 body 重新生成，编辑器只读派生行展示。
            headers: request
                .headers
                .iter()
                .filter(|header| {
                    let name = header.name.trim();
                    !["host", "content-length", "transfer-encoding"]
                        .iter()
                        .any(|reserved| name.eq_ignore_ascii_case(reserved))
                })
                .cloned()
                .collect(),
            body: request.body.clone(),
            body_state,
            allow_incomplete: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// 引擎向 UI 推送的事件，是引擎与 UI 之间唯一的耦合面。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)] // 事件经广播通道瞬时传递，非批量存储
pub enum EngineEvent {
    /// 引擎开始监听。
    Started {
        listen_addr: String,
        ca_cert_path: String,
    },
    /// 引擎已停止。
    Stopped,
    /// 收到新请求。
    RequestStarted { request: CapturedRequest },
    /// 请求完成（可能带错误），包含更新后的完整交换记录。
    RequestCompleted { exchange: CapturedExchange },
    /// 断点命中，请求已暂停等待决定；只带摘要，完整请求按 id 取。
    InterceptPaused {
        id: RequestId,
        summary: RequestSummary,
    },
    /// 断点暂停结束：已提交决定、超时或关闭开关放行。
    InterceptResolved { id: RequestId },
    /// 引擎级日志 / 错误。
    Log { level: LogLevel, message: String },
    /// WebSocket 连接收到一条新帧（实时推送，连接结束后以完整交换落库）。
    WebSocketFrame {
        id: RequestId,
        frame: WebSocketFrame,
    },
    /// WebSocket 断点命中：一条客户端→服务端消息等待决定。
    WebSocketInterceptPaused {
        connection_id: RequestId,
        message_id: RequestId,
        frame: WebSocketFrame,
    },
    /// WebSocket 断点暂停结束（已提交决定、超时或关闭开关放行）。
    WebSocketInterceptResolved { message_id: RequestId },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> CapturedRequest {
        CapturedRequest {
            id: Uuid::new_v4(),
            origin: Origin::Live,
            scheme: Scheme::Https,
            method: "GET".into(),
            url: "https://example.com/a?b=1".into(),
            host: "example.com".into(),
            port: 443,
            path: "/a?b=1".into(),
            version: "HTTP/1.1".into(),
            headers: vec![Header::new("Host", "example.com")],
            body: Vec::new(),
            body_truncated: false,
            body_complete: true,
            started_at: Utc::now(),
        }
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let req = sample_request();
        assert_eq!(req.header("host"), Some("example.com"));
        assert_eq!(req.header("HOST"), Some("example.com"));
        assert_eq!(req.header("missing"), None);
    }

    #[test]
    fn edit_drops_framing_headers() {
        let mut req = sample_request();
        req.headers = vec![
            Header::new("Host", "example.com"),
            Header::new("Content-Length", "12"),
            Header::new("transfer-encoding", "chunked"),
            Header::new("accept", "*/*"),
        ];
        let edit = RequestEdit::from_request(&req);
        assert_eq!(edit.headers, vec![Header::new("accept", "*/*")]);
    }

    #[test]
    fn summary_reflects_completion_state() {
        let exchange = CapturedExchange {
            request: sample_request(),
            response: None,
            error: None,
            duration_ms: 12,
            completed_at: None,
            websocket_frames: Vec::new(),
        };
        let summary = exchange.summary();
        assert!(!summary.completed);
        assert_eq!(summary.status, None);
        assert_eq!(summary.duration_ms, 12);
    }

    #[test]
    fn edit_body_state_follows_capture_completeness() {
        let mut req = sample_request();
        assert_eq!(
            RequestEdit::from_request(&req).body_state,
            BodyState::Complete
        );

        req.body_truncated = true;
        assert_eq!(
            RequestEdit::from_request(&req).body_state,
            BodyState::Truncated
        );

        req.body_complete = false;
        assert_eq!(
            RequestEdit::from_request(&req).body_state,
            BodyState::Missing,
            "未录完优先于超限"
        );
    }

    #[test]
    fn old_json_without_origin_deserializes_as_live() {
        let json = serde_json::json!({
            "id": Uuid::nil(),
            "scheme": "https",
            "method": "GET",
            "url": "https://example.com/",
            "host": "example.com",
            "port": 443,
            "path": "/",
            "version": "HTTP/1.1",
            "headers": [],
            "body": [],
            "body_truncated": false,
            "body_complete": true,
            "started_at": "2026-01-01T00:00:00Z"
        });
        let request: CapturedRequest = serde_json::from_value(json).unwrap();
        assert_eq!(request.origin, Origin::Live);
    }

    #[test]
    fn scheme_defaults_match_well_known_ports() {
        assert_eq!(Scheme::Http.default_port(), 80);
        assert_eq!(Scheme::Https.default_port(), 443);
        assert_eq!(Scheme::Https.to_string(), "https");
    }
}
