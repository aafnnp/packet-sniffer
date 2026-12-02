//! 上游连接：明文 TCP 与 TLS 统一成一个流类型，并按 ALPN 协商结果提供 HTTP/1.1 或 HTTP/2 客户端。

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use common::types::{
    BodyState, CapturedExchange, CapturedRequest, CapturedResponse, EngineEvent, Origin,
    RequestEdit, RequestId, Scheme,
};
use http::header::{HeaderValue, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
use http::{Request, Response, Version};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::client::conn::http2 as client_http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::mitm::tls;
use crate::protocol::body::{BodyRecorder, RecordingBody};
use crate::protocol::http1;
use crate::proxy::pool;
use crate::{EngineError, ProxyBody, ProxyContext, Result};

/// 发给上游的请求体：统一装箱后，live 流式与编辑后的内存 body 共用同一条发送路径。
pub(crate) type UpstreamRequestBody = ProxyBody;

/// 与上游实际使用的 HTTP 协议版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpstreamProtocol {
    Http1,
    Http2,
}

impl UpstreamProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http1 => "HTTP/1.1",
            Self::Http2 => "HTTP/2.0",
        }
    }
}

/// 上游请求发送端：把 h1 / h2 两种 `SendRequest` 包成同一个接口。
pub(crate) enum UpstreamSender {
    Http1(client_http1::SendRequest<UpstreamRequestBody>),
    Http2(client_http2::SendRequest<UpstreamRequestBody>),
}

impl UpstreamSender {
    pub async fn send_request(
        &mut self,
        request: http::Request<UpstreamRequestBody>,
    ) -> Result<http::Response<Incoming>> {
        match self {
            Self::Http1(sender) => sender.send_request(request).await,
            Self::Http2(sender) => sender.send_request(request).await,
        }
        .map_err(EngineError::Http)
    }

    /// 是否还能再开一条流：只有 HTTP/2 连接支持多路复用。
    pub fn is_reusable(&self) -> bool {
        match self {
            Self::Http1(_) => false,
            Self::Http2(sender) => !sender.is_closed() && sender.is_ready(),
        }
    }

    /// 复制一个发送端，用于在同一条 HTTP/2 连接上再开一条流。
    pub fn reuse(&self) -> Option<Self> {
        match self {
            Self::Http1(_) => None,
            Self::Http2(sender) if !sender.is_closed() && sender.is_ready() => {
                Some(Self::Http2(sender.clone()))
            }
            Self::Http2(_) => None,
        }
    }
}

/// 到上游站点的连接，可能是明文也可能是 TLS。
#[derive(Debug)]
pub enum UpstreamStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl UpstreamStream {
    /// TLS 协商出的 ALPN；明文连接恒为 `None`。
    fn alpn_protocol(&self) -> Option<&[u8]> {
        match self {
            UpstreamStream::Plain(_) => None,
            UpstreamStream::Tls(stream) => stream.get_ref().1.alpn_protocol(),
        }
    }
}

impl AsyncRead for UpstreamStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            UpstreamStream::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            UpstreamStream::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for UpstreamStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            UpstreamStream::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            UpstreamStream::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            UpstreamStream::Plain(stream) => Pin::new(stream).poll_flush(cx),
            UpstreamStream::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            UpstreamStream::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            UpstreamStream::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// 建立到上游站点的连接。
pub async fn connect(
    host: &str,
    port: u16,
    use_tls: bool,
    timeout: Duration,
    client_config: std::sync::Arc<rustls::ClientConfig>,
) -> Result<UpstreamStream> {
    let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| EngineError::Other(format!("连接 {host}:{port} 超时")))??;
    tcp.set_nodelay(true).ok();

    if !use_tls {
        return Ok(UpstreamStream::Plain(tcp));
    }

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| EngineError::InvalidServerName(host.to_string()))?;
    let connector = TlsConnector::from(client_config);
    let stream = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| EngineError::Other(format!("与 {host}:{port} 完成 TLS 握手超时")))?
        .map_err(|err| EngineError::Other(format!("与 {host}:{port} 的 TLS 握手失败：{err}")))?;

    Ok(UpstreamStream::Tls(Box::new(stream)))
}

/// 依据 ALPN 协商结果建立上游 HTTP 客户端，并在后台驱动连接任务。
///
/// 返回实际协议版本：调用方据此决定请求用 origin-form 还是完整 URI、版本号写 h1 还是 h2。
pub(crate) async fn handshake(
    stream: UpstreamStream,
) -> Result<(UpstreamSender, UpstreamProtocol)> {
    let protocol = if tls::is_http2(stream.alpn_protocol()) {
        UpstreamProtocol::Http2
    } else {
        UpstreamProtocol::Http1
    };

    let io = TokioIo::new(stream);
    match protocol {
        UpstreamProtocol::Http2 => {
            let (sender, connection) = client_http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(EngineError::Http)?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    debug!(error = %err, "上游 HTTP/2 连接关闭");
                }
            });
            Ok((UpstreamSender::Http2(sender), protocol))
        }
        UpstreamProtocol::Http1 => {
            let (sender, connection) = client_http1::handshake(io)
                .await
                .map_err(EngineError::Http)?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    debug!(error = %err, "上游连接关闭");
                }
            });
            Ok((UpstreamSender::Http1(sender), protocol))
        }
    }
}

