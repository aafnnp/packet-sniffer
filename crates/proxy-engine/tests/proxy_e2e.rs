//! 端到端测试：真实走一遍「客户端 → 代理 → 上游」的全链路。
//!
//! 覆盖三条路径：
//! 1. 明文 HTTP 代理（absolute-form 请求）；
//! 2. CONNECT 隧道 + MITM 解密（客户端信任代理根证书，HTTP/1.1）；
//! 3. CONNECT 隧道 + MITM 解密 + ALPN 协商出 HTTP/2（上游仍为 HTTP/1.1）。

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::types::{
    BodyState, CapturedExchange, EngineEvent, Header, InterceptDecision, Origin, RequestEdit,
    RequestId, Scheme, WsInterceptDecision,
};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use proxy_engine::protocol::websocket::{frame_bytes, read_frame};
use proxy_engine::rules::{Rule, RuleAction};
use proxy_engine::{EngineConfig, EngineError, InterceptFilter, MemoryStore, ProxyEngine};
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair};
use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("packet-sniffer-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// 启动一个明文 HTTP 上游，响应体回显请求行。
async fn spawn_plain_upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let Ok(read) = stream.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let request_line = request.lines().next().unwrap_or_default().to_string();
                let body = format!("echo:{request_line}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    addr
}

/// 启动一个使用自签 CA 的 HTTPS 上游（不声明 ALPN，因此只会协商到 HTTP/1.1）。
async fn spawn_tls_upstream() -> (SocketAddr, String) {
    spawn_tls_upstream_with_alpn(&[]).await
}

/// 启动一个按 ALPN 选择 HTTP/1.1 或 HTTP/2 的 HTTPS 上游。
///
/// 响应体回显上游实际看到的协议版本、URI 与 `TE` 首部，并附带一个尾部首部，
/// 用于验证「h2 上游 + 绝对 URI + TE: trailers + 尾部首部抓取」。
async fn spawn_tls_upstream_with_alpn(alpns: &[&[u8]]) -> (SocketAddr, String) {
    let (addr, pem, _accepted) = spawn_tls_upstream_counting(alpns).await;
    (addr, pem)
}

/// 生成一套测试用 TLS 身份：自签 CA、`localhost` 叶证书与给定 ALPN。
fn tls_upstream_identity(alpns: &[&[u8]]) -> (rustls::ServerConfig, String) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name = DistinguishedName::new();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Test Upstream CA");
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    leaf_params.distinguished_name = DistinguishedName::new();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    let leaf = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

    let mut server_config = rustls::ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        )
        .unwrap();
    server_config.alpn_protocols = alpns.iter().map(|alpn| alpn.to_vec()).collect();
    (server_config, ca_cert.pem())
}

/// 同上，但额外返回上游累计接受的 TCP 连接数，用于验证连接复用。
async fn spawn_tls_upstream_counting(alpns: &[&[u8]]) -> (SocketAddr, String, Arc<AtomicUsize>) {
    let (server_config, pem) = tls_upstream_identity(alpns);
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let accepted = Arc::new(AtomicUsize::new(0));
    let accept_counter = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            accept_counter.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let http2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                let service = service_fn(|req: Request<Incoming>| async move {
                    // 回显上游实际看到的协议、URI 与 TE，便于断言代理的转发形态。
                    let te = req
                        .headers()
                        .get("te")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("-");
                    let summary = format!(
                        "hello from upstream; {:?}; {}; te={te}",
                        req.version(),
                        req.uri()
                    );
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("x-upstream-trailer", http::HeaderValue::from_static("ok"));
                    let body = TrailersBody {
                        data: Some(Bytes::from(summary)),
                        trailers: Some(trailers),
                    };
                    Ok::<_, std::convert::Infallible>(Response::new(body))
                });
                if http2 {
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                } else {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                }
            });
        }
    });

    (addr, pem, accepted)
}

/// 明文 HTTP 上游：读完整请求体，回显请求行、`x-edited` 首部、body 长度与前 64 字节。
async fn spawn_echo_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let service = service_fn(|req: Request<Incoming>| async move {
                    let line = format!("{} {} {:?}", req.method(), req.uri(), req.version());
                    let edited = req
                        .headers()
                        .get("x-edited")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("-")
                        .to_string();
                    let framing = format!(
                        "content-length={} transfer-encoding={}",
                        req.headers()
                            .get("content-length")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("-"),
                        req.headers()
                            .get("transfer-encoding")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("-"),
                    );
                    // 按原始字节回显，`0x80` 以上的 obs-text 不会经过字符串转换。
                    let raw = req
                        .headers()
                        .get("x-raw")
                        .map(|value| {
                            value
                                .as_bytes()
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        })
                        .unwrap_or_else(|| "-".to_string());
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    let preview =
                        String::from_utf8_lossy(&bytes[..bytes.len().min(64)]).into_owned();
                    let body = format!(
                        "line:{line}\nx-edited:{edited}\nlen:{}\nframing:{framing}\nraw:{raw}\nbody:{preview}",
                        bytes.len()
                    );
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(body))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, accepted)
}

/// 启动一个最小 WebSocket 回显上游：完成 101 握手后逐帧回显。
async fn spawn_ws_echo_upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _request = read_headers(&mut stream).await;
                let response = "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: dummy\r\n\r\n";
                let _ = stream.write_all(response.as_bytes()).await;
                loop {
                    let Ok(frame) = read_frame(&mut stream, 1 << 20).await else {
                        break;
                    };
                    let echo = frame_bytes(frame.opcode, frame.fin, false, &frame.payload);
                    if stream.write_all(&echo).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

/// TLS + ALPN h2 上游：读完整请求体后回显长度，用于验证大体积 h2 上传不被截断。
async fn spawn_h2_echo_upstream() -> (SocketAddr, String) {
    let (server_config, pem) = tls_upstream_identity(&[b"h2"]);
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(|req: Request<Incoming>| async move {
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(
                        format!("len:{}", bytes.len()),
                    ))))
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (addr, pem)
}

/// TLS + ALPN h2 上游：响应体分三段慢速流出，用于验证响应流结束后连接仍可复用。
async fn spawn_h2_slow_upstream() -> (SocketAddr, String, Arc<AtomicUsize>) {
    let (server_config, pem) = tls_upstream_identity(&[b"h2"]);
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(|_req: Request<Incoming>| async move {
                    let mut chunks = VecDeque::new();
                    for index in 0..3 {
                        chunks.push_back(Bytes::from(format!("chunk-{index};")));
                    }
                    let body = SlowBody {
                        chunks,
                        delay: None,
                        delay_for: Duration::from_millis(40),
                    };
                    Ok::<_, std::convert::Infallible>(Response::new(body))
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (addr, pem, accepted)
}

/// 按 `delay_for` 逐个产出数据块，模拟慢速流式响应。
struct SlowBody {
    chunks: VecDeque<Bytes>,
    delay: Option<Pin<Box<tokio::time::Sleep>>>,
    delay_for: Duration,
}

impl Body for SlowBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(sleep) = this.delay.as_mut() {
            match sleep.as_mut().poll(cx) {
                Poll::Ready(()) => this.delay = None,
                Poll::Pending => return Poll::Pending,
            }
        }
        let Some(chunk) = this.chunks.pop_front() else {
            return Poll::Ready(None);
        };
        if !this.chunks.is_empty() {
            this.delay = Some(Box::pin(tokio::time::sleep(this.delay_for)));
        }
        Poll::Ready(Some(Ok(Frame::data(chunk))))
    }
}

