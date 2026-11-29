//! Real CEF runtime slice (feature `cef-runtime`).
//!
//! Owns in-process CEF initialization, native child surfaces, per-scope request
//! contexts, the external message pump, target lifecycle and event/devtools
//! queues. It stays on the GUI thread: `CefRuntime` is `Rc`-based and must not be
//! moved into worker threads. Product code talks to it through a GUI-thread
//! facade, not by sharing CEF handles.
//!
//! Scope: manual browsing (T4) plus the in-process DevTools transport that T5 will
//! build observation/input on. It intentionally does not implement the whole
//! `BrowserHost` trait yet: typed observation/locator/input live in T5.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytehost_browser_core::*;
use cef::*;

use crate::profile::{instance_lock_path, profile_paths};
use crate::runtime_guard::{require_closed, require_creation_slot, validate_identity};

pub type PumpScheduler = Arc<dyn Fn(i64) + Send + Sync>;
pub type NavigationPolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct CefRuntimeConfig {
    /// Product data root (derives `browser/cef/...`).
    pub data_root: PathBuf,
    pub framework_dir: Option<PathBuf>,
    pub helper_path: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub no_sandbox: bool,
    pub persist_session_cookies: bool,
    pub user_agent: Option<String>,
    /// Downloads are written under `browser/cef/artifacts/downloads` and
    /// canceled when they exceed this many bytes.
    pub max_download_bytes: u64,
    /// Wake the host event loop; must only schedule, never pump from another thread.
    pub scheduler: PumpScheduler,
    /// Navigation gate for API calls and all frame navigations/redirects.
    /// Defaults to http/https/file/about:blank/data HTML and denies
    /// javascript:/dozer:/chrome:.
    pub navigation_policy: Option<NavigationPolicy>,
}

impl std::fmt::Debug for CefRuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CefRuntimeConfig")
            .field("data_root", &self.data_root)
            .field("no_sandbox", &self.no_sandbox)
            .field("persist_session_cookies", &self.persist_session_cookies)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevToolsResult {
    pub id: i32,
    /// Flat-session id for OOPIF commands (`None` is the page session).
    pub session_id: Option<String>,
    pub method: Option<String>,
    /// Raw JSON body (`{"id":..,"result":..}` or `{"id":..,"error":..}`).
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevToolsEvent {
    /// Target that produced this event. The event queue is shared by every
    /// target in the runtime, so this is what lets a product attribute
    /// console/network events to the right tab.
    pub target: Option<TargetId>,
    /// Flat-session id when the event came from an attached child target
    /// (OOPIF); `None` is the page session.
    pub session_id: Option<String>,
    pub method: String,
    pub params: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub remaining_targets: usize,
    pub drain_ms: u128,
    pub shutdown_ms: u128,
}

/// A JS dialog that is blocking its renderer until the product answers (or the
/// deadline in [`DIALOG_TIMEOUT`] passes). `kind` is one of `alert`, `confirm`,
/// `prompt`, `before_unload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDialog {
    pub dialog_id: String,
    pub target: TargetId,
    pub kind: String,
    pub message: String,
    pub default_prompt: Option<String>,
    pub is_reload: bool,
    pub opened_at_ms: u64,
}

/// A popup/new-window attempt that was blocked and recorded. Popups never
/// become untracked CEF browsers in this slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupRecord {
    pub url: String,
    pub opener: Option<TargetId>,
    pub at_ms: u64,
}

/// How long a dialog may block before `pump` dismisses it. Without this a page
/// could hang every later observe/input command forever.
pub const DIALOG_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded popup history per runtime; the wire keeps only the newest.
pub const POPUP_HISTORY: usize = 64;
/// Default download ceiling; larger downloads are canceled with `too_large`.
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// Bounded download history per runtime.
pub const DOWNLOAD_HISTORY: usize = 64;

/// One browser download. `path` is absolute and always under the runtime's
/// downloads root; the product decides whether/how to surface it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadInfo {
    pub download_id: String,
    pub target: Option<TargetId>,
    pub url: String,
    pub suggested_name: String,
    pub path: Option<String>,
    /// `in_progress` / `completed` / `canceled` / `interrupted`.
    pub state: String,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub percent: i32,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub interrupt_reason: Option<String>,
}

struct DownloadState {
    info: DownloadInfo,
    cancel_requested: bool,
}

fn sanitize_download_name(suggested: &str) -> String {
    let file = Path::new(suggested)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name: String = file
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    name = name.trim().trim_start_matches('.').to_owned();
    if name.is_empty() {
        name = "download".to_owned();
    }
    name.chars().take(120).collect()
}