/// 请求体的来源：live 转发保持首部原样，编辑后的请求由调用方重新生成长度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyMode {
    /// 沿用原始首部（含 content-length），body 边转发边录。
    LiveStream,
    /// 剔除 content-length / transfer-encoding，由 hyper 按实际 body 重新生成。
    Edited,
}

pub(crate) struct UpstreamRequestSpec {
    pub method: http::Method,
    /// 唯一权威：scheme / host / port / path 都从这里解析。
    pub url: String,
    /// live 路径直接携带原始 `HeaderMap`，避免经过有损的字符串往返。
    pub headers: http::HeaderMap,
    pub body: ProxyBody,
    pub body_mode: BodyMode,
}

/// 上游响应与本次连接的发送端。`sender` 必须活到响应体 EOF。
pub(crate) struct UpstreamResponse {
    pub response: Response<Incoming>,
    pub protocol: UpstreamProtocol,
    /// h2 下提前丢弃会触发 GOAWAY，h1 没有池化副本；不能把保活寄托在池条目上。
    pub sender: UpstreamSender,
    /// 实际发给上游的首部，重放据此记录真实请求。
    pub headers: http::HeaderMap,
}

/// 唯一的上游发送入口：live 转发、重放与断点改包都走这里。
///
/// 池键、TLS SNI、`Host` / `:authority` 全部由 `spec.url` 解析结果重算，调用方不单独传目标。
pub(crate) async fn send_upstream(
    ctx: &ProxyContext,
    spec: UpstreamRequestSpec,
) -> Result<UpstreamResponse> {
    let uri: http::Uri = spec
        .url
        .parse()
        .map_err(|err| EngineError::Other(format!("无效的 URL {}：{err}", spec.url)))?;
    let target = http1::resolve_target(&uri, &http::HeaderMap::new(), Scheme::Http, None)?;

    let pool_key = pool::PoolKey::new(
        target.host.clone(),
        target.port,
        target.scheme == Scheme::Https,
    );
    let (mut sender, protocol) = match ctx.pool.acquire(&pool_key) {
        // 复用已有的 HTTP/2 连接：同一连接上再开一条流。
        Some(sender) => (sender, UpstreamProtocol::Http2),
        None => {
            let stream = connect(
                &target.host,
                target.port,
                target.scheme == Scheme::Https,
                ctx.config.connect_timeout,
                ctx.tls_client.clone(),
            )
            .await?;
            let (sender, protocol) = handshake(stream).await?;
            // 只有 HTTP/2 连接可以留在池里给后续请求复用。
            if let Some(pooled) = sender.reuse() {
                ctx.pool.store(pool_key, pooled);
            }
            (sender, protocol)
        }
    };

    let mut headers = http1::filter_headers(&spec.headers);
    if matches!(spec.body_mode, BodyMode::Edited) {
        headers.remove(CONTENT_LENGTH);
        headers.remove(TRANSFER_ENCODING);
    }
    let (upstream_uri, upstream_version) = match protocol {
        UpstreamProtocol::Http1 => {
            // h1 上游需要 Host：HTTP/2 客户端不发该首部，隧道内的 Host 也可能与真实目标不一致。
            if let Ok(value) = HeaderValue::from_str(&target.authority()) {
                headers.insert(HOST, value);
            }
            (target.path.clone(), Version::HTTP_11)
        }
        UpstreamProtocol::Http2 => {
            // HTTP/2 用 `:authority` 表达目标，Host 首部多余且可能与 URI 冲突。
            headers.remove(HOST);
            (target.url.clone(), Version::HTTP_2)
        }
    };

    let mut request = Request::builder()
        .method(spec.method)
        .uri(upstream_uri)
        .version(upstream_version)
        .body(spec.body)?;
    *request.headers_mut() = headers;
    let sent_headers = request.headers().clone();

    let response = sender.send_request(request).await?;
    Ok(UpstreamResponse {
        response,
        protocol,
        sender,
        headers: sent_headers,
    })
}

