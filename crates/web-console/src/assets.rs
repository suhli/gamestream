//! Pre-compressed static SPA asset serving embedded at compile time from `web/dist`.

use crate::http::{HttpRequest, HttpResponse};

include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));

const FALLBACK_HTML: &[u8] = br#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>GameStream Web Console</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; background: #0f172a; color: #e2e8f0; margin: 0; padding: 2rem; }
    .card { max-width: 600px; margin: 4rem auto; background: #1e293b; border: 1px solid #334155; border-radius: 12px; padding: 1.5rem 2rem; }
    code { background: #0f172a; padding: 2px 6px; border-radius: 4px; color: #38bdf8; }
  </style>
</head>
<body>
  <div class="card">
    <h1>GameStream Web Console API Ready</h1>
    <p>Static frontend assets (<code>web/dist</code>) were not built before compiling <code>streamd</code>.</p>
    <p>Run <code>cd web &amp;&amp; npm install &amp;&amp; npm run build</code> and rebuild <code>streamd</code>, or use the Vite dev server with API proxy during development.</p>
  </div>
</body>
</html>
"#;

/// Serve an embedded static file or SPA fallback (`index.html`).
///
/// Rejects path traversal attempts (`..`, backslashes, NUL bytes) and serves pre-compressed
/// `.gz` assets with zero runtime CPU overhead whenever the client sends `Accept-Encoding: gzip`.
pub fn serve_static(req: &HttpRequest) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error_json(405, "method_not_allowed", "Method not allowed");
    }

    let trimmed = req.path.trim_start_matches('/');
    // Strictly reject path traversal or control characters
    if trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
    {
        return HttpResponse::error_json(400, "invalid_path", "Invalid asset path");
    }

    let accepts_gzip = req
        .header("accept-encoding")
        .map(|v| v.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false);

    let is_asset_lookup = !trimmed.is_empty() && trimmed.contains('.');
    let lookup_path = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    if let Some(asset) = find_asset(lookup_path) {
        return build_asset_response(req, asset, accepts_gzip);
    }

    // Missing concrete file under /assets or with file extension -> 404 (not SPA fallback)
    if is_asset_lookup || trimmed.starts_with("assets/") {
        return HttpResponse::error_json(404, "not_found", "Asset not found");
    }

    // SPA client-side route fallback to index.html
    if let Some(index) = find_asset("index.html") {
        return build_asset_response(req, index, accepts_gzip);
    }

    let mut resp = HttpResponse::new(
        200,
        "OK",
        "text/html; charset=utf-8",
        FALLBACK_HTML.to_vec(),
    );
    resp.set_header("Cache-Control", "no-cache");
    if req.method == "HEAD" {
        resp.body.clear();
    }
    resp
}

fn find_asset(path: &str) -> Option<&'static EmbeddedAsset> {
    ASSETS.iter().find(|a| a.path == path)
}

fn build_asset_response(
    req: &HttpRequest,
    asset: &'static EmbeddedAsset,
    accepts_gzip: bool,
) -> HttpResponse {
    let cache_ctrl = if asset.immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    if let Some(inm) = req.header("if-none-match") {
        if inm.trim() == asset.etag {
            let mut resp = HttpResponse::new(304, "Not Modified", asset.content_type, Vec::new());
            resp.set_header("ETag", asset.etag);
            resp.set_header("Cache-Control", cache_ctrl);
            resp.set_header("Vary", "Accept-Encoding");
            return resp;
        }
    }

    let (bytes, is_gzip) = if accepts_gzip {
        if let Some(gz) = asset.gzip {
            (gz, true)
        } else if let Some(raw) = asset.raw {
            (raw, false)
        } else {
            return HttpResponse::error_json(404, "not_found", "Asset unavailable");
        }
    } else if let Some(raw) = asset.raw {
        (raw, false)
    } else if let Some(gz) = asset.gzip {
        // Fallback when only pre-compressed gzip was embedded
        (gz, true)
    } else {
        return HttpResponse::error_json(404, "not_found", "Asset unavailable");
    };

    let body = if req.method == "HEAD" {
        Vec::new()
    } else {
        bytes.to_vec()
    };

    let mut resp = HttpResponse::new(200, "OK", asset.content_type, body);
    resp.set_header("ETag", asset.etag);
    resp.set_header("Cache-Control", cache_ctrl);
    resp.set_header("Vary", "Accept-Encoding");
    if is_gzip {
        resp.set_header("Content-Encoding", "gzip");
    }
    if req.method == "HEAD" {
        resp.set_header("Content-Length", &bytes.len().to_string());
    }
    resp
}

pub fn has_embedded_bundle() -> bool {
    HAS_WEB_BUNDLE
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn make_req(path: &str) -> HttpRequest {
        HttpRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
            peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
            local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080),
            is_tls: false,
        }
    }

    #[test]
    fn rejects_path_traversal() {
        let resp = serve_static(&make_req("/../../etc/passwd"));
        assert_eq!(resp.status, 400);
        let resp2 = serve_static(&make_req("/assets/..\\secret"));
        assert_eq!(resp2.status, 400);
    }

    #[test]
    fn spa_route_serves_html() {
        let resp = serve_static(&make_req("/metrics"));
        assert_eq!(resp.status, 200);
        assert!(resp.content_type.contains("text/html"));
    }
}
