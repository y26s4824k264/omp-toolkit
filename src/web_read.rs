//! Clean web page, documentation, feed, and PDF URL reader powered by upstream `omp-web`
//! + pure-Rust `reqwest` (`rustls`) + `pdf-inspector`.
//!
//! Features:
//! - Sans-I/O `omp_web::reader::Reader` driving reader-mode DOM extraction, GitHub/arXiv/feed
//!   site handlers, Markdown/plain-text rendering, and raw wire encoding handling
//! - Automatic `pdf-inspector` Markdown conversion for `application/pdf` blobs (e.g. `arxiv.org/pdf/...`)
//! - Offline `html` rendering mode (zero network)
//! - SSRF guard blocking `file://`, loopback, link-local, and RFC1918 private IPs by default

use std::{
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use omp_web::{
    Hidden,
    reader::{self, Output, Reader, Response as WebResponse, Retry, Step},
    render,
};
use reqwest::{
    Client, Method,
    header::{HeaderName, HeaderValue},
};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::lookup_host;
use url::Url;

use crate::smart_read::{convert_pdf_bytes_to_markdown, parse_line_ranges};

const MAX_READER_STEPS: usize = 16;
const MAX_FETCH_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WebReadInput {
    /// Absolute `http://` or `https://` URL to fetch and extract as clean Markdown/text.
    /// Mutually exclusive with `html`.
    #[serde(default)]
    pub url: Option<String>,
    /// Raw HTML document to render offline into clean reader-mode Markdown/text.
    /// Mutually exclusive with `url`.
    #[serde(default)]
    pub html: Option<String>,
    /// Optional base URL used to resolve relative links when rendering `html`.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Output format: `"markdown"` (default) or `"text"`.
    #[serde(default)]
    pub format: Option<String>,
    /// Selection mode: `"auto"` / `"reader"` (default, strips nav/sidebars) or `"full"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Hidden-content retention policy: `"drop"` (default), `"reachable"`, or `"all"`.
    #[serde(default)]
    pub hidden: Option<String>,
    /// Keep Markdown images (default: true).
    #[serde(default)]
    pub images: Option<bool>,
    /// Optional 1-based line selector on the rendered output (e.g. `"1-120"`, `"-40"`).
    #[serde(default)]
    pub selector: Option<String>,
    /// Optional page selector when the fetched URL is a PDF (e.g. `"1-3"`).
    #[serde(default)]
    pub pages: Option<String>,
    /// Per-request HTTP timeout in seconds (default: 20, clamped 1..=60).
    #[serde(default)]
    pub timeout_sec: Option<u64>,
    /// Maximum inline bytes budget for MCP response (default: 8500, clamped 500..=32000).
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// Allow fetching private/loopback/link-local hosts (default: false — SSRF guard).
    #[serde(default)]
    pub allow_private: Option<bool>,
}

/// Execute a `web_read` request (offline HTML rendering or async HTTP fetch via `omp-web`).
pub async fn execute(input: WebReadInput) -> Result<Value> {
    let has_url = input
        .url
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_html = input.html.is_some();
    ensure!(
        has_url ^ has_html,
        "provide exactly one of `url` or `html` to web_read"
    );

    let render_opts = build_render_options(
        input.format.as_deref(),
        input.mode.as_deref(),
        input.hidden.as_deref(),
        input.images,
    )?;

    if let Some(html) = input.html {
        let base = match input.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(Url::parse(raw).with_context(|| format!("invalid base_url '{raw}'"))?),
            None => None,
        };
        let rendered = tokio::task::spawn_blocking(move || {
            render::render(&html, base.as_ref(), &render_opts)
        })
        .await?;
        let content = apply_optional_selector(&rendered.content, input.selector.as_deref())?;
        return Ok(json!({
            "ok": true,
            "mode": "html",
            "title": rendered.title,
            "format": match render_opts.format {
                render::Format::Markdown => "markdown",
                render::Format::Text => "text",
            },
            "strategy": rendered.strategy,
            "verdict": format!("{:?}", rendered.verdict).to_ascii_lowercase(),
            "content": content,
        }));
    }

    let raw_url = input.url.as_deref().unwrap().trim().to_owned();
    let allow_private = input.allow_private.unwrap_or(false);
    validate_fetch_url(&raw_url, allow_private).await?;

    let timeout = Duration::from_secs(input.timeout_sec.unwrap_or(20).clamp(1, 60));
    let mut client_builder = Client::builder()
        .cookie_store(true)
        .redirect(reqwest::redirect::Policy::limited(10))
        .timeout(timeout);
    if allow_private {
        client_builder = client_builder.no_proxy();
    }
    let client = client_builder.build().context("build HTTP client")?;

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let reader_opts = reader::Options {
        raw: false,
        render: render_opts,
        browser: false,
        sites: true,
        now_ms,
        api_user_agent: format!("omp-toolkit/{}", env!("CARGO_PKG_VERSION")),
        ..Default::default()
    };

    let mut reader = Reader::new(reader_opts);
    let mut step = reader.open(&raw_url);
    let mut last_body: Vec<u8> = Vec::new();

    for _ in 0..MAX_READER_STEPS {
        match step {
            Step::Fetch(req) => {
                if let Err(err) = validate_fetch_url(&req.url, allow_private).await {
                    let resp = WebResponse {
                        status: 0,
                        url: req.url.clone(),
                        error: Some(format!("blocked by SSRF guard: {err:#}")),
                        ..Default::default()
                    };
                    step = reader.resolve(resp);
                    continue;
                }
                let resp = perform_fetch_with_retry(&client, &req, allow_private).await;
                last_body = resp.body.clone();
                step = reader.resolve(resp);
            }
            Step::Browse { url } => {
                return Ok(json!({
                    "ok": false,
                    "url": url,
                    "verdict": "js-shell",
                    "note": "Page requires a headless browser to render dynamic JavaScript; use a browser tool instead.",
                }));
            }
            Step::Done(output) => {
                return finalize_output(
                    output,
                    &last_body,
                    input.selector.as_deref(),
                    input.pages.as_deref(),
                )
                .await;
            }
        }
    }

    bail!("web_read exceeded maximum reader steps ({MAX_READER_STEPS}) for '{raw_url}'")
}

