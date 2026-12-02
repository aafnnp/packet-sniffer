//! 断点控制：开关、过滤器、暂停槽位、pending 表与 oneshot 决定通道。
//!
//! 这里不碰 HTTP 发送：`forward` 负责预读 body 并把快照交进来，本模块只决定
//! 「能不能拦」以及「怎么把决定送回等待中的请求」。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use common::types::{CapturedRequest, InterceptDecision, RequestId, RequestSummary};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// 同时暂停（含预读中）的请求上限。
pub const MAX_PENDING: usize = 8;
/// 等待决定的默认时限，超时按原请求放行。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// 断点过滤器：三个条件全部满足才暂停，空条件忽略。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InterceptFilter {
    pub method: Option<String>,
    pub url_contains: String,
    pub host_suffix: String,
}

impl InterceptFilter {
    /// 空条件不限制；大小写不敏感；host 按标签边界匹配。
    pub fn matches(&self, request: &CapturedRequest) -> bool {
        if !crate::rules::matches_parts(self.method.as_deref(), &self.url_contains, request) {
            return false;
        }
        let suffix = self
            .host_suffix
            .trim()
            .trim_start_matches('.')
            .to_lowercase();
        if !suffix.is_empty() {
            let host = request.host.to_lowercase();
            // gstack-shortcut(dec-D17): 规则匹配保持普通后缀，只有断点过滤器按标签边界。
            if host != suffix && !host.ends_with(&format!(".{suffix}")) {
                return false;
            }
        }
        true
    }
}

struct PendingIntercept {
    request: Arc<CapturedRequest>,
    sender: oneshot::Sender<InterceptDecision>,
    deadline: Instant,
}

/// UI 轮询用的轻量快照：只有摘要，不复制 body。
#[derive(Debug, Clone)]
pub struct PendingSnapshot {
    pub id: RequestId,
    pub summary: RequestSummary,
    pub remaining: Duration,
}

pub struct InterceptControl {
    enabled: AtomicBool,
    filters: RwLock<Vec<InterceptFilter>>,
    timeout: RwLock<Duration>,
    max_pending: usize,
    /// 已占用的槽位；预读前原子预留，`PendingGuard` 释放。
    slots: Mutex<usize>,
    pending: Mutex<HashMap<RequestId, PendingIntercept>>,
}

impl InterceptControl {
    pub fn new(max_pending: usize) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            filters: RwLock::new(Vec::new()),
            timeout: RwLock::new(DEFAULT_TIMEOUT),
            max_pending,
            slots: Mutex::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set(&self, enabled: bool, filters: Vec<InterceptFilter>, timeout: Duration) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if let Ok(mut slot) = self.filters.write() {
            *slot = filters;
        }
        if let Ok(mut slot) = self.timeout.write() {
            *slot = timeout;
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
            .read()
            .map(|slot| *slot)
            .unwrap_or(DEFAULT_TIMEOUT)
    }

    /// 开关打开、且任一过滤器命中（空列表匹配全部）才暂停。
    pub fn matches(&self, request: &CapturedRequest) -> bool {
        if !self.enabled() {
            return false;
        }
        self.filters
            .read()
            .map(|filters| filters.is_empty() || filters.iter().any(|f| f.matches(request)))
            .unwrap_or(false)
    }

    /// 预读 body 前原子预留一个槽位；返回的 guard 在 drop 时释放。
    pub fn reserve_slot(self: &Arc<Self>) -> Option<PendingGuard> {
        let mut slots = self.slots.lock().ok()?;
        if *slots >= self.max_pending {
            return None;
        }
        *slots += 1;
        Some(PendingGuard {
            control: self.clone(),
            id: None,
        })
    }

    pub fn resolve(&self, id: RequestId, decision: InterceptDecision) -> bool {
        let Some(entry) = self.pending.lock().ok().and_then(|mut map| map.remove(&id)) else {
            tracing::debug!(%id, "断点决定未命中 pending（可能已超时或已放行）");
            return false;
        };
        entry.sender.send(decision).is_ok()
    }

