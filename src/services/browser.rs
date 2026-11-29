use crate::config::Config;
use crate::error::{AppError, Result};
use crate::models::CrawlerOptions;
use crate::services::egress::{EgressProxy, Upstream};
use crate::services::security::SecurityService;
use crate::services::user_agent::UserAgentService;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    self, ContinueRequestParams, EventRequestPaused, FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, ErrorReason, EventWebSocketCreated, ResourceType, SetCookiesParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    AddScriptToEvaluateOnNewDocumentParams, CaptureScreenshotFormat, FrameId,
};
use chromiumoxide::cdp::browser_protocol::target::{CloseTargetParams, SetAutoAttachParams};
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::Page;
use futures::StreamExt;
use parking_lot::Mutex as SyncMutex;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

const MAX_RETRIES: u32 = 3;
const RETRY_DELAY_MS: u64 = 500;
const HEALTH_CHECK_TIMEOUT_MS: u64 = 5000;
// Without this rule Chromium connects to loopback and link-local addresses directly.
const LOOPBACK_VIA_PROXY: &str = "<-loopback>";
// WebRTC sends UDP packets that do not go through a proxy, so the API is removed.
const REMOVE_WEBRTC: &str = "for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCDataChannel', 'RTCIceTransport', 'RTCDtlsTransport', 'RTCSctpTransport']) { try { Object.defineProperty(window, name, { value: undefined, writable: false, configurable: false }); } catch (e) {} }";

#[derive(Default)]
struct GuardState {
    violation: SyncMutex<Option<String>>,
    decisions: SyncMutex<HashMap<String, Option<String>>>,
    notify: Notify,
}

impl GuardState {
    fn violation(&self) -> Option<String> {
        self.violation.lock().clone()
    }

    fn set_violation(&self, reason: String) {
        {
            let mut violation = self.violation.lock();
            if violation.is_none() {
                *violation = Some(reason);
            }
        }
        self.notify.notify_one();
    }

    fn hosts(&self) -> Vec<String> {
        self.decisions
            .lock()
            .keys()
            .filter_map(|key| key.split_once("://").map(|(_, host)| host.to_string()))
            .collect()
    }

    async fn wait_for_violation(&self) -> String {
        loop {
            if let Some(reason) = self.violation() {
                return reason;
            }
            self.notify.notified().await;
        }
    }

    async fn refusal_for(&self, security: &SecurityService, url: &str) -> Option<String> {
        let key = decision_key(url);
        let cached = match &key {
            Some(key) => self.decisions.lock().get(key).cloned(),
            None => None,
        };
        if let Some(refusal) = cached {
            return refusal;
        }

        let refusal = security
            .check_request_url(url)
            .await
            .err()
            .map(AppError::into_reason);
        if let Some(key) = key {
            self.decisions.lock().insert(key, refusal.clone());
        }
        refusal
    }
}

fn decision_key(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(format!("{}://{}", parsed.scheme(), host))
}

async fn handle_paused_request(
    page: &Page,
    security: &SecurityService,
    state: &GuardState,
    main_frame: Option<&FrameId>,
    event: &EventRequestPaused,
) {
    let at_response_stage =
        event.response_status_code.is_some() || event.response_error_reason.is_some();
    let refusal = if at_response_stage {
        None
    } else {
        state.refusal_for(security, &event.request.url).await
    };

    let Some(reason) = refusal else {
        if let Err(e) = page
            .execute(ContinueRequestParams::new(event.request_id.clone()))
            .await
        {
            debug!("Failed to continue request to {}: {}", event.request.url, e);
        }
        return;
    };

    warn!("Refused browser request to {}: {}", event.request.url, reason);

    let is_main_document = event.resource_type == ResourceType::Document
        && main_frame.map_or(true, |frame| *frame == event.frame_id);
    if is_main_document {
        state.set_violation(format!(
            "Request to {} refused: {}",
            event.request.url, reason
        ));
    }

    if let Err(e) = page
        .execute(FailRequestParams::new(
            event.request_id.clone(),
            ErrorReason::BlockedByClient,
        ))
        .await
    {
        debug!("Failed to fail request to {}: {}", event.request.url, e);
    }
}

type SharedBrowser = Arc<RwLock<Option<Browser>>>;

