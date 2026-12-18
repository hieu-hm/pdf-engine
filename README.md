# pdf-engine

Prints Odoo reports with headless Chrome, as a service several Odoo instances
share. It replaces wkhtmltopdf: same templates, same paperformats, same
page layout, without wkhtmltopdf's problems (no CSS from after 2012, headers
of fixed height, rows cut across pages, workers hung on a print).

Odoo talks to it through the `report_chrome_pdf` addon
(<https://apps.odoo.com/apps/modules/19.0/report_chrome_pdf>):
with a service URL configured, the addon sends each print job here instead of
running Chrome inside the Odoo server. The service never calls Odoo back.

## How a job is printed

1. Odoo renders the report as usual and calls `_run_wkhtmltopdf` with one
   HTML body per record, a header document and a footer document.
2. The addon collects every URL those documents load (stylesheets, the fonts
   and images the stylesheets load, images, barcodes), resolves each in the
   printing user's environment, and uploads the ones the service does not
   hold yet, by SHA-256 (`/assets/check`, `PUT /assets/{sha256}`). Asset
   bundles and fonts go once; later jobs only send hashes.
3. `POST /render` carries the bodies, header, footer, page geometry and the
   URL -> hash map. The service:
   * measures each record's header and footer (paperformats in *fit* mode);
   * prints the bodies over its tabs in parallel, each tab its own renderer
     process, kept from record to record of a job;
   * prints the header/footer sheets (one per body page, page numbers and
     wkhtmltopdf's `sitepage`/`sitepages` for the footer scripts), in chunks;
   * stamps the sheets onto the body pages and writes the per-record outline
     Odoo splits the file with;
   * makes the file smaller (`src/compact.rs`): each record was printed as a
     PDF of its own, with its own copy of the logo, its own Type3 glyphs and
     its own subset of every font. Identical objects are kept once, and the
     subsets of each font merged into one font (Chrome keeps glyph ids when it
     subsets, so subsets of one font merge without touching the pages; a
     subset that disagrees on any glyph it shares is left alone).
4. A URL no attribute named (made by a script) is answered 409 with the
   list; the addon resolves it and sends the job again.

Chrome's requests never reach the network: each is answered from the job's
resources or refused.

## API

| | |
|---|---|
| `GET /health` | `{"status", "browsers", "tabs", "busy"}`; no token |
| `GET /metrics` | Prometheus text; no token |
| `POST /assets/check` | `{"sha256": [...]}` -> `{"missing": [...]}` |
| `PUT /assets/{sha256}` | the bytes; 204, or 400 if they hash otherwise |
| `POST /render` | JSON below -> `application/pdf` (`X-Pdf-Pages`, `X-Pdf-Timings`), or 409 `{"missing": [urls]}` when `strict` |

```json
{
  "bodies": ["<!DOCTYPE html>...", "..."],
  "header": "<!DOCTYPE html>... id=\"minimal_layout_report_headers\" ...",
  "footer": "...",
  "page": {"width": 210, "height": 297, "margin_top": 40, "margin_bottom": 28,
           "margin_left": 7, "margin_right": 7, "header_spacing": 35,
           "scale": 0.8533, "auto": false, "gap": 3, "header_line": false},
  "resources": {"https://report.invalid/web/assets/1a2b/web.report_assets_common.min.css":
                  {"sha256": "...", "mime": "text/css"},
                "https://report.invalid/web/image/9": null},
  "now": "2026-12-18T17:05:09",
  "strict": true,
  "merge_fonts": false
}
```

`merge_fonts` (default true): merge the records' font subsets. Odoo sends
false for several records: it splits the file per record (attachments), where
a font merged over all records would weigh on each, and merges the fonts when
it puts the files back together (`report_chrome_pdf`'s `_merge_pdfs`).

Relative URLs are keyed against `https://report.invalid/`, where the
documents are served. `null`: Odoo has nothing there (refused, not missing).
`scale` reproduces wkhtmltopdf's size: `96 / dpi`, times 0.8 with smart
shrinking (Odoo's default paperformat: 0.8533).

Every call but `/health` and `/metrics` needs `Authorization: Bearer <token>`
when tokens are configured.

## Build and run

```sh
cargo build --release              # target/release/pdf-engine, one binary
target/release/pdf-engine pdf-engine.toml
```

Chrome: any recent Chrome or Chromium, or Chrome for Testing's
`chrome-headless-shell` (a zip, no system package, no root):
<https://googlechromelabs.github.io/chrome-for-testing/>. Fonts come from the
system: install the ones the reports use (the layouts' web fonts are uploaded
with the stylesheets; system fallback fonts still matter, e.g. for Thai or CJK).

Configuration: `pdf-engine.example.toml`. As a service: `deploy/pdf-engine.service`.

## Odoo side

In the server configuration file of each Odoo instance:

```ini
chrome_pdf_service_url = http://127.0.0.1:8090
chrome_pdf_service_token = <its token>
```

(or the system parameters `report_chrome_pdf.service_url` /
`report_chrome_pdf.service_token`). Without a URL the addon runs Chrome in
the Odoo server itself; when the service fails it falls back to wkhtmltopdf
(`report_chrome_pdf.fallback`).

## Layout

| | |
|---|---|
| `src/cdp.rs` | Chrome processes, the DevTools protocol, pages, request interception |
| `src/render.rs` | a job: measure, bodies, header/footer sheets, assembly |
| `src/layout.rs` | page geometry, `@page` CSS, document preparation |
| `src/js/layout.js` | header/footer builder, run inside Chrome |
| `src/js/drop_empty_breaks.js` | forced page breaks with nothing before or after |
| `src/pdf.rs` | stamping, merging, outline (lopdf) |
| `src/compact.rs` | font subsets merged, identical objects shared (port of `report_chrome_pdf/tools/compact.py`) |
| `src/assets.rs` | the content-addressed cache |
| `src/api.rs` | HTTP API (axum) |

Tests: `cargo test`. The page layout is the Python engine's
(`report_chrome_pdf/tools/layout.py`), measured against wkhtmltopdf 0.12.6;
keep both in step.

## License

LGPL-3.0-only (`COPYING.LESSER`, with the GPL it builds on in `COPYING`).
Author: Hoang Minh Hieu.
