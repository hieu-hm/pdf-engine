//! One print job: what Odoo's `_run_wkhtmltopdf` gets (a body per record, the
//! header and footer documents, the paperformat), printed on the pool.
//!
//! 1. auto margins: measure every record's header and footer;
//! 2. bodies, spread over the tabs, each tab keeping its page (and renderer)
//!    from record to record;
//! 3. header/footer sheets, once the page counts are known, in chunks;
//! 4. assembly: sheets stamped onto the body pages, outline per record.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use lopdf::Document;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::task::JoinSet;
use tracing::warn;

use crate::api::AppState;
use crate::cdp::{FetchHandler, Page};
use crate::layout::{self, Geometry, Shell};
use crate::pdf;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderRequest {
    pub bodies: Vec<String>,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub footer: Option<String>,
    pub page: Geometry,
    /// Every URL the documents use: its asset, or null when Odoo has none
    /// (refused without counting as missing).
    #[serde(default)]
    pub resources: HashMap<String, Option<Resource>>,
    /// The printing user's local time, `YYYY-MM-DDTHH:MM:SS`.
    #[serde(default)]
    pub now: Option<String>,
    /// Answer 409 with the URLs no resource was given for, instead of a PDF.
    #[serde(default)]
    pub strict: bool,
    /// Outline titles; by default each body's first heading.
    #[serde(default)]
    pub titles: Option<Vec<String>>,
    /// Merge the font subsets of the records into one font each (default:
    /// yes). Odoo splits a print of several records into a file per record
    /// (attachments), where a font merged over all of them would weigh on
    /// each: it sends false then, and merges when it puts the files together.
    #[serde(default)]
    pub merge_fonts: Option<bool>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub sha256: String,
    pub mime: String,
}