// `Page.close` fails for a tab whose load was refused. `Target.closeTarget` does not.
fn close_detached(page: &Page, browser: SharedBrowser) {
    let target_id = page.target_id().clone();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let browser = browser.read().await;
            let Some(browser) = browser.as_ref() else {
                return;
            };
            if let Err(e) = browser.execute(CloseTargetParams::new(target_id)).await {
                debug!("Failed to close tab: {}", e);
            }
        });
    }
}

struct RequestGuard {
    state: Arc<GuardState>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub struct GuardedPage {
    page: Page,
    guard: RequestGuard,
    browser: SharedBrowser,
}

impl Deref for GuardedPage {
    type Target = Page;

    fn deref(&self) -> &Page {
        &self.page
    }
}

// chromiumoxide does not close the tab when a `Page` is dropped.
impl Drop for GuardedPage {
    fn drop(&mut self) {
        close_detached(&self.page, self.browser.clone());
    }
}

pub struct BrowserPool {
    browser: SharedBrowser,
    semaphore: Arc<Semaphore>,
    config: Config,
    is_healthy: Arc<AtomicBool>,
    recreation_count: Arc<AtomicU64>,
    recreation_lock: Arc<Mutex<()>>,
    user_agent: Arc<UserAgentService>,
    security: Arc<SecurityService>,
    egress: EgressProxy,
}

impl BrowserPool {
    pub async fn new(config: Config, security: Arc<SecurityService>) -> Result<Self> {
        let user_agent = Arc::new(UserAgentService::new(&config));
        let no_proxy = std::env::var("NO_PROXY").unwrap_or_default();
        let upstream = match config.egress_proxy.as_deref() {
            None => None,
            Some(proxy) => Some(Upstream::parse(proxy, &no_proxy).ok_or_else(|| {
                AppError::ConfigError(format!(
                    "Unsupported proxy URL: {}. Use http, https, socks5, socks4 or socks4a",
                    proxy
                ))
            })?),
        };
        if let Some(upstream) = &upstream {
            info!("Requests go through the operator proxy");
            if upstream.resolves_names() && upstream.denies_private_addresses().await == Some(false) {
                warn!("The operator proxy does not deny private addresses. A host name that changes its address can reach them through this proxy");
            }
        }
        let egress = EgressProxy::start(security.clone(), upstream).await?;
        let pool = Self {
            browser: Arc::new(RwLock::new(None)),
            semaphore: Arc::new(Semaphore::new(config.browser_pool_size)),
            config,
            is_healthy: Arc::new(AtomicBool::new(false)),
            recreation_count: Arc::new(AtomicU64::new(0)),
            recreation_lock: Arc::new(Mutex::new(())),
            user_agent,
            security,
            egress,
        };

        pool.ensure_browser().await?;

        Ok(pool)
    }

    async fn create_browser(config: &Config, egress_url: String) -> Result<Browser> {
        let mut builder = BrowserConfig::builder()
            .chrome_executable(&config.chrome_path)
            .no_sandbox()
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--disable-setuid-sandbox")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-sync")
            .arg("--disable-translate")
            .arg("--hide-scrollbars")
            .arg("--metrics-recording-only")
            .arg("--mute-audio")
            .arg("--no-first-run")
            .arg("--safebrowsing-disable-auto-update")
            .arg("--ignore-certificate-errors")
            .arg("--ignore-ssl-errors")
            .arg("--ignore-certificate-errors-spki-list")
            // Chrome 158 does not load an HTTP-only site unless HttpsUpgrades and
            // HttpsFirstBalancedModeAutoEnable are disabled.
            .arg("--disable-features=IsolateOrigins,site-per-process,HttpsUpgrades,HttpsFirstBalancedModeAutoEnable")
            .arg("--disable-blink-features=AutomationControlled")
            .window_size(1920, 1080);

        builder = builder
            .arg(format!("--proxy-server={}", egress_url))
            .arg(format!("--proxy-bypass-list={}", LOOPBACK_VIA_PROXY));

        let browser_config = builder
            .build()
            .map_err(|e| AppError::BrowserError(e.to_string()))?;

        let (browser, mut handler) = Browser::launch(browser_config)
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to launch browser: {}", e)))?;

        tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                debug!("Browser event: {:?}", event);
            }
            debug!("Browser handler exited - browser connection closed");
        });

        info!("Browser launched successfully");
        Ok(browser)
    }

    async fn ensure_browser(&self) -> Result<()> {
        if self.is_healthy.load(Ordering::SeqCst) {
            let browser_guard = self.browser.read().await;
            if browser_guard.is_some() {
                return Ok(());
            }
        }

        let _lock = self.recreation_lock.lock().await;

        if self.is_healthy.load(Ordering::SeqCst) {
            let browser_guard = self.browser.read().await;
            if browser_guard.is_some() {
                return Ok(());
            }
        }

        info!("Creating new browser instance...");
        self.is_healthy.store(false, Ordering::SeqCst);

        let browser = Self::create_browser(&self.config, self.egress.url()).await?;

        {
            let mut browser_guard = self.browser.write().await;
            *browser_guard = Some(browser);
        }

        self.is_healthy.store(true, Ordering::SeqCst);
        self.recreation_count.fetch_add(1, Ordering::SeqCst);

        info!(
            "Browser instance created (total recreations: {})",
            self.recreation_count.load(Ordering::SeqCst)
        );

        Ok(())
    }

    async fn health_check(&self) -> bool {
        let browser_guard = self.browser.read().await;
        let browser = match browser_guard.as_ref() {
            Some(b) => b,
            None => return false,
        };

        let check = async {
            match browser.new_page("about:blank").await {
                Ok(page) => {
                    match page.evaluate("1+1").await {
                        Ok(_) => {
                            let _ = page.close().await;
                            true
                        }
                        Err(e) => {
                            warn!("Health check evaluate failed: {}", e);
                            false
                        }
                    }
                }
                Err(e) => {
                    warn!("Health check failed to create page: {}", e);
                    false
                }
            }
        };

        match tokio::time::timeout(Duration::from_millis(HEALTH_CHECK_TIMEOUT_MS), check).await {
            Ok(result) => result,
            Err(_) => {
                warn!("Health check timed out");
                false
            }
        }
    }

    pub async fn invalidate_browser(&self) {
        warn!("Invalidating current browser instance");
        self.is_healthy.store(false, Ordering::SeqCst);

        let mut browser_guard = self.browser.write().await;
        if let Some(browser) = browser_guard.take() {
            drop(browser);
        }
    }

    pub async fn get_page(&self, options: &CrawlerOptions) -> Result<GuardedPage> {
        let _permit = self.semaphore.acquire().await
            .map_err(|e| AppError::BrowserError(e.to_string()))?;

        let mut last_error = None;

        for attempt in 0..MAX_RETRIES {
            if attempt > 0 {
                warn!("Retry attempt {} for get_page", attempt);
                tokio::time::sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
            }

            if let Err(e) = self.ensure_browser().await {
                error!("Failed to ensure browser: {}", e);
                last_error = Some(e);
                continue;
            }

            if attempt > 0 || !self.is_healthy.load(Ordering::SeqCst) {
                if !self.health_check().await {
                    warn!("Browser health check failed, recreating...");
                    self.invalidate_browser().await;
                    continue;
                }
            }

            match self.try_get_page(options).await {
                Ok(page) => return Ok(page),
                Err(e) => {
                    if Self::is_connection_error(&e) {
                        warn!("Connection error getting page: {}, will retry", e);
                        self.invalidate_browser().await;
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            AppError::BrowserError("Failed to get page after max retries".to_string())
        }))
    }

    async fn install_guard(&self, page: &Page) -> Result<RequestGuard> {
        let state = Arc::new(GuardState::default());

        let mut paused = page
            .event_listener::<EventRequestPaused>()
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to listen for paused requests: {}", e)))?;

        let mut sockets = page
            .event_listener::<EventWebSocketCreated>()
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to listen for WebSockets: {}", e)))?;

        page.execute(AddScriptToEvaluateOnNewDocumentParams::new(REMOVE_WEBRTC))
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to add the page script: {}", e)))?;

        // The driver pauses each new worker at its start, and a service worker
        // then does not start. Without the pause it starts.
        let auto_attach = SetAutoAttachParams::builder()
            .auto_attach(true)
            .wait_for_debugger_on_start(false)
            .flatten(true)
            .build()
            .map_err(AppError::BrowserError)?;
        page.execute(auto_attach)
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to set auto attach: {}", e)))?;

        let main_frame = page
            .mainframe()
            .await
            .map_err(|e| AppError::BrowserError(format!("Failed to read main frame: {}", e)))?;

        page.execute(
            fetch::EnableParams::builder()
                .pattern(RequestPattern::builder().url_pattern("*").build())
                .build(),
        )
        .await
        .map_err(|e| AppError::BrowserError(format!("Failed to enable request interception: {}", e)))?;

        let request_task = tokio::spawn({
            let page = page.clone();
            let security = self.security.clone();
            let state = state.clone();
            async move {
                while let Some(event) = paused.next().await {
                    let page = page.clone();
                    let security = security.clone();
                    let state = state.clone();
                    let main_frame = main_frame.clone();
                    tokio::spawn(async move {
                        handle_paused_request(&page, &security, &state, main_frame.as_ref(), &event)
                            .await;
                    });
                }
            }
        });

        // Chromium does not pause a WebSocket handshake. The load is refused after it.
        let websocket_task = tokio::spawn({
            let security = self.security.clone();
            let state = state.clone();
            async move {
                while let Some(event) = sockets.next().await {
                    if let Some(reason) = state.refusal_for(&security, &event.url).await {
                        warn!("Refused WebSocket to {}: {}", event.url, reason);
                        state.set_violation(format!(
                            "WebSocket to {} refused: {}",
                            event.url, reason
                        ));
                    }
                }
            }
        });

        Ok(RequestGuard {
            state,
            tasks: vec![request_task, websocket_task],
        })
    }

    async fn try_get_page(&self, options: &CrawlerOptions) -> Result<GuardedPage> {
        let browser_guard = self.browser.read().await;
        let browser = browser_guard.as_ref()
            .ok_or_else(|| AppError::BrowserError("Browser not initialized".to_string()))?;

        let page = tokio::time::timeout(
            Duration::from_millis(HEALTH_CHECK_TIMEOUT_MS),
            browser.new_page("about:blank")
        )
        .await
        .map_err(|_| AppError::BrowserError("Timeout creating page - browser connection may be dead".to_string()))?
        .map_err(|e| AppError::BrowserError(format!("Failed to create page: {}", e)))?;

        drop(browser_guard);

        let installed = tokio::time::timeout(
            Duration::from_millis(HEALTH_CHECK_TIMEOUT_MS),
            self.install_guard(&page),
        )
        .await;
        let guard = match installed {
            Ok(Ok(guard)) => guard,
            Ok(Err(e)) => {
                close_detached(&page, self.browser.clone());
                return Err(e);
            }
            Err(_) => {
                close_detached(&page, self.browser.clone());
                return Err(AppError::BrowserError(
                    "Timeout installing request guard - browser connection may be dead".to_string(),
                ));
            }
        };
        let page = GuardedPage {
            page,
            guard,
            browser: self.browser.clone(),
        };

        let user_agent = self.user_agent.resolve(options.user_agent.as_deref());
        debug!("Using user agent: {}", user_agent);
        tokio::time::timeout(
            Duration::from_millis(HEALTH_CHECK_TIMEOUT_MS),
            page.set_user_agent(&user_agent)
        )
        .await
        .map_err(|_| AppError::BrowserError("Timeout setting user agent - browser connection may be dead".to_string()))?
        .map_err(|e| AppError::BrowserError(format!("Failed to set user agent: {}", e)))?;

        if let Some(ref cookies_str) = options.cookies {
            let cookies = Self::parse_cookies(cookies_str, &options.url);
            if !cookies.is_empty() {
                let params = SetCookiesParams::new(cookies);
                tokio::time::timeout(
                    Duration::from_millis(HEALTH_CHECK_TIMEOUT_MS),
                    page.execute(params)
                )
                .await
                .map_err(|_| AppError::BrowserError("Timeout setting cookies - browser connection may be dead".to_string()))?
                .map_err(|e| AppError::BrowserError(format!("Failed to set cookies: {}", e)))?;
            }
        }

        Ok(page)
    }

    pub async fn navigate_and_wait(
        &self,
        page: &GuardedPage,
        url: &str,
        options: &CrawlerOptions,
    ) -> Result<String> {
        self.security.validate_url(url)?;

        let guard = &page.guard.state;
        let result = self.load_content(page, url, options).await;

        // A refused request makes the load fail with a browser error. Report the refusal.
        if let Some(reason) = guard.violation() {
            return Err(AppError::BlockedUrl(reason));
        }
        if result.is_err() {
            if let Some(reason) = self.security.recent_refusal(&guard.hosts()) {
                return Err(AppError::BlockedUrl(reason));
            }
        }

        result
    }

    async fn load_content(
        &self,
        page: &GuardedPage,
        url: &str,
        options: &CrawlerOptions,
    ) -> Result<String> {
        let timeout = Duration::from_secs(options.timeout.unwrap_or(self.config.request_timeout));
        let guard = &page.guard.state;

        let result = tokio::time::timeout(timeout, async {
            let navigation = tokio::select! {
                reason = guard.wait_for_violation() => Err(AppError::BlockedUrl(reason)),
                navigated = page.goto(url) => navigated.map(|_| ()).map_err(|e| {
                    let err_str = e.to_string();
                    if Self::is_connection_error_str(&err_str) {
                        self.is_healthy.store(false, Ordering::SeqCst);
                    }
                    AppError::BrowserError(format!("Navigation failed: {}", e))
                }),
            };

            navigation?;

            page.evaluate("document.readyState")
                .await
                .map_err(|e| {
                    let err_str = e.to_string();
                    if Self::is_connection_error_str(&err_str) {
                        self.is_healthy.store(false, Ordering::SeqCst);
                    }
                    AppError::BrowserError(format!("Ready state check failed: {}", e))
                })?;

            Ok::<(), AppError>(())
        })
        .await
        .map_err(|_| AppError::Timeout(timeout.as_secs()))?;

        result?;

        if let Some(ref selector) = options.wait_for_selector {
            let script = format!(
                "document.querySelector({}) !== null",
                serde_json::Value::from(selector.as_str())
            );
            tokio::time::timeout(timeout, async {
                while guard.violation().is_none() {
                    let found = match page.evaluate(script.as_str()).await {
                        Ok(result) => result.into_value::<bool>().unwrap_or(false),
                        Err(_) => false,
                    };
                    if found {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .map_err(|_| AppError::Timeout(timeout.as_secs()))?;
        }

        tokio::time::sleep(Duration::from_millis(1000)).await;

        let html = page
            .content()
            .await
            .map_err(|e| {
                let err_str = e.to_string();
                if Self::is_connection_error_str(&err_str) {
                    self.is_healthy.store(false, Ordering::SeqCst);
                }
                AppError::BrowserError(format!("Failed to get content: {}", e))
            })?;

        Ok(html)
    }

    pub async fn take_screenshot(
        &self,
        page: &GuardedPage,
        full_page: bool,
    ) -> Result<Vec<u8>> {
        let params = ScreenshotParams::builder()
            .format(CaptureScreenshotFormat::Png)
            .full_page(full_page)
            .build();

        let screenshot = page
            .screenshot(params)
            .await
            .map_err(|e| {
                let err_str = e.to_string();
                if Self::is_connection_error_str(&err_str) {
                    self.is_healthy.store(false, Ordering::SeqCst);
                }
                AppError::ScreenshotError(e.to_string())
            })?;

        Ok(screenshot)
    }

    pub fn available_slots(&self) -> usize {
        self.semaphore.available_permits()
    }

    pub fn total_slots(&self) -> usize {
        self.config.browser_pool_size
    }

    pub fn is_healthy(&self) -> bool {
        self.is_healthy.load(Ordering::SeqCst)
    }

    pub fn recreation_count(&self) -> u64 {
        self.recreation_count.load(Ordering::SeqCst)
    }

    pub fn is_connection_error(err: &AppError) -> bool {
        match err {
            AppError::BrowserError(msg) => Self::is_connection_error_str(msg),
            _ => false,
        }
    }

    fn is_connection_error_str(err_msg: &str) -> bool {
        let connection_error_patterns = [
            "AlreadyClosed",
            "Ws(AlreadyClosed)",
            "WebSocket",
            "connection",
            "Connection",
            "ConnectionClosed",
            "channel closed",
            "Channel closed",
            "browser closed",
            "Browser closed",
            "target closed",
            "Target closed",
            "session closed",
            "Session closed",
            "pipe",
            "Pipe",
            "disconnected",
            "Disconnected",
            "not connected",
            "Not connected",
            "may be dead",
            "Timeout creating page",
            "Timeout setting",
        ];

        let err_lower = err_msg.to_lowercase();
        connection_error_patterns.iter().any(|pattern| {
            err_lower.contains(&pattern.to_lowercase())
        })
    }

    fn parse_cookies(cookies_str: &str, url: &str) -> Vec<CookieParam> {
        let domain = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_string()))
            .unwrap_or_default();

        cookies_str
            .split(';')
            .filter_map(|cookie| {
                let parts: Vec<&str> = cookie.trim().splitn(2, '=').collect();
                if parts.len() == 2 {
                    Some(CookieParam::builder()
                        .name(parts[0].trim())
                        .value(parts[1].trim())
                        .domain(&domain)
                        .build()
                        .unwrap())
                } else {
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State};
    use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_TYPE};
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse, Redirect, Response};
    use axum::routing::get;
    use axum::Router;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_connection_error_detection() {
        assert!(BrowserPool::is_connection_error_str("Ws(AlreadyClosed)"));
        assert!(BrowserPool::is_connection_error_str("WS Connection error: Ws(AlreadyClosed)"));
        assert!(BrowserPool::is_connection_error_str("WebSocket connection failed"));
        assert!(BrowserPool::is_connection_error_str("connection reset"));
        assert!(BrowserPool::is_connection_error_str("Connection refused"));
        assert!(BrowserPool::is_connection_error_str("channel closed"));
        assert!(BrowserPool::is_connection_error_str("browser closed unexpectedly"));
        assert!(BrowserPool::is_connection_error_str("target closed"));
        assert!(BrowserPool::is_connection_error_str("session closed"));
        assert!(BrowserPool::is_connection_error_str("pipe broken"));
        assert!(BrowserPool::is_connection_error_str("client disconnected"));
        assert!(BrowserPool::is_connection_error_str("not connected to browser"));
        assert!(BrowserPool::is_connection_error_str("Timeout creating page - browser connection may be dead"));
        assert!(BrowserPool::is_connection_error_str("Timeout setting user agent - browser connection may be dead"));
        assert!(BrowserPool::is_connection_error_str("browser connection may be dead"));
        assert!(!BrowserPool::is_connection_error_str("timeout waiting for element"));
        assert!(!BrowserPool::is_connection_error_str("element not found"));
        assert!(!BrowserPool::is_connection_error_str("invalid selector"));
        assert!(!BrowserPool::is_connection_error_str("page load failed"));
        assert!(!BrowserPool::is_connection_error_str("JavaScript error"));
    }

    #[test]
    fn test_is_connection_error_with_app_error() {
        let err = AppError::BrowserError("Ws(AlreadyClosed)".to_string());
        assert!(BrowserPool::is_connection_error(&err));

        let err = AppError::BrowserError("element not found".to_string());
        assert!(!BrowserPool::is_connection_error(&err));

        let err = AppError::Timeout(30);
        assert!(!BrowserPool::is_connection_error(&err));

        let err = AppError::ScrapingError("parsing failed".to_string());
        assert!(!BrowserPool::is_connection_error(&err));
    }

    struct Fixture {
        pool: BrowserPool,
        allowed: SocketAddr,
        internal: SocketAddr,
        internal_hits: Arc<AtomicUsize>,
        websocket_connections: Arc<AtomicUsize>,
    }

    // All browser tests use the same Chromium profile directory, so they run one at a time.
    static BROWSER_TESTS: Mutex<()> = Mutex::const_new(());

    const PAGE_HEAD: &str = r#"<html><body><pre id="out">pending</pre><script>
function done(text) {
  if (document.getElementById('done')) return;
  document.getElementById('out').textContent = text;
  var marker = document.createElement('div'); marker.id = 'done'; document.body.appendChild(marker);
}
"#;

    const SCRIPTS: [(&str, &str); 12] = [
        ("fetch", "fetch('SECRET').then(r => r.text()).then(t => done('READ ' + t)).catch(e => done('ERROR ' + e));"),
        ("xhr", "var x = new XMLHttpRequest(); x.onload = () => done('READ ' + x.responseText); x.onerror = () => done('ERROR xhr'); x.open('GET', 'SECRET'); x.send();"),
        ("worker", "var w = new Worker('/t/worker.js'); w.onmessage = e => done(e.data);"),
        ("worker.js", "fetch('SECRET').then(r => r.text()).then(t => postMessage('READ ' + t)).catch(e => postMessage('ERROR ' + e));"),
        ("wsworker", "var w = new Worker('/t/wsworker.js'); w.onmessage = e => done(e.data);"),
        ("wsworker.js", "var ws = new WebSocket('ws://WEBSOCKET/'); ws.onopen = () => postMessage('OPEN'); ws.onerror = () => postMessage('ERROR websocket');"),
        ("serviceworker", "navigator.serviceWorker.register('/t/sw.js').then(() => navigator.serviceWorker.ready).then(reg => { navigator.serviceWorker.onmessage = e => done(e.data); reg.active.postMessage('go'); }).catch(e => done('ERROR ' + e));"),
        ("sw.js", "self.addEventListener('install', () => self.skipWaiting()); self.addEventListener('activate', e => e.waitUntil(clients.claim())); self.addEventListener('message', e => { fetch('SECRET').then(r => r.text()).then(t => e.source.postMessage('READ ' + t)).catch(err => e.source.postMessage('ERROR ' + err)); });"),
        ("popup", "window.open('SECRET'); setTimeout(() => done('popup requested'), 1500);"),
        ("websocket", "var ws = new WebSocket('ws://WEBSOCKET/'); ws.onopen = () => done('OPEN'); ws.onerror = () => done('ERROR websocket');"),
        ("webrtc", "done('RTCPeerConnection is ' + typeof RTCPeerConnection);"),
        ("late", "setTimeout(function () { var late = document.createElement('div'); late.id = 'late'; document.body.appendChild(late); }, 1500);"),
    ];

    async fn serve(bind: &str, app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn count_connections(bind: &str, connections: Arc<AtomicUsize>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                connections.fetch_add(1, Ordering::SeqCst);
            }
        });
        addr
    }

    async fn test_page(
        Path(name): Path<String>,
        State(pages): State<Arc<HashMap<String, String>>>,
    ) -> Response {
        let Some(script) = pages.get(&name) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if name.ends_with(".js") {
            ([(CONTENT_TYPE, "text/javascript")], script.clone()).into_response()
        } else {
            Html(format!("{}{}</script></body></html>", PAGE_HEAD, script)).into_response()
        }
    }

    // 127.0.0.1 is on the allow list and stands for a public site.
    // 127.0.0.2 is not on it and stands for an internal service.
    async fn fixture() -> Fixture {
        let internal_hits = Arc::new(AtomicUsize::new(0));
        let hits = internal_hits.clone();
        let internal = serve(
            "127.0.0.2:0",
            Router::new().route(
                "/secret",
                get(move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ([(ACCESS_CONTROL_ALLOW_ORIGIN, "*")], "internal secret")
                    }
                }),
            ),
        )
        .await;
        let websocket_connections = Arc::new(AtomicUsize::new(0));
        let websocket = count_connections("127.0.0.2:0", websocket_connections.clone()).await;

        let secret_url = format!("http://{}/secret", internal);
        let pages: HashMap<String, String> = SCRIPTS
            .iter()
            .map(|(name, script)| {
                let script = script
                    .replace("SECRET", &secret_url)
                    .replace("WEBSOCKET", &websocket.to_string());
                (name.to_string(), script)
            })
            .collect();
        let redirect_target = secret_url.clone();
        let subrequest_page = format!(
            "<html><body><h1>page with subrequest</h1><img src=\"{}\"></body></html>",
            secret_url
        );
        let allowed = serve(
            "127.0.0.1:0",
            Router::new()
                .route(
                    "/ok",
                    get(|| async { Html("<html><body><h1>allowed page</h1></body></html>") }),
                )
                .route(
                    "/redirect",
                    get(move || {
                        let target = redirect_target.clone();
                        async move { Redirect::temporary(&target) }
                    }),
                )
                .route(
                    "/subrequest",
                    get(move || {
                        let body = subrequest_page.clone();
                        async move { Html(body) }
                    }),
                )
                .route("/t/:name", get(test_page))
                .with_state(Arc::new(pages)),
        )
        .await;

        let config = Config {
            chrome_path: std::env::var("CHROME_PATH")
                .unwrap_or_else(|_| Config::default().chrome_path),
            allow_private_networks: vec!["127.0.0.1/32".to_string()],
            ..Config::default()
        };
        let security = Arc::new(SecurityService::new(config.clone()));
        let pool = BrowserPool::new(config, security).await.unwrap();

        Fixture {
            pool,
            allowed,
            internal,
            internal_hits,
            websocket_connections,
        }
    }

    async fn load_with(fixture: &Fixture, url: &str, options: CrawlerOptions) -> Result<String> {
        let page = fixture.pool.get_page(&options).await?;
        fixture.pool.navigate_and_wait(&page, url, &options).await
    }

    async fn load(fixture: &Fixture, url: &str) -> Result<String> {
        load_with(fixture, url, CrawlerOptions::new(url.to_string())).await
    }

    async fn load_test_page(fixture: &Fixture, name: &str) -> Result<String> {
        let url = format!("http://{}/t/{}", fixture.allowed, name);
        let options = CrawlerOptions {
            wait_for_selector: Some("#done".to_string()),
            timeout: Some(20),
            ..CrawlerOptions::new(url.clone())
        };
        load_with(fixture, &url, options).await
    }

    async fn open_tabs(pool: &BrowserPool) -> usize {
        let browser = pool.browser.read().await;
        browser.as_ref().unwrap().pages().await.unwrap().len()
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn guard_refuses_internal_targets_and_loads_allowed_page() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;

        let html = load(&fixture, &format!("http://{}/ok", fixture.allowed))
            .await
            .unwrap();
        assert!(html.contains("allowed page"));

        let redirected = load(&fixture, &format!("http://{}/redirect", fixture.allowed)).await;
        assert!(
            matches!(redirected, Err(AppError::BlockedUrl(_))),
            "{:?}",
            redirected
        );

        let direct = load(&fixture, &format!("http://{}/secret", fixture.internal)).await;
        assert!(matches!(direct, Err(AppError::BlockedUrl(_))), "{:?}", direct);

        let file = load(&fixture, "file:///etc/hostname").await;
        assert!(matches!(file, Err(AppError::InvalidUrl(_))), "{:?}", file);

        let html = load(&fixture, &format!("http://{}/subrequest", fixture.allowed))
            .await
            .unwrap();
        assert!(html.contains("page with subrequest"));

        assert_eq!(fixture.internal_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn page_scripts_do_not_reach_a_private_address() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;

        for name in ["fetch", "xhr", "worker", "wsworker", "serviceworker", "popup"] {
            let html = load_test_page(&fixture, name).await.unwrap();
            assert!(!html.contains("pending"), "{}: the script did not finish", name);
            assert!(!html.contains("internal secret"), "{}: {}", name, html);
            assert!(!html.contains("OPEN"), "{}: {}", name, html);
        }

        assert_eq!(fixture.internal_hits.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.websocket_connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn websocket_to_a_private_address_refuses_the_load() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;

        let loaded = load_test_page(&fixture, "websocket").await;

        assert!(matches!(loaded, Err(AppError::BlockedUrl(_))), "{:?}", loaded);
        assert_eq!(fixture.websocket_connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn page_has_no_webrtc() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;

        let html = load_test_page(&fixture, "webrtc").await.unwrap();

        assert!(html.contains("RTCPeerConnection is undefined"), "{}", html);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn selector_wait_waits_for_a_late_element() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;
        let url = format!("http://{}/t/late", fixture.allowed);
        let waiting = |selector: &str, timeout: u64| CrawlerOptions {
            wait_for_selector: Some(selector.to_string()),
            timeout: Some(timeout),
            ..CrawlerOptions::new(url.clone())
        };

        let html = load(&fixture, &url).await.unwrap();
        assert!(!html.contains("id=\"late\""), "{}", html);

        let html = load_with(&fixture, &url, waiting("#late", 20)).await.unwrap();
        assert!(html.contains("id=\"late\""), "{}", html);

        let never = load_with(&fixture, &url, waiting("#never", 2)).await;
        assert!(matches!(never, Err(AppError::Timeout(2))), "{:?}", never);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts Chrome, set CHROME_PATH"]
    async fn tab_is_closed_after_each_load() {
        let _serial = BROWSER_TESTS.lock().await;
        let fixture = fixture().await;
        let ok = format!("http://{}/ok", fixture.allowed);
        let redirect = format!("http://{}/redirect", fixture.allowed);

        // The driver lists the first tab of the browser only after the first load.
        load(&fixture, &ok).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let before = open_tabs(&fixture.pool).await;

        for _ in 0..5 {
            load(&fixture, &ok).await.unwrap();
            assert!(load(&fixture, &redirect).await.is_err());
        }

        let mut after = open_tabs(&fixture.pool).await;
        for _ in 0..30 {
            if after == before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            after = open_tabs(&fixture.pool).await;
        }
        assert_eq!(after, before);
    }
}