/// 通过明文代理发一个 absolute-form 请求，读完响应体。
async fn send_plain(
    proxy_addr: SocketAddr,
    method: &'static str,
    url: String,
    headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
) -> (u16, http::HeaderMap, Vec<u8>) {
    let stream = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("HTTP/1.1 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let mut builder = Request::builder().method(method).uri(url);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let request = builder.body(Full::new(Bytes::from(body))).unwrap();
    let response = sender.send_request(request).await.expect("代理请求失败");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body.to_vec())
}

/// 启动引擎并等待监听地址，返回引擎、事件流与运行任务。
async fn start_engine(
    config: EngineConfig,
) -> (
    Arc<ProxyEngine>,
    broadcast::Receiver<EngineEvent>,
    SocketAddr,
    tokio::task::JoinHandle<proxy_engine::Result<()>>,
) {
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let addr = wait_for_started(&mut events).await;
    (engine, events, addr, run)
}

async fn stop_engine(
    engine: Arc<ProxyEngine>,
    run: tokio::task::JoinHandle<proxy_engine::Result<()>>,
    dir: PathBuf,
) {
    engine.shutdown_token().cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 等待指定条数的请求进入暂停队列。
async fn wait_for_pending(engine: &ProxyEngine, count: usize) {
    let deadline = Instant::now() + IO_TIMEOUT;
    while engine.pending_intercepts().len() != count {
        assert!(
            Instant::now() < deadline,
            "等待暂停队列为 {count} 超时，当前：{:?}",
            engine.pending_intercepts()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 轮询条件成立；用于等待异步释放（断开、drain）落地。
async fn wait_for_condition(what: &str, predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + IO_TIMEOUT;
    while !predicate() {
        assert!(Instant::now() < deadline, "等待{what}超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 收集 `count` 个 `InterceptPaused` 事件，返回暂停的请求 id。
async fn collect_paused(
    events: &mut broadcast::Receiver<EngineEvent>,
    count: usize,
) -> Vec<RequestId> {
    let mut ids = Vec::new();
    while ids.len() < count {
        let event = tokio::time::timeout(IO_TIMEOUT, events.recv())
            .await
            .expect("等待断点暂停事件超时")
            .expect("事件通道已关闭");
        if let EngineEvent::InterceptPaused { id, .. } = event {
            ids.push(id);
        }
    }
    ids
}

/// 等待某个暂停 id 的解决事件。
async fn wait_for_resolved(
    events: &mut broadcast::Receiver<EngineEvent>,
    target: RequestId,
) -> bool {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(EngineEvent::InterceptResolved { id })) if id == target => return true,
            Ok(Ok(_)) => {}
            Ok(Err(_)) => panic!("事件通道已关闭"),
            Err(_) => return false,
        }
    }
}

/// 打开一条原始 TCP 连接，发出带 body 的 absolute-form POST，不等待响应。
async fn open_paused_request(
    proxy_addr: SocketAddr,
    upstream: SocketAddr,
    path: &str,
    body: &[u8],
) -> TcpStream {
    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "POST http://{upstream}{path} HTTP/1.1\r\nHost: {upstream}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream
}

/// 读取一条原始响应：头部与按 `content-length` 读取的 body。
async fn read_raw_response(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let headers = read_headers(stream).await;
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    let _ = tokio::time::timeout(IO_TIMEOUT, stream.read_exact(&mut body)).await;
    (headers, body)
}

/// 只产出一段数据与一个尾部首部的最小 body，用于验证 trailers 的抓取与转发。
#[derive(Debug)]
struct TrailersBody {
    data: Option<Bytes>,
    trailers: Option<http::HeaderMap>,
}

impl Body for TrailersBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(data) = this.data.take() {
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        if let Some(trailers) = this.trailers.take() {
            return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
        }
        Poll::Ready(None)
    }
}

/// 建立 CONNECT 隧道并与 MITM 端点完成 TLS 握手，可选声明 ALPN。
async fn connect_tunnel_tls(
    proxy_addr: SocketAddr,
    proxy_ca_path: &Path,
    authority: &str,
    alpn: Option<&[u8]>,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut raw = TcpStream::connect(proxy_addr).await.unwrap();
    let connect_request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    raw.write_all(connect_request.as_bytes()).await.unwrap();
    let response = read_headers(&mut raw).await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "CONNECT 失败：{response}"
    );

    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(proxy_ca_path).unwrap();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    if let Some(alpn) = alpn {
        config.alpn_protocols = vec![alpn.to_vec()];
    }

    TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), raw)
        .await
        .expect("MITM TLS 握手失败（代理根证书未被信任？）")
}

/// 在一条 HTTP/1.1 隧道上连续发若干个请求并读完响应体。
async fn send_sequential_requests(
    proxy_addr: SocketAddr,
    proxy_ca_path: &Path,
    authority: &str,
    count: usize,
) {
    let tls = connect_tunnel_tls(proxy_addr, proxy_ca_path, authority, None).await;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .expect("HTTP/1.1 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    for index in 0..count {
        let request = Request::builder()
            .uri(format!("/seq/{index}"))
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.expect("请求失败");
        assert_eq!(response.status(), 200);
        response.into_body().collect().await.unwrap();
    }
}

async fn wait_for_started(events: &mut broadcast::Receiver<EngineEvent>) -> SocketAddr {
    let event = tokio::time::timeout(IO_TIMEOUT, events.recv())
        .await
        .expect("等待启动事件超时")
        .expect("事件通道已关闭");
    match event {
        EngineEvent::Started { listen_addr, .. } => listen_addr.parse().expect("监听地址可解析"),
        other => panic!("首个事件应为 Started，实际为 {other:?}"),
    }
}

