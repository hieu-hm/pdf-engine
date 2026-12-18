//! Page geometry and the documents Chrome prints: the report bodies with their
//! `@page` rules, and the shell document the header/footer builder
//! (`js/layout.js`) fills with each page's header and footer.
//!
//! Port of report_chrome_pdf/tools/layout.py; the DOM work happens in Chrome.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::{NoExpand, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cdp::VIRTUAL_ORIGIN;

/// A CSS px, in mm.
pub const PX_MM: f64 = 25.4 / 96.0;

/// What wkhtmltopdf did without being asked.
pub const COMPAT_CSS: &str = "
/* pdf-engine: keep the wkhtmltopdf layout */
.container { max-width: none !important; }
tr { break-inside: avoid; }
/* Bootstrap 5.3's CSS grid utility is \".grid { display: grid }\": wkhtmltopdf
   never knew CSS grid, so templates name their tables \"grid\" and get a table. */
table.grid { display: table; }
";

pub const DROP_EMPTY_BREAKS_JS: &str = include_str!("js/drop_empty_breaks.js");
const BUILDER_JS: &str = include_str!("js/layout.js");

static BASE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<base\s[^>]*>").unwrap());
static HEAD_END_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</head\s*>").unwrap());
static BODY_END_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</body\s*>").unwrap());
static BODY_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<body\b([^>]*)>").unwrap());
static SCRIPT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").unwrap());
static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<h[1-6][^>]*>(.*?)</h[1-6]>").unwrap());
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)(?:^|\s)class\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap());
static DIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)(?:^|\s)dir\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap());

fn one() -> f64 {
    1.0
}

fn three() -> f64 {
    3.0
}

/// A paperformat in millimetres, orientation applied: what Odoo's
/// paperformat and the report's `data-report-*` arguments make of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Geometry {
    pub width: f64,
    pub height: f64,
    pub margin_top: f64,
    pub margin_bottom: f64,
    pub margin_left: f64,
    pub margin_right: f64,
    #[serde(default)]
    pub header_spacing: f64,
    /// Size of a CSS px compared to Chrome's (wkhtmltopdf's dpi and shrinking).
    #[serde(default = "one")]
    pub scale: f64,
    /// Margins from the measured header and footer instead of the paperformat.
    #[serde(default)]
    pub auto: bool,
    /// Space between header/footer and body in auto mode.
    #[serde(default = "three")]
    pub gap: f64,
    #[serde(default)]
    pub header_line: bool,
}

impl Geometry {
    pub fn check(&self) -> Result<(), String> {
        let ok = self.width > 0.0 && self.height > 0.0 && self.scale > 0.0 && self.scale <= 10.0;
        if ok {
            Ok(())
        } else {
            Err(format!("bad page geometry: {self:?}"))
        }
    }

    /// Where wkhtmltopdf puts the top of the header: the header document of
    /// Odoo's minimal layout is 0px tall, so its top lands `header_spacing`
    /// above the body, whatever it holds.
    pub fn header_top(&self) -> f64 {
        self.margin_top - self.header_spacing
    }
}

pub fn fmt(value: f64) -> String {
    let s = format!("{value:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.to_string()
    }
}

pub fn page_css(g: &Geometry, top_first: f64, top_other: f64, bottom: f64) -> String {
    format!(
        "@page {{ size: {}mm {}mm !important; margin: {}mm {}mm {}mm {}mm !important; }}\n\
         @page :first {{ margin-top: {}mm !important; }}\n",
        fmt(g.width),
        fmt(g.height),
        fmt(top_other),
        fmt(g.margin_right),
        fmt(bottom),
        fmt(g.margin_left),
        fmt(top_first),
    )
}

/// A report document ready for Chrome: its `<base>` points at the virtual
/// origin, the compatibility CSS last in `<head>`. String surgery rather than
/// a parse: bodies weigh megabytes, and a reparse would drop the doctype.
pub fn prepare_document(html: &str, extra_css: &str, body_end: &str) -> String {
    let base = format!("<base href=\"{VIRTUAL_ORIGIN}/\"/>");
    let mut html = BASE_RE.replacen(html, 1, NoExpand(&base)).into_owned();
    let style = format!("<style>{COMPAT_CSS}{extra_css}</style>");
    match HEAD_END_RE.find(&html).map(|m| m.start()) {
        Some(at) => html.insert_str(at, &style),
        None => html.insert_str(0, &style),
    }
    if !body_end.is_empty() {
        match BODY_END_RE.find(&html).map(|m| m.start()) {
            Some(at) => html.insert_str(at, body_end),
            None => html.push_str(body_end),
        }
    }
    html
}