async fn finalize_output(
    output: Output,
    last_body: &[u8],
    selector: Option<&str>,
    pages: Option<&str>,
) -> Result<Value> {
    match output {
        Output::Page(page) => {
            let content = apply_optional_selector(&page.content, selector)?;
            Ok(json!({
                "ok": true,
                "url": page.url,
                "title": page.title,
                "format": page.format,
                "content_type": page.content_type,
                "strategy": page.strategy,
                "verdict": page.verdict,
                "status": page.status,
                "truncated": page.truncated,
                "notes": page.notes,
                "content": content,
            }))
        }
        Output::Blob {
            mime,
            url,
            extension,
        } => {
            let is_pdf = mime.to_ascii_lowercase().contains("pdf")
                || extension.eq_ignore_ascii_case("pdf")
                || last_body.starts_with(b"%PDF-");
            if is_pdf && !last_body.is_empty() {
                let bytes = last_body.to_vec();
                let pages_owned = pages.map(str::to_owned);
                let converted = tokio::task::spawn_blocking(move || {
                    convert_pdf_bytes_to_markdown(&bytes, pages_owned.as_deref())
                })
                .await??;
                let content = apply_optional_selector(&converted.markdown, selector)?;
                return Ok(json!({
                    "ok": true,
                    "url": url,
                    "title": converted.title,
                    "format": "markdown",
                    "content_type": mime,
                    "strategy": "pdf-inspector",
                    "verdict": "ok",
                    "page_count": converted.page_count,
                    "pages_needing_ocr": converted.pages_needing_ocr,
                    "has_encoding_issues": converted.has_encoding_issues,
                    "content": content,
                }));
            }
            Ok(json!({
                "ok": false,
                "url": url,
                "verdict": "blob",
                "mime": mime,
                "extension": extension,
                "bytes": last_body.len(),
                "note": "URL returned a binary blob that is not a readable HTML/Markdown/PDF document.",
            }))
        }
        Output::Failed {
            status,
            url,
            verdict,
            wall,
            notes,
        } => Ok(json!({
            "ok": false,
            "url": url,
            "status": status,
            "verdict": verdict,
            "wall": wall,
            "notes": notes,
        })),
    }
}