/// 轮询内存存储，直到出现满足条件且已录完 body 的记录。
async fn wait_for_exchange(
    store: &MemoryStore,
    predicate: impl Fn(&CapturedExchange) -> bool,
) -> CapturedExchange {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        if let Some(found) = store
            .list_all()
            .into_iter()
            .find(|exchange| exchange.is_completed() && predicate(exchange))
        {
            let body_done = found
                .response
                .as_ref()
                .map(|response| response.body_complete)
                .unwrap_or(true);
            if body_done {
                return found;
            }
        }

        assert!(
            Instant::now() < deadline,
            "等待抓取结果超时，当前记录：{:#?}",
            store.list_all()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 读取响应直到对端关闭连接。
async fn read_to_end(mut stream: impl AsyncReadExt + Unpin) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = tokio::time::timeout(IO_TIMEOUT, stream.read_to_end(&mut buffer)).await;
    buffer
}

/// 逐字节读到空行为止，避免把后续数据一起读走。
async fn read_headers(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    for _ in 0..8192 {
        match tokio::time::timeout(IO_TIMEOUT, stream.read(&mut byte)).await {
            Ok(Ok(1)) => {
                buffer.push(byte[0]);
                if buffer.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

#[tokio::test]
async fn proxies_plain_http_and_captures_exchange() {
    let upstream = spawn_plain_upstream().await;
    let dir = temp_dir("plain");

    let engine = Arc::new(
        ProxyEngine::new(
            EngineConfig::new()
                .with_port(0)
                .with_ca_dir(dir.join("certs")),
        )
        .unwrap(),
    );
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{upstream}/hello HTTP/1.1\r\nHost: {upstream}\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();

    let response = String::from_utf8_lossy(&read_to_end(client).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "代理响应异常：{response}"
    );
    assert!(
        response.contains("echo:GET /hello"),
        "响应体异常：{response}"
    );

    let exchange =
        wait_for_exchange(&store, |exchange| exchange.request.scheme == Scheme::Http).await;

    assert_eq!(exchange.request.method, "GET");
    assert_eq!(exchange.request.host, "127.0.0.1");
    assert_eq!(exchange.request.port, upstream.port());
    assert_eq!(exchange.request.path, "/hello");
    assert_eq!(exchange.request.url, format!("http://{upstream}/hello"));

    let captured = exchange.response.expect("应记录响应");
    assert_eq!(captured.status, 200);
    assert_eq!(captured.status_text, "OK");
    assert!(captured
        .header("content-type")
        .is_some_and(|value| value.starts_with("text/plain")));
    assert!(String::from_utf8_lossy(&captured.body).contains("echo:GET /hello"));

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_upstream_is_recorded_as_completed_exchange() {
    let dir = temp_dir("failed-upstream");
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);

    let engine = Arc::new(
        ProxyEngine::new(
            EngineConfig::new()
                .with_port(0)
                .with_ca_dir(dir.join("certs")),
        )
        .unwrap(),
    );
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{dead_addr}/fail HTTP/1.1\r\nHost: {dead_addr}\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let response = String::from_utf8_lossy(&read_to_end(client).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 502"),
        "连接失败应返回 502：{response}"
    );

    let exchange = wait_for_exchange(&store, |exchange| exchange.request.path == "/fail").await;
    assert!(exchange.response.is_none());
    assert!(exchange.error.is_some(), "失败请求应记录错误");
    assert!(exchange.completed_at.is_some());

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rules_mock_responses_without_upstream() {
    let dir = temp_dir("rules");
    let rule = Rule::new(
        "mock-teapot",
        RuleAction::Mock {
            status: 418,
            content_type: "text/plain; charset=utf-8".into(),
            body: "teapot from rule".into(),
        },
    )
    .with_url("/mock");

    let engine = Arc::new(
        ProxyEngine::new(
            EngineConfig::new()
                .with_port(0)
                .with_ca_dir(dir.join("certs"))
                .with_rules(vec![rule]),
        )
        .unwrap(),
    );
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            b"GET http://example.test/mock HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_to_end(client).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 418"),
        "规则响应异常：{response}"
    );
    assert!(response.contains("teapot from rule"));

    let exchange =
        wait_for_exchange(&store, |exchange| exchange.request.url.contains("/mock")).await;
    let captured = exchange.response.expect("规则响应应被记录");
    assert_eq!(captured.status, 418);
    assert_eq!(
        captured.header("x-packet-sniffer-rule"),
        Some("mock-teapot")
    );
    assert_eq!(String::from_utf8_lossy(&captured.body), "teapot from rule");

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn decrypts_https_through_connect_tunnel() {
    let (upstream, upstream_ca_pem) = spawn_tls_upstream().await;
    let dir = temp_dir("mitm");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    // 1. 建立 CONNECT 隧道
    let mut raw = TcpStream::connect(proxy_addr).await.unwrap();
    let authority = format!("localhost:{}", upstream.port());
    let connect_request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    raw.write_all(connect_request.as_bytes()).await.unwrap();
    let connect_response = read_headers(&mut raw).await;
    assert!(
        connect_response.starts_with("HTTP/1.1 200"),
        "CONNECT 失败：{connect_response}"
    );

    // 2. 信任代理根证书后与 MITM 端点握手
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(&proxy_ca_path).unwrap();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_config = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_config));
    let mut tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), raw)
        .await
        .expect("MITM TLS 握手失败（代理根证书未被信任？）");

    // 3. 隧道内发送 origin-form 请求
    tls.write_all(b"GET /secret HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_to_end(tls).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "MITM 转发响应异常：{response}"
    );
    assert!(
        response.contains("hello from upstream"),
        "响应体异常：{response}"
    );

    // 4. 校验解密后的记录已入库（上游目标取自 CONNECT，而非 Host 首部）
    let exchange =
        wait_for_exchange(&store, |exchange| exchange.request.scheme == Scheme::Https).await;

    assert_eq!(exchange.request.method, "GET");
    assert_eq!(exchange.request.host, "localhost");
    assert_eq!(exchange.request.port, upstream.port());
    assert_eq!(exchange.request.path, "/secret");
    assert_eq!(
        exchange.request.header("host").map(str::to_string),
        Some("localhost".to_string())
    );

    let captured = exchange.response.expect("应记录解密后的响应");
    assert_eq!(captured.status, 200);
    assert!(String::from_utf8_lossy(&captured.body).contains("hello from upstream"));

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 与 `decrypts_https_through_connect_tunnel` 同一条链路，但客户端经 ALPN 协商到 HTTP/2。
///
/// 代理需要按 h2 与客户端通信、按 h1 与上游通信，抓包记录里保留客户端侧的协议版本。
#[tokio::test]
async fn decrypts_http2_through_connect_tunnel() {
    let (upstream, upstream_ca_pem) = spawn_tls_upstream().await;
    let dir = temp_dir("mitm-h2");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let mut raw = TcpStream::connect(proxy_addr).await.unwrap();
    let authority = format!("localhost:{}", upstream.port());
    let connect_request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    raw.write_all(connect_request.as_bytes()).await.unwrap();
    let connect_response = read_headers(&mut raw).await;
    assert!(
        connect_response.starts_with("HTTP/1.1 200"),
        "CONNECT 失败：{connect_response}"
    );

    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(&proxy_ca_path).unwrap();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut client_config = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_config.alpn_protocols = vec![b"h2".to_vec()];
    let tls = TlsConnector::from(Arc::new(client_config))
        .connect(ServerName::try_from("localhost").unwrap(), raw)
        .await
        .expect("MITM TLS 握手失败（代理根证书未被信任？）");
    assert_eq!(
        tls.get_ref().1.alpn_protocol(),
        Some(&b"h2"[..]),
        "代理应协商出 HTTP/2"
    );

    // 隧道内用 HTTP/2 发请求，URI 必须带 scheme 与 authority。
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .expect("HTTP/2 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .uri(format!("https://localhost:{}/secret", upstream.port()))
        .header("x-captured-by", "h2-client")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.expect("HTTP/2 请求失败");
    assert_eq!(response.status(), 200);
    assert_eq!(response.version(), hyper::Version::HTTP_2);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(body.contains("hello from upstream"), "响应体异常：{body}");
    assert!(
        body.contains("HTTP/1.1"),
        "代理应把 h2 请求降级为 h1 转发，实际上游收到：{body}"
    );

    let exchange = wait_for_exchange(&store, |exchange| {
        exchange.request.scheme == Scheme::Https && exchange.request.path == "/secret"
    })
    .await;
    assert_eq!(exchange.request.version, "HTTP/2.0");
    assert_eq!(
        exchange.request.header("x-captured-by"),
        Some("h2-client"),
        "h2 首部应被记录"
    );

    let captured = exchange.response.expect("应记录解密后的响应");
    assert_eq!(captured.status, 200);
    assert_eq!(
        captured.version, "HTTP/1.1",
        "上游响应版本仍按实际收到的记录"
    );
    assert!(String::from_utf8_lossy(&captured.body).contains("hello from upstream"));

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 客户端走 HTTP/1.1，但上游声明 h2：代理应改用 h2 转发，并完整抓取尾部首部。
#[tokio::test]
async fn forwards_http2_to_upstream_and_captures_trailers() {
    let (upstream, upstream_ca_pem) = spawn_tls_upstream_with_alpn(&[b"h2"]).await;
    let dir = temp_dir("upstream-h2");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    // 客户端不声明 ALPN，因此下行是 HTTP/1.1。
    let tls = connect_tunnel_tls(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        None,
    )
    .await;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .expect("HTTP/1.1 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .uri("/secret")
        .header("host", "localhost")
        .header("te", "trailers")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.expect("请求失败");
    assert_eq!(response.status(), 200);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(body.contains("HTTP/2.0"), "上游应收到 h2 请求：{body}");
    assert!(
        body.contains("https://localhost:"),
        "h2 上游必须收到绝对 URI：{body}"
    );
    assert!(
        body.contains("te=trailers"),
        "TE: trailers 必须保留：{body}"
    );

    // HTTP/1.1 只有在响应声明 `Trailer` 时才允许携带尾部首部，因此这里只校验抓包结果。
    let exchange = wait_for_exchange(&store, |exchange| exchange.request.path == "/secret").await;
    assert_eq!(exchange.request.version, "HTTP/1.1");
    let captured = exchange.response.expect("应记录响应");
    assert_eq!(
        captured.version, "HTTP/2.0",
        "响应版本应反映上游实际使用的协议"
    );
    assert!(
        captured.trailers.iter().any(|header| header
            .name
            .eq_ignore_ascii_case("x-upstream-trailer")
            && header.value == "ok"),
        "抓包应记录尾部首部：{:?}",
        captured.trailers
    );

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 连续请求同一个 h2 上游时应复用连接：上游只应看到一次 TCP 建连。
#[tokio::test]
async fn reuses_http2_upstream_connection() {
    let (upstream, upstream_ca_pem, accepted) = spawn_tls_upstream_counting(&[b"h2"]).await;
    let dir = temp_dir("pool-on");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    send_sequential_requests(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        3,
    )
    .await;

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "连续请求应复用同一条 HTTP/2 上游连接"
    );

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 连接池关闭时，每个请求都会新建上游连接。
#[tokio::test]
async fn opens_a_connection_per_request_without_pool() {
    let (upstream, upstream_ca_pem, accepted) = spawn_tls_upstream_counting(&[b"h2"]).await;
    let dir = temp_dir("pool-off");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path))
        .with_upstream_pool(Duration::from_secs(90), 0);
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    send_sequential_requests(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        3,
    )
    .await;

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        3,
        "关闭连接池后每个请求都应新建上游连接"
    );

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 空闲超过池的回收时间后，下一次请求会重新建连。
#[tokio::test]
async fn expires_idle_http2_upstream_connection() {
    let (upstream, upstream_ca_pem, accepted) = spawn_tls_upstream_counting(&[b"h2"]).await;
    let dir = temp_dir("pool-idle");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path))
        .with_upstream_pool(Duration::from_millis(50), 4);
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;
    let authority = format!("localhost:{}", upstream.port());

    send_sequential_requests(proxy_addr, &proxy_ca_path, &authority, 1).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    send_sequential_requests(proxy_addr, &proxy_ca_path, &authority, 1).await;

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        2,
        "超过空闲时间后应重新建连"
    );

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 客户端与上游都协商出 HTTP/2，是最常见的真实场景。
#[tokio::test]
async fn decrypts_http2_on_both_sides() {
    let (upstream, upstream_ca_pem) = spawn_tls_upstream_with_alpn(&[b"h2"]).await;
    let dir = temp_dir("both-h2");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();

    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let engine = Arc::new(ProxyEngine::new(config).unwrap());
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();
    let proxy_ca_path = engine.ca_cert_path();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let tls = connect_tunnel_tls(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        Some(b"h2"),
    )
    .await;
    assert_eq!(
        tls.get_ref().1.alpn_protocol(),
        Some(&b"h2"[..]),
        "代理应协商出 HTTP/2"
    );

    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .expect("HTTP/2 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .uri(format!("https://localhost:{}/secret", upstream.port()))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.expect("HTTP/2 请求失败");
    assert_eq!(response.status(), 200);
    assert_eq!(response.version(), hyper::Version::HTTP_2);

    let collected = response.into_body().collect().await.unwrap();
    let client_trailers = collected.trailers().cloned();
    let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
    assert!(body.contains("HTTP/2.0"), "上游也应是 h2：{body}");
    assert_eq!(
        client_trailers
            .as_ref()
            .and_then(|trailers| trailers.get("x-upstream-trailer"))
            .and_then(|value| value.to_str().ok()),
        Some("ok"),
        "h2 客户端应收到尾部首部"
    );

    let exchange = wait_for_exchange(&store, |exchange| exchange.request.path == "/secret").await;
    assert_eq!(exchange.request.version, "HTTP/2.0");
    let captured = exchange.response.expect("应记录响应");
    assert_eq!(captured.version, "HTTP/2.0");
    assert!(String::from_utf8_lossy(&captured.body).contains("hello from upstream"));

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn proxies_h2c_prior_knowledge_request() {
    let upstream = spawn_plain_upstream().await;
    let dir = temp_dir("h2c");

    let engine = Arc::new(
        ProxyEngine::new(
            EngineConfig::new()
                .with_port(0)
                .with_ca_dir(dir.join("certs")),
        )
        .unwrap(),
    );
    let mut events = engine.subscribe();
    let store = engine.store();
    let shutdown = engine.shutdown_token();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    // 明文入口没有 ALPN，靠 HTTP/2 preface 自动识别。
    let stream = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("h2c 握手失败");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .uri(format!("http://{upstream}/hello"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.expect("h2c 请求失败");
    assert_eq!(response.status(), 200);
    assert_eq!(response.version(), hyper::Version::HTTP_2);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(body.contains("echo:GET /hello"), "响应体异常：{body}");

    let exchange =
        wait_for_exchange(&store, |exchange| exchange.request.scheme == Scheme::Http).await;
    assert_eq!(exchange.request.version, "HTTP/2.0");
    assert_eq!(exchange.request.path, "/hello");
    assert_eq!(exchange.request.url, format!("http://{upstream}/hello"));

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn serves_status_page_instead_of_proxying_itself() {
    let dir = temp_dir("self");

    let engine = Arc::new(
        ProxyEngine::new(
            EngineConfig::new()
                .with_port(0)
                .with_ca_dir(dir.join("certs")),
        )
        .unwrap(),
    );
    let mut events = engine.subscribe();
    let shutdown = engine.shutdown_token();

    let run = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run().await })
    };
    let proxy_addr = wait_for_started(&mut events).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{proxy_addr}/ HTTP/1.1\r\nHost: {proxy_addr}\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let response = String::from_utf8_lossy(&read_to_end(client).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "应返回状态页：{response}"
    );
    assert!(
        response.contains("packet-sniffer"),
        "状态页内容异常：{response}"
    );

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{proxy_addr}/favicon.ico HTTP/1.1\r\nHost: {proxy_addr}\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let response = String::from_utf8_lossy(&read_to_end(client).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 204"),
        "favicon 应返回 204：{response}"
    );

    shutdown.cancel();
    run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 断点 / 重放 / body 上限的端到端用例（CP1-CP4、EC2-EC6）。
// ---------------------------------------------------------------------------

/// CP1a：超过抓取上限的 h1 请求体仍完整转发，落库只保留前缀且标为截断。
#[tokio::test]
async fn body_over_capture_limit_is_forwarded_whole_and_recorded_truncated() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("limit-h1");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_max_body_bytes(1024);
    let (engine, _events, proxy_addr, run) = start_engine(config).await;

    let (status, _headers, response) = send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/upload"),
        vec![],
        vec![b'x'; 4096],
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        String::from_utf8_lossy(&response).contains("len:4096"),
        "上游应收到完整 body：{}",
        String::from_utf8_lossy(&response)
    );

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/upload"
    })
    .await;
    assert_eq!(exchange.request.body.len(), 1024);
    assert!(exchange.request.body_truncated);
    assert!(
        exchange.request.body_complete,
        "录完并截断后应视为已结束：{:#?}",
        exchange.request
    );

    stop_engine(engine, run, dir).await;
}

/// CP1b：h2 上游同样按上限截断落库，但上游收到完整 body。
#[tokio::test]
async fn h2_body_over_capture_limit_is_forwarded_whole() {
    let (upstream, upstream_ca_pem) = spawn_h2_echo_upstream().await;
    let dir = temp_dir("limit-h2");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_max_body_bytes(1024)
        .with_upstream_extra_root(Some(upstream_ca_path));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;
    let proxy_ca_path = engine.ca_cert_path();

    let tls = connect_tunnel_tls(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        None,
    )
    .await;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::builder()
        .method("POST")
        .uri("/upload")
        .header("host", "localhost")
        .body(Full::new(Bytes::from(vec![b'y'; 4096])))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        String::from_utf8_lossy(&body).contains("len:4096"),
        "h2 上游应收到完整 body：{}",
        String::from_utf8_lossy(&body)
    );

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/upload"
    })
    .await;
    assert_eq!(exchange.request.body.len(), 1024);
    assert!(exchange.request.body_truncated);

    stop_engine(engine, run, dir).await;
}