/// Pick a path under `root` that does not collide with an existing file. The
/// caller must already have created `root`.
fn unique_download_path(root: &Path, name: &str) -> PathBuf {
    let stem = Path::new(name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let extension = Path::new(name)
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    for index in 0..1000 {
        let candidate_name = if index == 0 {
            name.to_owned()
        } else {
            match &extension {
                Some(extension) => format!("{stem}-{index}.{extension}"),
                None => format!("{stem}-{index}"),
            }
        };
        let candidate = root.join(&candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    root.join(format!("download-{}", now_ms()))
}

fn push_popup(queue: &mut VecDeque<PopupRecord>, record: PopupRecord) {
    queue.push_back(record);
    while queue.len() > POPUP_HISTORY {
        queue.pop_front();
    }
}

struct PendingDialogState {
    info: PendingDialog,
    identity: TargetIdentity,
    callback: JsdialogCallback,
    deadline: Instant,
}

struct TargetEntry {
    identity: TargetIdentity,
    tab: TabId,
    browser: Browser,
    browser_id: i32,
    hidden: bool,
    url: String,
    title: String,
    loading: bool,
    active: bool,
    document_serial: u64,
}

struct PendingCreate {
    tab: TabId,
    identity: TargetIdentity,
}

struct RuntimeState {
    provider: ProviderVersion,
    session: BrowserSessionId,
    context_initialized: bool,
    next_target_serial: u64,
    next_devtools_id: i32,
    next_sequence: u64,
    targets: HashMap<TargetId, TargetEntry>,
    browser_targets: HashMap<i32, TargetId>,
    profiles: HashMap<String, RequestContext>,
    pending_create: Option<PendingCreate>,
    clients: Vec<Client>,
    observers: Vec<DevToolsMessageObserver>,
    registrations: Vec<Registration>,
    pending_devtools: HashMap<i32, String>,
    devtools_results: VecDeque<DevToolsResult>,
    devtools_events: VecDeque<DevToolsEvent>,
    events: VecDeque<EventEnvelope>,
    closing: HashSet<TargetId>,
    next_dialog_serial: u64,
    dialogs: HashMap<String, PendingDialogState>,
    popups: VecDeque<PopupRecord>,
    downloads_root: PathBuf,
    max_download_bytes: u64,
    downloads: VecDeque<DownloadState>,
    allow: NavigationPolicy,
}

impl RuntimeState {
    fn emit(&mut self, identity: Option<TargetIdentity>, event: BrowserEvent) {
        self.next_sequence += 1;
        let sequence = self.next_sequence;
        let envelope = EventEnvelope {
            sequence,
            at_ms: now_ms(),
            identity,
            event,
        };
        if self.events.len() >= 4096 {
            self.events.pop_front();
        }
        self.events.push_back(envelope);
    }

    fn target(&self, target: &TargetId) -> Option<&TargetEntry> {
        self.targets.get(target)
    }

    fn browser_target(&self, browser: Option<&Browser>) -> Option<TargetId> {
        let browser_id = browser?.identifier();
        self.targets
            .iter()
            .find(|(_, entry)| entry.browser.identifier() == browser_id)
            .map(|(target, _)| target.clone())
    }

    fn scope_key(scope: &ProfileScope) -> String {
        scope.storage_segment()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn default_navigation_allowed(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower == "about:blank"
        || lower.starts_with("data:text/html")
}

// ---------------------------------------------------------------------------
// CEF handlers
// ---------------------------------------------------------------------------

wrap_app! {
    struct RuntimeApp {
        shared: Rc<RefCell<RuntimeState>>,
        scheduler: PumpScheduler,
    }

    impl App {
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(RuntimeBrowserProcessHandler::new(
                self.shared.clone(),
                self.scheduler.clone(),
            ))
        }
    }
}

wrap_browser_process_handler! {
    struct RuntimeBrowserProcessHandler {
        shared: Rc<RefCell<RuntimeState>>,
        scheduler: PumpScheduler,
    }

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            self.shared.borrow_mut().context_initialized = true;
        }

        fn on_schedule_message_pump_work(&self, delay_ms: i64) {
            // Contract: schedule, do not pump from CEF's thread.
            (self.scheduler)(delay_ms);
        }
    }
}

wrap_client! {
    struct RuntimeClient {
        shared: Rc<RefCell<RuntimeState>>,
        allow: NavigationPolicy,
    }

    impl Client {
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(RuntimeLifeSpanHandler::new(self.shared.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(RuntimeLoadHandler::new(self.shared.clone()))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(RuntimeDisplayHandler::new(self.shared.clone()))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(RuntimeRequestHandler::new(
                self.allow.clone(),
                self.shared.clone(),
            ))
        }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(RuntimeJsDialogHandler::new(self.shared.clone()))
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(RuntimeDownloadHandler::new(self.shared.clone()))
        }
    }
}

// The request handler needs the runtime state to report `target="_blank"`
// links as new-tab requests (the host opens its own tab; the native one is
// always blocked). It never touches GUI state beyond that.
wrap_request_handler! {
    struct RuntimeRequestHandler {
        allow: NavigationPolicy,
        shared: Rc<RefCell<RuntimeState>>,
    }
    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: i32,
            _is_redirect: i32,
        ) -> i32 {
            let url = request.map(|request| CefString::from(&request.url()).to_string());
            match url {
                Some(url) if !url.is_empty() => (!(self.allow)(&url)) as i32,
                _ => 0,
            }
        }

        fn on_open_urlfrom_tab(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: i32,
        ) -> i32 {
            let url = target_url.map(|url| url.to_string()).unwrap_or_default();
            if !url.is_empty() && (self.allow)(&url) {
                let mut browser = browser.cloned();
                let identity = {
                    let state = self.shared.borrow();
                    browser_identity(&state, browser.as_mut())
                };
                let mut state = self.shared.borrow_mut();
                state.emit(identity, BrowserEvent::NewTabRequested { url });
            }
            // Always block the native new tab/window; the host opens its own.
            1
        }
    }
}

fn frame_url(frame: Option<&mut Frame>) -> String {
    frame
        .map(|frame| CefString::from(&frame.url()).to_string())
        .unwrap_or_default()
}

fn browser_identity(state: &RuntimeState, browser: Option<&mut Browser>) -> Option<TargetIdentity> {
    let mut browser = browser?.clone();
    let id = browser.identifier();
    state
        .browser_targets
        .get(&id)
        .and_then(|target| state.targets.get(target))
        .map(|entry| entry.identity.clone())
}

wrap_life_span_handler! {
    struct RuntimeLifeSpanHandler {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            // Never create an untracked popup. Record the attempt (with opener)
            // so the product can report it, then block it. A user-gesture popup
            // is additionally reported as a new-tab request so a browsing panel
            // can open it; silent popups stay blocked.
            let url = target_url.map(|url| url.to_string()).unwrap_or_default();
            if !url.is_empty() {
                let mut browser = browser.cloned();
                let identity = {
                    let state = self.shared.borrow();
                    browser_identity(&state, browser.as_mut())
                };
                let opener = identity.as_ref().map(|identity| identity.target.clone());
                let mut state = self.shared.borrow_mut();
                push_popup(
                    &mut state.popups,
                    PopupRecord {
                        url: url.clone(),
                        opener: opener.clone(),
                        at_ms: now_ms(),
                    },
                );
                let allow_new_tab = user_gesture != 0 && (state.allow)(&url);
                state.emit(
                    identity.clone(),
                    BrowserEvent::Popup {
                        url: url.clone(),
                        opener,
                    },
                );
                if allow_new_tab {
                    state.emit(identity, BrowserEvent::NewTabRequested { url });
                }
            }
            1
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser.cloned() else { return };
            let mut state = self.shared.borrow_mut();
            let Some(pending) = state.pending_create.take() else {
                return;
            };
            let browser_id = browser.identifier();
            let pending_target = pending.identity.target.clone();
            state.emit(
                Some(pending.identity.clone()),
                BrowserEvent::TargetCreated {
                    tab: pending.tab.clone(),
                },
            );
            state.browser_targets.insert(
                browser_id,
                pending.identity.target.clone(),
            );
            state.targets.insert(
                pending.identity.target.clone(),
                TargetEntry {
                    identity: pending.identity,
                    tab: pending.tab,
                    browser,
                    browser_id,
                    hidden: false,
                    url: String::new(),
                    title: String::new(),
                    loading: true,
                    active: true,
                    document_serial: 0,
                },
            );
            drop(state);
            // Observer registration can deliver a callback synchronously.
            // Publish this browser's identity first, with no RefCell borrow
            // across the CEF call (including when other targets are alive).
            let browser = self.shared.borrow().targets.get(&pending_target).unwrap().browser.clone();
            if let Some(host) = browser.host() {
                let mut observer = RuntimeDevToolsObserver::new(self.shared.clone());
                let registration = host.add_dev_tools_message_observer(Some(&mut observer));
                let mut state = self.shared.borrow_mut();
                state.observers.push(observer);
                if let Some(registration) = registration { state.registrations.push(registration); }
            }
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser.cloned() else { return };
            let mut state = self.shared.borrow_mut();
            let id = browser.identifier();
            let Some(target) = state.browser_targets.remove(&id) else {
                return;
            };
            if let Some(entry) = state.targets.remove(&target) {
                let dialog_ids: Vec<String> = state
                    .dialogs
                    .iter()
                    .filter(|(_, dialog)| dialog.info.target == target)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in dialog_ids {
                    if let Some(dialog) = state.dialogs.remove(&id) {
                        state.emit(
                            Some(dialog.identity),
                            BrowserEvent::DialogClosed { dialog_id: id },
                        );
                    }
                }
                state.closing.remove(&target);
                state.emit(
                    Some(entry.identity),
                    BrowserEvent::TargetClosed { tab: entry.tab },
                );
            }
        }

        fn do_close(&self, _browser: Option<&mut Browser>) -> i32 {
            0
        }
    }
}