    pub fn snapshots(&self) -> Vec<PendingSnapshot> {
        let now = Instant::now();
        self.pending
            .lock()
            .map(|map| {
                map.values()
                    .map(|entry| PendingSnapshot {
                        id: entry.request.id,
                        summary: entry.request.summary(),
                        remaining: entry.deadline.saturating_duration_since(now),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn request(&self, id: RequestId) -> Option<Arc<CapturedRequest>> {
        self.pending
            .lock()
            .ok()
            .and_then(|map| map.get(&id).map(|entry| entry.request.clone()))
    }

    /// 关闭开关并放行全部暂停请求：丢弃发送端，等待方按超时路径继续转发。
    pub fn disable_and_drain(&self) -> Vec<RequestId> {
        self.enabled.store(false, Ordering::Relaxed);
        let Ok(entries) = self.pending.lock().map(|mut map| std::mem::take(&mut *map)) else {
            return Vec::new();
        };
        let mut ids = Vec::with_capacity(entries.len());
        for (id, entry) in entries {
            // 丢弃 sender：等待方收到 RecvError，按超时路径继续转发原请求。
            drop(entry.sender);
            ids.push(id);
        }
        ids
    }
}

/// 槽位与 pending 条目的 RAII 归属：收到决定、超时或客户端断开都走同一个 Drop。
pub struct PendingGuard {
    control: Arc<InterceptControl>,
    id: Option<RequestId>,
}

impl PendingGuard {
    /// 把完整快照与决定通道交给控制面；之后 UI 才能看到并解决它。
    ///
    /// 返回与快照倒计时共用的截止时间，等待方用它做超时，避免两套计时。
    pub fn publish(
        &mut self,
        request: Arc<CapturedRequest>,
        sender: oneshot::Sender<InterceptDecision>,
    ) -> Instant {
        let id = request.id;
        let deadline = Instant::now() + self.control.timeout();
        let inserted = self.control.pending.lock().map(|mut map| {
            map.insert(
                id,
                PendingIntercept {
                    request,
                    sender,
                    deadline,
                },
            );
        });
        if inserted.is_ok() {
            self.id = Some(id);
        }
        deadline
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            if let Ok(mut map) = self.control.pending.lock() {
                map.remove(&id);
            }
        }
        if let Ok(mut slots) = self.control.slots.lock() {
            *slots = slots.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use common::types::{Header, Origin, Scheme};
    use uuid::Uuid;

    fn request(method: &str, url: &str, host: &str) -> Arc<CapturedRequest> {
        Arc::new(CapturedRequest {
            id: Uuid::new_v4(),
            origin: Origin::Live,
            scheme: Scheme::Https,
            method: method.into(),
            url: url.into(),
            host: host.into(),
            port: 443,
            path: "/".into(),
            version: "HTTP/1.1".into(),
            headers: Vec::<Header>::new(),
            body: Vec::new(),
            body_truncated: false,
            body_complete: true,
            started_at: Utc::now(),
        })
    }

    #[test]
    fn filters_and_requires_all_three_conditions() {
        let filter = InterceptFilter {
            method: Some("post".into()),
            url_contains: "/API/".into(),
            host_suffix: "example.com".into(),
        };
        assert!(filter.matches(&request(
            "POST",
            "https://api.example.com/api/x",
            "api.example.com"
        )));
        assert!(!filter.matches(&request(
            "GET",
            "https://api.example.com/api/x",
            "api.example.com"
        )));
        assert!(!filter.matches(&request(
            "POST",
            "https://api.example.com/other",
            "api.example.com"
        )));
        assert!(!filter.matches(&request(
            "POST",
            "https://notexample.com/api/x",
            "notexample.com"
        )));
        assert!(InterceptFilter::default().matches(&request(
            "GET",
            "https://other.test/",
            "other.test"
        )));
    }

    #[test]
    fn slots_are_capped_and_released_on_drop() {
        let control = Arc::new(InterceptControl::new(2));
        let first = control.reserve_slot().unwrap();
        let second = control.reserve_slot().unwrap();
        assert!(control.reserve_slot().is_none());
        drop(first);
        assert!(control.reserve_slot().is_some());
        drop(second);
    }

    #[test]
    fn resolve_reports_delivery_and_drain_releases_all() {
        let control = Arc::new(InterceptControl::new(4));
        let mut guard = control.reserve_slot().unwrap();
        let (sender, receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        assert_eq!(control.snapshots().len(), 1);
        assert!(control.resolve(id, InterceptDecision::Abort));
        assert!(receiver.blocking_recv().is_ok());
        assert!(!control.resolve(id, InterceptDecision::Abort));

        let mut guard = control.reserve_slot().unwrap();
        let (sender, receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        assert_eq!(control.disable_and_drain(), vec![id]);
        drop(guard);
        assert!(receiver.blocking_recv().is_err());
        assert!(control.snapshots().is_empty());
        assert!(!control.enabled());
    }

    #[test]
    fn pending_request_is_gone_after_resolve_and_after_release() {
        let control = Arc::new(InterceptControl::new(2));
        let mut guard = control.reserve_slot().unwrap();
        let (sender, _receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        assert!(control.request(id).is_some(), "暂停中应能取到完整请求");
        assert!(control.resolve(id, InterceptDecision::Abort));
        assert!(control.request(id).is_none(), "解决后不应再返回请求");

        let mut guard = control.reserve_slot().unwrap();
        let (sender, _receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        drop(guard);
        assert!(control.request(id).is_none(), "释放后不应再返回请求");
    }

    #[test]
    fn snapshots_count_down_and_saturate_at_zero() {
        use std::time::Duration;

        let control = Arc::new(InterceptControl::new(2));
        control.set(true, Vec::new(), Duration::from_millis(80));
        let mut guard = control.reserve_slot().unwrap();
        let (sender, _receiver) = oneshot::channel();
        guard.publish(
            request("GET", "https://example.com/", "example.com"),
            sender,
        );

        let before = control.snapshots()[0].remaining;
        std::thread::sleep(Duration::from_millis(40));
        let after = control.snapshots()[0].remaining;
        assert!(
            after < before,
            "剩余时间应单调减少：{before:?} -> {after:?}"
        );

        std::thread::sleep(Duration::from_millis(80));
        assert!(
            control.snapshots()[0].remaining.is_zero(),
            "过期后剩余时间应饱和为 0"
        );

        drop(guard);
        assert!(control.snapshots().is_empty());
    }

    #[test]
    fn resolve_is_false_after_release_or_drain() {
        let control = Arc::new(InterceptControl::new(2));
        let mut guard = control.reserve_slot().unwrap();
        let (sender, _receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        drop(guard);
        assert!(!control.resolve(id, InterceptDecision::Abort));

        let mut guard = control.reserve_slot().unwrap();
        let (sender, _receiver) = oneshot::channel();
        let req = request("GET", "https://example.com/", "example.com");
        let id = req.id;
        guard.publish(req, sender);
        assert_eq!(control.disable_and_drain(), vec![id]);
        assert!(!control.resolve(id, InterceptDecision::Abort));
    }
}
