//! Headless Chrome over the DevTools protocol: a small client of its own
//! (no generated protocol crate), the same calls the Python engine makes.
//!
//! Every page lives in a browser context of its own, so Chrome gives it its
//! own renderer process and pages print in parallel. Every request a page
//! makes is paused (`Fetch`) and answered by the job's handler: nothing
//! reaches the network.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

/// Documents are served from this origin and so are their resources: fonts
/// are CORS-checked, one origin keeps them loading. `.invalid` never resolves.
pub const VIRTUAL_ORIGIN: &str = "https://report.invalid";
const DOC_PREFIX: &str = "/__pdf_engine__/";

/// A response: the body, base64-encoded as CDP wants it, and its mimetype.
pub type Fetched = Option<(Arc<str>, String)>;
/// Answers a page's request for a URL; `None` refuses it.
pub type FetchHandler = Arc<dyn Fn(String) -> BoxFuture<'static, Fetched> + Send + Sync>;

#[derive(Clone)]
pub struct LaunchOptions {
    pub binary: PathBuf,
    pub sandbox: bool,
    pub args: Vec<String>,
    pub call_timeout: Duration,
}

struct Session {
    events: mpsc::UnboundedSender<Value>,
    fetch: FetchHandler,
}

struct Shared {
    out: mpsc::UnboundedSender<Message>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    sessions: Mutex<HashMap<String, Session>>,
    next_id: AtomicU64,
    alive: AtomicBool,
}

impl Shared {
    fn post_raw(&self, text: String) -> bool {
        self.out.send(Message::Text(text.into())).is_ok()
    }

    fn post(&self, method: &str, params: Value, session: Option<&str>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        self.post_raw(msg.to_string());
        id
    }

    fn fail_pending(&self, why: &str) {
        let pending: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Err(why.to_string()));
        }
    }
}

pub struct Browser {
    shared: Arc<Shared>,
    child: tokio::sync::Mutex<Option<Child>>,
    _profile: tempfile::TempDir,
    pages: AtomicUsize,
    call_timeout: Duration,
    pub id: usize,
}