fn dialog_kind_label(kind: JsdialogType) -> &'static str {
    if kind.get_raw() == JsdialogType::ALERT.get_raw() {
        "alert"
    } else if kind.get_raw() == JsdialogType::CONFIRM.get_raw() {
        "confirm"
    } else if kind.get_raw() == JsdialogType::PROMPT.get_raw() {
        "prompt"
    } else {
        "other"
    }
}

fn drop_dialogs_for(shared: &Rc<RefCell<RuntimeState>>, browser: Option<&mut Browser>) {
    let mut browser = browser.cloned();
    let identity = {
        let state = shared.borrow();
        browser_identity(&state, browser.as_mut())
    };
    let Some(identity) = identity else { return };
    let mut state = shared.borrow_mut();
    let ids: Vec<String> = state
        .dialogs
        .iter()
        .filter(|(_, dialog)| dialog.info.target == identity.target)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        if let Some(dialog) = state.dialogs.remove(&id) {
            state.emit(
                Some(dialog.identity),
                BrowserEvent::DialogClosed { dialog_id: id },
            );
        }
    }
}

wrap_jsdialog_handler! {
    struct RuntimeJsDialogHandler {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            browser: Option<&mut Browser>,
            _origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message_text: Option<&CefString>,
            default_prompt_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            _suppress_message: Option<&mut i32>,
        ) -> i32 {
            let Some(callback) = callback.cloned() else { return 0 };
            let mut browser = browser.cloned();
            let identity = {
                let state = self.shared.borrow();
                browser_identity(&state, browser.as_mut())
            };
            let Some(identity) = identity else { return 0 };
            let mut state = self.shared.borrow_mut();
            state.next_dialog_serial += 1;
            let dialog_id = format!("dialog-{}", state.next_dialog_serial);
            let info = PendingDialog {
                dialog_id: dialog_id.clone(),
                target: identity.target.clone(),
                kind: dialog_kind_label(dialog_type).to_owned(),
                message: message_text
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
                default_prompt: default_prompt_text.map(|text| text.to_string()),
                is_reload: false,
                opened_at_ms: now_ms(),
            };
            state.emit(
                Some(identity.clone()),
                BrowserEvent::DialogOpened {
                    dialog_id: dialog_id.clone(),
                    dialog_kind: info.kind.clone(),
                    message: info.message.clone(),
                },
            );
            state.dialogs.insert(
                dialog_id,
                PendingDialogState {
                    info,
                    identity,
                    callback,
                    deadline: Instant::now() + DIALOG_TIMEOUT,
                },
            );
            // Handled: CEF must not fall back to its own untracked modal dialog.
            1
        }

        fn on_before_unload_dialog(
            &self,
            browser: Option<&mut Browser>,
            message_text: Option<&CefString>,
            is_reload: i32,
            callback: Option<&mut JsdialogCallback>,
        ) -> i32 {
            let Some(callback) = callback.cloned() else { return 0 };
            let mut browser = browser.cloned();
            let identity = {
                let state = self.shared.borrow();
                browser_identity(&state, browser.as_mut())
            };
            let Some(identity) = identity else { return 0 };
            let mut state = self.shared.borrow_mut();
            state.next_dialog_serial += 1;
            let dialog_id = format!("dialog-{}", state.next_dialog_serial);
            let info = PendingDialog {
                dialog_id: dialog_id.clone(),
                target: identity.target.clone(),
                kind: "before_unload".to_owned(),
                message: message_text
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
                default_prompt: None,
                is_reload: is_reload != 0,
                opened_at_ms: now_ms(),
            };
            state.emit(
                Some(identity.clone()),
                BrowserEvent::DialogOpened {
                    dialog_id: dialog_id.clone(),
                    dialog_kind: info.kind.clone(),
                    message: info.message.clone(),
                },
            );
            state.dialogs.insert(
                dialog_id,
                PendingDialogState {
                    info,
                    identity,
                    callback,
                    deadline: Instant::now() + DIALOG_TIMEOUT,
                },
            );
            1
        }

        fn on_reset_dialog_state(&self, browser: Option<&mut Browser>) {
            drop_dialogs_for(&self.shared, browser);
        }

        fn on_dialog_closed(&self, browser: Option<&mut Browser>) {
            drop_dialogs_for(&self.shared, browser);
        }
    }
}