/// CP2：慢速 h2 响应体读完后连接仍留在池里，第二个请求复用同一条连接。
#[tokio::test]
async fn reuses_h2_connection_after_slow_streamed_response() {
    let (upstream, upstream_ca_pem, accepted) = spawn_h2_slow_upstream().await;
    let dir = temp_dir("pool-slow");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_upstream_extra_root(Some(upstream_ca_path));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;
    let proxy_ca_path = engine.ca_cert_path();

    let tls = connect_tunnel_tls(
        proxy_addr,
        &proxy_ca_path,
        &format!("localhost:{}", upstream.port()),
        None,
    )
    .await;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    for index in 0..2 {
        let request = Request::builder()
            .uri(format!("/slow/{index}"))
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        for chunk in ["chunk-0;", "chunk-1;", "chunk-2;"] {
            assert!(
                text.contains(chunk),
                "第 {index} 次响应缺少 {chunk}：{text}"
            );
        }
    }

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "慢速响应读完后应复用同一条 h2 连接"
    );
    stop_engine(engine, run, dir).await;
}

/// CP3a：Continue 用编辑后的方法、URL、首部与 body 发上游，记录来源标记为断点。
#[tokio::test]
async fn continue_decision_sends_the_edited_request() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-continue");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let client = tokio::spawn(send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/original"),
        vec![("x-original", "1")],
        b"original".to_vec(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    let pending = engine.pending_request(id).expect("暂停中应能取到完整请求");
    assert_eq!(pending.path, "/original");

    let edit = RequestEdit {
        method: "PUT".into(),
        url: format!("http://{upstream}/edited"),
        headers: vec![Header::new("x-edited", "yes")],
        body: b"edited-body".to_vec(),
        body_state: BodyState::Complete,
        allow_incomplete: false,
    };
    assert!(engine.resolve_intercept(id, InterceptDecision::Continue(edit)));

    let (status, _headers, body) = client.await.unwrap();
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("line:PUT /edited"), "{text}");
    assert!(text.contains("x-edited:yes"), "{text}");
    assert!(text.contains("len:11"), "{text}");
    assert!(text.contains("body:edited-body"), "{text}");

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/edited"
    })
    .await;
    assert_eq!(exchange.request.id, id);
    assert_eq!(exchange.request.origin, Origin::Intercept);
    assert_eq!(exchange.request.method, "PUT");
    assert_eq!(exchange.request.body, b"edited-body");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);

    stop_engine(engine, run, dir).await;
}

