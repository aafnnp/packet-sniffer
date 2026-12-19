//! WebSocket 支持：识别 Upgrade 握手、建立透明隧道、抓帧、断点与重放。
//!
//! 流程：`http::handle` 检测到 `Upgrade: websocket` 后转到这里。握手阶段保留
//! 双方 Upgrade 语义（客户端与上游都用 `hyper::upgrade`），拿到 101 后把两端
//! 连接交给隧道任务做帧级双向转发。透传路径字节级原样保留掩码；只有断点编辑
//! 或重放时才重帧并重新掩码。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use common::types::{
    CapturedExchange, CapturedRequest, CapturedResponse, EngineEvent, Origin, RequestId, Scheme,
    WebSocketFrame, WsDirection, WsInterceptDecision, WsPendingSnapshot,
};
use http::header::{CONNECTION, HOST, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

use crate::protocol::http1;
use crate::protocol::websocket::{self as frame_codec, Frame};
use crate::proxy::http::{empty_body, error_response, is_self_target};
use crate::proxy::upstream;
use crate::{BoxError, ProxyBody, ProxyContext, Result};

/// 单帧负载的传输上限：超过即判定为畸形帧并断开隧道，避免无界分配。
const WS_MAX_FRAME: u64 = 16 * 1024 * 1024;

/// 判断一个请求是否为 WebSocket Upgrade 握手（GET + `Upgrade: websocket` + `Connection: upgrade`）。
pub(crate) fn is_upgrade_request(req: &Request<Incoming>) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let is_websocket = req
        .headers()
        .get(UPGRADE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    let connection_upgrade = req
        .headers()
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    is_websocket && connection_upgrade
}

/// 同时暂停的 WS 消息上限，与 HTTP 断点槽位一致；满员后新帧直接放行。
const WS_MAX_PENDING: usize = 8;

/// WebSocket 断点控制：暂停中的消息表 + 活跃连接的重放注入通道。
pub(crate) struct WsInterceptControl {
    max_pending: usize,
    pending: Mutex<HashMap<RequestId, PendingWs>>,
    replay_senders: Mutex<HashMap<RequestId, mpsc::Sender<Vec<u8>>>>,
}

struct PendingWs {
    connection_id: RequestId,
    frame: WebSocketFrame,
    sender: oneshot::Sender<WsInterceptDecision>,
    deadline: Instant,
}

impl WsInterceptControl {
    pub fn new(max_pending: usize) -> Self {
        Self {
            max_pending: max_pending.max(1),
            pending: Mutex::new(HashMap::new()),
            replay_senders: Mutex::new(HashMap::new()),
        }
    }

    /// 登记一条等待决定的消息；`message_id` 由调用方生成。
    /// 返回与快照倒计时共用的截止时间，等待方用它做超时，避免两套计时；
    /// 暂停队列已满时返回 `None`，调用方按原样转发。
    pub fn pause(
        &self,
        connection_id: RequestId,
        message_id: RequestId,
        frame: WebSocketFrame,
        sender: oneshot::Sender<WsInterceptDecision>,
        timeout: Duration,
    ) -> Option<Instant> {
        let deadline = Instant::now() + timeout;
        let mut map = self.pending.lock().ok()?;
        if map.len() >= self.max_pending {
            return None;
        }
        map.insert(
            message_id,
            PendingWs {
                connection_id,
                frame,
                sender,
                deadline,
            },
        );
        Some(deadline)
    }

    /// 提交决定：移除 pending 并把决定送回等待中的隧道。
    pub fn resolve(&self, message_id: RequestId, decision: WsInterceptDecision) -> bool {
        let entry = self
            .pending
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&message_id));
        match entry {
            Some(entry) => entry.sender.send(decision).is_ok(),
            None => false,
        }
    }

    /// 移除一条 pending（超时 / 隧道结束清理用，幂等）。
    pub fn drop_pending(&self, message_id: RequestId) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&message_id);
        }
    }

    /// 隧道结束时清理该连接下所有暂停中的消息（丢弃发送端，等待方按超时路径放行）。
    pub fn drop_pending_for_connection(&self, connection_id: RequestId) {
        if let Ok(mut map) = self.pending.lock() {
            map.retain(|_, entry| entry.connection_id != connection_id);
        }
    }

    /// 关闭断点时放行全部消息，返回放行的 message_id 列表。
    pub fn disable_and_drain(&self) -> Vec<RequestId> {
        let entries = self
            .pending
            .lock()
            .map(|mut map| std::mem::take(&mut *map))
            .unwrap_or_default();
        entries.into_keys().collect()
    }

    /// UI 轮询用的轻量快照。
    pub fn snapshots(&self) -> Vec<WsPendingSnapshot> {
        let now = Instant::now();
        self.pending
            .lock()
            .map(|map| {
                map.iter()
                    .map(|(message_id, entry)| WsPendingSnapshot {
                        message_id: *message_id,
                        connection_id: entry.connection_id,
                        frame: entry.frame.clone(),
                        remaining_ms: entry
                            .deadline
                            .saturating_duration_since(now)
                            .as_millis() as u64,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn register_replay(&self, connection_id: RequestId, tx: mpsc::Sender<Vec<u8>>) {
        if let Ok(mut map) = self.replay_senders.lock() {
            map.insert(connection_id, tx);
        }
    }

    pub fn unregister_replay(&self, connection_id: RequestId) {
        if let Ok(mut map) = self.replay_senders.lock() {
            map.remove(&connection_id);
        }
    }

    pub fn replay_sender(&self, connection_id: RequestId) -> Option<mpsc::Sender<Vec<u8>>> {
        self.replay_senders
            .lock()
            .ok()
            .and_then(|map| map.get(&connection_id).cloned())
    }
}

impl Default for WsInterceptControl {
    fn default() -> Self {
        Self::new(WS_MAX_PENDING)
    }
}

/// WebSocket Upgrade 握手入口：建立上游连接、交换 101、再交给隧道任务。
pub(crate) async fn handle_upgrade(
    ctx: Arc<ProxyContext>,
    scheme: Scheme,
    tunnel_authority: Option<String>,
    req: Request<Incoming>,
) -> Response<ProxyBody> {
    let target = match http1::resolve_target(
        req.uri(),
        req.headers(),
        scheme,
        tunnel_authority.as_deref(),
    ) {
        Ok(target) => target,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("WebSocket 目标无效：{err}"),
            )
        }
    };
    if is_self_target(&target, ctx.listen_addr()) {
        return error_response(StatusCode::BAD_REQUEST, "WebSocket 不能指向代理自身");
    }

    let started_at = Utc::now();
    let clock = Instant::now();
    let client_version = req.version();
    let method = req.method().clone();
    let original_headers = req.headers().clone();

    let captured_request = CapturedRequest {
        id: Uuid::new_v4(),
        origin: Origin::Live,
        scheme: target.scheme,
        method: method.as_str().to_string(),
        url: target.url.clone(),
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        version: http1::version_to_string(client_version),
        headers: http1::header_map_to_headers(&original_headers),
        body: Vec::new(),
        body_truncated: false,
        body_complete: true,
        started_at,
    };
    let connection_id = captured_request.id;
    // WS 帧断点与 HTTP 断点共用开关与过滤器：界面已能消费并解决暂停的帧。
    let intercept_on = ctx.intercept.matches(&captured_request);
    ctx.emit(EngineEvent::RequestStarted {
        request: captured_request.clone(),
    });

    // 必须在返回响应前保留客户端升级句柄。
    let client_upgrade = hyper::upgrade::on(req);

    let stream = match upstream::connect(
        &target.host,
        target.port,
        target.scheme == Scheme::Https,
        ctx.config.connect_timeout,
        ctx.tls_client.clone(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(err) => {
            record_ws_failure(&ctx, captured_request, clock, err.to_string());
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("WebSocket 上游连接失败：{err}"),
            );
        }
    };

    // 强制 HTTP/1.1 客户端并开启 Upgrade 支持（WebSocket 升级只发生在 h1）。
    let io = TokioIo::new(stream);
    let (mut sender, connection) = match client_http1::handshake::<_, ProxyBody>(io).await {
        Ok(pair) => pair,
        Err(err) => {
            record_ws_failure(&ctx, captured_request, clock, err.to_string());
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("WebSocket 上游握手失败：{err}"),
            );
        }
    };
    tokio::spawn(async move {
        if let Err(err) = connection.with_upgrades().await {
            debug!(error = %err, "WebSocket 上游连接关闭");
        }
    });

    // 构造上游请求：剥掉 hop-by-hop 后重新加回 upgrade 语义，并补 Host。
    let mut upstream_headers = http1::filter_headers(&original_headers);
    upstream_headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    upstream_headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(value) = HeaderValue::from_str(&target.authority()) {
        upstream_headers.insert(HOST, value);
    }
    let mut upstream_req = match Request::builder()
        .method(method)
        .uri(target.path.clone())
        .version(Version::HTTP_11)
        .body(empty_body())
    {
        Ok(req) => req,
        Err(err) => {
            record_ws_failure(&ctx, captured_request, clock, err.to_string());
            return error_response(StatusCode::BAD_GATEWAY, "WebSocket 上游请求构造失败");
        }
    };
    *upstream_req.headers_mut() = upstream_headers;

    let response = match sender.send_request(upstream_req).await {
        Ok(response) => response,
        Err(err) => {
            record_ws_failure(&ctx, captured_request, clock, err.to_string());
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("WebSocket 上游请求失败：{err}"),
            );
        }
    };

    // 上游拒绝升级：把响应当作普通 HTTP 响应回传。
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let status = response.status();
        let headers = http1::header_map_to_headers(response.headers());
        let (parts, body) = response.into_parts();
        let body: ProxyBody = body.map_err(|err| Box::new(err) as BoxError).boxed();
        record_ws_rejected(&ctx, captured_request, clock, status, headers);
        return Response::from_parts(parts, body);
    }

    // 101：保留上游升级句柄，构建客户端 101 响应。
    let response_headers = response.headers().clone();
    let upstream_upgrade = hyper::upgrade::on(response);

    let captured_response = CapturedResponse {
        status: StatusCode::SWITCHING_PROTOCOLS.as_u16(),
        status_text: http1::status_text(StatusCode::SWITCHING_PROTOCOLS),
        version: "HTTP/1.1".to_string(),
        headers: http1::header_map_to_headers(&response_headers),
        body: Vec::new(),
        body_truncated: false,
        body_complete: true,
        trailers: Vec::new(),
        received_at: Utc::now(),
    };

    // 先以「进行中」落库，让 UI 立刻看到这条连接；隧道结束时再补全帧与耗时。
    ctx.store.upsert(CapturedExchange {
        request: captured_request.clone(),
        response: Some(captured_response.clone()),
        error: None,
        duration_ms: 0,
        completed_at: None,
        websocket_frames: Vec::new(),
    });

    // 注册重放注入通道，供引擎在连接存活期间向服务端推帧。
    let (replay_tx, replay_rx) = mpsc::channel(16);
    ctx.ws_intercept.register_replay(connection_id, replay_tx);

    let tunnel_ctx = ctx.clone();
    tokio::spawn(async move {
        let client_upgraded = match client_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                debug!(error = %err, "WebSocket 客户端升级失败");
                finalize_ws_error(
                    &tunnel_ctx,
                    connection_id,
                    captured_request,
                    captured_response,
                    err.to_string(),
                    clock,
                );
                return;
            }
        };
        let upstream_upgraded = match upstream_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(err) => {
                debug!(error = %err, "WebSocket 上游升级失败");
                finalize_ws_error(
                    &tunnel_ctx,
                    connection_id,
                    captured_request,
                    captured_response,
                    err.to_string(),
                    clock,
                );
                return;
            }
        };
        let _ = run_tunnel(
            tunnel_ctx,
            connection_id,
            captured_request,
            captured_response,
            intercept_on,
            client_upgraded,
            upstream_upgraded,
            replay_rx,
            clock,
        )
        .await;
    });

    let mut client_response = Response::new(empty_body());
    *client_response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    *client_response.version_mut() = client_version;
    copy_ws_response_headers(client_response.headers_mut(), &response_headers);
    client_response
}