wrap_download_handler! {
    struct RuntimeDownloadHandler {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> i32 {
            1
        }

        fn on_before_download(
            &self,
            browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> i32 {
            let (Some(item), Some(callback)) = (download_item, callback) else {
                return 0;
            };
            let callback = callback.clone();
            let id = item.id().to_string();
            let url = CefString::from(&item.url()).to_string();
            let suggested = suggested_name
                .map(|name| name.to_string())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("download-{id}"));
            let name = sanitize_download_name(&suggested);
            let mut browser = browser.cloned();
            let identity = {
                let state = self.shared.borrow();
                browser_identity(&state, browser.as_mut())
            };
            let target = identity.as_ref().map(|identity| identity.target.clone());
            let path = {
                let mut state = self.shared.borrow_mut();
                let path = unique_download_path(&state.downloads_root, &name);
                while state.downloads.len() >= DOWNLOAD_HISTORY {
                    state.downloads.pop_front();
                }
                let now = now_ms();
                let path_text = path.to_string_lossy().into_owned();
                state.downloads.push_back(DownloadState {
                    info: DownloadInfo {
                        download_id: id.clone(),
                        target,
                        url: url.clone(),
                        suggested_name: name,
                        path: Some(path_text.clone()),
                        state: "in_progress".to_owned(),
                        received_bytes: 0,
                        total_bytes: 0,
                        percent: 0,
                        started_at_ms: now,
                        updated_at_ms: now,
                        interrupt_reason: None,
                    },
                    cancel_requested: false,
                });
                state.emit(
                    identity,
                    BrowserEvent::Download {
                        download_id: id,
                        url,
                        path: Some(path_text),
                        state: "in_progress".to_owned(),
                    },
                );
                path
            };
            let cef_path = CefString::from(path.to_string_lossy().as_ref());
            // show_dialog=0: write straight to the product-owned downloads root.
            callback.cont(Some(&cef_path), 0);
            1
        }

        fn on_download_updated(
            &self,
            browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let callback = callback.cloned();
            let id = item.id().to_string();
            let received = item.received_bytes().max(0) as u64;
            let total = item.total_bytes().max(0) as u64;
            let percent = item.percent_complete();
            let in_progress = item.is_in_progress() != 0;
            let complete = item.is_complete() != 0;
            let canceled = item.is_canceled() != 0;
            let interrupted = item.is_interrupted() != 0;
            let full_path = CefString::from(&item.full_path()).to_string();
            let interrupt_reason = interrupted
                .then(|| format!("{:?}", item.interrupt_reason()));
            let mut browser = browser.cloned();
            let identity = {
                let state = self.shared.borrow();
                browser_identity(&state, browser.as_mut())
            };
            let cancel = {
                let mut state = self.shared.borrow_mut();
                let max = state.max_download_bytes;
                let Some(position) = state
                    .downloads
                    .iter()
                    .position(|record| record.info.download_id == id)
                else {
                    return;
                };
                let (cancel, event) = {
                    let record = &mut state.downloads[position];
                    record.info.received_bytes = received;
                    record.info.total_bytes = total;
                    record.info.percent = percent;
                    record.info.updated_at_ms = now_ms();
                    if !full_path.is_empty() {
                        record.info.path = Some(full_path);
                    }
                    let too_large = in_progress && received > max;
                    if too_large && record.info.interrupt_reason.is_none() {
                        record.info.interrupt_reason = Some("too_large".to_owned());
                    }
                    let next_state = if too_large {
                        "canceled"
                    } else if complete {
                        "completed"
                    } else if canceled {
                        "canceled"
                    } else if interrupted {
                        "interrupted"
                    } else {
                        "in_progress"
                    };
                    let cancel = in_progress && (record.cancel_requested || too_large);
                    let changed = record.info.state != next_state;
                    record.info.state = next_state.to_owned();
                    if interrupted && record.info.interrupt_reason.is_none() {
                        record.info.interrupt_reason = interrupt_reason;
                    }
                    let event = changed.then(|| {
                        (
                            record.info.download_id.clone(),
                            record.info.url.clone(),
                            record.info.path.clone(),
                            record.info.state.clone(),
                        )
                    });
                    (cancel, event)
                };
                if let Some((download_id, url, path, state_text)) = event {
                    state.emit(
                        identity,
                        BrowserEvent::Download {
                            download_id,
                            url,
                            path,
                            state: state_text,
                        },
                    );
                }
                cancel
            };
            if cancel
                && let Some(callback) = callback
            {
                callback.cancel();
            }
        }
    }
}

wrap_load_handler! {    struct RuntimeLoadHandler {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl LoadHandler {
        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            let is_main = frame.as_ref().map(|f| f.is_main() != 0).unwrap_or(false);
            let url = frame_url(frame);
            let mut state = self.shared.borrow_mut();
            let Some(target) = state.browser_target(browser.as_deref()) else { return };
            let identity = state
                .targets
                .get_mut(&target)
                .map(|entry| {
                    if is_main {
                        entry.url = url.clone();
                        entry.loading = true;
                    }
                    entry.identity.clone()
                });
            state.emit(
                identity,
                BrowserEvent::NavigationStarted { url, is_main },
            );
        }

        fn on_load_end(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            http_status_code: i32,
        ) {
            let is_main = frame.as_ref().map(|f| f.is_main() != 0).unwrap_or(false);
            let url = frame_url(frame);
            let mut state = self.shared.borrow_mut();
            let Some(target) = state.browser_target(browser.as_deref()) else { return };
            let mut emitted = None;
            if let Some(entry) = state.targets.get_mut(&target) {
                if is_main {
                    entry.loading = false;
                    entry.url = url.clone();
                    entry.document_serial += 1;
                }
                let document = DocumentId::new(format!(
                    "doc-{}-{}",
                    entry.identity.target, entry.document_serial.max(1)
                ))
                .ok();
                if let Some(document) = document {
                    emitted = Some((entry.identity.clone(), document));
                }
            }
            if let Some((identity, document)) = emitted {
                state.emit(
                    Some(identity),
                    BrowserEvent::NavigationReady {
                        url,
                        is_main,
                        document,
                        http_status: http_status_code,
                    },
                );
            }
        }

        fn on_load_error(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let code: sys::cef_errorcode_t = error_code.into();
            let is_main = frame.as_ref().map(|f| f.is_main() != 0).unwrap_or(false);
            let url = failed_url.map(|u| u.to_string()).unwrap_or_default();
            let mut state = self.shared.borrow_mut();
            let Some(target) = state.browser_target(browser.as_deref()) else { return };
            let identity = state.targets.get_mut(&target).map(|entry| {
                if is_main { entry.loading = false; }
                entry.identity.clone()
            });
            state.emit(
                identity,
                BrowserEvent::NavigationFailed {
                    url,
                    is_main,
                    code: code as i32,
                    message: error_text.map(|t| t.to_string()).unwrap_or_default(),
                },
            );
        }
    }
}

wrap_display_handler! {
    struct RuntimeDisplayHandler {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let title = title.map(|t| t.to_string()).unwrap_or_default();
            let mut state = self.shared.borrow_mut();
            let Some(target) = state.browser_target(browser.as_deref()) else { return };
            let identity = state
                .targets
                .get_mut(&target)
                .map(|entry| {
                    entry.title = title.clone();
                    entry.identity.clone()
                });
            if let Some(identity) = identity {
                state.emit(Some(identity), BrowserEvent::TitleChanged { title });
            }
        }

        fn on_address_change(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            let is_main = frame.as_ref().map(|f| f.is_main() != 0).unwrap_or(false);
            let url = url.map(|u| u.to_string()).unwrap_or_default();
            let mut state = self.shared.borrow_mut();
            let Some(target) = state.browser_target(browser.as_deref()) else { return };
            let identity = state
                .targets
                .get_mut(&target)
                .map(|entry| {
                    if is_main {
                        entry.url = url.clone();
                    }
                    entry.identity.clone()
                });
            state.emit(identity, BrowserEvent::UrlChanged { url, is_main });
        }
    }
}