// Value: protects=engine rejects Continue when the editor did not confirm an incomplete body; fails_when=the paused request is forwarded or the reject is not recorded; why_new=continue e2e only covers a complete edit and replay e2e covers the replay API; seam=none; no_claim=body completeness of the pre-read only.
#[tokio::test]
async fn continue_with_incomplete_body_is_rejected() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-incomplete-continue");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let client = tokio::spawn(send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/incomplete"),
        vec![],
        b"original".to_vec(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    let edit = RequestEdit {
        method: "POST".into(),
        url: format!("http://{upstream}/incomplete"),
        headers: Vec::new(),
        body: b"original".to_vec(),
        body_state: BodyState::Truncated,
        allow_incomplete: false,
    };
    assert!(engine.resolve_intercept(id, InterceptDecision::Continue(edit)));

    let (status, _headers, _body) = client.await.unwrap();
    assert_eq!(status, 502, "不完整 body 未确认时拒绝放行");

    let exchange = wait_for_exchange(&engine.store(), |exchange| exchange.request.id == id).await;
    assert_eq!(exchange.request.origin, Origin::Intercept);
    assert!(exchange.response.is_none());
    let error = exchange.error.expect("拒绝原因应落库");
    assert!(error.contains("截断"), "{error}");
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "不应连接上游");

    stop_engine(engine, run, dir).await;
}

