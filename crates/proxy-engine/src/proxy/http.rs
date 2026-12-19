//! 请求转发：抓取请求 / 响应并推送给 UI，同时保证转发语义不变。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use chrono::Utc;
use common::types::{
    BodyState, CapturedExchange, CapturedRequest, CapturedResponse, EngineEvent, InterceptDecision,
    LogLevel, Origin, RequestEdit, Scheme,
};
use http::header::{HeaderName, HeaderValue, CONTENT_LENGTH, TRANSFER_ENCODING};
use http::{Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use tokio::sync::oneshot;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::protocol::body::{BodyRecorder, PrefixedBody, RecordingBody};
use crate::protocol::http1::{self, RequestTarget};
use crate::proxy::upstream;
use crate::rules::{self, RuleAction};
use crate::{BoxError, EngineError, ProxyBody, ProxyContext, Result};

/// 处理一个普通 HTTP 请求（代理 absolute-form 或 MITM 后的 origin-form）。
pub(crate) async fn handle(
    ctx: Arc<ProxyContext>,
    scheme: Scheme,
    tunnel_authority: Option<String>,
    req: Request<Incoming>,
) -> Response<ProxyBody> {
    if crate::proxy::websocket::is_upgrade_request(&req) {
        return crate::proxy::websocket::handle_upgrade(ctx, scheme, tunnel_authority, req).await;
    }
    match forward(ctx, scheme, tunnel_authority, req).await {
        Ok(response) => response,
        Err(err) => {
            warn!(error = %err, "请求转发失败");
            error_response(StatusCode::BAD_GATEWAY, &format!("代理转发失败：{err}"))
        }
    }
}

async fn forward(
    ctx: Arc<ProxyContext>,
    scheme: Scheme,
    tunnel_authority: Option<String>,
    req: Request<Incoming>,
) -> Result<Response<ProxyBody>> {
    let started_at = Utc::now();
    let clock = Instant::now();

    let (parts, body) = req.into_parts();
    let client_version = parts.version;
    let target = http1::resolve_target(
        &parts.uri,
        &parts.headers,
        scheme,
        tunnel_authority.as_deref(),
    )?;

    // 目标就是代理自己（例如浏览器直接打开了代理端口）：返回内置状态页。
    // 否则会把自己再当成上游转发，形成无限递归并最终全部 502。
    if is_self_target(&target, ctx.listen_addr()) {
        return Ok(self_request_response(&target.path));
    }

    let (request_recorder, _request_done) = BodyRecorder::new(ctx.config.max_body_bytes);

    let mut captured_request = CapturedRequest {
        id: Uuid::new_v4(),
        origin: Origin::Live,
        scheme: target.scheme,
        method: parts.method.as_str().to_string(),
        url: target.url.clone(),
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        version: http1::version_to_string(parts.version),
        headers: http1::header_map_to_headers(&parts.headers),
        body: Vec::new(),
        body_truncated: false,
        body_complete: false,
        started_at,
    };
    ctx.emit(EngineEvent::RequestStarted {
        request: captured_request.clone(),
    });

    let matched = rules::matching(&ctx.config.rules, &captured_request);
    if let Some(rule) = rules::terminal(&matched) {
        return short_circuit(
            &ctx,
            rule,
            &matched,
            captured_request,
            clock,
            client_version,
        );
    }

    let mut upstream_headers = http1::filter_headers(&parts.headers);
    for rule in &matched {
        if let RuleAction::AddRequestHeader { name, value } = &rule.action {
            apply_header(&mut upstream_headers, name, value, "请求头规则");
        }
    }

    // 默认按原请求流式转发；断点命中时可能换成预读结果或编辑后的内容。
    let mut send_method = parts.method.clone();
    let mut send_url = target.url.clone();
    let mut send_headers = upstream_headers;
    let mut send_body: Option<ProxyBody> = None;
    let mut body_mode = upstream::BodyMode::LiveStream;
    let mut stream = Some(body);

    if ctx.intercept.matches(&captured_request) {
        match intercept_skip_reason(&parts.headers, ctx.config.max_body_bytes) {
            Some(reason) => ctx.log(
                LogLevel::Info,
                format!(
                    "断点跳过 {} {}：{reason}",
                    captured_request.method, captured_request.url
                ),
            ),
            None => match ctx.intercept.reserve_slot() {
                None => ctx.log(
                    LogLevel::Info,
                    format!(
                        "断点跳过 {} {}：暂停队列已满",
                        captured_request.method, captured_request.url
                    ),
                ),
                Some(mut guard) => {
                    let Some(body) = stream.as_mut() else {
                        record_failure(
                            &ctx,
                            captured_request,
                            &request_recorder,
                            clock,
                            "内部错误：请求体已在上游转发前被消费".to_string(),
                        );
                        return Err(EngineError::Other(
                            "内部错误：请求体已在上游转发前被消费".to_string(),
                        ));
                    };
                    let pre = match pre_read_body(&ctx, body).await {
                        Ok(pre) => pre,
                        Err(err) => {
                            record_failure(
                                &ctx,
                                captured_request,
                                &request_recorder,
                                clock,
                                format!("断点预读请求体失败：{err}"),
                            );
                            return Err(EngineError::Other(format!("读取请求体失败：{err}")));
                        }
                    };

                    match pre {
                        PreRead::Interrupted { prefix, reason } => {
                            // 预读超时或开关关闭：释放槽位，前缀与剩余流链接后按原请求转发。
                            drop(guard);
                            ctx.log(
                                LogLevel::Info,
                                format!(
                                    "断点{reason}，按原请求转发 {} {}",
                                    captured_request.method, captured_request.url
                                ),
                            );
                            request_recorder.record(&prefix);
                            let Some(stream) = stream.take() else {
                                record_failure(
                                    &ctx,
                                    captured_request,
                                    &request_recorder,
                                    clock,
                                    "内部错误：请求体已在上游转发前被消费".to_string(),
                                );
                                return Err(EngineError::Other(
                                    "内部错误：请求体已在上游转发前被消费".to_string(),
                                ));
                            };
                            let rest: ProxyBody =
                                RecordingBody::new(stream, request_recorder.clone())
                                    .map_err(|err| -> BoxError { Box::new(err) })
                                    .boxed();
                            send_body = Some(PrefixedBody::new(prefix, rest).boxed());
                            // 字节与 content-length 都没变，保留原始长度标记。
                            body_mode = upstream::BodyMode::LiveStream;
                        }
                        PreRead::Complete(bytes) => {
                            let snapshot = Arc::new(CapturedRequest {
                                body: bytes.to_vec(),
                                body_truncated: false,
                                body_complete: true,
                                // 暂停中的请求在 UI 里标记为断点来源；超时放行时仍按原请求入库。
                                origin: Origin::Intercept,
                                ..captured_request.clone()
                            });
                            let (sender, receiver) = oneshot::channel();
                            let deadline = guard.publish(snapshot.clone(), sender);

                            // D18：写入 pending 后复查开关，已关闭就直接放行，不产生暂停事件。
                            let mut timed_out = false;
                            let decision = if ctx.intercept.enabled() {
                                // 来源从 Live 改为断点，按 id 覆盖列表里的旧记录。
                                ctx.emit(EngineEvent::RequestStarted {
                                    request: (*snapshot).clone(),
                                });
                                ctx.emit(EngineEvent::InterceptPaused {
                                    id: snapshot.id,
                                    summary: snapshot.summary(),
                                });
                                // 与 PendingSnapshot.remaining 共用同一个截止时间。
                                match tokio::time::timeout_at(deadline.into(), receiver).await {
                                    Ok(Ok(decision)) => Some(decision),
                                    // drain 丢弃发送端：放行事件由关闭开关的路径统一发出。
                                    Ok(Err(_)) => None,
                                    Err(_) => {
                                        timed_out = true;
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            drop(guard);

                            if decision.is_some() || timed_out {
                                ctx.emit(EngineEvent::InterceptResolved { id: snapshot.id });
                            }
                            if timed_out {
                                ctx.log(
                                    LogLevel::Info,
                                    format!(
                                        "断点等待超时，按原请求转发 {} {}",
                                        captured_request.method, captured_request.url
                                    ),
                                );
                            }

                            match decision {
                                Some(InterceptDecision::Continue(edit)) => {
                                    match prepare_continue(
                                        &matched,
                                        &mut captured_request,
                                        edit,
                                        &request_recorder,
                                    ) {
                                        Ok(prepared) => {
                                            send_method = prepared.method;
                                            send_url = prepared.url;
                                            send_headers = prepared.headers;
                                            send_body = Some(prepared.body);
                                            body_mode = upstream::BodyMode::Edited;
                                        }
                                        Err(message) => {
                                            captured_request.origin = Origin::Intercept;
                                            record_failure(
                                                &ctx,
                                                captured_request,
                                                &request_recorder,
                                                clock,
                                                message.clone(),
                                            );
                                            return Err(EngineError::Other(message));
                                        }
                                    }
                                }
                                Some(InterceptDecision::Respond {
                                    status,
                                    headers,
                                    body,
                                }) => {
                                    captured_request.origin = Origin::Intercept;
                                    captured_request.body = bytes.to_vec();
                                    captured_request.body_truncated = false;
                                    captured_request.body_complete = true;
                                    let mut headers = respond_headers(headers);
                                    apply_response_rules(&mut headers, &matched);
                                    let status = respond_status(&ctx, status);
                                    // 204/304/HEAD 在线上没有 body，落库保持一致。
                                    let body = if status == StatusCode::NO_CONTENT
                                        || status == StatusCode::NOT_MODIFIED
                                        || captured_request.method.eq_ignore_ascii_case("HEAD")
                                    {
                                        Bytes::new()
                                    } else {
                                        Bytes::from(body)
                                    };
                                    return Ok(synthetic_response(
                                        &ctx,
                                        captured_request,
                                        status,
                                        headers,
                                        body,
                                        client_version,
                                        clock,
                                    ));
                                }
                                Some(InterceptDecision::Abort) => {
                                    captured_request.origin = Origin::Intercept;
                                    captured_request.body = bytes.to_vec();
                                    captured_request.body_truncated = false;
                                    captured_request.body_complete = true;
                                    let mut headers = http::HeaderMap::new();
                                    apply_header(
                                        &mut headers,
                                        "content-type",
                                        "text/plain; charset=utf-8",
                                        "断点中止",
                                    );
                                    apply_header(
                                        &mut headers,
                                        "x-packet-sniffer-intercept",
                                        "abort",
                                        "断点中止",
                                    );
                                    apply_response_rules(&mut headers, &matched);
                                    return Ok(synthetic_response(
                                        &ctx,
                                        captured_request,
                                        StatusCode::BAD_GATEWAY,
                                        headers,
                                        Bytes::from_static(b"Aborted by intercept\n"),
                                        client_version,
                                        clock,
                                    ));
                                }
                                None => {
                                    // 超时、关闭或 drain：用预读到的完整 body 按原请求转发。
                                    request_recorder.record(&bytes);
                                    request_recorder.finish();
                                    send_body =
                                        Some(Full::new(bytes).map_err(infallible_to_box).boxed());
                                    body_mode = upstream::BodyMode::Edited;
                                }
                            }
                        }
                    }
                }
            },
        }
    }

    let body = match send_body {
        Some(body) => body,
        None => {
            let stream = stream.take().ok_or_else(|| {
                EngineError::Other("内部错误：请求体已在上游转发前被消费".to_string())
            })?;
            RecordingBody::new(stream, request_recorder.clone())
                .map_err(|err| -> BoxError { Box::new(err) })
                .boxed()
        }
    };

    let spec = upstream::UpstreamRequestSpec {
        method: send_method,
        url: send_url,
        headers: send_headers,
        body,
        body_mode,
    };

    let upstream::UpstreamResponse {
        response,
        protocol: upstream_protocol,
        sender,
        ..
    } = match upstream::send_upstream(&ctx, spec).await {
        Ok(sent) => sent,
        Err(err) => {
            record_failure(
                &ctx,
                captured_request,
                &request_recorder,
                clock,
                err.to_string(),
            );
            return Err(err);
        }
    };

    debug!(
        host = %target.host,
        protocol = upstream_protocol.as_str(),
        "上游连接已建立"
    );

    let (response_parts, response_body) = response.into_parts();
    let (response_recorder, mut response_done) = BodyRecorder::new(ctx.config.max_body_bytes);
    let tapped_body: ProxyBody = RecordingBody::new(response_body, response_recorder.clone())
        .map_err(|err| -> BoxError { Box::new(err) })
        .boxed();

    let mut client_response = Response::builder()
        .status(response_parts.status)
        // 对客户端而言响应就是它协商到的版本（h2 客户端收到 h2 响应）。
        .version(client_version)
        .body(tapped_body)?;
    let mut response_headers = http1::filter_headers(&response_parts.headers);
    apply_response_rules(&mut response_headers, &matched);
    *client_response.headers_mut() = response_headers;

    let request_snapshot = request_recorder.snapshot();
    captured_request.body = request_snapshot.bytes;
    captured_request.body_truncated = request_snapshot.truncated;
    captured_request.body_complete = request_snapshot.finished;

    let status = response_parts.status;
    let response_version = http1::version_to_string(response_parts.version);
    let response_headers = http1::header_map_to_headers(&response_parts.headers);
    let duration_ms = clock.elapsed().as_millis() as u64;
    let idle_timeout = ctx.config.body_idle_timeout;

    // 响应体仍在向客户端流动，等它读完（或超时）后再把完整记录入库并通知 UI。
    let capture_ctx = ctx.clone();
    tokio::spawn(async move {
        // 发送端要活到响应体读完：HTTP/2 下提前丢弃会触发 GOAWAY 并可能截断 body。
        let _sender = sender;
        let _ = tokio::time::timeout(idle_timeout, &mut response_done).await;
        let snapshot = response_recorder.snapshot();

        let captured_response = CapturedResponse {
            status: status.as_u16(),
            status_text: http1::status_text(status),
            version: response_version,
            headers: response_headers,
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
            duration_ms,
            completed_at: Some(Utc::now()),
            websocket_frames: Vec::new(),
        };
        capture_ctx.store.upsert(exchange.clone());
        capture_ctx.emit(EngineEvent::RequestCompleted { exchange });
    });

    Ok(client_response)
}

/// 连接或握手失败时也要落库并通知 UI，避免请求永远停在“进行中”。
fn record_failure(
    ctx: &ProxyContext,
    mut request: CapturedRequest,
    recorder: &BodyRecorder,
    clock: Instant,
    error: String,
) {
    let snapshot = recorder.snapshot();
    request.body = snapshot.bytes;
    request.body_truncated = snapshot.truncated;
    request.body_complete = snapshot.finished;

    let exchange = CapturedExchange {
        request,
        response: None,
        error: Some(error),
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames: Vec::new(),
    };
    ctx.store.upsert(exchange.clone());
    ctx.emit(EngineEvent::RequestCompleted { exchange });
}

/// 只有「确定超过抓取上限」的请求体才直接跳过断点（content-length 可解析且大于上限）。
/// 其余情况——分块编码、HTTP/2 无 content-length、无法解析的长度——都交给 `pre_read_body`
/// 读到上限再决定：未超限进断点改包，超出则放行并继续流式转发。
fn intercept_skip_reason(headers: &http::HeaderMap, max_body_bytes: usize) -> Option<&'static str> {
    match headers.get(CONTENT_LENGTH) {
        Some(value) => match value
            .to_str()
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            Some(length) if length > max_body_bytes as u64 => Some("请求体超过抓取上限"),
            _ => None,
        },
        None => None,
    }
}

enum PreRead {
    Complete(Bytes),
    /// 预读被时限或开关打断，已读前缀需要与剩余流链接后按原请求转发。
    Interrupted {
        prefix: Bytes,
        reason: &'static str,
    },
}

/// 逐帧预读请求体：不能用 `collect()`，超时或关闭时要保住剩余流的所有权。
async fn pre_read_body(
    ctx: &ProxyContext,
    body: &mut Incoming,
) -> std::result::Result<PreRead, String> {
    let deadline = tokio::time::Instant::now() + ctx.config.pre_read_timeout;
    let mut buffer = BytesMut::new();
    loop {
        if !ctx.intercept.enabled() {
            return Ok(PreRead::Interrupted {
                prefix: buffer.freeze(),
                reason: "开关已关闭",
            });
        }
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Err(_) => {
                return Ok(PreRead::Interrupted {
                    prefix: buffer.freeze(),
                    reason: "预读超时",
                })
            }
            Ok(None) => return Ok(PreRead::Complete(buffer.freeze())),
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    buffer.extend_from_slice(data);
                }
                // h2 不会用声明的 content-length 约束 DATA 帧，只能自己设上限。
                if buffer.len() > ctx.config.max_body_bytes {
                    return Ok(PreRead::Interrupted {
                        prefix: buffer.freeze(),
                        reason: "请求体超过抓取上限",
                    });
                }
            }
            Ok(Some(Err(err))) => return Err(err.to_string()),
        }
    }
}

