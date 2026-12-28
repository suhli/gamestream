use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist_dir = manifest_dir.join("../../web/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let out_file = out_dir.join("embedded_assets.rs");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", dist_dir.display());

    let mut files: BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();

    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
    }

    let mut code = String::new();
    code.push_str("pub struct EmbeddedAsset {\n");
    code.push_str("    pub path: &'static str,\n");
    code.push_str("    pub content_type: &'static str,\n");
    code.push_str("    pub etag: &'static str,\n");
    code.push_str("    pub immutable: bool,\n");
    code.push_str("    pub raw: Option<&'static [u8]>,\n");
    code.push_str("    pub gzip: Option<&'static [u8]>,\n");
    code.push_str("}\n\n");

    let has_bundle = files.contains_key("index.html");
    code.push_str(&format!(
        "pub const HAS_WEB_BUNDLE: bool = {};\n\n",
        has_bundle
    ));

    code.push_str("pub static ASSETS: &[EmbeddedAsset] = &[\n");
    for (rel_path, (raw_path, gz_path)) in &files {
        let ct = content_type_for(rel_path);
        let immutable = rel_path.starts_with("assets/");

        // Compute deterministic weak/strong ETag from whichever file exists (prefer gz or raw)
        let hash_target = raw_path.as_ref().or(gz_path.as_ref()).unwrap();
        let bytes = fs::read(hash_target).unwrap_or_default();
        let etag = format!("\"{:016x}\"", fnv1a_64(&bytes));

        // Prefer embedding gzip-only for pre-compressed hashed assets (saves ~70% flash/RAM on RV1106),
        // while keeping raw index.html alongside gzip so even non-gzip clients work cleanly.
        let keep_raw = rel_path == "index.html" || gz_path.is_none();

        let raw_expr = if keep_raw {
            match raw_path {
                Some(p) => format!("Some(include_bytes!({:?}))", p.to_string_lossy()),
                None => "None".to_string(),
            }
        } else {
            "None".to_string()
        };
        let gz_expr = match gz_path {
            Some(p) => format!("Some(include_bytes!({:?}))", p.to_string_lossy()),
            None => "None".to_string(),
        };

        code.push_str(&format!(
            "    EmbeddedAsset {{\n        path: {:?},\n        content_type: {:?},\n        etag: {:?},\n        immutable: {},\n        raw: {},\n        gzip: {},\n    }},\n",
            rel_path, ct, etag, immutable, raw_expr, gz_expr
        ));
    }
    code.push_str("];\n");

    fs::write(&out_file, code).expect("write embedded_assets.rs");
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        println!("cargo:rerun-if-changed={}", path.display());
        if path.is_dir() {
            collect_files(root, &path, out);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        // Skip source maps in production embeds
        if rel_str.ends_with(".map") || rel_str.ends_with(".map.gz") {
            continue;
        }
        if let Some(base) = rel_str.strip_suffix(".gz") {
            let entry = out.entry(base.to_string()).or_insert((None, None));
            entry.1 = Some(path);
        } else {
            let entry = out.entry(rel_str).or_insert((None, None));
            entry.0 = Some(path);
        }
    }
}

fn content_type_for(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