impl Browser {
    pub async fn launch(id: usize, opts: &LaunchOptions) -> Result<Arc<Browser>> {
        let profile = tempfile::Builder::new().prefix("pdf-engine.").tempdir()?;
        let mut args: Vec<String> = vec![
            "--remote-debugging-port=0".into(),
            format!("--user-data-dir={}", profile.path().display()),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-gpu".into(),
            "--disable-extensions".into(),
            "--disable-default-apps".into(),
            "--disable-background-networking".into(),
            "--disable-component-update".into(),
            "--disable-sync".into(),
            "--metrics-recording-only".into(),
            "--no-pings".into(),
            "--mute-audio".into(),
            "--disable-features=Translate,MediaRouter,OptimizationHints,HttpsUpgrades,\
             AutofillServerCommunication,CertificateTransparencyComponentUpdater"
                .into(),
            // pages print in the background: no throttling of their timers
            "--disable-renderer-backgrounding".into(),
            "--disable-background-timer-throttling".into(),
            "--disable-backgrounding-occluded-windows".into(),
            // glyph advances without hinting: the same line breaks on every OS
            "--font-render-hinting=none".into(),
            "--force-color-profile=srgb".into(),
            "--hide-scrollbars".into(),
        ];
        let name = opts.binary.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if !name.contains("headless-shell") {
            args.push("--headless=new".into());
        }
        if cfg!(unix) {
            args.push("--disable-dev-shm-usage".into());
        }
        if !opts.sandbox {
            args.push("--no-sandbox".into());
        }
        args.extend(opts.args.iter().cloned());
        args.push("about:blank".into());

        let stderr = std::fs::File::create(profile.path().join("stderr.log"))?;
        let mut cmd = Command::new(&opts.binary);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().with_context(|| format!("cannot start {}", opts.binary.display()))?;

        let port_file = profile.path().join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(60);
        let endpoint = loop {
            if let Ok(text) = std::fs::read_to_string(&port_file) {
                let mut lines = text.lines();
                if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                    break format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
                }
            }
            if child.try_wait()?.is_some() || Instant::now() > deadline {
                let log = std::fs::read_to_string(profile.path().join("stderr.log")).unwrap_or_default();
                let tail: String = log.chars().rev().take(1500).collect::<Vec<_>>().into_iter().rev().collect();
                bail!("Chrome did not start ({}): {}", opts.binary.display(), tail.trim());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(1 << 30))
            .max_frame_size(Some(1 << 30));
        let (ws, _) = tokio_tungstenite::connect_async_with_config(endpoint.as_str(), Some(ws_config), false)
            .await
            .context("cannot connect to Chrome")?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut rx) = mpsc::unbounded_channel::<Message>();
        let shared = Arc::new(Shared {
            out,
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
        });

        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let reader = shared.clone();
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => dispatch(&reader, v),
                    Err(e) => warn!("unreadable message from Chrome: {e}"),
                }
            }
            reader.alive.store(false, Ordering::SeqCst);
            reader.fail_pending("the connection to Chrome was lost");
        });

        info!(browser = id, "Chrome started");
        Ok(Arc::new(Browser {
            shared,
            child: tokio::sync::Mutex::new(Some(child)),
            _profile: profile,
            pages: AtomicUsize::new(0),
            call_timeout: opts.call_timeout,
            id,
        }))
    }

    pub fn alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub fn pages(&self) -> usize {
        self.pages.load(Ordering::Relaxed)
    }

    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        self.shared.pending.lock().unwrap().insert(id, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        if !self.shared.post_raw(msg.to_string()) {
            self.shared.pending.lock().unwrap().remove(&id);
            bail!("{method}: Chrome is gone");
        }
        match tokio::time::timeout(self.call_timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => bail!("{method}: {e}"),
            Ok(Err(_)) => bail!("{method}: the connection to Chrome was lost"),
            Err(_) => {
                self.shared.pending.lock().unwrap().remove(&id);
                bail!("{method}: Chrome did not answer in {}s", self.call_timeout.as_secs())
            }
        }
    }

    /// A blank page in a browser context of its own.
    pub async fn new_page(self: &Arc<Self>, fetch: FetchHandler) -> Result<Page> {
        let context = self
            .call("Target.createBrowserContext", json!({"disposeOnDetach": true}), None)
            .await?["browserContextId"]
            .as_str()
            .ok_or_else(|| anyhow!("no browserContextId"))?
            .to_string();
        let target = match self
            .call("Target.createTarget", json!({"url": "about:blank", "browserContextId": context}), None)
            .await
        {
            Ok(v) => v["targetId"].as_str().unwrap_or_default().to_string(),
            Err(e) => {
                self.shared.post("Target.disposeBrowserContext", json!({"browserContextId": context}), None);
                return Err(e);
            }
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        let docs: Arc<Mutex<HashMap<String, Arc<str>>>> = Arc::new(Mutex::new(HashMap::new()));
        let served = docs.clone();
        let handler: FetchHandler = Arc::new(move |url: String| {
            let served = served.clone();
            let fetch = fetch.clone();
            Box::pin(async move {
                if url.starts_with(VIRTUAL_ORIGIN) && url[VIRTUAL_ORIGIN.len()..].starts_with(DOC_PREFIX) {
                    let key = url.split('#').next().unwrap_or(&url);
                    let doc = served.lock().unwrap().get(key).cloned();
                    return doc.map(|d| (d, "text/html; charset=utf-8".to_string()));
                }
                if url.ends_with("/favicon.ico") {
                    return None; // asked for by every page, never printed
                }
                fetch(url).await
            })
        });
        let mut page = Page {
            browser: self.clone(),
            session: String::new(),
            target: target.clone(),
            context,
            events,
            docs,
            seq: 0,
        };
        self.pages.fetch_add(1, Ordering::Relaxed);
        let session = self
            .call("Target.attachToTarget", json!({"targetId": target, "flatten": true}), None)
            .await?["sessionId"]
            .as_str()
            .ok_or_else(|| anyhow!("no sessionId"))?
            .to_string();
        self.shared
            .sessions
            .lock()
            .unwrap()
            .insert(session.clone(), Session { events: events_tx, fetch: handler });
        page.session = session;
        page.call("Page.enable", json!({})).await?;
        page.call("Fetch.enable", json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}))
            .await?;
        page.call("Emulation.setEmulatedMedia", json!({"media": "print"})).await?;
        Ok(page)
    }

    pub async fn close(&self) {
        if self.alive() {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.call("Browser.close", json!({}), None)).await;
        }
        if let Some(mut child) = self.child.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
    }
}