struct PreparedContinue {
    method: http::Method,
    url: String,
    headers: http::HeaderMap,
    body: ProxyBody,
}

/// 校验并落地用户的编辑：先录制编辑后的 body，失败路径也能留下真实请求。
/// `captured` 就地改写，调用方无需再 clone 一份原始请求。
fn prepare_continue(
    matched: &[&rules::Rule],
    captured: &mut CapturedRequest,
    edit: RequestEdit,
    request_recorder: &BodyRecorder,
) -> std::result::Result<PreparedContinue, String> {
    if !edit.allow_incomplete {
        match edit.body_state {
            BodyState::Complete => {}
            BodyState::Truncated => {
                return Err("请求体被截断，无法直接放行；请先确认编辑后的 body".into())
            }
            BodyState::Missing => {
                return Err("请求体未录完，无法直接放行；请先确认编辑后的 body".into())
            }
        }
    }

    // 校验失败也要留下用户确认过的 body，先录制再解析其余字段。
    request_recorder.record(&edit.body);
    request_recorder.finish();

    let method = http::Method::from_bytes(edit.method.trim().as_bytes())
        .map_err(|err| format!("无效的请求方法 {}：{err}", edit.method))?;

    let mut headers = http::HeaderMap::new();
    for header in &edit.headers {
        let name = HeaderName::from_bytes(header.name.trim().as_bytes())
            .map_err(|err| format!("无效的首部名称 {}：{err}", header.name))?;
        let value = HeaderValue::from_str(&header.value)
            .map_err(|err| format!("无效的首部值 {}：{err}", header.value))?;
        headers.append(name, value);
    }
    let target = http1::resolve_edited_url(&edit.url)?;

    let mut headers = http1::filter_headers(&headers);
    // 编辑后的 body 由 hyper 重新计算长度，旧的长度与分块标记必须清掉。
    headers.remove(CONTENT_LENGTH);
    headers.remove(TRANSFER_ENCODING);
    for rule in matched {
        if let RuleAction::AddRequestHeader { name, value } = &rule.action {
            apply_header(&mut headers, name, value, "请求头规则");
        }
    }

    let snapshot = request_recorder.snapshot();

    captured.origin = Origin::Intercept;
    captured.method = method.as_str().to_string();
    captured.scheme = target.scheme;
    captured.url = target.url.clone();
    captured.host = target.host.clone();
    captured.port = target.port;
    captured.path = target.path.clone();
    captured.headers = http1::header_map_to_headers(&headers);
    captured.body = snapshot.bytes;
    captured.body_truncated = snapshot.truncated;
    captured.body_complete = snapshot.finished;

    Ok(PreparedContinue {
        method,
        url: target.url,
        headers,
        body: Full::new(Bytes::from(edit.body))
            .map_err(infallible_to_box)
            .boxed(),
    })
}