/// CP3f：断点过滤器不命中时请求直接转发，不进入暂停队列。
// Value: protects=intercept filters gate pausing so unmatched traffic stays live; fails_when=a non-matching request pauses or a matching one is forwarded; why_new=filter unit test covers matches() but no e2e proves forward() consults it; seam=none; no_claim=filter persistence/UI wiring is not exercised.
#[tokio::test]
async fn intercept_filters_gate_pausing() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-filter-gate");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(
        true,
        vec![InterceptFilter {
            method: Some("POST".into()),
            url_contains: "/match".into(),
            host_suffix: String::new(),
        }],
        Duration::from_secs(5),
    );

    // 不命中：GET /other 立即转发并正常完成。
    let (status, _headers, _body) = send_plain(
        proxy_addr,
        "GET",
        format!("http://{upstream}/other"),
        vec![],
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200, "未命中过滤器的请求不应暂停");
    assert!(engine.pending_intercepts().is_empty());

    // 命中：POST /match 暂停，等用户处理。
    let client = tokio::spawn(send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/match"),
        vec![],
        b"hit".to_vec(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    assert_eq!(engine.pending_intercepts().len(), 1);
    assert!(engine.resolve_intercept(id, InterceptDecision::Abort));
    let (status, _headers, _body) = client.await.unwrap();
    assert_eq!(status, 502, "中止返回合成响应");

    stop_engine(engine, run, dir).await;
}

/// CP3g：分块编码（大小未知）的请求体未超上限时进断点，编辑后按新 body 转发。
/// h2 无 content-length 走同一条 `pre_read_body` 缓冲路径，由同一上限逻辑兜底。
#[tokio::test]
async fn chunked_request_within_limit_pauses_for_intercept() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-chunked");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let headers = format!(
        "POST http://{upstream}/chunked HTTP/1.1\r\nHost: {upstream}\r\nTransfer-Encoding: chunked\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    stream
        .write_all(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")
        .await
        .unwrap();

    let id = collect_paused(&mut events, 1).await[0];
    assert_eq!(
        engine.pending_intercepts().len(),
        1,
        "分块请求应进入暂停队列"
    );

    let edit = RequestEdit {
        method: "POST".into(),
        url: format!("http://{upstream}/chunked"),
        headers: Vec::new(),
        body: b"edited".to_vec(),
        body_state: BodyState::Complete,
        allow_incomplete: false,
    };
    assert!(engine.resolve_intercept(id, InterceptDecision::Continue(edit)));

    let (response_headers, body) = read_raw_response(&mut stream).await;
    assert!(
        response_headers.starts_with("HTTP/1.1 200"),
        "编辑后的分块请求应转发：{response_headers}"
    );
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("len:6"), "上游应收到编辑后的 body：{text}");
    assert!(
        text.contains("body:edited"),
        "上游应收到编辑后的 body：{text}"
    );

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/chunked"
    })
    .await;
    assert_eq!(exchange.request.origin, Origin::Intercept);
    assert_eq!(exchange.request.body, b"edited");
    assert!(!exchange.request.body_truncated);
    assert!(exchange.request.body_complete);

    stop_engine(engine, run, dir).await;
}

/// CP3b：Respond 不连上游直接回包，伪造的 content-length 会被重算。
#[tokio::test]
async fn respond_decision_returns_synthetic_response() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-respond");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let client = tokio::spawn(send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/synthetic"),
        vec![],
        b"request".to_vec(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    assert!(engine.resolve_intercept(
        id,
        InterceptDecision::Respond {
            status: 201,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("content-length".into(), "999".into()),
            ],
            body: br#"{"synthetic":true}"#.to_vec(),
        }
    ));

    let (status, headers, body) = client.await.unwrap();
    assert_eq!(status, 201);
    assert_eq!(String::from_utf8_lossy(&body), r#"{"synthetic":true}"#);
    assert_eq!(
        headers.get("content-length").and_then(|v| v.to_str().ok()),
        Some("18"),
        "content-length 必须按实际 body 重算"
    );

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/synthetic"
    })
    .await;
    assert_eq!(exchange.request.origin, Origin::Intercept);
    assert_eq!(exchange.response.expect("应记录合成响应").status, 201);
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "Respond 不应连上游");

    stop_engine(engine, run, dir).await;
}

/// CP3c：Abort 返回 502 与断点标记，记录合成响应且不连上游。
#[tokio::test]
async fn abort_decision_returns_502_without_upstream() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-abort");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let client = tokio::spawn(send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/abort"),
        vec![],
        b"request".to_vec(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    assert!(engine.resolve_intercept(id, InterceptDecision::Abort));

    let (status, headers, body) = client.await.unwrap();
    assert_eq!(status, 502);
    assert_eq!(
        headers
            .get("x-packet-sniffer-intercept")
            .and_then(|v| v.to_str().ok()),
        Some("abort")
    );
    assert_eq!(String::from_utf8_lossy(&body), "Aborted by intercept\n");

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/abort"
    })
    .await;
    assert_eq!(exchange.request.origin, Origin::Intercept);
    assert_eq!(exchange.response.expect("应记录合成响应").status, 502);
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "Abort 不应连上游");

    stop_engine(engine, run, dir).await;
}

/// CP3d：决定超时后按原请求转发，记录来源仍是 Live。
#[tokio::test]
async fn intercept_timeout_forwards_the_original_request() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-timeout");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_millis(300));

    let client = tokio::spawn(send_plain(
        proxy_addr,
        "GET",
        format!("http://{upstream}/timeout"),
        vec![],
        Vec::new(),
    ));
    let id = collect_paused(&mut events, 1).await[0];
    let (status, _headers, body) = client.await.unwrap();
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("line:GET /timeout"));

    assert!(
        wait_for_resolved(&mut events, id).await,
        "超时应发出解决事件"
    );
    wait_for_condition("暂停队列清空", || {
        engine.pending_intercepts().is_empty()
    })
    .await;

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/timeout"
    })
    .await;
    assert_eq!(exchange.request.origin, Origin::Live);

    stop_engine(engine, run, dir).await;
}