fn dispatch(shared: &Arc<Shared>, v: Value) {
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        if let Some(tx) = shared.pending.lock().unwrap().remove(&id) {
            let reply = match v.get("error") {
                Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(reply);
        }
        return;
    }
    let Some(session) = v.get("sessionId").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    if v.get("method").and_then(Value::as_str) == Some("Fetch.requestPaused") {
        // answered at once, whichever call is waiting: loading and printing
        // both block on the page's requests
        let handler = shared.sessions.lock().unwrap().get(&session).map(|s| s.fetch.clone());
        let request_id = v["params"]["requestId"].clone();
        let url = v["params"]["request"]["url"].as_str().unwrap_or_default().to_string();
        let shared = shared.clone();
        tokio::spawn(async move {
            let found = match handler {
                Some(h) => h(url.clone()).await,
                None => None,
            };
            let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
            let session_json = Value::from(session.as_str()).to_string();
            let text = match found {
                Some((body, mime)) => format!(
                    concat!(
                        r#"{{"id":{},"sessionId":{},"method":"Fetch.fulfillRequest","params":{{"requestId":{},"#,
                        r#""responseCode":200,"responseHeaders":[{{"name":"Content-Type","value":{}}},"#,
                        r#"{{"name":"Access-Control-Allow-Origin","value":"*"}},"#,
                        r#"{{"name":"Cache-Control","value":"private, max-age=3600"}}],"body":"{}"}}}}"#
                    ),
                    id,
                    session_json,
                    request_id,
                    Value::from(mime),
                    body
                ),
                None => {
                    debug!("refused {url}");
                    json!({"id": id, "sessionId": session, "method": "Fetch.failRequest",
                           "params": {"requestId": request_id, "errorReason": "BlockedByClient"}})
                    .to_string()
                }
            };
            shared.post_raw(text);
        });
        return;
    }
    if let Some(s) = shared.sessions.lock().unwrap().get(&session) {
        let _ = s.events.send(v);
    }
}

pub struct Page {
    browser: Arc<Browser>,
    session: String,
    target: String,
    context: String,
    events: mpsc::UnboundedReceiver<Value>,
    docs: Arc<Mutex<HashMap<String, Arc<str>>>>,
    seq: u64,
}