/// 1xx 不能作为最终响应，hyper 会改写成 500 且与落库不一致，这里直接归为 502。
fn respond_status(ctx: &ProxyContext, status: u16) -> StatusCode {
    match StatusCode::from_u16(status) {
        Ok(code) if (200..=599).contains(&status) => code,
        _ => {
            ctx.log(
                LogLevel::Warn,
                format!("断点响应状态码 {status} 无法直接返回，改用 502"),
            );
            StatusCode::BAD_GATEWAY
        }
    }
}

fn respond_headers(headers: Vec<(String, String)>) -> http::HeaderMap {
    let mut map = http::HeaderMap::new();
    for (name, value) in headers {
        apply_header(&mut map, &name, &value, "断点响应头");
    }
    // 用户可能照抄了原始长度；body 由这里决定，长度必须重算。
    map.remove(CONTENT_LENGTH);
    map.remove(TRANSFER_ENCODING);
    map
}

/// 不连上游直接回包：记录请求与合成响应，立即完成。来源由调用方决定。
fn synthetic_response(
    ctx: &ProxyContext,
    captured_request: CapturedRequest,
    status: StatusCode,
    headers: http::HeaderMap,
    body: Bytes,
    client_version: Version,
    clock: Instant,
) -> Response<ProxyBody> {
    let captured_response = CapturedResponse {
        status: status.as_u16(),
        status_text: http1::status_text(status),
        version: http1::version_to_string(client_version),
        headers: http1::header_map_to_headers(&headers),
        body: body.to_vec(),
        body_truncated: false,
        body_complete: true,
        trailers: Vec::new(),
        received_at: Utc::now(),
    };
    let exchange = CapturedExchange {
        request: captured_request,
        response: Some(captured_response),
        error: None,
        duration_ms: clock.elapsed().as_millis() as u64,
        completed_at: Some(Utc::now()),
        websocket_frames: Vec::new(),
    };
    ctx.store.upsert(exchange.clone());
    ctx.emit(EngineEvent::RequestCompleted { exchange });

    let mut response = Response::new(Full::new(body).map_err(infallible_to_box).boxed());
    *response.status_mut() = status;
    *response.version_mut() = client_version;
    *response.headers_mut() = headers;
    response
}