/// The header (else footer) document emptied: same head, same assets, no
/// script, an empty body. `js/layout.js` fills it.
pub struct Shell {
    pub html: String,
    pub body_class: String,
    pub body_dir: Option<String>,
}

fn attr(attrs: &str, re: &Regex) -> Option<String> {
    re.captures(attrs).and_then(|c| {
        c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)).map(|m| decode_entities(m.as_str()))
    })
}

pub fn shell_document(header: Option<&str>, footer: Option<&str>) -> Option<Shell> {
    let base = [header, footer].into_iter().flatten().find(|s| !s.trim().is_empty())?;
    let stripped = SCRIPT_RE.replace_all(base, "");
    let (html, body_class, body_dir) = match BODY_OPEN_RE.captures(&stripped) {
        Some(c) => {
            let whole = c.get(0).unwrap();
            let attrs = c.get(1).map(|m| m.as_str()).unwrap_or_default();
            let rest = match BODY_END_RE.find_at(&stripped, whole.end()) {
                Some(end) => stripped[end.start()..].to_string(),
                None => "</body>".to_string(),
            };
            let html = format!("{}<body>{}", &stripped[..whole.start()], rest);
            (html, attr(attrs, &CLASS_RE).unwrap_or_default(), attr(attrs, &DIR_RE))
        }
        None => (format!("{stripped}<body></body>"), String::new(), None),
    };
    Some(Shell { html: prepare_document(&html, "", ""), body_class, body_dir })
}

/// The expression running the header/footer builder on `spec`.
pub fn builder(spec: &Value) -> String {
    format!("({})({})", BUILDER_JS.trim().trim_end_matches(';'), spec)
}