impl Page {
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.browser.call(method, params, Some(&self.session)).await
    }

    /// Load `html` as a document of the virtual origin; returns once it, its
    /// images and its web fonts are loaded.
    pub async fn load(&mut self, html: &str) -> Result<()> {
        self.seq += 1;
        let url = format!("{VIRTUAL_ORIGIN}{DOC_PREFIX}{}-{}.html", self.target, self.seq);
        let body: Arc<str> = base64::engine::general_purpose::STANDARD.encode(html.as_bytes()).into();
        self.docs.lock().unwrap().insert(url.clone(), body);
        while self.events.try_recv().is_ok() {}
        let result = self.load_url(&url).await;
        self.docs.lock().unwrap().remove(&url);
        result
    }

    async fn load_url(&mut self, url: &str) -> Result<()> {
        let nav = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
            bail!("cannot load the report document: {err}");
        }
        let deadline = Instant::now() + self.browser.call_timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.events.recv()).await {
                Ok(Some(ev)) => match ev.get("method").and_then(Value::as_str) {
                    Some("Page.loadEventFired") => break,
                    Some("Inspector.targetCrashed") => bail!("the page crashed while loading"),
                    _ => continue,
                },
                Ok(None) => bail!("the page was closed while loading"),
                Err(_) => bail!("the document did not load in {}s", self.browser.call_timeout.as_secs()),
            }
        }
        self.evaluate("document.fonts.ready.then(() => true)", true).await?;
        Ok(())
    }

    pub async fn evaluate(&self, expression: &str, await_promise: bool) -> Result<Value> {
        let r = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": await_promise}),
            )
            .await?;
        if let Some(details) = r.get("exceptionDetails") {
            let text = details
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| details.to_string());
            bail!("script error: {text}");
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// `Page.printToPDF`, read back in chunks: a document of a thousand pages
    /// does not travel as one message.
    pub async fn print_pdf(&self, mut params: Value) -> Result<Vec<u8>> {
        params["transferMode"] = json!("ReturnAsStream");
        params["printBackground"] = json!(true);
        let handle = self.call("Page.printToPDF", params).await?["stream"]
            .as_str()
            .ok_or_else(|| anyhow!("printToPDF returned no stream"))?
            .to_string();
        let mut pdf = Vec::new();
        let engine = &base64::engine::general_purpose::STANDARD;
        let result = async {
            loop {
                let part = self.call("IO.read", json!({"handle": handle, "size": 8 << 20})).await?;
                let data = part["data"].as_str().unwrap_or_default();
                if part["base64Encoded"].as_bool().unwrap_or(false) {
                    pdf.extend(engine.decode(data)?);
                } else {
                    pdf.extend(data.bytes());
                }
                if part["eof"].as_bool().unwrap_or(true) {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        }
        .await;
        self.browser.shared.post("IO.close", json!({"handle": handle}), Some(&self.session));
        result?;
        Ok(pdf)
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        let shared = &self.browser.shared;
        shared.sessions.lock().unwrap().remove(&self.session);
        shared.post("Target.closeTarget", json!({"targetId": self.target}), None);
        shared.post("Target.disposeBrowserContext", json!({"browserContextId": self.context}), None);
        self.browser.pages.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The Chrome processes, and the limit on documents in work at once.
pub struct Pool {
    opts: LaunchOptions,
    browsers: tokio::sync::Mutex<Vec<Arc<Browser>>>,
    permits: Arc<Semaphore>,
    tabs: usize,
    launched: AtomicUsize,
}

impl Pool {
    pub async fn start(opts: LaunchOptions, browsers: usize, tabs: usize) -> Result<Pool> {
        let mut list = Vec::new();
        for id in 0..browsers {
            list.push(Browser::launch(id, &opts).await?);
        }
        Ok(Pool {
            opts,
            browsers: tokio::sync::Mutex::new(list),
            permits: Arc::new(Semaphore::new(tabs)),
            tabs,
            launched: AtomicUsize::new(browsers),
        })
    }

    pub fn tabs(&self) -> usize {
        self.tabs
    }

    pub fn busy(&self) -> usize {
        self.tabs - self.permits.available_permits()
    }

    /// The right to load or print one document; waits its turn (first come,
    /// first served across jobs).
    pub async fn permit(&self) -> Result<OwnedSemaphorePermit> {
        Ok(self.permits.clone().acquire_owned().await?)
    }

    /// A page on the least busy browser; a browser that died is started again.
    pub async fn page(&self, fetch: FetchHandler) -> Result<Page> {
        let browser = {
            let mut list = self.browsers.lock().await;
            for slot in list.iter_mut() {
                if !slot.alive() {
                    let id = self.launched.fetch_add(1, Ordering::Relaxed);
                    warn!(browser = slot.id, "Chrome is gone, starting it again");
                    *slot = Browser::launch(id, &self.opts).await?;
                }
            }
            list.iter().min_by_key(|b| b.pages()).cloned().ok_or_else(|| anyhow!("no browser"))?
        };
        browser.new_page(fetch).await
    }

    pub async fn alive(&self) -> usize {
        self.browsers.lock().await.iter().filter(|b| b.alive()).count()
    }

    pub async fn shutdown(&self) {
        for browser in self.browsers.lock().await.iter() {
            browser.close().await;
        }
    }
}