async fn perform_fetch_with_retry(
    client: &Client,
    req: &reader::Request,
    allow_private: bool,
) -> WebResponse {
    let first = perform_fetch_once(client, req, allow_private).await;
    let should_retry = match req.retry {
        Retry::None => false,
        Retry::RateLimit => first.status == 429,
        Retry::Transient => {
            first.status == 408 || first.status == 429 || (500..=599).contains(&first.status)
        }
    };
    if !should_retry {
        return first;
    }
    let max_wait_secs = match req.retry {
        Retry::RateLimit => 10,
        Retry::Transient => 2,
        Retry::None => 0,
    };
    let retry_after = first
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok());
    if let Some(secs) = retry_after
        && secs > max_wait_secs
    {
        return first;
    }
    let delay = Duration::from_secs(retry_after.unwrap_or(1).min(max_wait_secs));
    tokio::time::sleep(delay).await;
    perform_fetch_once(client, req, allow_private).await
}

async fn perform_fetch_once(
    client: &Client,
    req: &reader::Request,
    allow_private: bool,
) -> WebResponse {
    let method = Method::from_bytes(req.method.as_bytes()).unwrap_or(Method::GET);
    let mut builder = client.request(method, &req.url);
    for (k, v) in &req.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            builder = builder.header(name, val);
        }
    }
    if let Some(ref body) = req.body {
        builder = builder.body(body.clone());
    }

    let mut response = match builder.send().await {
        Ok(resp) => resp,
        Err(err) => {
            return WebResponse {
                status: 0,
                url: req.url.clone(),
                error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };

    let final_url = response.url().to_string();
    if !allow_private
        && let Err(err) = validate_fetch_url(&final_url, false).await
    {
        return WebResponse {
            status: 0,
            url: final_url,
            error: Some(format!("redirect blocked by SSRF guard: {err:#}")),
            ..Default::default()
        };
    }

    let status = response.status().as_u16();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
        .collect();

    let cap = req.max_bytes.clamp(1024, MAX_FETCH_BODY_BYTES);
    let mut body = Vec::new();
    let mut truncated = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > cap {
                    let take = cap.saturating_sub(body.len());
                    body.extend_from_slice(&chunk[..take]);
                    truncated = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                return WebResponse {
                    status,
                    url: final_url,
                    headers,
                    body,
                    truncated,
                    error: Some(err.to_string()),
                };
            }
        }
    }

    WebResponse {
        status,
        url: final_url,
        headers,
        body,
        truncated,
        error: None,
    }
}