wrap_dev_tools_message_observer! {
    struct RuntimeDevToolsObserver {
        shared: Rc<RefCell<RuntimeState>>,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> i32 {
            let Some(body) = message.map(|m| String::from_utf8_lossy(m).into_owned()) else {
                return 1;
            };
            let mut state = self.shared.borrow_mut();
            let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
            let session_id = parsed
                .as_ref()
                .and_then(|v| v.get("sessionId"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if let Some(id) = parsed
                .as_ref()
                .and_then(|v| v.get("id"))
                .and_then(|v| v.as_i64())
            {
                let id = id as i32;
                let method = state.pending_devtools.remove(&id);
                if state.devtools_results.len() >= 1024 {
                    state.devtools_results.pop_front();
                }
                state.devtools_results.push_back(DevToolsResult {
                    id,
                    session_id,
                    method,
                    body,
                });
            } else if let Some(method) = parsed
                .as_ref()
                .and_then(|v| v.get("method"))
                .and_then(|v| v.as_str())
            {
                let params = parsed
                    .as_ref()
                    .and_then(|v| v.get("params"))
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                if state.devtools_events.len() >= 4096 {
                    state.devtools_events.pop_front();
                }
                let mut browser = browser.cloned();
                let target = browser_identity(&state, browser.as_mut())
                    .map(|identity| identity.target);
                state.devtools_events.push_back(DevToolsEvent {
                    target,
                    session_id,
                    method: method.to_owned(),
                    params,
                });
            }
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Public runtime
// ---------------------------------------------------------------------------

pub struct CefRuntime {
    shared: Rc<RefCell<RuntimeState>>,
    library: library_loader::LibraryLoader,
    _args: args::Args,
    config: CefRuntimeConfig,
    scheduler: PumpScheduler,
}

impl CefRuntime {
    pub fn initialize(config: CefRuntimeConfig) -> Result<Self, BrowserError> {
        let mut config = config;
        if let Ok(root) = std::fs::canonicalize(&config.data_root) {
            config.data_root = root;
        }
        let exe = std::env::current_exe().map_err(|error| {
            BrowserError::new(ErrorClass::ProviderUnavailable, error.to_string())
        })?;
        let library = library_loader::LibraryLoader::new(&exe, false);
        if !library.load() {
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                format!("cannot load CEF framework next to {exe:?}"),
            ));
        }
        let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

        let args = args::Args::new();
        let shared = Rc::new(RefCell::new(RuntimeState {
            provider: ProviderVersion::new("cef-156.0.30").map_err(schema_error)?,
            session: BrowserSessionId::new(format!("cef-session-{}", std::process::id()))
                .map_err(schema_error)?,
            context_initialized: false,
            next_target_serial: 0,
            next_devtools_id: 0,
            next_sequence: 0,
            targets: HashMap::new(),
            browser_targets: HashMap::new(),
            profiles: HashMap::new(),
            pending_create: None,
            clients: Vec::new(),
            observers: Vec::new(),
            registrations: Vec::new(),
            pending_devtools: HashMap::new(),
            devtools_results: VecDeque::new(),
            devtools_events: VecDeque::new(),
            events: VecDeque::new(),
            closing: HashSet::new(),
            next_dialog_serial: 0,
            dialogs: HashMap::new(),
            popups: VecDeque::new(),
            downloads_root: config.data_root.join("browser/cef/artifacts/downloads"),
            max_download_bytes: config.max_download_bytes.max(1),
            downloads: VecDeque::new(),
            allow: config
                .navigation_policy
                .clone()
                .unwrap_or_else(|| Arc::new(default_navigation_allowed)),
        }));

        let profile_root = config.data_root.join("browser/cef");
        // The browser-process default context gets its own `system` directory;
        // `profiles/global` belongs to an explicit Global request context.
        // All scope request contexts must be descendants of this one root.
        let profiles_root = profile_root.join("profiles");
        let system_root = profiles_root.join("system");
        let system_cache = system_root.join("cache");
        std::fs::create_dir_all(&system_cache).map_err(io_error)?;
        std::fs::create_dir_all(profile_root.join("artifacts")).map_err(io_error)?;
        std::fs::create_dir_all(config.data_root.join("browser/cef/artifacts/downloads"))
            .map_err(io_error)?;

        let mut settings = Settings {
            external_message_pump: 1,
            no_sandbox: config.no_sandbox as _,
            persist_session_cookies: config.persist_session_cookies as _,
            cache_path: CefString::from(system_cache.to_string_lossy().as_ref()),
            root_cache_path: CefString::from(profiles_root.to_string_lossy().as_ref()),
            log_severity: sys::cef_log_severity_t::LOGSEVERITY_INFO.into(),
            ..Default::default()
        };
        if let Some(log) = &config.log_file {
            settings.log_file = CefString::from(log.to_string_lossy().as_ref());
        }
        if let Some(framework) = &config.framework_dir {
            settings.framework_dir_path = CefString::from(framework.to_string_lossy().as_ref());
        }
        if let Some(helper) = &config.helper_path {
            settings.browser_subprocess_path = CefString::from(helper.to_string_lossy().as_ref());
        }
        if let Some(agent) = &config.user_agent {
            settings.user_agent = CefString::from(agent.as_str());
        }

        let mut app = RuntimeApp::new(shared.clone(), config.scheduler.clone());
        let initialized = initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(&mut app),
            std::ptr::null_mut(),
        );
        if initialized != 1 {
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "cef_initialize failed",
            ));
        }

        let scheduler = config.scheduler.clone();
        let runtime = Self {
            shared,
            library,
            _args: args,
            config,
            scheduler,
        };
        // CEF fires OnContextInitialized during initialize in practice; pump a
        // bounded amount so callers can create targets immediately.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !runtime.shared.borrow().context_initialized && Instant::now() < deadline {
            runtime.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        if !runtime.shared.borrow().context_initialized {
            runtime.shutdown()?;
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "CEF context did not initialize",
            ));
        }
        Ok(runtime)
    }

    /// Load only the sandbox dylib. Used by the packaging preflight to isolate
    /// dyld/Library-Validation failures without starting CEF or a GUI.
    pub fn load_sandbox_library() -> bool {
        let library = cef::sandbox::Sandbox::new();
        drop(library);
        true
    }

    /// Subprocess entry point (renderer/GPU/utility). Call this **first** in the
    /// helper binary; it must not initialize GUI/winit/DB/Tokio.
    pub fn run_subprocess() -> Result<i32, BrowserError> {
        let args = args::Args::new();
        let is_helper = std::env::args().any(|arg| arg.starts_with("--type="));
        if !is_helper {
            return Err(BrowserError::new(
                ErrorClass::InvalidParams,
                "helper entry requires --type=<subprocess-role>",
            ));
        }
        let mut sandbox = cef::sandbox::Sandbox::new();
        sandbox.initialize(args.as_main_args());
        let exe = std::env::current_exe().map_err(|error| {
            BrowserError::new(ErrorClass::ProviderUnavailable, error.to_string())
        })?;
        let loader = library_loader::LibraryLoader::new(&exe, true);
        if !loader.load() {
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "helper cannot load bundled CEF framework",
            ));
        }
        let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
        let result = execute_process(Some(args.as_main_args()), None, std::ptr::null_mut());
        drop(loader);
        drop(sandbox);
        Ok(result)
    }

    pub fn provider_version(&self) -> ProviderVersion {
        self.shared.borrow().provider.clone()
    }

    pub fn session(&self) -> BrowserSessionId {
        self.shared.borrow().session.clone()
    }

    /// Single-instance marker path for this data root.
    pub fn instance_lock_path(&self) -> PathBuf {
        instance_lock_path(&self.config.data_root)
    }

    pub fn pump(&self) {
        self.expire_dialogs();
        do_message_loop_work();
    }

    /// Dismiss dialogs that have blocked their renderer past [`DIALOG_TIMEOUT`].
    /// Called from `pump` so a product that never answers cannot wedge the page
    /// forever; the renderer sees a cancel (`success=0`).
    fn expire_dialogs(&self) {
        let expired: Vec<PendingDialogState> = {
            let mut state = self.shared.borrow_mut();
            let now = Instant::now();
            let ids: Vec<String> = state
                .dialogs
                .iter()
                .filter(|(_, dialog)| dialog.deadline <= now)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| state.dialogs.remove(&id))
                .collect()
        };
        if expired.is_empty() {
            return;
        }
        for dialog in &expired {
            dialog.callback.cont(0, None);
        }
        let mut state = self.shared.borrow_mut();
        for dialog in expired {
            state.emit(
                Some(dialog.identity),
                BrowserEvent::DialogClosed {
                    dialog_id: dialog.info.dialog_id,
                },
            );
        }
    }

    /// Dialogs currently blocking a renderer, oldest first.
    pub fn pending_dialogs(&self) -> Vec<PendingDialog> {
        let state = self.shared.borrow();
        let mut dialogs: Vec<_> = state
            .dialogs
            .values()
            .map(|dialog| dialog.info.clone())
            .collect();
        dialogs.sort_by_key(|dialog| dialog.opened_at_ms);
        dialogs
    }

    /// Blocked popup attempts, oldest first (bounded by [`POPUP_HISTORY`]).
    pub fn popup_records(&self) -> Vec<PopupRecord> {
        self.shared.borrow().popups.iter().cloned().collect()
    }

    /// Browser downloads, oldest first (bounded by [`DOWNLOAD_HISTORY`]).
    pub fn downloads(&self) -> Vec<DownloadInfo> {
        self.shared
            .borrow()
            .downloads
            .iter()
            .map(|record| record.info.clone())
            .collect()
    }

    /// Request cancellation of an in-progress download. CEF can only be
    /// canceled from `on_download_updated`, so this arms the next update.
    pub fn cancel_download(&self, download_id: &str) -> Result<(), BrowserError> {
        let mut state = self.shared.borrow_mut();
        let Some(record) = state
            .downloads
            .iter_mut()
            .find(|record| record.info.download_id == download_id)
        else {
            return Err(BrowserError::new(
                ErrorClass::InvalidParams,
                format!("download {download_id} does not exist"),
            ));
        };
        if record.info.state != "in_progress" {
            return Err(BrowserError::new(
                ErrorClass::InvalidParams,
                format!(
                    "download {download_id} is {}, not in progress",
                    record.info.state
                ),
            ));
        }
        record.cancel_requested = true;
        Ok(())
    }

    /// Answer a pending dialog. `accept=false` dismisses/cancels (and keeps the
    /// page for `before_unload`); `prompt_text` is only used by `prompt`.
    pub fn respond_dialog(
        &self,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), BrowserError> {
        let dialog = self.shared.borrow_mut().dialogs.remove(dialog_id);
        let Some(dialog) = dialog else {
            return Err(BrowserError::new(
                ErrorClass::InvalidParams,
                format!("dialog {dialog_id} is not pending"),
            ));
        };
        let input = prompt_text.map(CefString::from);
        dialog.callback.cont(accept as i32, input.as_ref());
        let mut state = self.shared.borrow_mut();
        state.emit(
            Some(dialog.identity),
            BrowserEvent::DialogClosed {
                dialog_id: dialog.info.dialog_id,
            },
        );
        Ok(())
    }

    pub fn create_target(
        &self,
        parent_view: usize,
        scope: ProfileScope,
        tab: TabId,
        url: &str,
    ) -> Result<TargetInfo, BrowserError> {
        self.check_navigation(url)?;
        let (identity, context) = {
            let mut state = self.shared.borrow_mut();
            require_creation_slot(state.pending_create.is_some())?;
            state.next_target_serial += 1;
            let target = TargetId::new(format!("target-{}", state.next_target_serial))
                .map_err(schema_error)?;
            let generation = TargetGeneration::new(state.next_target_serial);
            let identity = TargetIdentity::new(
                state.provider.clone(),
                scope.clone(),
                state.session.clone(),
                target,
                generation,
            );
            let context = match state
                .profiles
                .get(&RuntimeState::scope_key(&scope))
                .cloned()
            {
                Some(context) => context,
                None => {
                    drop(state);
                    let context = self.create_request_context(&scope)?;
                    self.shared
                        .borrow_mut()
                        .profiles
                        .insert(RuntimeState::scope_key(&scope), context.clone());
                    return self.finish_create_target(parent_view, identity, tab, url, context);
                }
            };
            (identity, context)
        };
        self.finish_create_target(parent_view, identity, tab, url, context)
    }

    fn create_request_context(&self, scope: &ProfileScope) -> Result<RequestContext, BrowserError> {
        let paths = profile_paths(&self.config.data_root, scope);
        std::fs::create_dir_all(&paths.cache).map_err(io_error)?;
        let settings = RequestContextSettings {
            cache_path: CefString::from(paths.root.to_string_lossy().as_ref()),
            persist_session_cookies: self.config.persist_session_cookies as _,
            ..Default::default()
        };
        request_context_create_context(Some(&settings), None).ok_or_else(|| {
            BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "cannot create CEF request context",
            )
        })
    }

    fn finish_create_target(
        &self,
        parent_view: usize,
        identity: TargetIdentity,
        tab: TabId,
        url: &str,
        mut context: RequestContext,
    ) -> Result<TargetInfo, BrowserError> {
        let rect = cef::Rect {
            x: 0,
            y: 0,
            width: 1100,
            height: 800,
        };
        let window_info = WindowInfo::default().set_as_child(parent_view as *mut _, &rect);
        let allow = self.shared.borrow().allow.clone();
        let mut client = RuntimeClient::new(self.shared.clone(), allow);
        {
            let mut state = self.shared.borrow_mut();
            state.clients.push(client.clone());
            state.pending_create = Some(PendingCreate {
                tab: tab.clone(),
                identity: identity.clone(),
            });
        }
        let browser_settings = BrowserSettings::default();
        let created = browser_host_create_browser(
            Some(&window_info),
            Some(&mut client),
            Some(&CefString::from(url)),
            Some(&browser_settings),
            None,
            Some(&mut context),
        );
        if created == 0 {
            self.shared.borrow_mut().pending_create = None;
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "CreateBrowser was rejected",
            ));
        }
        // Creation may not schedule any network work (about:blank). Wake the host
        // once so it can pump OnAfterCreated and update the target map.
        (self.scheduler)(0);
        Ok(TargetInfo {
            identity,
            tab,
            url: url.to_owned(),
            title: String::new(),
            loading: true,
            active: true,
            retained: true,
        })
    }

    pub fn pending_creation(&self) -> bool {
        self.shared.borrow().pending_create.is_some()
    }

    pub fn targets(&self) -> Vec<TargetInfo> {
        let state = self.shared.borrow();
        let mut targets: Vec<TargetInfo> = state
            .targets
            .values()
            .map(|entry| TargetInfo {
                identity: entry.identity.clone(),
                tab: entry.tab.clone(),
                url: entry.url.clone(),
                title: entry.title.clone(),
                loading: entry.loading,
                active: entry.active,
                retained: true,
            })
            .collect();
        targets.sort_by(|a, b| a.tab.as_str().cmp(b.tab.as_str()));
        targets
    }

    pub fn navigate(&self, target: &TargetIdentity, url: &str) -> Result<(), BrowserError> {
        self.check_navigation(url)?;
        let mut state = self.shared.borrow_mut();
        let entry = state
            .targets
            .get_mut(&target.target)
            .ok_or_else(target_unavailable)?;
        validate_identity(&entry.identity, target)?;
        let browser = entry.browser.clone();
        let frame = browser.main_frame().ok_or_else(target_unavailable)?;
        entry.loading = true;
        drop(state);
        {
            frame.load_url(Some(&CefString::from(url)));
            Ok(())
        }
    }

    pub fn go_back(&self, target: &TargetIdentity) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| browser.go_back())
    }

    pub fn go_forward(&self, target: &TargetIdentity) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| browser.go_forward())
    }

    pub fn reload(&self, target: &TargetIdentity) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| browser.reload())
    }

    pub fn stop(&self, target: &TargetIdentity) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| browser.stop_load())
    }

    pub fn resize(&self, target: &TargetIdentity) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| {
            if let Some(host) = browser.host() {
                host.was_resized();
            }
        })
    }

    pub fn close_target(&self, target: &TargetId) -> Result<(), BrowserError> {
        let mut state = self.shared.borrow_mut();
        let Some(entry) = state.targets.get(target) else {
            return Err(target_unavailable());
        };
        let browser = entry.browser.clone();
        state.closing.insert(target.clone());
        drop(state);
        if let Some(host) = browser.host() {
            host.close_browser(1);
            Ok(())
        } else {
            Err(target_unavailable())
        }
    }

    pub fn set_hidden(&self, target: &TargetIdentity, hidden: bool) -> Result<(), BrowserError> {
        let mut state = self.shared.borrow_mut();
        let entry = state
            .targets
            .get_mut(&target.target)
            .ok_or_else(target_unavailable)?;
        validate_identity(&entry.identity, target)?;
        let browser = entry.browser.clone();
        entry.hidden = hidden;
        entry.active = !hidden;
        drop(state); // CEF calls may re-enter callbacks for another target.
        if let Some(host) = browser.host() {
            host.was_hidden(hidden as _);
        }
        Ok(())
    }

    pub fn set_focus(&self, target: &TargetIdentity, focus: bool) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| {
            if let Some(host) = browser.host() {
                host.set_focus(focus as _);
            }
        })
    }

    pub fn view_handle(&self, target: &TargetId) -> Result<usize, BrowserError> {
        let state = self.shared.borrow();
        let entry = state.targets.get(target).ok_or_else(target_unavailable)?;
        entry
            .browser
            .host()
            .map(|host| host.window_handle() as usize)
            .ok_or_else(target_unavailable)
    }

    pub fn can_go_back(&self, target: &TargetIdentity) -> Result<bool, BrowserError> {
        let state = self.shared.borrow();
        let entry = state
            .target(&target.target)
            .ok_or_else(target_unavailable)?;
        Ok(entry.browser.can_go_back() != 0)
    }

    pub fn can_go_forward(&self, target: &TargetIdentity) -> Result<bool, BrowserError> {
        let state = self.shared.borrow();
        let entry = state
            .target(&target.target)
            .ok_or_else(target_unavailable)?;
        Ok(entry.browser.can_go_forward() != 0)
    }

    pub fn find(
        &self,
        target: &TargetIdentity,
        text: &str,
        forward: bool,
        match_case: bool,
        find_next: bool,
    ) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| {
            if let Some(host) = browser.host() {
                host.find(
                    Some(&CefString::from(text)),
                    forward as _,
                    match_case as _,
                    find_next as _,
                );
            }
        })
    }

    pub fn stop_finding(
        &self,
        target: &TargetIdentity,
        clear_selection: bool,
    ) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| {
            if let Some(host) = browser.host() {
                host.stop_finding(clear_selection as _);
            }
        })
    }

    pub fn set_zoom(&self, target: &TargetIdentity, level: f64) -> Result<(), BrowserError> {
        self.with_browser(target, |browser| {
            if let Some(host) = browser.host() {
                host.set_zoom_level(level);
            }
        })
    }

    /// Send a bounded in-process DevTools command. Results/events are delivered
    /// through [`Self::drain_devtools_results`]/[`Self::drain_devtools_events`].
    pub fn send_devtools(
        &self,
        target: &TargetId,
        method: &str,
        params_json: Option<&serde_json::Value>,
    ) -> Result<i32, BrowserError> {
        self.send_devtools_message(target, None, method, params_json)
    }

    /// Send a DevTools command inside an attached flat session (OOPIF).
    pub fn send_devtools_in_session(
        &self,
        target: &TargetId,
        session_id: &str,
        method: &str,
        params_json: Option<&serde_json::Value>,
    ) -> Result<i32, BrowserError> {
        self.send_devtools_message(target, Some(session_id), method, params_json)
    }

    fn send_devtools_message(
        &self,
        target: &TargetId,
        session_id: Option<&str>,
        method: &str,
        params_json: Option<&serde_json::Value>,
    ) -> Result<i32, BrowserError> {
        let mut state = self.shared.borrow_mut();
        let Some(entry) = state.targets.get(target) else {
            return Err(target_unavailable());
        };
        let browser = entry.browser.clone();
        let host = browser.host().ok_or_else(target_unavailable)?;
        state.next_devtools_id += 1;
        let id = state.next_devtools_id;
        let mut message = serde_json::Map::new();
        message.insert("id".into(), serde_json::json!(id));
        message.insert("method".into(), serde_json::json!(method));
        if let Some(session_id) = session_id {
            message.insert("sessionId".into(), serde_json::json!(session_id));
        }
        if let Some(params) = params_json {
            message.insert("params".into(), params.clone());
        }
        let body = serde_json::Value::Object(message).to_string();
        state.pending_devtools.insert(id, method.to_owned());
        drop(state);
        let sent = host.send_dev_tools_message(Some(body.as_bytes()));
        if sent == 0 {
            self.shared.borrow_mut().pending_devtools.remove(&id);
            return Err(BrowserError::new(
                ErrorClass::ProviderUnavailable,
                "DevTools message was rejected",
            ));
        }
        Ok(id)
    }

    /// Forget a timed-out read; a late response has no associated method and
    /// must not complete a newer operation. Does not interrupt page execution.
    pub fn cancel_devtools(&self, id: i32) {
        self.shared.borrow_mut().pending_devtools.remove(&id);
    }

    pub fn drain_events(&self) -> Vec<EventEnvelope> {
        self.shared.borrow_mut().events.drain(..).collect()
    }

    pub fn drain_devtools_results(&self) -> Vec<DevToolsResult> {
        self.shared
            .borrow_mut()
            .devtools_results
            .drain(..)
            .collect()
    }

    pub fn drain_devtools_events(&self) -> Vec<DevToolsEvent> {
        self.shared.borrow_mut().devtools_events.drain(..).collect()
    }

    /// Close targets, pump to completion, then call `CefShutdown`.
    ///
    /// For windowed child surfaces the host must tear down the owning native
    /// view/window hierarchy before this call (after requesting browser close).
    /// On error CEF remains loaded intentionally; the host MUST terminate the
    /// process. Do not attempt another runtime or continue using CEF.
    pub fn shutdown(self) -> Result<ShutdownReport, BrowserError> {
        // A pending dialog would otherwise keep its renderer blocking teardown.
        let dialogs: Vec<PendingDialogState> = self
            .shared
            .borrow_mut()
            .dialogs
            .drain()
            .map(|(_, dialog)| dialog)
            .collect();
        for dialog in &dialogs {
            dialog.callback.cont(0, None);
        }

        let drain_start = Instant::now();
        let browsers: Vec<Browser> = self
            .shared
            .borrow()
            .targets
            .values()
            .map(|entry| entry.browser.clone())
            .collect();
        for browser in browsers {
            if let Some(host) = browser.host() {
                host.close_browser(1);
            }
        }
        let drain_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = self.shared.borrow();
            let done = state.targets.is_empty() && state.pending_create.is_none();
            drop(state);
            if done || Instant::now() >= drain_deadline {
                break;
            }
            self.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        let remaining_targets = self.shared.borrow().targets.len();
        let pending_create = self.shared.borrow().pending_create.is_some();
        let drain_ms = drain_start.elapsed().as_millis();
        if let Err(error) = require_closed(remaining_targets, pending_create) {
            // Unloading live CEF code / dropping its objects is unsafe. Preserve
            // ownership until the host's fatal exit instead of claiming success.
            std::mem::forget(self);
            return Err(error.with_detail(serde_json::json!({
                "remaining_targets": remaining_targets,
                "pending_create": pending_create,
                "drain_ms": drain_ms,
                "requires_process_exit": true,
            })));
        }
        {
            let mut state = self.shared.borrow_mut();
            state.registrations.clear();
            state.observers.clear();
            state.clients.clear();
            state.profiles.clear();
            state.pending_devtools.clear();
        }
        let shutdown_start = Instant::now();
        shutdown();
        let shutdown_ms = shutdown_start.elapsed().as_millis();
        drop(self._args);
        drop(self.library);
        Ok(ShutdownReport {
            remaining_targets: 0,
            drain_ms,
            shutdown_ms,
        })
    }

    fn check_navigation(&self, url: &str) -> Result<(), BrowserError> {
        let allowed = (self.shared.borrow().allow)(url);
        if allowed {
            Ok(())
        } else {
            Err(BrowserError::new(
                ErrorClass::Forbidden,
                "URL is not allowed by the browser navigation policy",
            ))
        }
    }

    fn with_browser(
        &self,
        target: &TargetIdentity,
        action: impl FnOnce(&Browser),
    ) -> Result<(), BrowserError> {
        let state = self.shared.borrow();
        let entry = state
            .target(&target.target)
            .ok_or_else(target_unavailable)?;
        validate_identity(&entry.identity, target)?;
        let browser = entry.browser.clone();
        drop(state); // CEF can re-enter callbacks; never hold RefCell across it.
        action(&browser);
        Ok(())
    }
}