pub enum RenderError {
    Bad(String),
    Missing(Vec<String>),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for RenderError {
    fn from(e: anyhow::Error) -> Self {
        RenderError::Failed(e)
    }
}

pub struct Rendered {
    pub pdf: Vec<u8>,
    pub pages: usize,
    pub missing: Vec<String>,
    pub timings: Vec<(&'static str, f64)>,
}

struct Job {
    resources: HashMap<String, Option<Resource>>,
    missing: Mutex<BTreeSet<String>>,
}

/// The form a URL is looked up in: no fragment, percent-decoded (Chrome
/// encodes what Odoo wrote raw, Thai in a barcode value for one).
pub fn canonical(url: &str) -> String {
    let url = url.split('#').next().unwrap_or(url);
    percent_encoding::percent_decode_str(url).decode_utf8_lossy().into_owned()
}

fn fetch_handler(st: &Arc<AppState>, job: Arc<Job>) -> FetchHandler {
    let cache = st.cache.clone();
    let metrics = st.metrics.clone();
    Arc::new(move |url: String| {
        let cache = cache.clone();
        let job = job.clone();
        let metrics = metrics.clone();
        Box::pin(async move {
            let found = match job.resources.get(&canonical(&url)) {
                Some(Some(res)) => cache.get_b64(&res.sha256).await.map(|body| (body, res.mime.clone())),
                Some(None) => {
                    metrics.requests_refused.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                None => None,
            };
            if found.is_some() {
                metrics.requests_served.fetch_add(1, Ordering::Relaxed);
            } else {
                metrics.requests_refused.fetch_add(1, Ordering::Relaxed);
                job.missing.lock().unwrap().insert(url);
            }
            found
        })
    })
}

pub async fn render(st: &Arc<AppState>, req: RenderRequest) -> Result<Rendered, RenderError> {
    if req.bodies.is_empty() {
        return Err(RenderError::Bad("no bodies".into()));
    }
    req.page.check().map_err(RenderError::Bad)?;
    let started = Instant::now();
    let mut mark = started;
    let mut timings = Vec::new();
    let mut lap = |name: &'static str| {
        let now = Instant::now();
        timings.push((name, (now - mark).as_secs_f64()));
        mark = now;
    };

    let g = Arc::new(req.page);
    let resources = req.resources.into_iter().map(|(url, res)| (canonical(&url), res)).collect();
    let job = Arc::new(Job { resources, missing: Mutex::new(BTreeSet::new()) });
    let fetch = fetch_handler(st, job.clone());
    let shell = layout::shell_document(req.header.as_deref(), req.footer.as_deref()).map(Arc::new);
    let header = Arc::new(req.header.unwrap_or_default());
    let footer = Arc::new(req.footer.unwrap_or_default());
    let now = req.now.unwrap_or_default();
    let bodies = Arc::new(req.bodies);
    let strict = req.strict;
    let check_missing = |job: &Job| -> Result<(), RenderError> {
        let missing = job.missing.lock().unwrap();
        if strict && !missing.is_empty() {
            return Err(RenderError::Missing(missing.iter().cloned().collect()));
        }
        Ok(())
    };

    // 1. measure
    let mut heights: HashMap<String, f64> = HashMap::new();
    if g.auto {
        if let Some(shell) = &shell {
            let _permit = st.pool.permit().await?;
            let mut page = st.pool.page(fetch.clone()).await?;
            page.load(&shell.html).await.context("header/footer document")?;
            let spec = json!({
                "mode": "measure", "header": *header, "footer": *footer, "count": bodies.len(),
                "geometry": *g, "now": now, "body_class": shell.body_class, "body_dir": shell.body_dir,
            });
            let result = page.evaluate(&layout::builder(&spec), true).await.context("measuring headers")?;
            heights = serde_json::from_value(result["heights"].clone()).unwrap_or_default();
            lap("measure");
        }
    }

    // 2. bodies
    let docs = print_bodies(st, &fetch, &bodies, &g, Arc::new(heights)).await?;
    lap("bodies");
    check_missing(&job)?;
    let counts: Vec<usize> = docs.iter().map(pdf::page_count).collect();
    let total: usize = counts.iter().sum();

    // 3. header/footer
    let overlays = match &shell {
        Some(shell) => {
            let overlays = print_overlays(st, &fetch, shell, &header, &footer, &counts, &g, &now).await?;
            lap("header/footer");
            check_missing(&job)?;
            overlays
        }
        None => Vec::new(),
    };

    // 4. assembly
    let titles = (bodies.len() > 1)
        .then(|| req.titles.unwrap_or_else(|| bodies.iter().map(|b| layout::first_heading(b)).collect()));
    let merge_fonts = req.merge_fonts.unwrap_or(true);
    let pdf = tokio::task::spawn_blocking(move || pdf::assemble(docs, overlays, titles, merge_fonts))
        .await
        .map_err(|e| anyhow!("assembly: {e}"))??;
    lap("assemble");
    let missing = job.missing.lock().unwrap().iter().cloned().collect();
    Ok(Rendered { pdf, pages: total, missing, timings })
}

async fn print_bodies(
    st: &Arc<AppState>,
    fetch: &FetchHandler,
    bodies: &Arc<Vec<String>>,
    g: &Arc<Geometry>,
    heights: Arc<HashMap<String, f64>>,
) -> Result<Vec<Document>> {
    let count = bodies.len();
    let next = Arc::new(AtomicUsize::new(0));
    let mut workers = JoinSet::new();
    for _ in 0..count.min(st.pool.tabs()) {
        let (st, fetch, bodies, g, heights, next) =
            (st.clone(), fetch.clone(), bodies.clone(), g.clone(), heights.clone(), next.clone());
        workers.spawn(async move {
            let mut page: Option<Page> = None;
            let mut done = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    break;
                }
                let permit = st.pool.permit().await?;
                if page.is_none() {
                    page = Some(st.pool.page(fetch.clone()).await?);
                }
                let page = page.as_mut().unwrap();
                let margins = layout::record_margins(&g, &heights, index);
                let css = layout::page_css(&g, margins.top_first, margins.top_other, margins.bottom);
                let spacer = if margins.spacer() > 0.0 {
                    format!(
                        "<div class=\"o_cpdf_last_footer_room\" style=\"height:{:.3}mm; break-inside: avoid\"></div>",
                        margins.spacer() / g.scale
                    )
                } else {
                    String::new()
                };
                let html = layout::prepare_document(&bodies[index], &css, &spacer);
                page.load(&html).await.with_context(|| format!("record {}", index + 1))?;
                page.evaluate(layout::DROP_EMPTY_BREAKS_JS, false).await?;
                let bytes = page.print_pdf(json!({"preferCSSPageSize": true, "scale": g.scale})).await?;
                drop(permit);
                let doc = tokio::task::spawn_blocking(move || pdf::load(&bytes)).await??;
                done.push((index, doc));
            }
            Ok::<_, anyhow::Error>(done)
        });
    }
    let mut out: Vec<Option<Document>> = (0..count).map(|_| None).collect();
    while let Some(result) = workers.join_next().await {
        for (index, doc) in result.map_err(|e| anyhow!("worker: {e}"))?? {
            out[index] = Some(doc);
        }
    }
    out.into_iter().map(|d| d.ok_or_else(|| anyhow!("a record was not printed"))).collect()
}