async fn validate_fetch_url(raw_url: &str, allow_private: bool) -> Result<()> {
    let parsed = Url::parse(raw_url).with_context(|| format!("invalid URL '{raw_url}'"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "unsupported URL scheme '{}' (only http and https are allowed)",
        parsed.scheme()
    );
    let host = parsed
        .host_str()
        .context("URL must contain a valid host")?;
    if allow_private {
        return Ok(());
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower == "metadata.google.internal"
    {
        bail!("access to local/private host '{host}' is blocked (pass allow_private=true to override)");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        ensure!(
            !is_private_ip(ip),
            "access to private/loopback IP '{ip}' is blocked (pass allow_private=true to override)"
        );
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    if let Ok(addrs) = lookup_host((host, port)).await {
        for addr in addrs {
            ensure!(
                !is_private_ip(addr.ip()),
                "host '{host}' resolved to private IP '{}' (blocked by SSRF guard)",
                addr.ip()
            );
        }
    }
    Ok(())
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || ((v6.segments()[0] & 0xfe00) == 0xfc00) // ULA fc00::/7
                || ((v6.segments()[0] & 0xffc0) == 0xfe80) // link-local fe80::/10
                || v6.to_ipv4_mapped().is_some_and(|v4| is_private_ip(IpAddr::V4(v4)))
        }
    }
}

fn build_render_options(
    format: Option<&str>,
    mode: Option<&str>,
    hidden: Option<&str>,
    images: Option<bool>,
) -> Result<render::Options> {
    let mut opts = render::Options::default();
    if let Some(fmt) = format.map(str::trim).filter(|s| !s.is_empty()) {
        opts.format = match fmt.to_ascii_lowercase().as_str() {
            "markdown" => render::Format::Markdown,
            "text" => render::Format::Text,
            other => bail!("invalid web_read format '{other}'; expected 'markdown' or 'text'"),
        };
    }
    if let Some(m) = mode.map(str::trim).filter(|s| !s.is_empty()) {
        opts.mode = render::Mode::parse(&m.to_ascii_lowercase())
            .ok_or_else(|| anyhow!("invalid web_read mode '{m}'; expected 'auto', 'reader', or 'full'"))?;
    }
    if let Some(h) = hidden.map(str::trim).filter(|s| !s.is_empty()) {
        opts.hidden = Hidden::parse(&h.to_ascii_lowercase())
            .ok_or_else(|| anyhow!("invalid web_read hidden policy '{h}'; expected 'drop', 'reachable', or 'all'"))?;
    }
    if let Some(img) = images {
        opts.images = img;
    }
    Ok(opts)
}

fn apply_optional_selector(content: &str, selector: Option<&str>) -> Result<String> {
    let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(content.to_owned());
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Ok(String::new());
    }
    let (ranges, _) = parse_line_ranges(sel, lines.len())?;
    let mut out = String::new();
    for (idx, (start, end)) in ranges.into_iter().enumerate() {
        if idx > 0 {
            out.push_str("...\n");
        }
        for line_no in start..=end {
            out.push_str(lines[line_no - 1]);
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn offline_html_strips_nav_and_resolves_relative_links() -> Result<()> {
        let html = r#"<!doctype html>
<html>
<head><title>Engine Guide</title><script>var secret = 1;</script></head>
<body>
  <nav><a href="/home">Home</a><a href="/pricing">Pricing</a></nav>
  <main>
    <article>
      <h1>Incremental Indexing</h1>
      <p>Tree-sitter extracts symbols cleanly and links to <a href="/docs/api">API Docs</a>.</p>
      <table><tr><th>Tool</th><th>Speed</th></tr><tr><td>repo_index</td><td>15ms</td></tr></table>
    </article>
  </main>
  <aside>Related ads sidebar</aside>
</body>
</html>"#;

        let res = execute(WebReadInput {
            html: Some(html.into()),
            base_url: Some("https://example.com/guide/".into()),
            format: Some("markdown".into()),
            mode: Some("auto".into()),
            ..Default::default()
        })
        .await?;

        assert_eq!(res["ok"], true);
        assert_eq!(res["title"], "Engine Guide");
        let content = res["content"].as_str().unwrap();
        assert!(content.contains("Incremental Indexing"), "{content}");
        assert!(content.contains("https://example.com/docs/api"), "{content}");
        assert!(!content.contains("var secret"), "{content}");
        Ok(())
    }

    #[tokio::test]
    async fn ssrf_guard_blocks_private_and_file_urls() {
        for bad in [
            "file:///etc/passwd",
            "http://127.0.0.1:8080/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://localhost:3000/",
        ] {
            let err = execute(WebReadInput {
                url: Some(bad.into()),
                allow_private: Some(false),
                ..Default::default()
            })
            .await;
            assert!(err.is_err(), "expected SSRF block for {bad}");
        }
    }

    #[tokio::test]
    async fn mock_http_server_html_and_pdf_flow() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let pdf_bytes = build_minimal_pdf("Mock Paper Full Text");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let n = socket.read(&mut req_buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                if req_str.starts_with("GET /paper.pdf ") {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        pdf_bytes.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&pdf_bytes).await;
                } else if req_str.starts_with("GET /doc ") {
                    let body = "<!doctype html><html><head><title>Mock Page</title></head><body><main><article><h1>Hello Web</h1><p>This is a full article paragraph with enough text to be selected by reader mode cleanly.</p></article></main></body></html>";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                } else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });

        let html_res = execute(WebReadInput {
            url: Some(format!("http://{addr}/doc")),
            allow_private: Some(true),
            ..Default::default()
        })
        .await?;
        assert_eq!(html_res["ok"], true, "{html_res}");
        assert!(html_res["content"].as_str().unwrap().contains("Hello Web"));

        let pdf_res = execute(WebReadInput {
            url: Some(format!("http://{addr}/paper.pdf")),
            allow_private: Some(true),
            ..Default::default()
        })
        .await?;
        assert_eq!(pdf_res["ok"], true, "{pdf_res}");
        assert_eq!(pdf_res["strategy"], "pdf-inspector");
        assert!(pdf_res["content"].as_str().unwrap().contains("Mock Paper Full Text"));

        server.abort();
        Ok(())
    }

    fn build_minimal_pdf(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_string(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
        );
        pdf
    }
}