/// 所有返回给客户端的响应（含规则与断点合成响应）都要套用响应头规则。
fn apply_response_rules(headers: &mut http::HeaderMap, matched: &[&rules::Rule]) {
    for rule in matched {
        if let RuleAction::AddResponseHeader { name, value } = &rule.action {
            apply_header(headers, name, value, "响应头规则");
        }
    }
}

fn apply_header(headers: &mut http::HeaderMap, name: &str, value: &str, context: &str) {
    match (
        HeaderName::from_bytes(name.trim().as_bytes()),
        HeaderValue::from_str(value),
    ) {
        (Ok(name), Ok(value)) => {
            headers.insert(name, value);
        }
        _ => warn!(name, value, context, "规则中的首部名称或取值无效"),
    }
}

/// 规则要求阻止请求或直接返回模拟响应。
fn short_circuit(
    ctx: &ProxyContext,
    rule: &rules::Rule,
    matched: &[&rules::Rule],
    mut captured_request: CapturedRequest,
    clock: Instant,
    client_version: Version,
) -> Result<Response<ProxyBody>> {
    let (status, content_type, body) = match &rule.action {
        RuleAction::Block { status } => (
            *status,
            "text/plain; charset=utf-8".to_string(),
            format!("Blocked by rule: {}\n", rule.name),
        ),
        RuleAction::Mock {
            status,
            content_type,
            body,
        } => (*status, content_type.clone(), body.clone()),
        _ => unreachable!("short_circuit 只用于终止型规则"),
    };
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    captured_request.body.clear();
    captured_request.body_complete = false;
    let bytes = Bytes::from(body);

    let mut headers = http::HeaderMap::new();
    apply_header(
        &mut headers,
        "content-type",
        if content_type.is_empty() {
            "text/plain; charset=utf-8"
        } else {
            &content_type
        },
        "规则模拟响应",
    );
    apply_header(
        &mut headers,
        "x-packet-sniffer-rule",
        &rule.name,
        "规则标记",
    );
    apply_response_rules(&mut headers, matched);

    Ok(synthetic_response(
        ctx,
        captured_request,
        status_code,
        headers,
        bytes,
        client_version,
        clock,
    ))
}