/// 重放一条历史请求：用编辑后的 body 走同一条发送路径，且不经过规则引擎。
///
/// 响应体读完后才落库并返回 id，因此调用方拿到 id 时记录已是终态。
pub(crate) async fn replay(ctx: &ProxyContext, edit: RequestEdit) -> Result<RequestId> {
    if !edit.allow_incomplete {
        match edit.body_state {
            BodyState::Complete => {}
            BodyState::Truncated => return Err(EngineError::IncompleteBody("截断")),
            BodyState::Missing => return Err(EngineError::IncompleteBody("未录完")),
        }
    }

    let method = http::Method::from_bytes(edit.method.as_bytes())
        .map_err(|err| EngineError::Other(format!("无效的请求方法 {}：{err}", edit.method)))?;
    for header in &edit.headers {
        http::header::HeaderName::from_bytes(header.name.trim().as_bytes())
            .map_err(|err| EngineError::Other(format!("无效的首部名称 {}：{err}", header.name)))?;
        http::header::HeaderValue::from_str(&header.value)
            .map_err(|err| EngineError::Other(format!("无效的首部值 {}：{err}", header.value)))?;
    }

    let uri: http::Uri = edit
        .url
        .parse()
        .map_err(|err| EngineError::Other(format!("无效的 URL {}：{err}", edit.url)))?;
    let target = http1::resolve_target(&uri, &http::HeaderMap::new(), Scheme::Http, None)?;

    let limit = ctx.config.max_body_bytes;
    let (recorded_body, body_truncated) = if edit.body.len() > limit {
        (edit.body[..limit].to_vec(), true)
    } else {
        (edit.body.clone(), false)
    };
    let mut captured_request = CapturedRequest {
        id: Uuid::new_v4(),
        origin: Origin::Replay,
        scheme: target.scheme,
        method: method.as_str().to_string(),
        url: target.url.clone(),
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        version: "HTTP/1.1".to_string(),
        headers: edit.headers.clone(),
        body: recorded_body,
        body_truncated,
        body_complete: true,
        started_at: Utc::now(),
    };
    let id = captured_request.id;
    let clock = Instant::now();
    ctx.store.upsert(CapturedExchange {
        request: captured_request.clone(),
        response: None,
        error: None,
        duration_ms: 0,
        completed_at: None,
    });
    ctx.emit(EngineEvent::RequestStarted {
        request: captured_request.clone(),
    });

    let spec = UpstreamRequestSpec {
        method,
        url: target.url,
        headers: http1::headers_to_map(&edit.headers),
        body: Full::new(Bytes::from(edit.body))
            .map_err(|never| -> crate::BoxError { match never {} })
            .boxed(),
        body_mode: BodyMode::Edited,
    };
    let UpstreamResponse {
        response,
        sender,
        headers,
        ..
    } = match send_upstream(ctx, spec).await {
        Ok(sent) => sent,
        Err(err) => {
            replay_failure(ctx, captured_request, clock, err.to_string());
            return Err(err);
        }
    };
    // 记录上游实际收到的首部：Edited 模式会剔除 hop-by-hop 与 content-length，并重算 Host。
    captured_request.headers = http1::header_map_to_headers(&headers);
    // 发送端要活到响应体读完：HTTP/2 下提前丢弃会触发 GOAWAY 并可能截断 body。
    let _sender = sender;

    let (response_parts, response_body) = response.into_parts();
    let (recorder, _done) = BodyRecorder::new(limit);
    let mut body: ProxyBody = RecordingBody::new(response_body, recorder.clone())
        .map_err(|err| -> crate::BoxError { Box::new(err) })
        .boxed();
    let drain = async {
        while let Some(frame) = body.frame().await {
            frame?;
        }
        Ok::<(), crate::BoxError>(())
    };
    match tokio::time::timeout(ctx.config.body_idle_timeout, drain).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            replay_failure(ctx, captured_request, clock, err.to_string());
            return Err(EngineError::Other(format!("读取重放响应失败：{err}")));
        }
        Err(_) => warn!("重放响应体读取超时，按已录部分落库"),
    }

    let snapshot = recorder.snapshot();
    let captured_response = CapturedResponse {
        status: response_parts.status.as_u16(),
        status_text: http1::status_text(response_parts.status),
        version: http1::version_to_string(response_parts.version),
        headers: http1::header_map_to_headers(&response_parts.headers),
        body: snapshot.bytes,
        body_truncated: snapshot.truncated,
        body_complete: snapshot.finished,
        trailers: snapshot.trailers,
        received_at: Utc::now(),
    };
    let exchange = CapturedExchange {
        request: captured_request,
        response: Some(captured_response),
        error: None,
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
    };
    ctx.store.upsert(exchange.clone());
    ctx.emit(EngineEvent::RequestCompleted { exchange });
    Ok(id)
}

fn replay_failure(ctx: &ProxyContext, request: CapturedRequest, clock: Instant, error: String) {
    let exchange = CapturedExchange {
        request,
        response: None,
        error: Some(error),
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
    };
    ctx.store.upsert(exchange.clone());
    ctx.emit(EngineEvent::RequestCompleted { exchange });
}