/// CP4a：重放完整记录，走同一发送路径并标记来源为 Replay。
#[tokio::test]
async fn replay_sends_recorded_request_and_marks_origin() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("replay-ok");
    let engine = ProxyEngine::new(
        EngineConfig::new()
            .with_port(0)
            .with_ca_dir(dir.join("certs")),
    )
    .unwrap();

    let edit = RequestEdit {
        method: "POST".into(),
        url: format!("http://{upstream}/replayed"),
        headers: vec![Header::new("x-edited", "yes")],
        body: b"replay-body".to_vec(),
        body_state: BodyState::Complete,
        allow_incomplete: false,
    };
    let id = engine.replay(edit).await.unwrap();
    let exchange = engine.store().get(id).expect("重放应落库");
    assert_eq!(exchange.request.origin, Origin::Replay);
    assert_eq!(exchange.request.path, "/replayed");
    assert_eq!(exchange.request.body, b"replay-body");
    let response = exchange.response.expect("应记录重放响应");
    assert_eq!(response.status, 200);
    assert!(
        String::from_utf8_lossy(&response.body).contains("x-edited:yes"),
        "上游应看到重放首部：{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// CP4b：截断或未录完的 body 默认拒绝，且不产生任何记录。
#[tokio::test]
async fn replay_rejects_incomplete_bodies_by_default() {
    let dir = temp_dir("replay-incomplete");
    let engine = ProxyEngine::new(
        EngineConfig::new()
            .with_port(0)
            .with_ca_dir(dir.join("certs")),
    )
    .unwrap();

    for (state, needle) in [
        (BodyState::Truncated, "截断"),
        (BodyState::Missing, "未录完"),
    ] {
        let edit = RequestEdit {
            method: "GET".into(),
            url: "http://127.0.0.1:1/".into(),
            headers: Vec::new(),
            body: Vec::new(),
            body_state: state,
            allow_incomplete: false,
        };
        let err = engine.replay(edit).await.unwrap_err();
        assert!(
            matches!(err, EngineError::IncompleteBody(reason) if reason == needle),
            "应拒绝 {state:?}：{err:?}"
        );
    }
    assert!(engine.store().list_all().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// CP4c：显式允许不完整 body 时完整发送，落库仍按上限截断。
#[tokio::test]
async fn replay_allows_incomplete_body_and_still_truncates_record() {
    // h2 回声只回 `len:N`（6 字节），不会被 8 字节上限截掉，便于验证上游收到全文。
    let (upstream, upstream_ca_pem) = spawn_h2_echo_upstream().await;
    let dir = temp_dir("replay-truncated");
    let upstream_ca_path = dir.join("upstream-ca.pem");
    std::fs::write(&upstream_ca_path, upstream_ca_pem).unwrap();
    let engine = ProxyEngine::new(
        EngineConfig::new()
            .with_port(0)
            .with_ca_dir(dir.join("certs"))
            .with_max_body_bytes(8)
            .with_upstream_extra_root(Some(upstream_ca_path)),
    )
    .unwrap();

    let edit = RequestEdit {
        method: "POST".into(),
        url: format!("https://localhost:{}/partial", upstream.port()),
        headers: Vec::new(),
        body: b"0123456789abcdefghij".to_vec(),
        body_state: BodyState::Truncated,
        allow_incomplete: true,
    };
    let id = engine.replay(edit).await.unwrap();
    let exchange = engine.store().get(id).expect("重放应落库");
    assert_eq!(exchange.request.body.len(), 8);
    assert!(exchange.request.body_truncated);
    let response = exchange.response.expect("应记录重放响应");
    assert!(
        String::from_utf8_lossy(&response.body).contains("len:20"),
        "上游应收到完整 20 字节：{}",
        String::from_utf8_lossy(&response.body)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// CP4d：上游连不上时重放返回错误，并留下带错误信息的失败记录。
#[tokio::test]
async fn replay_failure_is_recorded() {
    let dir = temp_dir("replay-dead");
    let engine = ProxyEngine::new(
        EngineConfig::new()
            .with_port(0)
            .with_ca_dir(dir.join("certs")),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = listener.local_addr().unwrap();
    drop(listener);

    let edit = RequestEdit {
        method: "GET".into(),
        url: format!("http://{dead}/dead"),
        headers: Vec::new(),
        body: Vec::new(),
        body_state: BodyState::Complete,
        allow_incomplete: false,
    };
    assert!(engine.replay(edit).await.is_err());

    let records = engine.store().list_all();
    assert_eq!(records.len(), 1, "失败应落一条记录：{records:#?}");
    let failure = &records[0];
    assert_eq!(failure.request.origin, Origin::Replay);
    assert!(failure.response.is_none());
    assert!(failure.error.is_some(), "失败记录应带错误信息");

    let _ = std::fs::remove_dir_all(&dir);
}

/// EC2：暂停中客户端断开，槽位随请求释放，既不转发也不落库。
#[tokio::test]
async fn client_disconnect_while_paused_releases_the_slot() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-disconnect");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let stream = open_paused_request(proxy_addr, upstream, "/drop", b"drop").await;
    wait_for_pending(&engine, 1).await;
    drop(stream);

    wait_for_condition("暂停队列清空", || {
        engine.pending_intercepts().is_empty()
    })
    .await;
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "断开后不应转发");
    assert!(engine.store().list_all().is_empty(), "断开后不应落库");

    stop_engine(engine, run, dir).await;
}

/// EC3：暂停队列满 8 条后，第 9 条直接放行；关闭开关能放行全部暂停请求。
#[tokio::test]
async fn pending_queue_caps_at_eight_and_drains_on_disable() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-full");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(10));

    let mut paused = Vec::new();
    for index in 0..8 {
        paused.push(
            open_paused_request(proxy_addr, upstream, &format!("/queue-{index}"), b"body").await,
        );
    }
    wait_for_pending(&engine, 8).await;

    let (status, _headers, body) = send_plain(
        proxy_addr,
        "POST",
        format!("http://{upstream}/overflow"),
        vec![],
        b"body".to_vec(),
    )
    .await;
    assert_eq!(status, 200, "队列满时应直接放行");
    assert!(String::from_utf8_lossy(&body).contains("len:4"));
    assert_eq!(engine.pending_intercepts().len(), 8);

    engine.set_intercept(false, vec![], proxy_engine::DEFAULT_TIMEOUT);
    for stream in &mut paused {
        let (headers, body) = read_raw_response(stream).await;
        assert!(headers.starts_with("HTTP/1.1 200"), "放行失败：{headers}");
        assert!(String::from_utf8_lossy(&body).contains("len:4"));
    }
    wait_for_condition("暂停队列清空", || {
        engine.pending_intercepts().is_empty()
    })
    .await;

    stop_engine(engine, run, dir).await;
}

/// EC5：关闭开关会放行全部暂停请求，并为每个 id 发一条解决事件。
#[tokio::test]
async fn disabling_intercept_drains_and_emits_resolved_events() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-drain");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(10));

    let mut paused = Vec::new();
    for index in 0..2 {
        paused.push(
            open_paused_request(proxy_addr, upstream, &format!("/drain-{index}"), b"body").await,
        );
    }
    wait_for_pending(&engine, 2).await;
    let ids: Vec<RequestId> = engine
        .pending_intercepts()
        .iter()
        .map(|snapshot| snapshot.id)
        .collect();

    engine.set_intercept(false, vec![], proxy_engine::DEFAULT_TIMEOUT);
    for stream in &mut paused {
        let (headers, body) = read_raw_response(stream).await;
        assert!(headers.starts_with("HTTP/1.1 200"), "放行失败：{headers}");
        assert!(String::from_utf8_lossy(&body).contains("len:4"));
    }
    for id in ids {
        assert!(
            wait_for_resolved(&mut events, id).await,
            "每个暂停 id 都应收到解决事件"
        );
    }
    wait_for_condition("暂停队列清空", || {
        engine.pending_intercepts().is_empty()
    })
    .await;

    stop_engine(engine, run, dir).await;
}

/// EC4：终态 Block 规则先于断点生效，拦截命中也不会暂停。
#[tokio::test]
async fn block_rule_short_circuits_before_intercept() {
    let (upstream, accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-block");
    let rule = Rule::new("block-intercept", RuleAction::Block { status: 403 }).with_url("/blocked");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_rules(vec![rule]);
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let (status, headers, _body) = send_plain(
        proxy_addr,
        "GET",
        format!("http://{upstream}/blocked"),
        vec![],
        Vec::new(),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        headers
            .get("x-packet-sniffer-rule")
            .and_then(|v| v.to_str().ok()),
        Some("block-intercept")
    );

    let deadline = Instant::now() + Duration::from_millis(300);
    let mut saw_paused = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(EngineEvent::InterceptPaused { .. })) => {
                saw_paused = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(!saw_paused, "Block 规则命中后不应产生暂停事件");
    assert!(engine.pending_intercepts().is_empty());
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "Block 不应连上游");

    stop_engine(engine, run, dir).await;
}

/// EC6：请求体持续慢速到达，预读超时后按原请求转发，body 仍完整记录。
#[tokio::test]
async fn pre_read_timeout_forwards_without_pausing() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("intercept-slow-body");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"))
        .with_pre_read_timeout(Duration::from_millis(300));
    let (engine, mut events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let headers = format!(
        "POST http://{upstream}/slow-body HTTP/1.1\r\nHost: {upstream}\r\nContent-Length: 10\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    stream.write_all(b"a").await.unwrap();

    // 超过预读时限后再发完剩余 body。
    tokio::time::sleep(Duration::from_millis(600)).await;
    stream.write_all(b"bcdefghij").await.unwrap();

    let (response_headers, body) = read_raw_response(&mut stream).await;
    assert!(
        response_headers.starts_with("HTTP/1.1 200"),
        "预读超时应按原请求转发：{response_headers}"
    );
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("len:10"));
    // 预读中断没有改动字节，上游必须仍按 Content-Length 收，而不是 chunked。
    assert!(
        text.contains("framing:content-length=10 transfer-encoding=-"),
        "上游收到的分帧不对：{text}"
    );

    let deadline = Instant::now() + Duration::from_millis(300);
    let mut saw_paused = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(EngineEvent::InterceptPaused { .. })) => {
                saw_paused = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(!saw_paused, "预读超时不应产生暂停事件");

    let exchange = wait_for_exchange(&engine.store(), |exchange| {
        exchange.request.path == "/slow-body"
    })
    .await;
    assert_eq!(exchange.request.body, b"abcdefghij");
    assert!(!exchange.request.body_truncated);
    assert_eq!(exchange.request.origin, Origin::Live);

    stop_engine(engine, run, dir).await;
}

/// 首部值里的 obs-text（0x80 以上字节）必须原样到达上游，不能经过有损字符串转换。
#[tokio::test]
async fn live_forward_preserves_obs_text_headers() {
    let (upstream, _accepted) = spawn_echo_upstream().await;
    let dir = temp_dir("obs-text-header");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;

    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let mut request =
        format!("GET http://{upstream}/obs-text HTTP/1.1\r\nHost: {upstream}\r\nx-raw: ")
            .into_bytes();
    request.push(0xE9);
    request.extend_from_slice(b"\r\n\r\n");
    stream.write_all(&request).await.unwrap();

    let (response_headers, body) = read_raw_response(&mut stream).await;
    assert!(
        response_headers.starts_with("HTTP/1.1 200"),
        "请求应被转发：{response_headers}"
    );
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("raw:e9"),
        "obs-text 首部在转发中被改写：{text}"
    );

    stop_engine(engine, run, dir).await;
}

#[tokio::test]
async fn websocket_upgrade_tunnels_and_captures_frames() {
    let upstream = spawn_ws_echo_upstream().await;
    let dir = temp_dir("ws-tunnel");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;

    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{upstream}/chat HTTP/1.1\r\nhost: {upstream}\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let headers = read_headers(&mut stream).await;
    assert!(
        headers.starts_with("HTTP/1.1 101"),
        "升级握手应返回 101：{headers}"
    );

    // 客户端发一条掩码文本帧，期望上游逐帧回显未掩码同负载。
    let ping = frame_bytes(0x1, true, true, b"ping");
    stream.write_all(&ping).await.unwrap();
    let echoed = read_frame(&mut stream, 1 << 20).await.unwrap();
    assert_eq!(echoed.opcode, 0x1);
    assert_eq!(echoed.payload, b"ping");

    // 断开连接，让隧道结束并补全交换记录，再校验帧已抓取。
    let _ = stream.shutdown().await;
    let store = engine.store();
    // WebSocket 交换在握手后先以「进行中」落库（completed_at 为空），
    // 隧道结束后才补全帧与耗时，所以不能复用 wait_for_exchange。
    let deadline = Instant::now() + IO_TIMEOUT;
    let exchange = loop {
        if let Some(found) = store
            .list_all()
            .into_iter()
            .find(|e| e.request.url.contains("/chat") && e.completed_at.is_some())
        {
            break found;
        }
        assert!(Instant::now() < deadline, "等待 WebSocket 交换完成超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(!exchange.websocket_frames.is_empty(), "应记录 WebSocket 帧");

    stop_engine(engine, run, dir).await;
}

#[tokio::test]
async fn websocket_intercept_pauses_and_resolves_edited_frame() {
    let upstream = spawn_ws_echo_upstream().await;
    let dir = temp_dir("ws-intercept");
    let config = EngineConfig::new()
        .with_port(0)
        .with_ca_dir(dir.join("certs"));
    let (engine, _events, proxy_addr, run) = start_engine(config).await;
    engine.set_intercept(true, vec![], Duration::from_secs(5));

    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let request = format!(
        "GET http://{upstream}/chat HTTP/1.1\r\nhost: {upstream}\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let headers = read_headers(&mut stream).await;
    assert!(
        headers.starts_with("HTTP/1.1 101"),
        "升级握手应返回 101：{headers}"
    );

    // 客户端发一条掩码文本帧，断点应暂停并等待决定。
    stream
        .write_all(&frame_bytes(0x1, true, true, b"ping"))
        .await
        .unwrap();

    let deadline = Instant::now() + IO_TIMEOUT;
    let snapshot = loop {
        if let Some(snapshot) = engine.pending_websocket_intercepts().into_iter().next() {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "等待 WS 断点暂停超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let message_id = snapshot.message_id;

    // 暂停期间重放注入应即时送达上游，而不是排队到断点结束。
    assert!(engine.replay_websocket(snapshot.connection_id, b"hello".to_vec()));
    let injected = read_frame(&mut stream, 1 << 20).await.unwrap();
    assert_eq!(injected.opcode, 0x1);
    assert_eq!(injected.payload, b"hello", "暂停期间注入的帧应被上游回显");

    // 编辑后放行：上游应回显编辑后的负载。
    assert!(engine.resolve_websocket_intercept(
        message_id,
        WsInterceptDecision::Edit {
            payload: b"edited".to_vec(),
        },
    ));

    let echoed = read_frame(&mut stream, 1 << 20).await.unwrap();
    assert_eq!(echoed.opcode, 0x1);
    assert_eq!(echoed.payload, b"edited");

    let _ = stream.shutdown().await;
    stop_engine(engine, run, dir).await;
}