/// 把上游 101 响应里的 WebSocket 相关首部复制给客户端。
fn copy_ws_response_headers(dst: &mut HeaderMap, src: &HeaderMap) {
    const KEEP: &[&str] = &[
        "upgrade",
        "connection",
        "sec-websocket-accept",
        "sec-websocket-protocol",
        "sec-websocket-extensions",
    ];
    for name in KEEP {
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            for value in src.get_all(&name) {
                dst.append(name.clone(), value.clone());
            }
        }
    }
}

/// 隧道中断点的处理结果。
enum InterceptOutcome {
    /// 原样转发（含超时、开关关闭、drain 放行）。
    Forward,
    Edit(Vec<u8>),
    Drop,
    Close(u16, String),
}

/// 双向帧泵：一边 client→upstream（含重放注入与断点），一边 upstream→client（纯透传）。
#[allow(clippy::too_many_arguments)] // 隧道上下文参数内聚，拆结构体收益低于可读性
async fn run_tunnel(
    ctx: Arc<ProxyContext>,
    connection_id: RequestId,
    captured_request: CapturedRequest,
    captured_response: CapturedResponse,
    intercept_on: bool,
    client_upgraded: Upgraded,
    upstream_upgraded: Upgraded,
    mut replay_rx: mpsc::Receiver<Vec<u8>>,
    clock: Instant,
) -> Result<()> {
    let (client_r, client_w) = tokio::io::split(TokioIo::new(client_upgraded));
    let (upstream_r, upstream_w) = tokio::io::split(TokioIo::new(upstream_upgraded));
    // 断点 Close 需要从上行方向写客户端，所以客户端写半部在两个方向共享。
    let client_w = Arc::new(tokio::sync::Mutex::new(client_w));

    let frames: Arc<Mutex<FrameLog>> = Arc::new(Mutex::new(FrameLog::new()));
    let token = CancellationToken::new();

    let up = {
        let ctx = ctx.clone();
        let frames = frames.clone();
        let client_w = client_w.clone();
        let token = token.clone();
        async move {
            let mut client_r = client_r;
            let mut upstream_w = upstream_w;
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    injected = replay_rx.recv() => {
                        match injected {
                            Some(payload) => {
                                if write_injected_frame(&ctx, &frames, connection_id, &mut upstream_w, &payload).await.is_err() {
                                    token.cancel();
                                    break;
                                }
                            }
                            None => {
                                token.cancel();
                                break;
                            }
                        }
                    }
                    result = frame_codec::read_frame(&mut client_r, WS_MAX_FRAME) => {
                        match result {
                            Ok(frame) => {
                                if intercept_on && frame.is_data() {
                                    match intercept_client_frame(
                                        &ctx,
                                        connection_id,
                                        &frame,
                                        &mut upstream_w,
                                        &mut replay_rx,
                                        &frames,
                                        &token,
                                    )
                                    .await
                                    {
                                        InterceptOutcome::Forward => {
                                            record_client_frame(&ctx, &frames, connection_id, &frame);
                                            if let Err(err) = frame_codec::write_frame_raw(&mut upstream_w, &frame).await {
                                                debug!(error = %err, "WebSocket 帧写入上游失败");
                                                token.cancel();
                                                break;
                                            }
                                        }
                                        InterceptOutcome::Edit(payload) => {
                                            let bytes = frame_codec::frame_bytes(
                                                frame.opcode, frame.fin, frame.masked, &payload,
                                            );
                                            // 记录编辑后的负载，与线缆上实际转发的内容一致。
                                            record_frame(&ctx, &frames, connection_id, WebSocketFrame {
                                                direction: WsDirection::Client,
                                                opcode: frame.opcode,
                                                fin: frame.fin,
                                                payload: payload.clone(),
                                                at: Utc::now(),
                                            });
                                            if let Err(err) = upstream_w.write_all(&bytes).await {
                                                debug!(error = %err, "WebSocket 编辑帧写入上游失败");
                                                token.cancel();
                                                break;
                                            }
                                        }
                                        // 丢弃的帧不记录，也不转发。
                                        InterceptOutcome::Drop => {}
                                        InterceptOutcome::Close(code, reason) => {
                                            record_client_frame(&ctx, &frames, connection_id, &frame);
                                            let payload = close_payload(code, &reason);
                                            let bytes = frame_codec::frame_bytes(0x8, true, false, &payload);
                                            let mut cw = client_w.lock().await;
                                            let _ = cw.write_all(&bytes).await;
                                            token.cancel();
                                            break;
                                        }
                                    }
                                } else {
                                    record_client_frame(&ctx, &frames, connection_id, &frame);
                                    if let Err(err) = frame_codec::write_frame_raw(&mut upstream_w, &frame).await {
                                        debug!(error = %err, "WebSocket 帧写入上游失败");
                                        token.cancel();
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                debug!(error = %err, "WebSocket 客户端帧读取结束");
                                token.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        }
    };

    let down = {
        let ctx = ctx.clone();
        let frames = frames.clone();
        let client_w = client_w.clone();
        let token = token.clone();
        async move {
            let mut upstream_r = upstream_r;
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    result = frame_codec::read_frame(&mut upstream_r, WS_MAX_FRAME) => {
                        match result {
                            Ok(frame) => {
                                let ws_frame = WebSocketFrame {
                                    direction: WsDirection::Server,
                                    opcode: frame.opcode,
                                    fin: frame.fin,
                                    payload: frame.payload.clone(),
                                    at: Utc::now(),
                                };
                                record_frame(&ctx, &frames, connection_id, ws_frame);
                                let mut cw = client_w.lock().await;
                                if let Err(err) = frame_codec::write_frame_raw(&mut *cw, &frame).await {
                                    debug!(error = %err, "WebSocket 帧写回客户端失败");
                                    token.cancel();
                                    break;
                                }
                            }
                            Err(err) => {
                                debug!(error = %err, "WebSocket 上游帧读取结束");
                                token.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        }
    };

    tokio::join!(up, down);

    // 隧道结束：注销重放通道、清理暂停消息、补全帧与耗时后落库。
    ctx.ws_intercept.unregister_replay(connection_id);
    ctx.ws_intercept.drop_pending_for_connection(connection_id);

    let websocket_frames = frames
        .lock()
        .map(|mut guard| std::mem::take(&mut guard.frames))
        .unwrap_or_default();
    let exchange = CapturedExchange {
        request: captured_request,
        response: Some(captured_response),
        error: None,
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames,
    };
    publish_exchange(&ctx, exchange);
    Ok(())
}

/// 把一条交换记录落库并广播完成事件。
fn publish_exchange(ctx: &ProxyContext, exchange: CapturedExchange) {
    ctx.store.upsert(exchange.clone());
    ctx.emit(EngineEvent::RequestCompleted { exchange });
}

/// 对一条客户端→服务端数据帧执行断点暂停并等待决定。
///
/// 等待期间继续消费重放注入通道，保证「暂停中仍可注入文本帧」即时送达上游，
/// 而不是在 mpsc 队列里排队到暂停结束。
async fn intercept_client_frame(
    ctx: &ProxyContext,
    connection_id: RequestId,
    frame: &Frame,
    upstream_w: &mut (impl AsyncWrite + Unpin),
    replay_rx: &mut mpsc::Receiver<Vec<u8>>,
    frames: &Mutex<FrameLog>,
    token: &CancellationToken,
) -> InterceptOutcome {
    if !ctx.intercept.enabled() {
        return InterceptOutcome::Forward;
    }
    let message_id = Uuid::new_v4();
    let ws_frame = WebSocketFrame {
        direction: WsDirection::Client,
        opcode: frame.opcode,
        fin: frame.fin,
        payload: frame.payload.clone(),
        at: Utc::now(),
    };
    let (sender, mut receiver) = oneshot::channel();
    // 与 PendingSnapshot 倒计时共用同一个截止时间；暂停队列满员时直接放行。
    let Some(deadline) = ctx.ws_intercept.pause(
        connection_id,
        message_id,
        ws_frame.clone(),
        sender,
        ctx.intercept.timeout(),
    ) else {
        return InterceptOutcome::Forward;
    };
    ctx.emit(EngineEvent::WebSocketInterceptPaused {
        connection_id,
        message_id,
        frame: ws_frame,
    });

    let decision = loop {
        tokio::select! {
            // 隧道另一端断开时立即放行，不要干等到断点超时。
            _ = token.cancelled() => break None,
            injected = replay_rx.recv() => {
                match injected {
                    Some(payload) => {
                        if write_injected_frame(ctx, frames, connection_id, upstream_w, &payload).await.is_err() {
                            token.cancel();
                            break None;
                        }
                    }
                    None => {
                        token.cancel();
                        break None;
                    }
                }
            }
            result = tokio::time::timeout_at(deadline.into(), &mut receiver) => {
                break match result {
                    Ok(Ok(decision)) => Some(decision),
                    // drain / 超时 / 关闭：sender 被丢弃或等待超时，都按原样放行。
                    Ok(Err(_)) => None,
                    Err(_) => None,
                };
            }
        }
    };
    ctx.ws_intercept.drop_pending(message_id);
    ctx.emit(EngineEvent::WebSocketInterceptResolved { message_id });

    match decision {
        Some(WsInterceptDecision::Forward) | None => InterceptOutcome::Forward,
        Some(WsInterceptDecision::Edit { payload }) => InterceptOutcome::Edit(payload),
        Some(WsInterceptDecision::Drop) => InterceptOutcome::Drop,
        Some(WsInterceptDecision::Close { code, reason }) => InterceptOutcome::Close(code, reason),
    }
}

/// 把一条文本重放帧写入上游并记录（重放注入共用路径）。
async fn write_injected_frame(
    ctx: &ProxyContext,
    frames: &Mutex<FrameLog>,
    connection_id: RequestId,
    upstream_w: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> std::io::Result<()> {
    record_frame(
        ctx,
        frames,
        connection_id,
        WebSocketFrame {
            direction: WsDirection::Client,
            opcode: 0x1,
            fin: true,
            payload: payload.to_vec(),
            at: Utc::now(),
        },
    );
    let bytes = frame_codec::frame_bytes(0x1, true, true, payload);
    upstream_w.write_all(&bytes).await
}

/// 隧道内累计的帧与负载字节数；抓帧超过预算后不再入库，避免长连接无界增长。
struct FrameLog {
    frames: Vec<WebSocketFrame>,
    bytes: usize,
}

impl FrameLog {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            bytes: 0,
        }
    }

    /// 在预算内记录一帧；超出预算不记录并返回 `false`。
    fn push(&mut self, frame: &WebSocketFrame, budget: usize) -> bool {
        if self.bytes.saturating_add(frame.payload.len()) > budget {
            return false;
        }
        self.bytes += frame.payload.len();
        self.frames.push(frame.clone());
        true
    }
}

/// 记录一条客户端→服务端帧（透传 / 断点转发前抓取用）。
fn record_client_frame(
    ctx: &ProxyContext,
    log: &Mutex<FrameLog>,
    connection_id: RequestId,
    frame: &Frame,
) {
    record_frame(
        ctx,
        log,
        connection_id,
        WebSocketFrame {
            direction: WsDirection::Client,
            opcode: frame.opcode,
            fin: frame.fin,
            payload: frame.payload.clone(),
            at: Utc::now(),
        },
    );
}

fn record_frame(
    ctx: &ProxyContext,
    log: &Mutex<FrameLog>,
    connection_id: RequestId,
    frame: WebSocketFrame,
) {
    // 单连接抓帧总预算复用正文上限：超出后停止入库（实时事件仍推送）。
    if let Ok(mut guard) = log.lock() {
        guard.push(&frame, ctx.config.max_body_bytes);
    }
    ctx.emit(EngineEvent::WebSocketFrame {
        id: connection_id,
        frame,
    });
}

fn close_payload(code: u16, reason: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason.as_bytes());
    payload
}

fn record_ws_failure(ctx: &ProxyContext, request: CapturedRequest, clock: Instant, error: String) {
    let exchange = CapturedExchange {
        request,
        response: None,
        error: Some(error),
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames: Vec::new(),
    };
    publish_exchange(ctx, exchange);
}

/// 隧道建立后（握手交换已以「进行中」落库）升级失败或提前结束时补全交换并清理重放通道。
fn finalize_ws_error(
    ctx: &ProxyContext,
    connection_id: RequestId,
    request: CapturedRequest,
    response: CapturedResponse,
    error: String,
    clock: Instant,
) {
    ctx.ws_intercept.unregister_replay(connection_id);
    ctx.ws_intercept.drop_pending_for_connection(connection_id);
    let exchange = CapturedExchange {
        request,
        response: Some(response),
        error: Some(error),
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames: Vec::new(),
    };
    publish_exchange(ctx, exchange);
}

fn record_ws_rejected(
    ctx: &ProxyContext,
    request: CapturedRequest,
    clock: Instant,
    status: StatusCode,
    headers: Vec<common::types::Header>,
) {
    let captured_response = CapturedResponse {
        status: status.as_u16(),
        status_text: http1::status_text(status),
        version: "HTTP/1.1".to_string(),
        headers,
        body: Vec::new(),
        body_truncated: false,
        body_complete: false,
        trailers: Vec::new(),
        received_at: Utc::now(),
    };
    let exchange = CapturedExchange {
        request,
        response: Some(captured_response),
        error: None,
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames: Vec::new(),
    };
    publish_exchange(ctx, exchange);
}

/// 引擎对外：向一条存活的 WebSocket 连接注入一条文本消息（重放）。
pub(crate) fn replay(ctx: &ProxyContext, connection_id: RequestId, payload: Vec<u8>) -> bool {
    match ctx.ws_intercept.replay_sender(connection_id) {
        Some(tx) => tx.try_send(payload).is_ok(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8]) -> WebSocketFrame {
        WebSocketFrame {
            direction: WsDirection::Client,
            opcode: 0x1,
            fin: true,
            payload: payload.to_vec(),
            at: Utc::now(),
        }
    }

    #[test]
    fn frame_log_rejects_frames_that_would_exceed_budget() {
        let mut log = FrameLog::new();
        assert!(log.push(&frame(b"abc"), 8));
        assert!(log.push(&frame(b"de"), 8));
        // 前两帧共 5 字节；第三帧会越过 8 字节预算，整帧不记录。
        assert!(!log.push(&frame(b"fghi"), 8));
        assert_eq!(log.frames.len(), 2);
        assert_eq!(log.bytes, 5);
        // 仍在预算内的帧继续记录。
        assert!(log.push(&frame(b"z"), 8));
        assert_eq!(log.frames.len(), 3);
        assert_eq!(log.bytes, 6);
        assert!(!log.push(&frame(b"abc"), 8));
        assert_eq!(log.frames.len(), 3);
    }

    #[test]
    fn frame_log_records_frame_that_fits_exactly() {
        let mut log = FrameLog::new();
        assert!(log.push(&frame(b"abcd"), 4));
        assert_eq!(log.frames.len(), 1);
        assert_eq!(log.bytes, 4);
    }

    #[test]
    fn ws_snapshots_expose_countdown_that_saturates_at_zero() {
        let control = WsInterceptControl::new(4);
        let (sender, _receiver) = oneshot::channel();
        control
            .pause(
                Uuid::new_v4(),
                Uuid::new_v4(),
                frame(b"hello"),
                sender,
                Duration::from_millis(30),
            )
            .expect("槽位充足");

        let remaining = control.snapshots()[0].remaining_ms;
        assert!(
            remaining > 0 && remaining <= 30,
            "剩余毫秒应在 (0, 30] 内：{remaining}"
        );

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(control.snapshots()[0].remaining_ms, 0, "过期后应饱和为 0");
    }

    #[test]
    fn ws_pending_is_capped_and_rejects_when_full() {
        let control = WsInterceptControl::new(2);
        let ids: Vec<RequestId> = (0..3).map(|_| Uuid::new_v4()).collect();
        let pause = |id: RequestId| {
            let (sender, _receiver) = oneshot::channel();
            control.pause(
                Uuid::new_v4(),
                id,
                frame(b"x"),
                sender,
                Duration::from_secs(30),
            )
        };

        assert!(pause(ids[0]).is_some());
        assert!(pause(ids[1]).is_some());
        // 满员后第 3 条直接返回 None，调用方按原样转发。
        assert!(pause(ids[2]).is_none());
        assert_eq!(control.snapshots().len(), 2);

        control.drop_pending(ids[0]);
        assert!(pause(ids[2]).is_some(), "释放一条后应能再次暂停");
    }
}