/// Text of the first heading of a body, for the PDF outline.
pub fn first_heading(html: &str) -> String {
    let Some(c) = HEADING_RE.captures(html) else {
        return String::new();
    };
    let text = TAG_RE.replace_all(c.get(1).unwrap().as_str(), " ");
    let text = decode_entities(&text);
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect()
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest[1..].find(';').map(|i| i + 1).filter(|&i| i <= 10);
        let decoded = end.and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ if name.starts_with("#x") || name.starts_with("#X") => {
                    u32::from_str_radix(&name[2..], 16).ok().and_then(char::from_u32)
                }
                _ if name.starts_with('#') => name[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Body margins of one record, in mm on paper.
#[derive(Debug, Clone, Copy)]
pub struct Margins {
    pub top_first: f64,
    pub top_other: f64,
    pub bottom: f64,
    pub bottom_last: f64,
}

impl Margins {
    /// Room to keep free after the content for a taller last footer.
    pub fn spacer(&self) -> f64 {
        (self.bottom_last - self.bottom).max(0.0)
    }
}

/// Margins of record `index` from the measured heights (CSS px before scale,
/// keyed `index:h|f:first last`), or the paperformat's in fixed mode.
pub fn record_margins(g: &Geometry, heights: &HashMap<String, f64>, index: usize) -> Margins {
    if !g.auto {
        return Margins {
            top_first: g.margin_top,
            top_other: g.margin_top,
            bottom: g.margin_bottom,
            bottom_last: g.margin_bottom,
        };
    }
    let mm = |part: &str, first: bool, last: bool| {
        heights.get(&format!("{index}:{part}:{}{}", first as u8, last as u8)).copied().unwrap_or(0.0)
            * PX_MM
            * g.scale
    };
    let has = |part: &str| heights.contains_key(&format!("{index}:{part}:11"));
    let (top_first, top_other) = if has("h") {
        let top = g.header_top().max(0.0);
        (
            top + mm("h", true, true).max(mm("h", true, false)) + g.gap,
            top + mm("h", false, true).max(mm("h", false, false)) + g.gap,
        )
    } else {
        (g.margin_top, g.margin_top)
    };
    let (bottom, bottom_last) = if has("f") {
        (
            mm("f", true, false).max(mm("f", false, false)) + g.gap,
            mm("f", true, true).max(mm("f", false, true)) + g.gap,
        )
    } else {
        (g.margin_bottom, g.margin_bottom)
    };
    Margins { top_first, top_other, bottom, bottom_last }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a4() -> Geometry {
        Geometry {
            width: 210.0,
            height: 297.0,
            margin_top: 40.0,
            margin_bottom: 28.0,
            margin_left: 7.0,
            margin_right: 7.0,
            header_spacing: 35.0,
            scale: 0.8533,
            auto: false,
            gap: 3.0,
            header_line: false,
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(fmt(40.0), "40");
        assert_eq!(fmt(0.85333), "0.853");
        assert_eq!(fmt(-2.5), "-2.5");
        assert_eq!(fmt(0.0), "0");
    }

    #[test]
    fn document_prepared() {
        let html = "<!DOCTYPE html><html><head><base href=\"http://odoo/\"><title>x</title></head>\
                    <body class=\"a\"><p>$1 \\1</p></body></html>";
        let out = prepare_document(html, "p{}", "<i>end</i>");
        assert!(out.starts_with("<!DOCTYPE html>"));
        assert!(out.contains("<base href=\"https://report.invalid/\"/>"));
        assert!(!out.contains("http://odoo/"));
        assert!(out.contains("table.grid { display: table; }\np{}</style></head>"));
        assert!(out.contains("<p>$1 \\1</p><i>end</i></body>"));
    }

    #[test]
    fn shell() {
        let header = "<html><head><script>function subst(){}</script><link href=\"/a.css\"/></head>\
                      <body class='container o_css_margins' dir=\"rtl\" onload=\"subst()\">\
                      <div id=\"minimal_layout_report_headers\"><div>H<script>x()</script></div></div>\
                      </body></html>";
        let shell = shell_document(Some(header), None).unwrap();
        assert_eq!(shell.body_class, "container o_css_margins");
        assert_eq!(shell.body_dir.as_deref(), Some("rtl"));
        assert!(!shell.html.contains("script"));
        assert!(!shell.html.contains("minimal_layout"));
        assert!(shell.html.contains("<body></body></html>"));
        assert!(shell.html.contains("<link href=\"/a.css\"/>"));
        assert!(shell_document(Some("  "), None).is_none());
        assert!(shell_document(Some(""), Some("<body>f</body>")).is_some());
    }

    #[test]
    fn heading() {
        assert_eq!(first_heading("<p>a</p><h2 class=\"x\">Invoice <span>INV/0001</span> &amp; co</h2>"),
                   "Invoice INV/0001 & co");
        assert_eq!(first_heading("<p>none</p>"), "");
        assert_eq!(decode_entities("&#3585;&#x0E01;&bogus; &"), "กก&bogus; &");
    }

    #[test]
    fn margins() {
        let mut g = a4();
        let fixed = record_margins(&g, &HashMap::new(), 0);
        assert_eq!((fixed.top_first, fixed.bottom), (40.0, 28.0));
        g.auto = true;
        let px = |mm: f64| mm / PX_MM / g.scale;
        let heights: HashMap<String, f64> = [
            ("0:h:11", px(30.0)), ("0:h:10", px(30.0)), ("0:h:01", px(10.0)), ("0:h:00", px(10.0)),
            ("0:f:11", px(20.0)), ("0:f:10", px(8.0)), ("0:f:01", px(20.0)), ("0:f:00", px(8.0)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let m = record_margins(&g, &heights, 0);
        assert!((m.top_first - (5.0 + 30.0 + 3.0)).abs() < 1e-6);
        assert!((m.top_other - (5.0 + 10.0 + 3.0)).abs() < 1e-6);
        assert!((m.bottom - 11.0).abs() < 1e-6);
        assert!((m.spacer() - 12.0).abs() < 1e-6);
        // record 1 measured nothing: the paperformat's margins
        assert_eq!(record_margins(&g, &heights, 1).top_first, 40.0);
    }
}