fn target_unavailable() -> BrowserError {
    BrowserError::new(ErrorClass::TargetUnavailable, "target is not available")
}

fn schema_error(error: impl std::fmt::Display) -> BrowserError {
    BrowserError::new(ErrorClass::Internal, error.to_string())
}

fn io_error(error: std::io::Error) -> BrowserError {
    BrowserError::new(ErrorClass::ProviderUnavailable, error.to_string())
}

/// Bounded backoff for hosts that only have `OnScheduleMessagePumpWork`.
pub fn schedule_deadline(delay_ms: i64) -> Instant {
    Instant::now() + Duration::from_millis(delay_ms.max(0) as u64)
}

pub fn profile_dir_for(data_root: &Path, scope: &ProfileScope) -> PathBuf {
    profile_paths(data_root, scope).root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn popup(n: usize) -> PopupRecord {
        PopupRecord {
            url: format!("https://example.test/{n}"),
            opener: None,
            at_ms: n as u64,
        }
    }

    #[test]
    fn popup_history_keeps_the_newest_and_drops_the_oldest() {
        let mut queue = VecDeque::new();
        for n in 0..(POPUP_HISTORY + 5) {
            push_popup(&mut queue, popup(n));
        }
        assert_eq!(queue.len(), POPUP_HISTORY);
        assert_eq!(
            queue.front().unwrap().url,
            format!("https://example.test/{}", 5)
        );
        assert_eq!(
            queue.back().unwrap().url,
            format!("https://example.test/{}", POPUP_HISTORY + 4)
        );
    }

    #[test]
    fn dialog_kinds_map_to_stable_wire_names() {
        assert_eq!(dialog_kind_label(JsdialogType::ALERT), "alert");
        assert_eq!(dialog_kind_label(JsdialogType::CONFIRM), "confirm");
        assert_eq!(dialog_kind_label(JsdialogType::PROMPT), "prompt");
    }

    #[test]
    fn dialog_timeout_is_bounded() {
        assert!(DIALOG_TIMEOUT >= Duration::from_secs(5));
        assert!(DIALOG_TIMEOUT <= Duration::from_secs(60));
    }

    #[test]
    fn download_names_cannot_escape_the_downloads_root() {
        assert_eq!(sanitize_download_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_name(".hidden"), "hidden");
        assert_eq!(sanitize_download_name("a/b\\c"), "b_c");
        assert_eq!(sanitize_download_name("   "), "download");
        assert_eq!(sanitize_download_name("report.pdf"), "report.pdf");
    }

    #[test]
    fn download_paths_do_not_collide() {
        let root = std::env::temp_dir().join(format!(
            "bytehost-downloads-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let first = unique_download_path(&root, "file.txt");
        assert_eq!(first.file_name().unwrap(), "file.txt");
        std::fs::write(&first, b"x").unwrap();
        let second = unique_download_path(&root, "file.txt");
        assert_eq!(second.file_name().unwrap(), "file-1.txt");
        std::fs::write(&second, b"x").unwrap();
        assert_eq!(
            unique_download_path(&root, "file.txt").file_name().unwrap(),
            "file-2.txt"
        );
        assert!(unique_download_path(&root, "../../escape").starts_with(&root));
        std::fs::remove_dir_all(&root).ok();
    }
}