#[allow(clippy::too_many_arguments)]
async fn print_overlays(
    st: &Arc<AppState>,
    fetch: &FetchHandler,
    shell: &Arc<Shell>,
    header: &Arc<String>,
    footer: &Arc<String>,
    counts: &[usize],
    g: &Arc<Geometry>,
    now: &str,
) -> Result<Vec<Document>> {
    let per_tab = st.cfg.overlay_sheets_per_tab.max(1);
    let total: usize = counts.iter().sum();
    let mut chunks: Vec<Vec<(usize, usize, usize)>> = Vec::new();
    let (mut chunk, mut sheets, mut offset) = (Vec::new(), 0, 0);
    for (index, &pages) in counts.iter().enumerate() {
        if !chunk.is_empty() && sheets + pages > per_tab {
            chunks.push(std::mem::take(&mut chunk));
            sheets = 0;
        }
        chunk.push((index, pages, offset));
        sheets += pages;
        offset += pages;
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    let chunks = Arc::new(chunks);
    let next = Arc::new(AtomicUsize::new(0));
    let now = Arc::new(now.to_string());
    let mut workers = JoinSet::new();
    for _ in 0..chunks.len().min(st.pool.tabs()) {
        let (st, fetch, shell, header, footer, g, chunks, next, now) = (
            st.clone(), fetch.clone(), shell.clone(), header.clone(), footer.clone(),
            g.clone(), chunks.clone(), next.clone(), now.clone(),
        );
        workers.spawn(async move {
            let mut page: Option<Page> = None;
            let mut done = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= chunks.len() {
                    break;
                }
                let records = &chunks[index];
                let expected: usize = records.iter().map(|r| r.1).sum();
                let _permit = st.pool.permit().await?;
                if page.is_none() {
                    page = Some(st.pool.page(fetch.clone()).await?);
                }
                let page = page.as_mut().unwrap();
                page.load(&shell.html).await.context("header/footer document")?;
                let spec = json!({
                    "mode": "overlay", "header": *header, "footer": *footer, "records": records,
                    "total": total, "geometry": *g, "now": *now,
                    "body_class": shell.body_class, "body_dir": shell.body_dir,
                });
                let result: Value = page.evaluate(&layout::builder(&spec), true).await.context("header/footer")?;
                if result["sheets"].as_u64().unwrap_or(0) == 0 {
                    return Ok::<_, anyhow::Error>(None); // no header nor footer at all
                }
                let bytes = page.print_pdf(json!({"preferCSSPageSize": true})).await?;
                let doc = tokio::task::spawn_blocking(move || pdf::load(&bytes)).await??;
                if pdf::page_count(&doc) != expected {
                    warn!(expected, printed = pdf::page_count(&doc), "header/footer sheets out of step");
                }
                done.push((index, doc));
            }
            Ok(Some(done))
        });
    }
    let mut out: Vec<Option<Document>> = (0..chunks.len()).map(|_| None).collect();
    while let Some(result) = workers.join_next().await {
        match result.map_err(|e| anyhow!("worker: {e}"))?? {
            None => return Ok(Vec::new()),
            Some(done) => {
                for (index, doc) in done {
                    out[index] = Some(doc);
                }
            }
        }
    }
    out.into_iter().map(|d| d.ok_or_else(|| anyhow!("a header/footer chunk was not printed"))).collect()
}
