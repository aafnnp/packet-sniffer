//! 界面状态：引擎生命周期、抓包记录、筛选、选中项与详情文本。
//!
//! 这里不直接依赖 NSH 元素；视图层只读取 [`Model`] 并把事件转成它的方法调用，
//! 再用 `revision` signal 触发重绘。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use async_channel::Receiver;
use common::types::{
    BodyState, CapturedRequest, EngineEvent, Header, InterceptDecision, LogLevel, Origin,
    RequestEdit, RequestId, RequestSummary, Scheme, WsInterceptDecision, WsPendingSnapshot,
};
use desktop::app::{App, EngineStatus};
use desktop::bridge::EventBridge;
use desktop::state::{Settings, Theme as AppearanceSetting, UiPrefs, default_settings_path};
use desktop::storage::{Annotation, Highlight, HistoryStore, default_history_path};
use proxy_engine::protocol::http1::resolve_edited_url;
use proxy_engine::{InterceptFilter, PendingSnapshot, ProxyEngine};

use crate::format;
use crate::ui::icons::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Traffic,
    Settings,
    Rules,
    Editor,
    WsFrame,
}

/// 编辑器草稿的来源：历史记录，或暂停中的断点请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSource {
    Replay(RequestId),
    Intercept(RequestId),
}

impl EditorSource {
    pub fn id(self) -> RequestId {
        match self {
            EditorSource::Replay(id) | EditorSource::Intercept(id) => id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorTab {
    Headers,
    Query,
    Body,
}

impl EditorTab {
    pub fn label(self) -> &'static str {
        match self {
            EditorTab::Headers => "首部",
            EditorTab::Query => "查询",
            EditorTab::Body => "正文",
        }
    }
}

/// 草稿里的正文：能按 UTF-8 解码的文本可编辑，二进制原样保留。
#[derive(Debug, Clone)]
pub enum DraftBody {
    Text(String),
    Binary(Vec<u8>),
}

impl DraftBody {
    fn from_bytes(body: &[u8]) -> Self {
        match std::str::from_utf8(body) {
            Ok(text) => DraftBody::Text(text.to_string()),
            Err(_) => DraftBody::Binary(body.to_vec()),
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            DraftBody::Text(text) => Some(text),
            DraftBody::Binary(_) => None,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        match self {
            DraftBody::Text(text) => text.as_bytes().to_vec(),
            DraftBody::Binary(body) => body.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EditorDraft {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: DraftBody,
    pub body_state: BodyState,
    pub allow_incomplete: bool,
    pub tab: EditorTab,
    /// 「直接返回」展开后，主按钮改为返回这里的合成响应。
    pub respond_open: bool,
    pub respond_status: String,
    pub respond_headers: Vec<(String, String)>,
    pub respond_body: String,
}

impl EditorDraft {
    fn from_edit(edit: RequestEdit) -> Self {
        Self {
            method: edit.method,
            url: edit.url,
            headers: edit
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect(),
            body: match edit.body_state {
                BodyState::Missing => DraftBody::Text(String::new()),
                _ => DraftBody::from_bytes(&edit.body),
            },
            body_state: edit.body_state,
            allow_incomplete: edit.allow_incomplete,
            tab: EditorTab::Headers,
            respond_open: false,
            respond_status: "200".to_string(),
            respond_headers: Vec::new(),
            respond_body: String::new(),
        }
    }

    pub fn incomplete(&self) -> bool {
        self.body_state != BodyState::Complete
    }

    /// 校验并组装放行 / 重放用的请求；错误信息直接给界面。
    fn validated_edit(&self) -> Result<RequestEdit, &'static str> {
        if self.incomplete() && !self.allow_incomplete {
            return Err("请求体不完整，勾选「仍然发送」后才能发送");
        }
        if resolve_edited_url(self.url.trim()).is_err() {
            return Err("URL 无效");
        }
        Ok(self.to_edit())
    }

    /// 组装发送用的请求；空首部名直接丢弃，值保持原样（可能含签名字段）。
    pub fn to_edit(&self) -> RequestEdit {
        RequestEdit {
            method: self.method.trim().to_uppercase(),
            url: self.url.trim().to_string(),
            headers: self
                .headers
                .iter()
                .filter(|(name, _)| !name.trim().is_empty())
                .map(|(name, value)| Header::new(name.trim(), value.as_str()))
                .collect(),
            body: self.body.bytes(),
            body_state: self.body_state,
            allow_incomplete: self.allow_incomplete,
        }
    }
}

/// 按来源保留的草稿上限；超过后淘汰最旧的。
const DRAFT_CAPACITY: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Index,
    Url,
    Client,
    Method,
    Status,
    Time,
    Duration,
    RequestSize,
    ResponseSize,
}

impl SortKey {
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Index => "#",
            SortKey::Url => "URL",
            SortKey::Client => "客户端",
            SortKey::Method => "方法",
            SortKey::Status => "状态",
            SortKey::Time => "时间",
            SortKey::Duration => "耗时",
            SortKey::RequestSize => "请求",
            SortKey::ResponseSize => "响应",
        }
    }
}

impl SortKey {
    /// 持久化用的稳定标识；未知值回落为 `Index`。
    pub fn stored(self) -> &'static str {
        match self {
            SortKey::Index => "index",
            SortKey::Url => "url",
            SortKey::Client => "client",
            SortKey::Method => "method",
            SortKey::Status => "status",
            SortKey::Time => "time",
            SortKey::Duration => "duration",
            SortKey::RequestSize => "request_size",
            SortKey::ResponseSize => "response_size",
        }
    }

    pub fn from_stored(s: &str) -> Self {
        match s {
            "url" => SortKey::Url,
            "client" => SortKey::Client,
            "method" => SortKey::Method,
            "status" => SortKey::Status,
            "time" => SortKey::Time,
            "duration" => SortKey::Duration,
            "request_size" => SortKey::RequestSize,
            "response_size" => SortKey::ResponseSize,
            _ => SortKey::Index,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindFilter {
    All,
    Http,
    Https,
    Json,
    Errors,
    Replay,
}

impl KindFilter {
    pub const ALL: [KindFilter; 6] = [
        KindFilter::All,
        KindFilter::Http,
        KindFilter::Https,
        KindFilter::Json,
        KindFilter::Errors,
        KindFilter::Replay,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KindFilter::All => "全部",
            KindFilter::Http => "HTTP",
            KindFilter::Https => "HTTPS",
            KindFilter::Json => "JSON",
            KindFilter::Errors => "错误",
            KindFilter::Replay => "重放",
        }
    }
}

impl KindFilter {
    /// 持久化用的稳定标识；未知值回落为 `All`。
    pub fn stored(self) -> &'static str {
        match self {
            KindFilter::All => "all",
            KindFilter::Http => "http",
            KindFilter::Https => "https",
            KindFilter::Json => "json",
            KindFilter::Errors => "errors",
            KindFilter::Replay => "replay",
        }
    }

    pub fn from_stored(s: &str) -> Self {
        match s {
            "http" => KindFilter::Http,
            "https" => KindFilter::Https,
            "json" => KindFilter::Json,
            "errors" => KindFilter::Errors,
            "replay" => KindFilter::Replay,
            _ => KindFilter::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTab {
    Summary,
    Headers,
    Query,
    Body,
    Raw,
}

impl RequestTab {
    pub const ALL: [RequestTab; 5] = [
        RequestTab::Summary,
        RequestTab::Headers,
        RequestTab::Query,
        RequestTab::Body,
        RequestTab::Raw,
    ];

    pub fn label(self) -> &'static str {
        match self {
            RequestTab::Summary => "概要",
            RequestTab::Headers => "首部",
            RequestTab::Query => "查询",
            RequestTab::Body => "正文",
            RequestTab::Raw => "原始",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseTab {
    Summary,
    Headers,
    Body,
    Raw,
    Json,
}

impl ResponseTab {
    pub const ALL: [ResponseTab; 5] = [
        ResponseTab::Summary,
        ResponseTab::Headers,
        ResponseTab::Body,
        ResponseTab::Raw,
        ResponseTab::Json,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ResponseTab::Summary => "概要",
            ResponseTab::Headers => "首部",
            ResponseTab::Body => "正文",
            ResponseTab::Raw => "原始",
            ResponseTab::Json => "JSON",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Facet {
    pub name: String,
    pub count: usize,
    pub icon: IconName,
}

#[derive(Debug, Clone)]
pub struct RowItem {
    pub index: usize,
    pub summary: RequestSummary,
    pub client: String,
    pub pinned: bool,
    pub highlight: Highlight,
    pub comment: String,
}

#[derive(Debug, Clone)]
pub struct Detail {
    pub summary: RequestSummary,
    pub client: String,
    pub status: Option<u16>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub content_type: Option<String>,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub query: Vec<(String, String)>,
    pub request_body: String,
    pub response_body: String,
    /// 请求 body 解析为 JSON 后的美化文本（不是 JSON 时为 `None`）。
    pub request_json: Option<String>,
    /// 响应 body 解析为 JSON 后的美化文本（不是 JSON 时为 `None`）。
    pub response_json: Option<String>,
    pub request_raw: String,
    pub response_raw: String,
    pub response_content_type: Option<String>,
    pub pinned: bool,
    pub highlight: Highlight,
    pub comment: String,
}

/// 设置页里的更新状态。网络与安装都在后台线程完成，结果经 `poll` 搬回界面线程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(Box<updater::Available>),
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
    Installed(String),
    Failed(String),
}

impl UpdateState {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            UpdateState::Checking | UpdateState::Downloading { .. }
        )
    }
}

enum UpdateEvent {
    Checked(Result<Option<Box<updater::Available>>, updater::Error>),
    Progress { received: u64, total: u64 },
    Installed(Result<updater::Outcome, updater::Error>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub label: String,
    pub running: bool,
    pub failed: bool,
    pub listen: Option<String>,
    pub ca_path: Option<PathBuf>,
    pub error: Option<String>,
    pub captured: usize,
    pub system_proxy: bool,
    /// 根证书是否已安装到系统信任存储。
    pub ca_installed: bool,
}

impl Status {
    pub fn is_running(&self) -> bool {
        self.running
    }
}

/// 后台重放线程回传结果的通道。
type ReplayOutcomes = Arc<Mutex<Vec<(EditorSource, Result<RequestId, String>)>>>;

pub struct Model {
    pub app: App,
    pub settings: Settings,
    pub view: View,
    pub kind: KindFilter,
    pub method: Option<String>,
    pub query: String,
    pub host: Option<String>,
    pub client: Option<String>,
    pub pinned_only: bool,
    pub pinned: HashSet<RequestId>,
    pub selected: Option<RequestId>,
    pub auto_select: bool,
    pub request_tab: RequestTab,
    pub response_tab: ResponseTab,
    pub sort: SortKey,
    pub ascending: bool,
    pub rows: Vec<RowItem>,
    pub hosts: Vec<Facet>,
    pub clients: Vec<Facet>,
    pub detail: Option<Detail>,
    pub status: Status,
    pub settings_message: Option<(bool, String)>,
    pub notice: Option<String>,
    pub rules_dirty: bool,
    pub draft: SettingsDraft,
    pub expanded_sections: Sections,
    pub annotations: HashMap<RequestId, Annotation>,
    pub history_count: usize,
    pub store: Option<HistoryStore>,
    pub update: UpdateState,
    update_events: Arc<Mutex<Vec<UpdateEvent>>>,
    clients_by_id: HashMap<RequestId, String>,
    detail_dirty: bool,
    ca_installed: bool,
    rx: Option<Receiver<EngineEvent>>,
    engine: Option<Arc<ProxyEngine>>,
    runtime: Option<tokio::runtime::Runtime>,
    failure: Arc<Mutex<Option<String>>>,
    /// 重放任务在后台线程结束后把来源与 id/错误放回这里，由 `poll` 消费。
    replay_outcomes: ReplayOutcomes,
    pending_replay: Option<RequestId>,
    /// 按来源保留的未发送草稿，最近使用的排在末尾。
    drafts: Vec<(EditorSource, EditorDraft)>,
    editor_source: Option<EditorSource>,
    /// 打开时请求就已结束：整页空态，不进入编辑态。
    editor_ended: bool,
    pub editor_sending: bool,
    /// 最近一次轮询到的暂停队列；剩余时间从大到小，第一条即最近暂停的。
    pending: Vec<PendingSnapshot>,
    /// 轮询缓存：id 集合与整秒剩余时间不变就不重绘。
    pending_ticks: Vec<(RequestId, u64)>,
    /// 暂停中的 WebSocket 消息；剩余毫秒从大到小，第一条即最近暂停的。
    pending_ws: Vec<WsPendingSnapshot>,
    /// WS 暂停队列的轮询缓存。
    pending_ws_ticks: Vec<(RequestId, u64)>,
    /// 当前正在编辑的 WS 暂停消息 id。
    ws_message_id: Option<RequestId>,
    /// WS 帧负载的编辑草稿（文本）。
    ws_payload_draft: String,
    /// 当前帧是否为可编辑文本帧（opcode=1 且负载为合法 UTF-8）。
    ws_frame_editable: bool,
    /// 向当前 WS 连接注入文本帧的草稿。
    ws_replay_draft: String,
    /// 已推给引擎的过滤器；设置页编辑的草稿只有点「应用」才会复制到这里并保存。
    intercept_filter_applied: InterceptFilter,
    intercept_filter_draft: InterceptFilter,
    started: bool,
}

#[derive(Debug, Clone)]
pub struct SettingsDraft {
    pub port: String,
    pub max_body_mb: String,
    pub capture: bool,
    pub system_proxy: bool,
    pub appearance: AppearanceSetting,
}

impl SettingsDraft {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            port: settings.listen_addr.port().to_string(),
            max_body_mb: (settings.max_body_bytes / (1024 * 1024)).max(1).to_string(),
            capture: settings.capture_enabled,
            system_proxy: settings.system_proxy,
            appearance: settings.theme,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Sections {
    pub favorites: bool,
    pub apps: bool,
    pub domains: bool,
}

impl Default for Sections {
    fn default() -> Self {
        Self {
            favorites: true,
            apps: true,
            domains: true,
        }
    }
}

impl Model {
    pub fn new(settings: Settings) -> Self {
        let store = HistoryStore::open(default_history_path()).ok();
        Self::with_store(settings, store)
    }

    /// 指定历史数据库（`None` 表示只保存在内存）。
    pub fn with_store(settings: Settings, store: Option<HistoryStore>) -> Self {
        let mut app = App::new(settings.clone());
        let mut annotations = HashMap::new();
        if let Some(store) = &store {
            let limit = settings.store_capacity.clamp(1, 5000);
            let records = store.load_recent(limit);
            for record in records {
                annotations.insert(record.exchange.request.id, record.annotation);
                app.restore([record.exchange]);
            }
        }
        let history_count = store.as_ref().map_or(0, HistoryStore::count);
        let draft = SettingsDraft::from_settings(&settings);
        let intercept_filter_draft = settings.intercept_filter.clone();
        let intercept_filter_applied = intercept_filter_draft.clone();
        let ui = settings.ui.clone();
        let mut model = Self {
            app,
            settings,
            view: View::Traffic,
            kind: KindFilter::from_stored(&ui.kind),
            method: ui.method.clone(),
            query: ui.query.clone(),
            host: ui.host.clone(),
            client: ui.client.clone(),
            pinned_only: ui.pinned_only,
            pinned: HashSet::new(),
            selected: None,
            auto_select: false,
            request_tab: RequestTab::Summary,
            response_tab: ResponseTab::Summary,
            sort: SortKey::from_stored(&ui.sort),
            ascending: ui.ascending,
            rows: Vec::new(),
            hosts: Vec::new(),
            clients: Vec::new(),
            detail: None,
            status: Status::default(),
            settings_message: None,
            notice: None,
            rules_dirty: false,
            draft,
            expanded_sections: Sections::default(),
            annotations,
            history_count,
            store,
            update: UpdateState::Idle,
            update_events: Arc::new(Mutex::new(Vec::new())),
            clients_by_id: HashMap::new(),
            detail_dirty: false,
            ca_installed: false,
            rx: None,
            engine: None,
            runtime: None,
            failure: Arc::new(Mutex::new(None)),
            replay_outcomes: Arc::new(Mutex::new(Vec::new())),
            pending_replay: None,
            drafts: Vec::new(),
            editor_source: None,
            editor_ended: false,
            editor_sending: false,
            pending: Vec::new(),
            pending_ticks: Vec::new(),
            pending_ws: Vec::new(),
            pending_ws_ticks: Vec::new(),
            ws_message_id: None,
            ws_payload_draft: String::new(),
            ws_frame_editable: false,
            ws_replay_draft: String::new(),
            intercept_filter_applied,
            intercept_filter_draft,
            started: false,
        };
        for summary in model.app.requests.iter() {
            if let Some(exchange) = model.app.exchange(summary.id) {
                model
                    .clients_by_id
                    .insert(summary.id, crate::format::client_name(&exchange.request));
            }
        }
        model.refresh();
        model.refresh_ca_installed();
        model
    }

    pub fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        self.apply_appearance();
        self.start_engine();
        self.refresh();
    }

    pub fn shutdown(&mut self) {
        self.stop_engine();
        self.persist_ui_prefs();
    }

    /// 把当前筛选 / 排序状态写回设置并落盘，下次启动恢复。
    fn persist_ui_prefs(&mut self) {
        self.settings.ui = UiPrefs {
            kind: self.kind.stored().to_string(),
            method: self.method.clone(),
            query: self.query.clone(),
            host: self.host.clone(),
            client: self.client.clone(),
            pinned_only: self.pinned_only,
            sort: self.sort.stored().to_string(),
            ascending: self.ascending,
        };
        let _ = self.settings.save(&default_settings_path());
    }

    /// 从事件桥取走已到达的事件；有变化时返回 `true`。
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut events = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.apply_event(event);
            changed = true;
        }
        if let Some(error) = self.failure.lock().ok().and_then(|mut slot| slot.take()) {
            self.app.handle_event(EngineEvent::Log {
                level: LogLevel::Error,
                message: error,
            });
            changed = true;
        }
        let outcomes = self
            .replay_outcomes
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default();
        for (source, outcome) in outcomes {
            self.editor_sending = false;
            match outcome {
                Ok(id) => {
                    // 只关闭发起重放的那个编辑器；期间打开的断点编辑页要保留。
                    if self.editor_source == Some(source) {
                        self.editor_source = None;
                        if self.view == View::Editor {
                            self.view = View::Traffic;
                        }
                    }
                    self.status.error = None;
                    self.pending_replay = Some(id);
                }
                // 失败时保留编辑器与草稿，用户可以改完再发。
                Err(message) => self.status.error = Some(format!("发送失败：{message}")),
            }
            changed = true;
        }
        if let Some(id) = self.pending_replay
            && self.app.exchange(id).is_some()
        {
            self.selected = Some(id);
            self.pending_replay = None;
            changed = true;
        }
        let update_events = self
            .update_events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default();
        for event in update_events {
            self.apply_update_event(event);
            changed = true;
        }
        if self.refresh_pending() {
            changed = true;
        }
        if changed {
            self.refresh();
        }
        changed
    }

    /// 每 120ms 轮询一次 HTTP 与 WS 暂停队列，只有 id 集合或整秒剩余时间变化才触发重绘。
    fn refresh_pending(&mut self) -> bool {
        let mut snapshots = self
            .engine
            .as_ref()
            .map(|engine| engine.pending_intercepts())
            .unwrap_or_default();
        // 最近暂停的剩余时间最长；队列切换与「最近一条」都按这个顺序。
        snapshots.sort_by_key(|left| std::cmp::Reverse(left.remaining));
        let mut ticks: Vec<(RequestId, u64)> = snapshots
            .iter()
            .map(|snapshot| (snapshot.id, snapshot.remaining.as_secs()))
            .collect();
        ticks.sort_by_key(|(id, _)| *id);

        let mut ws_snapshots = self
            .engine
            .as_ref()
            .map(|engine| engine.pending_websocket_intercepts())
            .unwrap_or_default();
        ws_snapshots.sort_by_key(|left| std::cmp::Reverse(left.remaining_ms));
        let mut ws_ticks: Vec<(RequestId, u64)> = ws_snapshots
            .iter()
            .map(|snapshot| (snapshot.message_id, snapshot.remaining_ms / 1000))
            .collect();
        ws_ticks.sort_by_key(|(id, _)| *id);

        if ticks == self.pending_ticks && ws_ticks == self.pending_ws_ticks {
            return false;
        }
        self.pending = snapshots;
        self.pending_ticks = ticks;
        self.pending_ws = ws_snapshots;
        self.pending_ws_ticks = ws_ticks;
        true
    }

    fn apply_update_event(&mut self, event: UpdateEvent) {
        match event {
            UpdateEvent::Checked(Ok(None)) => self.update = UpdateState::UpToDate,
            UpdateEvent::Checked(Ok(Some(available))) => {
                self.update = UpdateState::Available(available);
            }
            UpdateEvent::Checked(Err(error)) => {
                self.update = UpdateState::Failed(error.to_string())
            }
            UpdateEvent::Progress { received, total } => {
                if let UpdateState::Downloading {
                    received: current,
                    total: current_total,
                    ..
                } = &mut self.update
                {
                    *current = received;
                    *current_total = total;
                }
            }
            UpdateEvent::Installed(Ok(
                updater::Outcome::Replaced | updater::Outcome::Scheduled,
            )) => {
                self.update = UpdateState::Installed("更新已安装，正在重新启动…".to_owned());
                std::process::exit(0);
            }
            UpdateEvent::Installed(Ok(outcome)) => {
                self.update = UpdateState::Installed(outcome.message());
            }
            UpdateEvent::Installed(Err(error)) => {
                self.update = UpdateState::Failed(error.to_string());
            }
        }
    }

    /// 在后台线程检查更新。
    pub fn check_update(&mut self) {
        if self.update.is_busy() {
            return;
        }
        self.update = UpdateState::Checking;
        let events = self.update_events.clone();
        thread::spawn(move || {
            let result = updater::check().map(|available| available.map(Box::new));
            if let Ok(mut queue) = events.lock() {
                queue.push(UpdateEvent::Checked(result));
            }
        });
    }

    /// 下载并安装已知的新版本；界面会在替换完成后自动重启。
    pub fn install_update(&mut self) {
        let UpdateState::Available(available) = self.update.clone() else {
            return;
        };
        let version = available.version.to_string();
        self.update = UpdateState::Downloading {
            version: version.clone(),
            received: 0,
            total: 0,
        };
        let events = self.update_events.clone();
        thread::spawn(move || {
            let progress_events = events.clone();
            let result = updater::apply(&available, true, |progress| {
                if let Ok(mut queue) = progress_events.lock() {
                    // 只保留最新一条进度，避免轮询间隔里堆积。
                    queue.retain(|event| !matches!(event, UpdateEvent::Progress { .. }));
                    queue.push(UpdateEvent::Progress {
                        received: progress.received,
                        total: progress.total,
                    });
                }
            });
            if let Ok(mut queue) = events.lock() {
                queue.push(UpdateEvent::Installed(result));
            }
        });
    }

    fn apply_event(&mut self, event: EngineEvent) {
        if let EngineEvent::RequestCompleted { exchange } = &event {
            if let Some(store) = &self.store {
                store.insert_exchange(exchange, self.app.requests.capacity());
            }
            self.history_count += 1;
        }
        match &event {
            EngineEvent::RequestStarted { request } => {
                self.clients_by_id
                    .insert(request.id, format::client_name(request));
            }
            EngineEvent::RequestCompleted { exchange } => {
                self.clients_by_id
                    .insert(exchange.request.id, format::client_name(&exchange.request));
                if self.auto_select {
                    self.selected = Some(exchange.request.id);
                    self.detail_dirty = true;
                } else if self.selected == Some(exchange.request.id) {
                    self.detail_dirty = true;
                }
            }
            EngineEvent::Started { .. } => {
                self.status.error = None;
            }
            _ => {}
        }
        self.app.handle_event(event);
        self.detail_dirty = true;
    }

    fn refresh(&mut self) {
        let live: HashSet<RequestId> = self.app.requests.iter().map(|row| row.id).collect();
        self.clients_by_id.retain(|id, _| live.contains(id));
        self.rebuild_rows();
        self.rebuild_facets();
        if self.detail_dirty || self.detail.is_none() {
            self.rebuild_detail();
            self.detail_dirty = false;
        }
        self.refresh_status();
    }

    fn refresh_status(&mut self) {
        let mut status = Status {
            label: self.app.status.label().to_string(),
            running: self.app.status == EngineStatus::Running,
            failed: self.app.status == EngineStatus::Failed,
            listen: self.app.listen_addr.clone(),
            ca_path: self.app.ca_cert_path.clone(),
            error: self.app.last_error.clone(),
            captured: self.app.requests.len(),
            system_proxy: self.settings.system_proxy,
            ca_installed: self.ca_installed,
        };
        if self.engine.is_some() && !status.running && !status.failed {
            status.label = "启动中".to_string();
        }
        if let Some(error) = self.failure.lock().ok().and_then(|slot| slot.clone()) {
            status.error = Some(error);
        }
        self.status = status;
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::with_capacity(self.app.requests.len());
        for (position, summary) in self.app.requests.iter().enumerate() {
            if !self.matches(summary) {
                continue;
            }
            let client = self
                .clients_by_id
                .get(&summary.id)
                .cloned()
                .unwrap_or_else(|| "未知".to_string());
            let annotation = self
                .annotations
                .get(&summary.id)
                .cloned()
                .unwrap_or_default();
            rows.push(RowItem {
                index: position + 1,
                summary: summary.clone(),
                client,
                pinned: self.pinned.contains(&summary.id),
                highlight: annotation.highlight,
                comment: annotation.comment,
            });
        }
        let sort = self.sort;
        let ascending = self.ascending;
        rows.sort_by(|a, b| {
            let order = match sort {
                SortKey::Index => a.index.cmp(&b.index),
                SortKey::Url => a.summary.url.cmp(&b.summary.url),
                SortKey::Client => a.client.cmp(&b.client),
                SortKey::Method => a.summary.method.cmp(&b.summary.method),
                SortKey::Status => a.summary.status.cmp(&b.summary.status),
                SortKey::Time => a.summary.started_at.cmp(&b.summary.started_at),
                SortKey::Duration => a.summary.duration_ms.cmp(&b.summary.duration_ms),
                SortKey::RequestSize => a.summary.request_bytes.cmp(&b.summary.request_bytes),
                SortKey::ResponseSize => a.summary.response_bytes.cmp(&b.summary.response_bytes),
            }
            .then_with(|| a.index.cmp(&b.index));
            if ascending { order } else { order.reverse() }
        });
        self.rows = rows;
    }

    fn rebuild_facets(&mut self) {
        let mut hosts: HashMap<String, usize> = HashMap::new();
        let mut clients: HashMap<String, usize> = HashMap::new();
        for summary in self.app.requests.iter() {
            *hosts.entry(summary.host.clone()).or_default() += 1;
            let client = self
                .clients_by_id
                .get(&summary.id)
                .cloned()
                .unwrap_or_else(|| "未知".to_string());
            *clients.entry(client).or_default() += 1;
        }
        self.hosts = facet_list(hosts, IconName::Globe);
        self.clients = facet_list(clients, IconName::App);
    }

    fn rebuild_detail(&mut self) {
        let Some(id) = self.selected else {
            self.detail = None;
            return;
        };
        let Some(exchange) = self.app.exchange(id) else {
            self.detail = None;
            self.selected = None;
            return;
        };
        let summary = self
            .app
            .requests
            .get(id)
            .cloned()
            .unwrap_or_else(|| exchange.summary());
        let client = self
            .clients_by_id
            .get(&id)
            .cloned()
            .unwrap_or_else(|| "未知".to_string());
        let request_content_type =
            format::content_type(&exchange.request.headers).map(str::to_string);
        let mut request_body =
            format::body_preview(&exchange.request.body, request_content_type.as_deref());
        let request_json =
            format::json_preview(&exchange.request.body, request_content_type.as_deref()).map(
                |text| {
                    body_note(
                        text,
                        exchange.request.body_truncated,
                        exchange.request.body_complete,
                    )
                },
            );
        if exchange.request.body_truncated {
            request_body.push_str("\n\n… 已按抓取上限截断");
        } else if !exchange.request.body_complete {
            request_body.push_str("\n\n… body 尚未读完");
        }
        let response_content_type = exchange
            .response
            .as_ref()
            .and_then(|response| format::content_type(&response.headers))
            .map(str::to_string);
        let mut response_body = exchange.response.as_ref().map_or_else(
            || "（等待响应）".to_string(),
            |response| format::body_preview(&response.body, response_content_type.as_deref()),
        );
        let response_json = exchange.response.as_ref().and_then(|response| {
            format::json_preview(&response.body, response_content_type.as_deref())
                .map(|text| body_note(text, response.body_truncated, response.body_complete))
        });
        if let Some(response) = &exchange.response {
            if response.body_truncated {
                response_body.push_str("\n\n… 已按抓取上限截断");
            } else if !response.body_complete {
                response_body.push_str("\n\n… body 尚未读完");
            }
        }
        self.detail = Some(Detail {
            summary,
            client,
            status: exchange.status(),
            error: exchange.error.clone(),
            duration_ms: exchange.duration_ms,
            request_bytes: exchange.request.body.len() as u64,
            response_bytes: exchange
                .response
                .as_ref()
                .map_or(0, |response| response.body.len() as u64),
            content_type: request_content_type.clone(),
            request_headers: format::headers_rows(&exchange.request.headers),
            response_headers: exchange
                .response
                .as_ref()
                .map(|response| format::headers_rows(&response.headers))
                .unwrap_or_default(),
            query: format::query_pairs(&exchange.request.url),
            request_body,
            response_body,
            request_json,
            response_json,
            request_raw: format::raw_request(&exchange.request),
            response_raw: exchange
                .response
                .as_ref()
                .map(format::raw_response)
                .unwrap_or_else(|| "（等待响应）".to_string()),
            response_content_type,
            pinned: self.pinned.contains(&id),
            highlight: self
                .annotations
                .get(&id)
                .map_or(Highlight::None, |annotation| annotation.highlight),
            comment: self
                .annotations
                .get(&id)
                .map(|annotation| annotation.comment.clone())
                .unwrap_or_default(),
        });
    }

    fn matches(&self, summary: &RequestSummary) -> bool {
        if self.pinned_only && !self.pinned.contains(&summary.id) {
            return false;
        }
        if let Some(host) = &self.host
            && &summary.host != host
        {
            return false;
        }
        if let Some(client) = &self.client {
            let row_client = self
                .clients_by_id
                .get(&summary.id)
                .cloned()
                .unwrap_or_else(|| "未知".to_string());
            if &row_client != client {
                return false;
            }
        }
        if let Some(method) = &self.method
            && !summary.method.eq_ignore_ascii_case(method)
        {
            return false;
        }
        match self.kind {
            KindFilter::All => {}
            KindFilter::Http => {
                if summary.scheme != Scheme::Http {
                    return false;
                }
            }
            KindFilter::Https => {
                if summary.scheme != Scheme::Https {
                    return false;
                }
            }
            KindFilter::Json => {
                let is_json = self.app.exchange(summary.id).is_some_and(|exchange| {
                    format::is_json(format::content_type(&exchange.request.headers))
                        || exchange.response.as_ref().is_some_and(|response| {
                            format::is_json(format::content_type(&response.headers))
                        })
                });
                if !is_json {
                    return false;
                }
            }
            KindFilter::Errors => {
                let is_error =
                    summary.error.is_some() || summary.status.is_some_and(|status| status >= 400);
                if !is_error {
                    return false;
                }
            }
            KindFilter::Replay => {
                if summary.origin != Origin::Replay {
                    return false;
                }
            }
        }
        let query = self.query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        summary.url.to_lowercase().contains(&query)
            || summary.host.to_lowercase().contains(&query)
            || summary.method.to_lowercase().contains(&query)
            || self.exchange_matches_query(summary.id, &query)
    }

    /// 查询串是否命中请求/响应的首部、正文或错误文本（大小写不敏感）。
    fn exchange_matches_query(&self, id: RequestId, query: &str) -> bool {
        let Some(exchange) = self.app.exchange(id) else {
            return false;
        };
        let request = &exchange.request;
        if request.headers.iter().any(|h| {
            h.name.to_lowercase().contains(query) || h.value.to_lowercase().contains(query)
        }) || String::from_utf8_lossy(&request.body)
            .to_lowercase()
            .contains(query)
        {
            return true;
        }
        if let Some(response) = &exchange.response
            && (response.headers.iter().any(|h| {
                h.name.to_lowercase().contains(query) || h.value.to_lowercase().contains(query)
            }) || response.trailers.iter().any(|h| {
                h.name.to_lowercase().contains(query) || h.value.to_lowercase().contains(query)
            }) || String::from_utf8_lossy(&response.body)
                .to_lowercase()
                .contains(query))
        {
            return true;
        }
        exchange
            .error
            .as_ref()
            .is_some_and(|e| e.to_lowercase().contains(query))
    }

    pub fn select(&mut self, id: RequestId) {
        self.selected = Some(id);
        self.request_tab = RequestTab::Summary;
        self.response_tab = ResponseTab::Summary;
        self.detail_dirty = true;
        self.refresh();
    }

    /// 键盘 ↑/↓ 在筛选后的行列表里移动选中项，返回新行在 `rows` 中的索引。
    /// 非主页面（设置/规则/编辑器）不响应，交由文本框自行处理。
    pub fn select_relative(&mut self, delta: isize) -> Option<usize> {
        if self.view != View::Traffic || self.rows.is_empty() {
            return None;
        }
        let current = self
            .selected
            .and_then(|id| self.rows.iter().position(|row| row.summary.id == id));
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize,
            None => {
                if delta < 0 {
                    self.rows.len() - 1
                } else {
                    0
                }
            }
        };
        let row = self.rows.get(next)?;
        self.selected = Some(row.summary.id);
        self.detail_dirty = true;
        self.refresh();
        Some(next)
    }

    pub fn clear(&mut self) {
        self.app.clear();
        self.pinned.clear();
        self.annotations.clear();
        self.selected = None;
        self.detail = None;
        self.clients_by_id.clear();
        self.refresh();
    }

    pub fn toggle_pin(&mut self) {
        let Some(id) = self.selected else {
            return;
        };
        self.toggle_pin_id(id);
    }

    pub fn toggle_pin_id(&mut self, id: RequestId) {
        if !self.pinned.remove(&id) {
            self.pinned.insert(id);
        }
        if self.selected == Some(id) {
            self.detail_dirty = true;
        }
        self.refresh();
    }

    pub fn remove(&mut self, id: RequestId) {
        self.app.remove(id);
        self.pinned.remove(&id);
        self.clients_by_id.remove(&id);
        self.annotations.remove(&id);
        if let Some(store) = &self.store {
            store.delete(id);
        }
        self.history_count = self.history_count.saturating_sub(1);
        if self.selected == Some(id) {
            self.selected = None;
            self.detail = None;
            self.detail_dirty = true;
        }
        self.refresh();
    }

    /// 删除全部重放记录（`origin=Replay`），返回删除条数。
    pub fn remove_replay_records(&mut self) -> usize {
        let ids: Vec<RequestId> = self
            .app
            .requests
            .iter()
            .filter(|summary| summary.origin == Origin::Replay)
            .map(|summary| summary.id)
            .collect();
        if ids.is_empty() {
            return 0;
        }
        for id in &ids {
            self.app.remove(*id);
            self.pinned.remove(id);
            self.clients_by_id.remove(id);
            self.annotations.remove(id);
        }
        if let Some(store) = &self.store {
            store.delete_many(&ids);
        }
        self.history_count = self.history_count.saturating_sub(ids.len());
        if self.selected.is_some_and(|id| ids.contains(&id)) {
            self.selected = None;
            self.detail = None;
            self.detail_dirty = true;
        }
        self.notice = Some(format!("已删除 {} 条重放记录", ids.len()));
        self.refresh();
        ids.len()
    }

    pub fn annotation(&self, id: RequestId) -> Annotation {
        self.annotations.get(&id).cloned().unwrap_or_default()
    }

    pub fn set_highlight(&mut self, id: RequestId, highlight: Highlight) {
        let annotation = self.annotations.entry(id).or_default();
        annotation.highlight = highlight;
        if let Some(store) = &self.store {
            store.update_annotation(id, annotation);
        }
        if self.selected == Some(id) {
            self.detail_dirty = true;
        }
        self.refresh();
    }

    pub fn set_comment(&mut self, id: RequestId, comment: String) {
        let annotation = self.annotations.entry(id).or_default();
        annotation.comment = comment;
        if let Some(store) = &self.store {
            store.update_annotation(id, annotation);
        }
        if self.selected == Some(id) {
            self.detail_dirty = true;
        }
        self.refresh();
    }

    pub fn persist_annotation(&self, id: RequestId) {
        if let Some(store) = &self.store
            && let Some(annotation) = self.annotations.get(&id)
        {
            store.update_annotation(id, annotation);
        }
    }

    pub fn clear_history(&mut self) {
        if let Some(store) = &self.store {
            store.clear();
        }
        self.annotations.clear();
        self.history_count = 0;
        self.clear();
    }

    pub fn url_of(&self, id: RequestId) -> Option<String> {
        self.app.requests.get(id).map(|summary| summary.url.clone())
    }

    pub fn curl_of(&self, id: RequestId) -> Option<String> {
        self.app
            .exchange(id)
            .map(|exchange| crate::format::curl(&exchange.request))
    }

    pub fn request_raw_of(&self, id: RequestId) -> Option<String> {
        self.app
            .exchange(id)
            .map(|exchange| crate::format::raw_request(&exchange.request))
    }

    pub fn response_raw_of(&self, id: RequestId) -> Option<String> {
        self.app.exchange(id).map(|exchange| {
            exchange
                .response
                .as_ref()
                .map(crate::format::raw_response)
                .unwrap_or_else(String::new)
        })
    }

    pub fn set_kind(&mut self, kind: KindFilter) {
        self.kind = kind;
        self.refresh();
    }

    pub fn set_method(&mut self, method: Option<String>) {
        self.method = method;
        self.refresh();
    }

    pub fn reset_filters(&mut self) {
        self.query.clear();
        self.kind = KindFilter::All;
        self.method = None;
        self.host = None;
        self.client = None;
        self.pinned_only = false;
        self.refresh();
    }

    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.refresh();
    }

    pub fn set_host(&mut self, host: Option<String>) {
        self.host = host;
        self.refresh();
    }

    pub fn set_client(&mut self, client: Option<String>) {
        self.client = client;
        self.refresh();
    }

    pub fn set_pinned_only(&mut self, pinned: bool) {
        self.pinned_only = pinned;
        self.refresh();
    }

    pub fn set_request_tab(&mut self, tab: RequestTab) {
        self.request_tab = tab;
    }

    pub fn set_response_tab(&mut self, tab: ResponseTab) {
        self.response_tab = tab;
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
        self.settings_message = None;
        if view != View::Editor {
            self.editor_source = None;
            self.editor_sending = false;
        }
        if view != View::WsFrame {
            self.ws_message_id = None;
            self.ws_payload_draft.clear();
            self.ws_frame_editable = false;
            self.ws_replay_draft.clear();
        }
        if view == View::Settings {
            self.draft = SettingsDraft::from_settings(&self.settings);
            self.refresh_ca_installed();
        }
    }

    pub fn set_draft_port(&mut self, value: String) {
        self.draft.port = value;
    }

    pub fn set_draft_max_body(&mut self, value: String) {
        self.draft.max_body_mb = value;
    }

    pub fn set_draft_capture(&mut self, value: bool) {
        self.draft.capture = value;
    }

    pub fn set_draft_system_proxy(&mut self, value: bool) {
        self.draft.system_proxy = value;
    }

    pub fn set_draft_appearance(&mut self, value: AppearanceSetting) {
        self.draft.appearance = value;
        self.settings.theme = value;
        self.apply_appearance();
        let _ = self.settings.save(&default_settings_path());
    }

    pub fn apply_draft(&mut self) {
        let port = self.draft.port.trim().parse::<u16>();
        let max_body = self.draft.max_body_mb.trim().parse::<usize>();
        let (Ok(port), Ok(max_body)) = (port, max_body) else {
            self.settings_message = Some((false, "端口与正文上限必须是数字".to_string()));
            return;
        };
        let capture = self.draft.capture;
        let system_proxy = self.draft.system_proxy;
        let appearance = self.draft.appearance;
        self.apply_settings(port, capture, system_proxy, max_body, appearance);
    }

    pub fn set_auto_select(&mut self, value: bool) {
        self.auto_select = value;
    }

    pub fn set_sort(&mut self, key: SortKey) {
        if self.sort == key {
            self.ascending = !self.ascending;
        } else {
            self.sort = key;
            self.ascending = true;
        }
        self.refresh();
    }

    pub fn toggle_sort(&mut self) {
        if self.sort == SortKey::Index {
            self.ascending = !self.ascending;
        } else {
            self.sort = SortKey::Index;
            self.ascending = false;
        }
        self.refresh();
    }

    pub fn toggle_section(&mut self, section: Section) {
        match section {
            Section::Favorites => {
                self.expanded_sections.favorites = !self.expanded_sections.favorites
            }
            Section::Apps => self.expanded_sections.apps = !self.expanded_sections.apps,
            Section::Domains => self.expanded_sections.domains = !self.expanded_sections.domains,
        }
    }

    /// 打开当前选中记录的编辑器。
    pub fn edit_selected(&mut self) {
        match self.selected {
            Some(id) => {
                self.open_editor(EditorSource::Replay(id));
            }
            None => self.status.error = Some("没有选中的请求".to_string()),
        }
    }

    pub fn edit_request(&mut self, id: RequestId) {
        self.open_editor(EditorSource::Replay(id));
    }

    /// 打开编辑器；同一来源的草稿原样回来，否则从记录预填。
    pub fn open_editor(&mut self, source: EditorSource) -> bool {
        // 暂停请求在打开前已经结束：整页空态，不给出可提交的编辑态。
        if let EditorSource::Intercept(id) = source
            && self.status.running
            && self.pending.iter().all(|snapshot| snapshot.id != id)
        {
            self.editor_source = Some(source);
            self.editor_ended = true;
            self.editor_sending = false;
            self.status.error = None;
            self.view = View::Editor;
            return true;
        }
        self.editor_ended = false;
        match self.draft_index(source) {
            Some(index) => {
                let entry = self.drafts.remove(index);
                self.drafts.push(entry);
            }
            None => {
                let Some(request) = self.capture(source) else {
                    self.status.error = Some("请求已不在记录中".to_string());
                    return false;
                };
                if self.drafts.len() >= DRAFT_CAPACITY {
                    self.drafts.remove(0);
                }
                let draft = EditorDraft::from_edit(RequestEdit::from_request(&request));
                self.drafts.push((source, draft));
            }
        }
        self.editor_source = Some(source);
        self.editor_sending = false;
        self.status.error = None;
        self.view = View::Editor;
        true
    }

    pub fn close_editor(&mut self) {
        if self.view != View::Editor {
            return;
        }
        self.editor_source = None;
        self.editor_ended = false;
        self.editor_sending = false;
        self.view = View::Traffic;
    }

    pub fn editor_source(&self) -> Option<EditorSource> {
        self.editor_source
    }

    /// 打开时请求已结束。
    pub fn editor_ended(&self) -> bool {
        self.editor_ended
    }

    /// 暂停请求在编辑中被放行（超时、关闭开关或提交返回 false）。
    pub fn editor_stale(&self) -> bool {
        if self.editor_ended {
            return false;
        }
        let Some(EditorSource::Intercept(id)) = self.editor_source else {
            return false;
        };
        self.status.running && self.pending.iter().all(|snapshot| snapshot.id != id)
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len() + self.pending_ws.len()
    }

    pub fn pending_http_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_ws_count(&self) -> usize {
        self.pending_ws.len()
    }

    /// 最近暂停项（HTTP 请求或 WS 消息）的剩余整秒，用于暂停条文案。
    pub fn pending_seconds(&self) -> Option<u64> {
        let http = self.pending.first().map(|s| s.remaining.as_secs());
        let ws = self.pending_ws.first().map(|s| s.remaining_ms / 1000);
        match (http, ws) {
            (Some(http), Some(ws)) => Some(http.max(ws)),
            (Some(http), None) => Some(http),
            (None, Some(ws)) => Some(ws),
            (None, None) => None,
        }
    }

    /// 当前编辑的暂停请求在队列中的位置（从 1 开始）与队列长度。
    pub fn pending_position(&self) -> Option<(usize, usize)> {
        let EditorSource::Intercept(id) = self.editor_source? else {
            return None;
        };
        let index = self.pending.iter().position(|snapshot| snapshot.id == id)?;
        Some((index + 1, self.pending.len()))
    }

    /// 暂停条上的「查看」：打开 HTTP 与 WS 两队列中剩余时间更长（更晚暂停）的那条。
    pub fn view_pending(&mut self) {
        let http = self.pending.first().map(|s| s.remaining);
        let ws = self
            .pending_ws
            .first()
            .map(|s| Duration::from_millis(s.remaining_ms));
        let open_ws = match (http, ws) {
            (Some(http), Some(ws)) => ws > http,
            (None, Some(_)) => true,
            _ => false,
        };
        if open_ws {
            if let Some(snapshot) = self.pending_ws.first() {
                let id = snapshot.message_id;
                self.open_ws_frame(id);
            }
        } else if let Some(snapshot) = self.pending.first() {
            self.open_editor(EditorSource::Intercept(snapshot.id));
        }
    }

    /// 队列里切到下一条暂停请求；每条草稿按来源保留。
    pub fn next_pending(&mut self) {
        if self.pending.len() < 2 {
            return;
        }
        let current = match self.editor_source {
            Some(EditorSource::Intercept(id)) => self.pending.iter().position(|s| s.id == id),
            _ => None,
        };
        let index = current.map_or(0, |index| (index + 1) % self.pending.len());
        let id = self.pending[index].id;
        self.open_editor(EditorSource::Intercept(id));
    }

    /// 打开一条暂停中的 WS 消息到帧编辑页。
    pub fn open_ws_frame(&mut self, message_id: RequestId) {
        let Some(snapshot) = self
            .pending_ws
            .iter()
            .find(|snapshot| snapshot.message_id == message_id)
            .cloned()
        else {
            self.status.error = Some("该 WS 消息已不在暂停队列中".to_string());
            return;
        };
        self.ws_message_id = Some(message_id);
        // 只有文本帧（opcode=1）且负载是合法 UTF-8 才允许改包，
        // 二进制 / 分片帧只能查看并原样放行，避免 lossy 文本往返损坏负载。
        self.ws_frame_editable = snapshot.frame.opcode == 0x1
            && std::str::from_utf8(&snapshot.frame.payload).is_ok();
        self.ws_payload_draft = String::from_utf8_lossy(&snapshot.frame.payload).into_owned();
        self.status.error = None;
        self.view = View::WsFrame;
    }

    pub fn close_ws_frame(&mut self) {
        if self.view != View::WsFrame {
            return;
        }
        self.ws_message_id = None;
        self.ws_payload_draft.clear();
        self.ws_frame_editable = false;
        self.ws_replay_draft.clear();
        self.view = View::Traffic;
    }

    /// 当前 WS 帧编辑页对应的暂停快照。
    pub fn ws_frame_snapshot(&self) -> Option<WsPendingSnapshot> {
        let id = self.ws_message_id?;
        self.pending_ws
            .iter()
            .find(|snapshot| snapshot.message_id == id)
            .cloned()
    }

    pub fn ws_payload_draft(&self) -> &str {
        &self.ws_payload_draft
    }

    pub fn ws_frame_editable(&self) -> bool {
        self.ws_frame_editable
    }

    pub fn current_ws_message_id(&self) -> Option<RequestId> {
        self.ws_message_id
    }

    pub fn ws_replay_draft(&self) -> &str {
        &self.ws_replay_draft
    }

    pub fn set_ws_replay_draft(&mut self, value: String) {
        self.ws_replay_draft = value;
    }

    pub fn set_ws_payload(&mut self, value: String) {
        self.ws_payload_draft = value;
    }

    /// 暂停消息在编辑期间被放行（超时、关闭开关或提交返回 false）。
    pub fn ws_frame_stale(&self) -> bool {
        let Some(id) = self.ws_message_id else {
            return false;
        };
        self.status.running && self.pending_ws.iter().all(|s| s.message_id != id)
    }

    /// 当前编辑的 WS 消息在队列中的位置（从 1 开始）与队列长度。
    pub fn ws_frame_position(&self) -> Option<(usize, usize)> {
        let id = self.ws_message_id?;
        let index = self.pending_ws.iter().position(|s| s.message_id == id)?;
        Some((index + 1, self.pending_ws.len()))
    }

    /// 切换到队列里的下一条 WS 暂停消息。
    pub fn next_pending_ws(&mut self) {
        if self.pending_ws.len() < 2 {
            return;
        }
        let current = self
            .ws_message_id
            .and_then(|id| self.pending_ws.iter().position(|s| s.message_id == id));
        let index = current.map_or(0, |index| (index + 1) % self.pending_ws.len());
        let id = self.pending_ws[index].message_id;
        self.open_ws_frame(id);
    }

    /// 提交一条暂停 WS 消息的决定；失败的 id 说明它已超时或被别的路径放行。
    pub fn resolve_ws(&mut self, message_id: RequestId, decision: WsInterceptDecision) {
        let Some(engine) = self.engine.clone() else {
            self.status.error = Some("发送失败：引擎未启动".to_string());
            return;
        };
        if engine.resolve_websocket_intercept(message_id, decision) {
            self.ws_message_id = None;
            self.ws_payload_draft.clear();
            self.ws_frame_editable = false;
            self.ws_replay_draft.clear();
            if self.view == View::WsFrame {
                self.view = View::Traffic;
            }
            self.status.error = None;
        } else {
            self.pending_ws.retain(|s| s.message_id != message_id);
            self.pending_ws_ticks
                .retain(|(pending_id, _)| *pending_id != message_id);
        }
    }

    /// 向一条存活的 WS 连接注入一条文本消息（重放）。
    pub fn replay_ws(&mut self, connection_id: RequestId, payload: String) {
        let Some(engine) = self.engine.clone() else {
            self.status.error = Some("发送失败：引擎未启动".to_string());
            return;
        };
        if engine.replay_websocket(connection_id, payload.into_bytes()) {
            self.notice = Some("已注入一条文本帧".to_string());
            self.status.error = None;
        } else {
            self.status.error = Some("该连接已断开，无法重放".to_string());
        }
        self.refresh();
    }

    pub fn editor_draft(&self) -> Option<&EditorDraft> {
        let source = self.editor_source?;
        self.draft_index(source).map(|index| &self.drafts[index].1)
    }

    /// 首部行数；行内取值走 `editor_draft`，避免输入时整页重建。
    pub fn editor_header_count(&self) -> usize {
        self.editor_draft().map_or(0, |draft| draft.headers.len())
    }

    fn editor_draft_mut(&mut self) -> Option<&mut EditorDraft> {
        let source = self.editor_source?;
        let index = self.draft_index(source)?;
        Some(&mut self.drafts[index].1)
    }

    fn draft_index(&self, source: EditorSource) -> Option<usize> {
        self.drafts.iter().position(|(saved, _)| *saved == source)
    }

    fn capture(&self, source: EditorSource) -> Option<CapturedRequest> {
        match source {
            EditorSource::Replay(id) => self.app.exchange(id).map(|e| e.request.clone()),
            EditorSource::Intercept(id) => self
                .engine
                .as_ref()?
                .pending_request(id)
                .map(|request| (*request).clone()),
        }
    }

    pub fn set_editor_tab(&mut self, tab: EditorTab) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.tab = tab;
        }
    }

    pub fn set_editor_method(&mut self, value: String) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.method = value;
        }
    }

    pub fn set_editor_url(&mut self, value: String) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.url = value;
        }
    }

    pub fn set_editor_header_name(&mut self, index: usize, value: String) {
        if let Some((name, _)) = self
            .editor_draft_mut()
            .and_then(|draft| draft.headers.get_mut(index))
        {
            *name = value;
        }
    }

    pub fn set_editor_header_value(&mut self, index: usize, value: String) {
        if let Some((_, header_value)) = self
            .editor_draft_mut()
            .and_then(|draft| draft.headers.get_mut(index))
        {
            *header_value = value;
        }
    }

    pub fn add_editor_header(&mut self) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.headers.push((String::new(), String::new()));
        }
    }

    pub fn remove_editor_header(&mut self, index: usize) {
        if let Some(draft) = self.editor_draft_mut()
            && index < draft.headers.len()
        {
            draft.headers.remove(index);
        }
    }

    pub fn set_editor_body(&mut self, value: String) {
        if let Some(draft) = self.editor_draft_mut()
            && let DraftBody::Text(text) = &mut draft.body
        {
            *text = value;
        }
    }

    pub fn set_editor_allow_incomplete(&mut self, value: bool) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.allow_incomplete = value;
        }
    }

    pub fn editor_respond_open(&self) -> bool {
        self.editor_draft().is_some_and(|draft| draft.respond_open)
    }

    pub fn set_editor_respond_open(&mut self, open: bool) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.respond_open = open;
        }
    }

    pub fn editor_respond_status(&self) -> String {
        self.editor_draft()
            .map(|draft| draft.respond_status.clone())
            .unwrap_or_default()
    }

    pub fn set_editor_respond_status(&mut self, value: String) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.respond_status = value;
        }
    }

    pub fn editor_respond_status_valid(&self) -> bool {
        self.editor_draft()
            .and_then(|draft| draft.respond_status.trim().parse::<u16>().ok())
            .is_some_and(|status| (200..=599).contains(&status))
    }

    pub fn editor_respond_header_count(&self) -> usize {
        self.editor_draft()
            .map_or(0, |draft| draft.respond_headers.len())
    }

    pub fn set_editor_respond_header_name(&mut self, index: usize, value: String) {
        if let Some((name, _)) = self
            .editor_draft_mut()
            .and_then(|draft| draft.respond_headers.get_mut(index))
        {
            *name = value;
        }
    }

    pub fn set_editor_respond_header_value(&mut self, index: usize, value: String) {
        if let Some((_, header_value)) = self
            .editor_draft_mut()
            .and_then(|draft| draft.respond_headers.get_mut(index))
        {
            *header_value = value;
        }
    }

    pub fn add_editor_respond_header(&mut self) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.respond_headers.push((String::new(), String::new()));
        }
    }

    pub fn remove_editor_respond_header(&mut self, index: usize) {
        if let Some(draft) = self.editor_draft_mut()
            && index < draft.respond_headers.len()
        {
            draft.respond_headers.remove(index);
        }
    }

    pub fn set_editor_respond_body(&mut self, value: String) {
        if let Some(draft) = self.editor_draft_mut() {
            draft.respond_body = value;
        }
    }

    /// 主按钮的可用条件：直接返回只看状态码，放行沿用请求的检查。
    pub fn editor_can_submit(&self) -> bool {
        if self.editor_ended() || self.editor_stale() {
            return false;
        }
        if self.editor_respond_open() {
            self.view == View::Editor
                && !self.editor_sending
                && self.status.running
                && self.editor_respond_status_valid()
        } else {
            self.editor_can_send()
        }
    }

    /// URL 可解析、body 完整或已允许、引擎在跑，才能发送。
    pub fn editor_can_send(&self) -> bool {
        if self.view != View::Editor
            || self.editor_sending
            || !self.status.running
            || self.editor_ended()
            || self.editor_stale()
        {
            return false;
        }
        let Some(draft) = self.editor_draft() else {
            return false;
        };
        (!draft.incomplete() || draft.allow_incomplete)
            && resolve_edited_url(draft.url.trim()).is_ok()
    }

    /// 按来源发送草稿：历史记录进重放，断点请求直接放行。
    pub fn send_editor(&mut self) {
        if self.view != View::Editor || self.editor_sending {
            return;
        }
        let Some(source) = self.editor_source else {
            return;
        };
        if self.editor_ended() {
            return;
        }
        if self.editor_stale() {
            self.status.error = Some("已超时，原请求已转发".to_string());
            return;
        }
        let Some(draft) = self.editor_draft() else {
            return;
        };
        if !self.status.running {
            self.status.error = Some("代理未运行，无法发送".to_string());
            return;
        }
        match source {
            EditorSource::Replay(_) => {
                let edit = match draft.validated_edit() {
                    Ok(edit) => edit,
                    Err(message) => {
                        self.status.error = Some(message.to_string());
                        return;
                    }
                };
                match self.replay(edit, source) {
                    Ok(()) => {
                        self.editor_sending = true;
                        self.status.error = None;
                    }
                    Err(message) => self.status.error = Some(format!("发送失败：{message}")),
                }
            }
            EditorSource::Intercept(id) => {
                let decision = if draft.respond_open {
                    let Some(status) = draft
                        .respond_status
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|status| (200..=599).contains(status))
                    else {
                        self.status.error = Some("状态码需在 200-599 之间".to_string());
                        return;
                    };
                    let mut headers: Vec<(String, String)> = draft
                        .respond_headers
                        .iter()
                        .filter(|(name, _)| !name.trim().is_empty())
                        .map(|(name, value)| (name.trim().to_string(), value.clone()))
                        .collect();
                    if headers.is_empty() {
                        headers.push((
                            "content-type".to_string(),
                            "application/json; charset=utf-8".to_string(),
                        ));
                    }
                    InterceptDecision::Respond {
                        status,
                        headers,
                        body: draft.respond_body.clone().into_bytes(),
                    }
                } else {
                    match draft.validated_edit() {
                        Ok(edit) => InterceptDecision::Continue(edit),
                        Err(message) => {
                            self.status.error = Some(message.to_string());
                            return;
                        }
                    }
                };
                self.resolve_decision(id, decision);
            }
        }
    }

    /// 中止暂停中的请求：不连上游，返回 502。
    pub fn abort_editor(&mut self) {
        if self.view != View::Editor || self.editor_sending {
            return;
        }
        let Some(EditorSource::Intercept(id)) = self.editor_source else {
            return;
        };
        if self.editor_ended() {
            return;
        }
        if self.editor_stale() {
            self.status.error = Some("已超时，原请求已转发".to_string());
            return;
        }
        if !self.status.running {
            self.status.error = Some("代理未运行，无法中止".to_string());
            return;
        }
        self.resolve_decision(id, InterceptDecision::Abort);
    }

    /// 提交决定并回到列表；失败的 id 说明它已超时或被别的路径放行。
    fn resolve_decision(&mut self, id: RequestId, decision: InterceptDecision) {
        let Some(engine) = self.engine.clone() else {
            self.status.error = Some("发送失败：引擎未启动".to_string());
            return;
        };
        if engine.resolve_intercept(id, decision) {
            self.editor_source = None;
            self.editor_sending = false;
            if self.view == View::Editor {
                self.view = View::Traffic;
            }
            self.pending_replay = Some(id);
            self.status.error = None;
        } else {
            // 本地队列立刻摘掉，编辑页转到只读，不用等下一轮轮询。
            self.pending.retain(|snapshot| snapshot.id != id);
            self.pending_ticks
                .retain(|(pending_id, _)| *pending_id != id);
        }
    }

    /// 在引擎 runtime 上发起重放，不阻塞 UI 线程。
    pub fn replay(&mut self, edit: RequestEdit, source: EditorSource) -> Result<(), String> {
        let Some(engine) = self.engine.clone() else {
            return Err("引擎未启动".to_string());
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return Err("引擎未启动".to_string());
        };
        let outcomes = self.replay_outcomes.clone();
        runtime.spawn(async move {
            let outcome = engine.replay(edit).await.map_err(|err| err.to_string());
            if let Ok(mut list) = outcomes.lock() {
                list.push((source, outcome));
            }
        });
        Ok(())
    }

    pub fn toggle_engine(&mut self) {
        if self.engine.is_some() && !self.status.failed {
            self.stop_engine();
        } else {
            self.start_engine();
        }
        self.refresh();
    }

    pub fn start_engine(&mut self) {
        if self.engine.is_some() {
            if self.status.failed {
                self.stop_engine();
            } else {
                return;
            }
        }
        if let Ok(mut slot) = self.failure.lock() {
            *slot = None;
        }
        self.app.status = EngineStatus::Stopped;
        self.app.last_error = None;
        self.status.error = None;
        self.status.label = "启动中".to_string();
        let engine = match ProxyEngine::new(self.settings.engine_config()) {
            Ok(engine) => Arc::new(engine),
            Err(error) => {
                let message = error.to_string();
                self.app.status = EngineStatus::Failed;
                self.app.last_error = Some(message.clone());
                self.status.error = Some(message);
                self.status.label = "异常".to_string();
                self.status.failed = true;
                return;
            }
        };
        engine.set_intercept(
            self.settings.intercept_enabled,
            vec![self.intercept_filter_applied.clone()],
            proxy_engine::DEFAULT_TIMEOUT,
        );
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let message = error.to_string();
                self.app.status = EngineStatus::Failed;
                self.app.last_error = Some(message.clone());
                self.status.error = Some(message);
                self.status.label = "异常".to_string();
                self.status.failed = true;
                return;
            }
        };
        let bridge = runtime.block_on(async { EventBridge::spawn(engine.subscribe()) });
        self.rx = Some(bridge.receiver());
        let failure = self.failure.clone();
        let runner = engine.clone();
        runtime.spawn(async move {
            if let Err(error) = runner.run().await
                && let Ok(mut slot) = failure.lock()
            {
                *slot = Some(error.to_string());
            }
        });
        if self.settings.system_proxy
            && let Err(error) = system_proxy_apply(
                self.settings.listen_addr.ip().to_string(),
                self.settings.listen_addr.port(),
            )
        {
            self.app.last_error = Some(error.clone());
            self.status.error = Some(error);
        }
        self.engine = Some(engine);
        self.runtime = Some(runtime);
        self.refresh_ca_installed();
    }

    pub fn stop_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
        self.rx = None;
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(400));
        }
        if let Ok(mut slot) = self.failure.lock() {
            *slot = None;
        }
        if self.settings.system_proxy {
            let _ = system_bridge::proxy::clear();
        }
        self.app.last_error = None;
        self.editor_sending = false;
        self.pending_replay = None;
        self.app.handle_event(EngineEvent::Stopped);
        self.status.label = "已停止".to_string();
        self.status.running = false;
        self.status.failed = false;
        self.refresh_status();
    }

    pub fn apply_settings(
        &mut self,
        port: u16,
        capture: bool,
        system_proxy: bool,
        max_body_mb: usize,
        appearance: AppearanceSetting,
    ) {
        let was_running = self.engine.is_some();
        if was_running {
            self.stop_engine();
        }
        self.settings.listen_addr.set_port(port);
        self.settings.capture_enabled = capture;
        self.settings.system_proxy = system_proxy;
        self.settings.max_body_bytes = max_body_mb.max(1) * 1024 * 1024;
        self.settings.theme = appearance;
        self.detail_dirty = true;
        let saved = self.settings.save(&default_settings_path());
        self.settings_message = Some(match saved {
            Ok(()) => (true, "设置已保存".to_string()),
            Err(error) => (false, format!("保存设置失败：{error}")),
        });
        self.apply_appearance();
        if was_running {
            self.start_engine();
        }
        self.refresh();
    }

    pub fn apply_appearance(&self) {
        use nsh_core::platform::Appearance;
        let appearance = match self.settings.theme {
            AppearanceSetting::System => Appearance::System,
            AppearanceSetting::Light => Appearance::Light,
            AppearanceSetting::Dark => Appearance::Dark,
        };
        nsh_core::element::ambient::set_color_scheme(appearance);
    }

    pub fn install_ca(&mut self) {
        let path = self.ca_path();
        if !path.exists() {
            self.settings_message = Some((
                false,
                format!("根证书尚未生成，请先启动代理：{}", path.display()),
            ));
            return;
        }
        let common_name = self.settings.engine_config().ca_common_name;
        self.settings_message = Some(match system_bridge::cert::install(&path, &common_name) {
            Ok(()) => (true, "根证书已安装到系统信任存储".to_string()),
            Err(error) => (
                false,
                format!(
                    "{error}\n可手动安装：{}",
                    system_bridge::cert::install_hint(&path)
                ),
            ),
        });
        self.refresh_ca_installed();
    }

    /// 根证书文件路径：引擎已启动时用引擎报告的路径，否则用配置里的路径。
    fn ca_path(&self) -> PathBuf {
        self.app
            .ca_cert_path
            .clone()
            .unwrap_or_else(|| self.settings.engine_config().ca_cert_path())
    }

    /// 重新查询系统信任存储，避免根证书已安装时仍然提示安装。
    fn refresh_ca_installed(&mut self) {
        let common_name = self.settings.engine_config().ca_common_name;
        self.ca_installed =
            self.ca_path().exists() && system_bridge::cert::is_installed(&common_name);
        self.status.ca_installed = self.ca_installed;
    }

    pub fn export_ca(&mut self) {
        let source = self.ca_path();
        if !source.exists() {
            self.settings_message = Some((
                false,
                format!("根证书尚未生成，请先启动代理：{}", source.display()),
            ));
            return;
        }
        let out = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Downloads")
            .join("packet-sniffer-root-ca.pem");
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.settings_message = Some(match std::fs::copy(&source, &out) {
            Ok(_) => (true, format!("已导出到 {}", out.display())),
            Err(error) => (false, format!("导出失败：{error}")),
        });
    }

    pub fn clear_settings_message(&mut self) {
        self.settings_message = None;
    }

    pub fn add_rule(&mut self) {
        self.settings
            .rules
            .push(proxy_engine::rules::Rule::default());
        self.rules_dirty = true;
        self.refresh();
    }

    pub fn remove_rule(&mut self, index: usize) {
        if index < self.settings.rules.len() {
            self.settings.rules.remove(index);
            self.rules_dirty = true;
            self.refresh();
        }
    }

    pub fn update_rule(
        &mut self,
        index: usize,
        update: impl FnOnce(&mut proxy_engine::rules::Rule),
    ) {
        if let Some(rule) = self.settings.rules.get_mut(index) {
            update(rule);
            self.rules_dirty = true;
        }
    }

    /// 保存规则并重启正在运行的引擎，使新规则生效。
    pub fn apply_rules(&mut self) {
        let was_running = self.engine.is_some();
        if was_running {
            self.stop_engine();
        }
        self.rules_dirty = false;
        let saved = self.settings.save(&default_settings_path());
        if was_running {
            self.start_engine();
        }
        self.notice = Some(match saved {
            Ok(()) if was_running => format!(
                "规则已保存并应用（{} 条），代理已重启",
                self.settings.rules.len()
            ),
            Ok(()) => format!("规则已保存（{} 条）", self.settings.rules.len()),
            Err(error) => format!("保存规则失败：{error}"),
        });
        self.refresh();
    }

    /// 工具栏断点开关：运行时控制，立即生效，不重启引擎。
    pub fn set_intercept_enabled(&mut self, enabled: bool) {
        self.settings.intercept_enabled = enabled;
        let released = self.push_intercept();
        if !enabled {
            // 引擎已按原请求放行；本地队列立即清空，暂停条与编辑页同步。
            self.pending.clear();
            self.pending_ticks.clear();
        }
        match self.settings.save(&default_settings_path()) {
            Err(error) => self.notice = Some(format!("保存断点开关失败：{error}")),
            Ok(()) if released > 0 => {
                self.notice = Some(format!("已放行 {released} 条暂停请求"));
            }
            Ok(()) => {}
        }
    }

    pub fn toggle_intercept(&mut self) {
        self.set_intercept_enabled(!self.settings.intercept_enabled);
    }

    pub(crate) fn intercept_filter_draft(&self) -> &InterceptFilter {
        &self.intercept_filter_draft
    }

    /// 过滤器编辑只改草稿；点「应用过滤器」才写回设置并推给引擎。
    pub fn update_intercept_filter(&mut self, update: impl FnOnce(&mut InterceptFilter)) {
        update(&mut self.intercept_filter_draft);
    }

    pub fn apply_intercept_filter(&mut self) {
        self.settings.intercept_filter = self.intercept_filter_draft.clone();
        self.intercept_filter_applied = self.intercept_filter_draft.clone();
        self.push_intercept();
        self.settings_message = Some(match self.settings.save(&default_settings_path()) {
            Ok(()) => (true, "断点过滤器已保存并应用".to_string()),
            Err(error) => (false, format!("保存过滤器失败：{error}")),
        });
    }

    /// 推给引擎，返回本次关闭放行的暂停条数。
    fn push_intercept(&self) -> usize {
        self.engine.as_ref().map_or(0, |engine| {
            engine.set_intercept(
                self.settings.intercept_enabled,
                vec![self.intercept_filter_applied.clone()],
                proxy_engine::DEFAULT_TIMEOUT,
            )
        })
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// 把当前筛选 / 排序后的请求摘要导出为 JSON 文件。
    pub fn export_requests(&mut self) {
        let rows: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                let summary = &row.summary;
                serde_json::json!({
                    "id": summary.id,
                    "method": summary.method,
                    "scheme": summary.scheme.as_str(),
                    "host": summary.host,
                    "path": summary.path,
                    "url": summary.url,
                    "status": summary.status,
                    "duration_ms": summary.duration_ms,
                    "request_bytes": summary.request_bytes,
                    "response_bytes": summary.response_bytes,
                    "started_at": summary.started_at.to_rfc3339(),
                    "completed": summary.completed,
                    "error": summary.error,
                })
            })
            .collect();
        let text = match serde_json::to_string_pretty(&rows) {
            Ok(text) => text,
            Err(error) => {
                self.notice = Some(format!("导出失败：{error}"));
                return;
            }
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let out = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Downloads")
            .join(format!("packet-sniffer-requests-{stamp}.json"));
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.notice = Some(match std::fs::write(&out, text) {
            Ok(()) => format!("已导出 {} 条请求到 {}", rows.len(), out.display()),
            Err(error) => format!("导出失败：{error}"),
        });
    }

    pub fn clear_error(&mut self) {
        if self.status.failed {
            self.stop_engine();
        } else {
            self.app.last_error = None;
            self.refresh_status();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Favorites,
    Apps,
    Domains,
}

fn facet_list(counts: HashMap<String, usize>, icon: IconName) -> Vec<Facet> {
    let mut list: Vec<Facet> = counts
        .into_iter()
        .map(|(name, count)| Facet { name, count, icon })
        .collect();
    list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    list.truncate(24);
    list
}

fn system_proxy_apply(host: String, port: u16) -> Result<(), String> {
    let settings = system_bridge::proxy::ProxySettings::new(host, port);
    system_bridge::proxy::apply(&settings).map_err(|error| error.to_string())
}

/// 在 body 文本后补充抓取状态说明。
fn body_note(mut text: String, truncated: bool, complete: bool) -> String {
    if truncated {
        text.push_str("\n\n… 已按抓取上限截断");
    } else if !complete {
        text.push_str("\n\n… body 尚未读完");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use common::types::{CapturedRequest, CapturedResponse, Header, Origin, Scheme};
    use uuid::Uuid;

    fn request(host: &str, method: &str, agent: &str) -> CapturedRequest {
        CapturedRequest {
            id: Uuid::new_v4(),
            origin: Origin::Live,
            scheme: Scheme::Https,
            method: method.into(),
            url: format!("https://{host}/"),
            host: host.into(),
            port: 443,
            path: "/".into(),
            version: "HTTP/1.1".into(),
            headers: vec![Header::new("User-Agent", agent)],
            body: Vec::new(),
            body_truncated: false,
            body_complete: true,
            started_at: Utc::now(),
        }
    }

    fn exchange(request: CapturedRequest, status: u16) -> common::types::CapturedExchange {
        common::types::CapturedExchange {
            request,
            response: Some(CapturedResponse {
                status,
                status_text: "OK".into(),
                version: "HTTP/1.1".into(),
                headers: vec![Header::new("Content-Type", "application/json")],
                body: br#"{"ok":true}"#.to_vec(),
                body_truncated: false,
                body_complete: true,
                trailers: Vec::new(),
                received_at: Utc::now(),
            }),
            error: None,
            duration_ms: 12,
            completed_at: Some(Utc::now()),
            websocket_frames: Vec::new(),
        }
    }

    #[test]
    fn events_build_rows_and_detail() {
        let mut model = Model::with_store(Settings::default(), None);
        let first = request("api.example.com", "GET", "curl/8.7.1");
        let second = request("web.example.com", "POST", "curl/8.7.1");
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(first.clone(), 200),
        });
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(second.clone(), 500),
        });
        model.refresh();

        assert_eq!(model.rows.len(), 2);
        assert_eq!(model.rows[0].summary.id, first.id);
        assert_eq!(model.rows[0].index, 1);
        assert_eq!(model.rows[0].client, "curl");
        assert_eq!(model.rows[1].summary.id, second.id);
        assert_eq!(model.hosts.len(), 2);
        assert_eq!(model.clients[0].name, "curl");

        model.select(first.id);
        let detail = model.detail.as_ref().expect("详情已生成");
        assert_eq!(detail.status, Some(200));
        assert!(detail.request_raw.contains("GET / HTTP/1.1"));

        model.set_kind(KindFilter::Errors);
        assert_eq!(model.rows.len(), 1);
        assert_eq!(model.rows[0].summary.id, second.id);

        model.set_kind(KindFilter::All);
        model.set_host(Some("api.example.com".into()));
        assert_eq!(model.rows.len(), 1);
        assert_eq!(model.rows[0].summary.id, first.id);

        model.set_host(None);
        model.set_client(Some("curl".into()));
        assert_eq!(model.rows.len(), 2);
    }

    #[test]
    fn query_filters_url_and_method() {
        let mut model = Model::with_store(Settings::default(), None);
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(request("api.example.com", "GET", "curl/8.7.1"), 200),
        });
        model.refresh();

        model.set_query("POST");
        assert!(model.rows.is_empty());
        model.set_query("api.example");
        assert_eq!(model.rows.len(), 1);
        model.set_query("");
        model.set_method(Some("POST".into()));
        assert!(model.rows.is_empty());
        model.set_method(Some("get".into()));
        assert_eq!(model.rows.len(), 1);
    }

    #[test]
    fn pinning_and_clearing_update_the_list() {
        let mut model = Model::with_store(Settings::default(), None);
        let request = request("api.example.com", "GET", "curl/8.7.1");
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(request.clone(), 200),
        });
        model.refresh();
        model.select(request.id);
        model.toggle_pin();
        assert!(model.pinned.contains(&request.id));
        assert_eq!(model.pinned.len(), 1);
        model.set_pinned_only(true);
        assert_eq!(model.rows.len(), 1);

        model.clear();
        assert!(model.rows.is_empty());
        assert!(model.pinned.is_empty());
        assert!(model.detail.is_none());
        assert!(model.app.requests.is_empty());
    }

    #[test]
    fn remove_deletes_the_request_and_its_detail() {
        let mut model = Model::with_store(Settings::default(), None);
        let first = request("api.example.com", "GET", "curl/8.7.1");
        let second = request("web.example.com", "GET", "curl/8.7.1");
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(first.clone(), 200),
        });
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(second.clone(), 200),
        });
        model.refresh();
        model.select(first.id);
        assert!(model.detail.is_some());

        model.remove(first.id);
        assert_eq!(model.rows.len(), 1);
        assert_eq!(model.rows[0].summary.id, second.id);
        assert_eq!(model.selected, None);
        assert!(model.detail.is_none());
        assert!(model.app.exchange(first.id).is_none());
    }

    #[test]
    fn sorting_by_duration_and_status() {
        let mut model = Model::with_store(Settings::default(), None);
        let fast = request("a.example.com", "GET", "curl/8.7.1");
        let slow = request("b.example.com", "GET", "curl/8.7.1");
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: common::types::CapturedExchange {
                request: fast.clone(),
                response: Some(common::types::CapturedResponse {
                    status: 500,
                    status_text: "Server Error".into(),
                    version: "HTTP/1.1".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                    body_truncated: false,
                    body_complete: true,
                    trailers: Vec::new(),
                    received_at: Utc::now(),
                }),
                error: None,
                duration_ms: 5,
                completed_at: Some(Utc::now()),
                websocket_frames: Vec::new(),
            },
        });
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: common::types::CapturedExchange {
                request: slow.clone(),
                response: Some(common::types::CapturedResponse {
                    status: 200,
                    status_text: "OK".into(),
                    version: "HTTP/1.1".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                    body_truncated: false,
                    body_complete: true,
                    trailers: Vec::new(),
                    received_at: Utc::now(),
                }),
                error: None,
                duration_ms: 50,
                completed_at: Some(Utc::now()),
                websocket_frames: Vec::new(),
            },
        });
        model.refresh();

        model.set_sort(SortKey::Duration);
        assert_eq!(model.rows[0].summary.id, fast.id);
        model.set_sort(SortKey::Duration);
        assert_eq!(model.rows[0].summary.id, slow.id);
        model.set_sort(SortKey::Status);
        assert_eq!(model.rows[0].summary.id, slow.id);
    }

    #[test]
    fn highlights_and_comments_reach_rows_and_detail() {
        let mut model = Model::with_store(Settings::default(), None);
        let request = request("api.example.com", "GET", "curl/8.7.1");
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(request.clone(), 200),
        });
        model.refresh();
        model.select(request.id);
        model.set_highlight(request.id, Highlight::Orange);
        model.set_comment(request.id, "重点".into());

        assert_eq!(model.rows[0].highlight, Highlight::Orange);
        assert_eq!(model.rows[0].comment, "重点");
        let detail = model.detail.as_ref().expect("详情存在");
        assert_eq!(detail.highlight, Highlight::Orange);
        assert_eq!(detail.comment, "重点");
        assert_eq!(model.annotation(request.id).comment, "重点");
    }

    #[test]
    fn rules_can_be_added_edited_and_removed() {
        let mut model = Model::with_store(Settings::default(), None);
        model.add_rule();
        assert_eq!(model.settings.rules.len(), 1);
        assert!(model.rules_dirty);
        model.update_rule(0, |rule| {
            rule.name = "block".into();
            rule.enabled = false;
        });
        assert_eq!(model.settings.rules[0].name, "block");
        assert!(!model.settings.rules[0].enabled);
        model.remove_rule(0);
        assert!(model.settings.rules.is_empty());
    }

    #[test]
    fn newest_first_toggle_reverses_rows() {
        let mut model = Model::with_store(Settings::default(), None);
        for index in 0..3 {
            model.apply_event(EngineEvent::RequestCompleted {
                exchange: exchange(
                    request(&format!("host{index}.example.com"), "GET", "curl/8.7.1"),
                    200,
                ),
            });
        }
        model.refresh();
        let first = model.rows[0].summary.id;
        model.toggle_sort();
        assert_ne!(model.rows[0].summary.id, first);
        model.toggle_sort();
        assert_eq!(model.rows[0].summary.id, first);
    }

    fn seed(model: &mut Model, count: usize) -> Vec<RequestId> {
        let mut ids = Vec::new();
        for index in 0..count {
            let request = request(&format!("host{index}.example.com"), "POST", "curl/8.7.1");
            ids.push(request.id);
            model.apply_event(EngineEvent::RequestCompleted {
                exchange: exchange(request, 200),
            });
        }
        model.refresh();
        ids
    }

    #[test]
    fn editor_prefills_and_round_trips_edits() {
        let mut model = Model::with_store(Settings::default(), None);
        let id = seed(&mut model, 1)[0];
        assert!(model.open_editor(EditorSource::Replay(id)));
        assert_eq!(model.view, View::Editor);
        assert_eq!(model.editor_draft().unwrap().method, "POST");
        assert_eq!(model.editor_draft().unwrap().headers.len(), 1);

        model.set_editor_method(" put ".into());
        model.set_editor_url("https://api.example.com/x?a=1".into());
        model.add_editor_header();
        model.set_editor_header_name(1, "  ".into());
        model.set_editor_body("hello".into());
        model.close_editor();
        assert_eq!(model.view, View::Traffic);

        assert!(model.open_editor(EditorSource::Replay(id)));
        let edit = model.editor_draft().unwrap().to_edit();
        assert_eq!(edit.method, "PUT");
        assert_eq!(edit.url, "https://api.example.com/x?a=1");
        assert_eq!(edit.headers.len(), 1, "空首部名被丢弃");
        assert_eq!(edit.body, b"hello");
    }

    #[test]
    fn editor_keeps_32_drafts_and_evicts_oldest() {
        let mut model = Model::with_store(Settings::default(), None);
        let ids = seed(&mut model, 33);
        for id in &ids {
            assert!(model.open_editor(EditorSource::Replay(*id)));
        }
        assert_eq!(model.drafts.len(), DRAFT_CAPACITY);
        assert_eq!(
            model.drafts.first().map(|(source, _)| *source),
            Some(EditorSource::Replay(ids[1])),
            "最旧草稿被淘汰"
        );
        assert!(
            model
                .drafts
                .iter()
                .any(|(source, _)| *source == EditorSource::Replay(ids[32]))
        );
    }

    #[test]
    fn editor_send_needs_running_engine_complete_body_and_valid_url() {
        let mut model = Model::with_store(Settings::default(), None);
        let mut incomplete = request("api.example.com", "POST", "curl/8.7.1");
        incomplete.body_complete = false;
        let id = incomplete.id;
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(incomplete, 200),
        });
        model.refresh();
        assert!(model.open_editor(EditorSource::Replay(id)));

        assert!(!model.editor_can_send(), "引擎未运行不能发送");
        model.status.running = true;
        assert!(!model.editor_can_send(), "未勾选「仍然发送」");
        model.set_editor_allow_incomplete(true);
        assert!(model.editor_can_send());
        model.set_editor_url("not a url".into());
        assert!(!model.editor_can_send());
    }

    #[test]
    fn editor_respond_needs_valid_status_and_running_engine() {
        let mut model = Model::with_store(Settings::default(), None);
        let id = seed(&mut model, 1)[0];
        assert!(model.open_editor(EditorSource::Replay(id)));
        model.set_editor_respond_open(true);
        model.status.running = true;
        assert!(model.editor_can_submit(), "默认 200 可提交");
        model.set_editor_respond_status("99".into());
        assert!(!model.editor_respond_status_valid());
        assert!(!model.editor_can_submit());
        model.set_editor_respond_status("204".into());
        assert!(model.editor_can_submit());
        model.status.running = false;
        assert!(!model.editor_can_submit(), "引擎未运行不能提交");
    }

    #[test]
    fn editor_rejects_unknown_request() {
        let mut model = Model::with_store(Settings::default(), None);
        assert!(!model.open_editor(EditorSource::Replay(Uuid::new_v4())));
        assert_eq!(model.view, View::Traffic);
        assert!(model.status.error.is_some());
    }

    /// U11：打开时暂停请求已经结束，整页空态，不给出可提交的编辑态。
    #[test]
    fn intercept_opened_after_end_shows_empty_editor() {
        let mut model = Model::with_store(Settings::default(), None);
        model.status.running = true;
        let id = Uuid::new_v4();
        assert!(model.open_editor(EditorSource::Intercept(id)));
        assert_eq!(model.view, View::Editor);
        assert!(model.editor_ended());
        assert!(!model.editor_stale(), "结束不是超时");
        assert!(model.editor_draft().is_none(), "不进入编辑态");
        assert!(!model.editor_can_submit());
        assert!(!model.editor_can_send());
        model.send_editor();
        assert_eq!(model.view, View::Editor);
        assert!(model.status.error.is_none());

        model.close_editor();
        assert_eq!(model.view, View::Traffic);
        assert!(!model.editor_ended());
    }

    /// U12：编辑中被放行（超时、关闭开关或提交返回 false）后只读。
    #[test]
    fn intercept_editor_goes_read_only_once_released() {
        let mut model = Model::with_store(Settings::default(), None);
        let request = request("api.example.com", "POST", "curl/8.7.1");
        let id = request.id;
        let draft = EditorDraft::from_edit(RequestEdit::from_request(&request));
        model.drafts.push((EditorSource::Intercept(id), draft));
        model.editor_source = Some(EditorSource::Intercept(id));
        model.view = View::Editor;
        model.status.running = true;
        model.pending.push(PendingSnapshot {
            id,
            summary: request.summary(),
            remaining: Duration::from_secs(5),
        });
        assert!(!model.editor_stale());
        assert!(model.editor_can_submit());

        model.pending.clear();
        assert!(model.editor_stale());
        assert!(!model.editor_can_submit());
        model.send_editor();
        assert_eq!(model.view, View::Editor);
        assert_eq!(model.status.error.as_deref(), Some("已超时，原请求已转发"));
        model.status.error = None;
        model.abort_editor();
        assert_eq!(model.status.error.as_deref(), Some("已超时，原请求已转发"));
        assert_eq!(model.view, View::Editor, "超时后留在编辑页只读");
    }

    /// U12 的另一条路径：提交时引擎返回 false，本地队列立即摘掉并转只读。
    #[test]
    fn intercept_resolve_failure_flips_editor_to_stale() {
        let dir = std::env::temp_dir().join(format!(
            "packet-sniffer-ui-intercept-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let settings = Settings {
            ca_dir: dir,
            ..Settings::default()
        };
        let engine = Arc::new(ProxyEngine::new(settings.engine_config()).expect("引擎可创建"));
        let mut model = Model::with_store(settings, None);
        model.engine = Some(engine);

        let request = request("api.example.com", "POST", "curl/8.7.1");
        let id = request.id;
        let draft = EditorDraft::from_edit(RequestEdit::from_request(&request));
        model.drafts.push((EditorSource::Intercept(id), draft));
        model.editor_source = Some(EditorSource::Intercept(id));
        model.view = View::Editor;
        model.status.running = true;
        model.pending.push(PendingSnapshot {
            id,
            summary: request.summary(),
            remaining: Duration::from_secs(5),
        });
        assert!(model.editor_can_submit());

        // 引擎里没有这条 pending，提交返回 false。
        model.resolve_decision(id, InterceptDecision::Abort);
        assert_eq!(model.view, View::Editor, "提交失败留在编辑页");
        assert!(model.pending.is_empty(), "本地队列立即摘掉");
        assert!(model.editor_stale());
        assert!(!model.editor_can_submit());
        assert!(model.status.error.is_none());
    }

    /// U13：发送失败保留草稿与编辑页，等用户改完再发。
    #[test]
    fn replay_failure_keeps_editor_and_draft() {
        let mut model = Model::with_store(Settings::default(), None);
        let id = seed(&mut model, 1)[0];
        assert!(model.open_editor(EditorSource::Replay(id)));
        model.status.running = true;
        model.set_editor_url("https://edited.example.com/x".into());
        assert!(model.editor_can_submit());

        model.send_editor();
        assert_eq!(model.view, View::Editor);
        assert!(!model.editor_sending);
        assert_eq!(
            model.editor_draft().unwrap().url,
            "https://edited.example.com/x"
        );
        assert!(
            model
                .status
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("发送失败"))
        );
    }

    /// U14：轮询不抢焦点，也不覆盖正在编辑的草稿。
    #[test]
    fn polling_keeps_focus_and_draft() {
        let mut model = Model::with_store(Settings::default(), None);
        let id = seed(&mut model, 1)[0];
        model.select(id);
        assert!(model.open_editor(EditorSource::Replay(id)));
        model.set_editor_url("https://edited.example.com/x".into());

        model.poll();
        model.poll();
        assert_eq!(model.view, View::Editor);
        assert_eq!(model.editor_source(), Some(EditorSource::Replay(id)));
        assert_eq!(model.selected, Some(id));
        assert_eq!(
            model.editor_draft().unwrap().url,
            "https://edited.example.com/x"
        );
    }

    // Value: protects=pause-bar order and queue position (newest first, wrapping); fails_when=pending_position/next_pending disagree with the sorted queue or fail to wrap; why_new=no existing test drives pending navigation; seam=none; no_claim=refresh_pending polling against a live engine is not exercised.
    #[test]
    fn pending_queue_navigates_newest_first_and_wraps() {
        let mut model = Model::with_store(Settings::default(), None);
        let mut pending = Vec::new();
        for (index, remaining) in [(0u64, 10u64), (1, 9), (2, 8)] {
            let request = request(&format!("host{index}.example.com"), "GET", "curl/8.7.1");
            let id = request.id;
            model.drafts.push((
                EditorSource::Intercept(id),
                EditorDraft::from_edit(RequestEdit::from_request(&request)),
            ));
            pending.push(PendingSnapshot {
                id,
                summary: request.summary(),
                remaining: Duration::from_secs(remaining),
            });
        }
        // refresh_pending 按 Reverse(remaining) 排序，最近暂停的排在最前。
        model.pending = pending;
        model.status.running = true;

        model.view_pending();
        assert_eq!(
            model.editor_source(),
            Some(EditorSource::Intercept(model.pending[0].id))
        );
        assert_eq!(model.pending_count(), 3);
        assert_eq!(model.pending_seconds(), Some(10));
        assert_eq!(model.pending_position(), Some((1, 3)));

        model.next_pending();
        assert_eq!(model.pending_position(), Some((2, 3)));
        model.next_pending();
        assert_eq!(model.pending_position(), Some((3, 3)));
        model.next_pending();
        assert_eq!(model.pending_position(), Some((1, 3)), "末条回到首条");
    }

    // Value: protects=non-UTF8 bodies survive the editor round-trip byte-for-byte; fails_when=from_bytes lossy-converts or to_edit changes the bytes; why_new=the editor round-trip test only uses UTF-8 text; seam=none; no_claim=the replayed request is never sent to an upstream.
    #[test]
    fn editor_preserves_binary_body_bytes() {
        let mut model = Model::with_store(Settings::default(), None);
        let mut binary = request("api.example.com", "POST", "curl/8.7.1");
        binary.body = vec![0xff, 0x00, 0x80, b'a'];
        let id = binary.id;
        model.apply_event(EngineEvent::RequestCompleted {
            exchange: exchange(binary, 200),
        });
        model.refresh();

        assert!(model.open_editor(EditorSource::Replay(id)));
        let draft = model.editor_draft().unwrap();
        assert!(
            matches!(draft.body, DraftBody::Binary(_)),
            "非 UTF-8 正文不能当文本编辑"
        );
        assert!(draft.body.text().is_none());
        assert_eq!(draft.to_edit().body, vec![0xff, 0x00, 0x80, b'a']);
    }
}