/// 判断转发目标是否就是代理自身的监听地址。
pub(crate) fn is_self_target(target: &RequestTarget, listen_addr: SocketAddr) -> bool {
    if target.port != listen_addr.port() {
        return false;
    }
    match target.host.parse::<IpAddr>() {
        Ok(ip) => ip == listen_addr.ip() || ip.is_loopback() || ip.is_unspecified(),
        Err(_) => target.host.eq_ignore_ascii_case("localhost"),
    }
}

/// 代理端口被直接访问时的最小响应。
///
/// 必须拦截「请求指向自己」，否则代理会把自己当成上游，形成无限递归并全部 502。
/// 界面在桌面 GUI 里，这里只回一行纯文本，不提供任何网页。
fn self_request_response(path: &str) -> Response<ProxyBody> {
    if path.starts_with("/favicon") {
        let mut response = Response::new(empty_body());
        *response.status_mut() = StatusCode::NO_CONTENT;
        return response;
    }

    let mut response = Response::new(text_body(
        "packet-sniffer proxy is running; requests to this port are not captured.\n",
    ));
    response.headers_mut().insert(
        ::http::header::CONTENT_TYPE,
        ::http::header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// 生成带文本内容的错误响应。
pub(crate) fn error_response(status: StatusCode, message: &str) -> Response<ProxyBody> {
    let mut response = Response::new(text_body(message));
    *response.status_mut() = status;
    response
}

pub(crate) fn text_body(text: &str) -> ProxyBody {
    Full::new(Bytes::from(text.to_string()))
        .map_err(infallible_to_box)
        .boxed()
}

pub(crate) fn empty_body() -> ProxyBody {
    Full::new(Bytes::new()).map_err(infallible_to_box).boxed()
}

fn infallible_to_box(never: std::convert::Infallible) -> BoxError {
    match never {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::types::Scheme;

    fn target(host: &str, port: u16) -> RequestTarget {
        RequestTarget {
            scheme: Scheme::Http,
            host: host.to_string(),
            port,
            path: "/".to_string(),
            url: format!("http://{host}:{port}/"),
        }
    }

    #[test]
    fn detects_self_target() {
        let listen: SocketAddr = "127.0.0.1:8899".parse().unwrap();
        assert!(is_self_target(&target("127.0.0.1", 8899), listen));
        assert!(is_self_target(&target("localhost", 8899), listen));
        assert!(is_self_target(&target("0.0.0.0", 8899), listen));
        assert!(is_self_target(&target("::1", 8899), listen));
    }

    // 只跳过「确定超限」的请求体；分块/未知大小交给 pre_read_body 按上限决定。
    #[test]
    fn intercept_skips_only_definite_oversize() {
        let limit = 1024;

        let mut too_big = http::HeaderMap::new();
        too_big.insert(CONTENT_LENGTH, HeaderValue::from_static("1025"));
        assert!(
            intercept_skip_reason(&too_big, limit).is_some(),
            "确定超过抓取上限的 body 应跳过"
        );

        let mut chunked = http::HeaderMap::new();
        chunked.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        assert!(
            intercept_skip_reason(&chunked, limit).is_none(),
            "分块编码大小未知，交给预读按上限决定"
        );

        let mut unparseable = http::HeaderMap::new();
        unparseable.insert(CONTENT_LENGTH, HeaderValue::from_static("not-a-number"));
        assert!(
            intercept_skip_reason(&unparseable, limit).is_none(),
            "无法解析的长度按未知大小处理"
        );

        let mut at_limit = http::HeaderMap::new();
        at_limit.insert(CONTENT_LENGTH, HeaderValue::from_static("1024"));
        assert!(
            intercept_skip_reason(&at_limit, limit).is_none(),
            "恰好等于上限仍可暂停"
        );

        assert!(
            intercept_skip_reason(&http::HeaderMap::new(), limit).is_none(),
            "无 body 或大小未知交给预读决定"
        );
    }

    #[test]
    fn other_targets_are_not_self() {
        let listen: SocketAddr = "127.0.0.1:8899".parse().unwrap();
        assert!(!is_self_target(&target("127.0.0.1", 80), listen));
        assert!(!is_self_target(&target("example.com", 8899), listen));
        assert!(!is_self_target(&target("192.168.1.10", 8899), listen));
    }
}
