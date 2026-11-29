use super::{Candidate, EndpointConfig, MAX_CHECKSUMS_BYTES, MAX_MANIFEST_BYTES, REPO, current_version_str};
use futures_util::StreamExt;
use reqwest::{Client, Url, redirect};
use semver::Version;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[derive(Deserialize)]
pub(super) struct LatestManifest {
    version: String,
    #[serde(default)]
    pub_date: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    url: Option<String>,
    platforms: HashMap<String, ManifestPlatform>,
}

#[derive(Deserialize)]
pub(super) struct ManifestPlatform {
    pub(super) url: String,
    pub(super) sha256: String,
    #[serde(default)]
    pub(super) size: Option<u64>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
pub(super) struct GitHubAsset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
    #[serde(default)]
    pub(super) size: Option<u64>,
    #[serde(default)]
    pub(super) digest: Option<String>,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum PlatformKind {
    WindowsX64,
    MacosArm64,
    AndroidArm64,
    Unsupported,
}

pub(super) fn platform_signed() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::macos::is_signed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        !cfg!(debug_assertions)
    }
}

pub(super) fn current_platform() -> PlatformKind {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        PlatformKind::WindowsX64
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        PlatformKind::MacosArm64
    }
    #[cfg(all(target_os = "android", target_arch = "aarch64"))]
    {
        PlatformKind::AndroidArm64
    }
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "aarch64"),
    )))]
    {
        PlatformKind::Unsupported
    }
}

fn is_trusted_github_host(host: &str) -> bool {
    matches!(host, "github.com" | "api.github.com")
        || (host.len() > ".githubusercontent.com".len()
            && host.ends_with(".githubusercontent.com"))
}

pub(super) fn is_allowed_url(url: &Url, endpoints: &EndpointConfig) -> bool {
    if url.scheme() == "https" {
        return url.host_str().is_some_and(is_trusted_github_host);
    }
    if let Some((scheme, host, port)) = &endpoints.test_origin {
        return url.scheme() == scheme
            && url.host_str() == Some(host.as_str())
            && url.port_or_known_default() == *port;
    }
    false
}

pub(super) fn safe_release_page(raw: Option<&str>, endpoints: &EndpointConfig) -> Option<String> {
    let raw = raw?.trim();
    let parsed = Url::parse(raw).ok()?;
    if parsed.scheme() == "https"
        && parsed.host_str() == Some("github.com")
        && parsed.path().starts_with(&format!("/{REPO}/"))
    {
        return Some(parsed.to_string());
    }
    if let Some((scheme, host, port)) = &endpoints.test_origin
        && parsed.scheme() == scheme
        && parsed.host_str() == Some(host.as_str())
        && parsed.port_or_known_default() == *port
    {
        return Some(parsed.to_string());
    }
    None
}

fn valid_sha256_hex(hex_str: &str) -> Option<String> {
    let clean = hex_str
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(hex_str.trim());
    if clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(clean.to_ascii_lowercase())
    } else {
        None
    }
}

pub(super) fn safe_asset_filename(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 160
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(super) fn select_manifest_platform(
    platforms: &HashMap<String, ManifestPlatform>,
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Option<(String, &ManifestPlatform)> {
    let keys: &[&str] = match kind {
        PlatformKind::WindowsX64 => &["windows-x86_64"],
        PlatformKind::MacosArm64 => {
            if mac_signed {
                &["darwin-aarch64", "darwin-aarch64-dmg"]
            } else {
                &[
                    "darwin-aarch64",
                    "darwin-aarch64-unsigned",
                    "darwin-aarch64-dmg",
                    "darwin-aarch64-unsigned-dmg",
                ]
            }
        }
        PlatformKind::AndroidArm64 => {
            if debug {
                &["android-aarch64", "android-aarch64-debug"]
            } else {
                &["android-aarch64"]
            }
        }
        PlatformKind::Unsupported => return None,
    };
    for &key in keys {
        if let Some(entry) = platforms.get(key) {
            return Some((key.to_owned(), entry));
        }
    }
    None
}

pub(super) fn select_github_asset(
    assets: &[GitHubAsset],
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Option<&GitHubAsset> {
    let suffixes: &[&str] = match kind {
        PlatformKind::WindowsX64 => &["_windows-x64-setup.exe"],
        PlatformKind::MacosArm64 => {
            if mac_signed {
                &["_macos-arm64.app.tar.gz", "_macos-arm64.dmg"]
            } else {
                &[
                    "_macos-arm64.app.tar.gz",
                    "_macos-arm64-unsigned.app.tar.gz",
                    "_macos-arm64.dmg",
                    "_macos-arm64-unsigned.dmg",
                ]
            }
        }
        PlatformKind::AndroidArm64 => {
            if debug {
                &["_android-arm64.apk", "_android-arm64-debug.apk"]
            } else {
                &["_android-arm64.apk"]
            }
        }
        PlatformKind::Unsupported => return None,
    };
    for suffix in suffixes {
        if let Some(asset) = assets.iter().find(|a| a.name.ends_with(suffix)) {
            return Some(asset);
        }
    }
    None
}

fn is_notes_heading(trimmed: &str) -> bool {
    let bare = trimmed.trim_start_matches('#').trim().to_ascii_lowercase();
    matches!(
        bare.as_str(),
        "what's changed" | "whats changed" | "更新内容" | "更新摘要"
    )
}

fn is_boilerplate_section(trimmed: &str) -> bool {
    let bare = trimmed.trim_start_matches('#').trim().to_ascii_lowercase();
    bare.starts_with("server (docker") || bare == "downloads"
}

pub fn clean_release_notes(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized.lines().collect();
    if let Some(idx) = lines.iter().position(|l| is_notes_heading(l.trim())) {
        lines.drain(..=idx);
    } else if let Some(idx) = lines
        .iter()
        .position(|l| l.trim().contains("Verify checksums against"))
    {
        lines.drain(..=idx);
    }

    let mut out: Vec<String> = Vec::new();
    let mut skip_section = false;
    let mut in_fence = false;
    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if is_boilerplate_section(trimmed) {
            skip_section = true;
            continue;
        }
        if skip_section {
            if trimmed.starts_with('#') || is_notes_heading(trimmed) {
                skip_section = false;
            } else {
                continue;
            }
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
            continue;
        }
        if trimmed.starts_with("**Full Changelog**:")
            || trimmed.starts_with("Full Changelog:")
            || trimmed.contains("Verify checksums against")
            || is_notes_heading(trimmed)
        {
            continue;
        }
        if trimmed.starts_with("export FESEN_")
            || trimmed.starts_with("docker compose ")
            || trimmed.starts_with("New Contributors")
        {
            if trimmed.starts_with("New Contributors") {
                break;
            }
            continue;
        }
        out.push(raw_line.trim_end().to_owned());
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    let text = out.join("\n").trim().to_owned();
    if text.chars().count() > 6000 {
        text.chars().take(6000).collect()
    } else {
        text
    }
}

pub(super) fn merge_multi_version_notes(releases: &[(Version, String)]) -> String {
    if releases.is_empty() {
        return String::new();
    }
    if releases.len() == 1 {
        return releases[0].1.clone();
    }
    let mut seen_bullets: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut sections = Vec::new();
    for (ver, notes) in releases.iter().take(6) {
        let mut kept = Vec::new();
        for line in notes.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
                let norm = trimmed[2..].trim().to_owned();
                if !seen_bullets.insert(norm) {
                    continue;
                }
            }
            kept.push(line.trim_end());
        }
        if !kept.is_empty() {
            sections.push(format!("### v{ver}\n{}", kept.join("\n")));
        }
    }
    let merged = sections.join("\n\n");
    if merged.chars().count() > 6000 {
        merged.chars().take(6000).collect()
    } else {
        merged
    }
}

pub(super) fn parse_checksum_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        let file = file.trim_start_matches('*');
        if file == asset_name
            && let Some(valid) = valid_sha256_hex(hash)
        {
            return Some(valid);
        }
    }
    None
}

fn build_tls_config() -> Result<rustls::ClientConfig, String> {
    static CONFIG: std::sync::OnceLock<rustls::ClientConfig> = std::sync::OnceLock::new();
    if let Some(cfg) = CONFIG.get() {
        return Ok(cfg.clone());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    roots.add_parsable_certificates(native.certs);
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "internal".to_owned())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let _ = CONFIG.set(cfg.clone());
    Ok(cfg)
}

pub(super) fn build_http_client(endpoints: &EndpointConfig) -> Result<Client, String> {
    let cfg = build_tls_config()?;
    let allowed = endpoints.clone();
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 6 {
            attempt.error("too many redirects")
        } else if is_allowed_url(attempt.url(), &allowed) {
            attempt.follow()
        } else {
            attempt.error("untrusted redirect")
        }
    });
    let ua = format!(
        "fesen/{} ({}; {})",
        current_version_str(),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    Client::builder()
        .tls_backend_preconfigured(cfg)
        .user_agent(ua)
        .connect_timeout(Duration::from_secs(12))
        .redirect(policy)
        .build()
        .map_err(|_| "internal".to_owned())
}

pub(super) fn parse_version_allowed(raw: &str, current: &Version) -> Option<Version> {
    let parsed = Version::parse(raw.trim().trim_start_matches(['v', 'V'])).ok()?;
    if !parsed.pre.is_empty() && current.pre.is_empty() {
        return None;
    }
    if parsed > *current {
        Some(parsed)
    } else {
        None
    }
}

pub(super) async fn read_bounded_bytes(
    resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > limit
    {
        return Err("update_network".to_owned());
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(15), stream.next())
        .await
        .map_err(|_| "update_network".to_owned())?
    {
        let chunk = chunk.map_err(|_| "update_network".to_owned())?;
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err("update_network".to_owned());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn resolve_from_manifest(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Result<Option<Candidate>, String> {
    let url = Url::parse(&endpoints.manifest_url).map_err(|_| "internal".to_owned())?;
    if !is_allowed_url(&url, endpoints) {
        return Err("internal".to_owned());
    }
    let resp = tokio::time::timeout(Duration::from_secs(12), client.get(url).send())
        .await
        .map_err(|_| "update_network".to_owned())?
        .map_err(|_| "update_network".to_owned())?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("manifest_missing".to_owned());
    }
    if !resp.status().is_success() {
        return Err("update_network".to_owned());
    }
    let bytes = read_bounded_bytes(resp, MAX_MANIFEST_BYTES).await?;
    let manifest: LatestManifest =
        serde_json::from_slice(&bytes).map_err(|_| "manifest_invalid".to_owned())?;
    let Some(next_ver) = parse_version_allowed(&manifest.version, current) else {
        return Ok(None);
    };
    let Some((_, entry)) = select_manifest_platform(&manifest.platforms, kind, mac_signed, debug)
    else {
        return Ok(None);
    };
    let dl_url = Url::parse(&entry.url).map_err(|_| "manifest_invalid".to_owned())?;
    if !is_allowed_url(&dl_url, endpoints) {
        return Err("manifest_invalid".to_owned());
    }
    let asset_name = dl_url
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .and_then(safe_asset_filename)
        .ok_or_else(|| "manifest_invalid".to_owned())?;
    let sha256 = valid_sha256_hex(&entry.sha256).ok_or_else(|| "manifest_invalid".to_owned())?;
    let notes = clean_release_notes(manifest.notes.as_deref().unwrap_or_default());
    Ok(Some(Candidate {
        version: next_ver.to_string(),
        notes,
        pub_date: manifest.pub_date,
        release_url: safe_release_page(manifest.url.as_deref(), endpoints),
        asset_name,
        download_url: dl_url.to_string(),
        sha256,
        size: entry.size,
    }))
}

async fn resolve_from_github_api(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Result<Option<Candidate>, String> {
    let url = Url::parse(&endpoints.api_url).map_err(|_| "internal".to_owned())?;
    if !is_allowed_url(&url, endpoints) {
        return Err("internal".to_owned());
    }
    let resp = tokio::time::timeout(
        Duration::from_secs(12),
        client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send(),
    )
    .await
    .map_err(|_| "update_network".to_owned())?
    .map_err(|_| "update_network".to_owned())?;
    if !resp.status().is_success() {
        return Err("update_network".to_owned());
    }
    let bytes = read_bounded_bytes(resp, MAX_MANIFEST_BYTES).await?;
    let release: GitHubRelease =
        serde_json::from_slice(&bytes).map_err(|_| "update_network".to_owned())?;
    if release.draft || (release.prerelease && current.pre.is_empty()) {
        return Ok(None);
    }
    let Some(next_ver) = parse_version_allowed(&release.tag_name, current) else {
        return Ok(None);
    };
    let Some(asset) = select_github_asset(&release.assets, kind, mac_signed, debug) else {
        return Ok(None);
    };
    let asset_name =
        safe_asset_filename(&asset.name).ok_or_else(|| "update_network".to_owned())?;
    let dl_url =
        Url::parse(&asset.browser_download_url).map_err(|_| "update_network".to_owned())?;
    if !is_allowed_url(&dl_url, endpoints) {
        return Err("update_network".to_owned());
    }

    let mut sha256 = asset.digest.as_deref().and_then(valid_sha256_hex);
    if sha256.is_none()
        && let Some(sums_asset) = release.assets.iter().find(|a| a.name == "SHA256SUMS.txt")
        && let Ok(sums_url) = Url::parse(&sums_asset.browser_download_url)
        && is_allowed_url(&sums_url, endpoints)
        && let Ok(Ok(sums_resp)) =
            tokio::time::timeout(Duration::from_secs(10), client.get(sums_url).send()).await
        && sums_resp.status().is_success()
        && let Ok(sums_bytes) = read_bounded_bytes(sums_resp, MAX_CHECKSUMS_BYTES).await
        && let Ok(sums_text) = String::from_utf8(sums_bytes)
    {
        sha256 = parse_checksum_for_asset(&sums_text, &asset_name);
    }
    let sha256 = sha256.ok_or_else(|| "update_verify_failed".to_owned())?;
    let notes = clean_release_notes(release.body.as_deref().unwrap_or_default());
    Ok(Some(Candidate {
        version: next_ver.to_string(),
        notes,
        pub_date: release.published_at,
        release_url: safe_release_page(release.html_url.as_deref(), endpoints),
        asset_name,
        download_url: dl_url.to_string(),
        sha256,
        size: asset.size,
    }))
}

async fn resolve_from_web_fallback(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Result<Option<Candidate>, String> {
    let url = Url::parse(&endpoints.web_latest_url).map_err(|_| "internal".to_owned())?;
    if !is_allowed_url(&url, endpoints) {
        return Err("internal".to_owned());
    }
    let resp = tokio::time::timeout(Duration::from_secs(12), client.get(url).send())
        .await
        .map_err(|_| "update_network".to_owned())?
        .map_err(|_| "update_network".to_owned())?;
    if !resp.status().is_success() {
        return Err("update_network".to_owned());
    }
    let final_url = resp.url().clone();
    let Some(tag) = final_url
        .path()
        .split("/releases/tag/")
        .nth(1)
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty() && !s.contains('/'))
    else {
        return Err("update_network".to_owned());
    };
    let Some(next_ver) = parse_version_allowed(tag, current) else {
        return Ok(None);
    };
    let html_bytes = read_bounded_bytes(resp, MAX_MANIFEST_BYTES)
        .await
        .unwrap_or_default();
    let html = String::from_utf8_lossy(&html_bytes);
    let notes = extract_notes_from_release_html(&html);

    let sums_url_str = format!(
        "{}/{}/SHA256SUMS.txt",
        endpoints.download_base_url.trim_end_matches('/'),
        tag
    );
    let sums_url = Url::parse(&sums_url_str).map_err(|_| "update_network".to_owned())?;
    if !is_allowed_url(&sums_url, endpoints) {
        return Err("update_network".to_owned());
    }
    let sums_resp = tokio::time::timeout(Duration::from_secs(10), client.get(sums_url).send())
        .await
        .map_err(|_| "update_network".to_owned())?
        .map_err(|_| "update_network".to_owned())?;
    if !sums_resp.status().is_success() {
        return Err("update_verify_failed".to_owned());
    }
    let sums_bytes = read_bounded_bytes(sums_resp, MAX_CHECKSUMS_BYTES).await?;
    let sums_text = String::from_utf8(sums_bytes).map_err(|_| "update_verify_failed".to_owned())?;

    let mut assets = Vec::new();
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next().and_then(valid_sha256_hex) else {
            continue;
        };
        let Some(file) = parts.next().map(|f| f.trim_start_matches('*')) else {
            continue;
        };
        let Some(name) = safe_asset_filename(file) else {
            continue;
        };
        let dl_url = format!(
            "{}/{}/{}",
            endpoints.download_base_url.trim_end_matches('/'),
            tag,
            name
        );
        assets.push(GitHubAsset {
            name,
            browser_download_url: dl_url,
            size: None,
            digest: Some(format!("sha256:{hash}")),
        });
    }

    let Some(asset) = select_github_asset(&assets, kind, mac_signed, debug) else {
        return Ok(None);
    };
    let dl_url =
        Url::parse(&asset.browser_download_url).map_err(|_| "update_network".to_owned())?;
    if !is_allowed_url(&dl_url, endpoints) {
        return Err("update_network".to_owned());
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(valid_sha256_hex)
        .ok_or_else(|| "update_verify_failed".to_owned())?;
    Ok(Some(Candidate {
        version: next_ver.to_string(),
        notes,
        pub_date: None,
        release_url: safe_release_page(Some(final_url.as_str()), endpoints),
        asset_name: asset.name.clone(),
        download_url: dl_url.to_string(),
        sha256,
        size: None,
    }))
}

pub(super) fn extract_notes_from_release_html(html: &str) -> String {
    let Some(start_marker) = html.find("class=\"markdown-body") else {
        return String::new();
    };
    let Some(gt) = html[start_marker..].find('>') else {
        return String::new();
    };
    let after = &html[start_marker + gt + 1..];
    let mut depth = 1usize;
    let mut i = 0usize;
    let bytes = after.as_bytes();
    while i < bytes.len() && depth > 0 {
        if bytes[i..].starts_with(b"<div") {
            depth += 1;
            i += 4;
        } else if bytes[i..].starts_with(b"</div>") {
            depth -= 1;
            if depth == 0 {
                break;
            }
            i += 6;
        } else {
            i += 1;
        }
    }
    let body_html = &after[..i];
    let mut text = String::new();
    let mut in_tag = false;
    let mut skip_tag: Option<&'static str> = None;
    let mut tag_buf = String::new();
    for ch in body_html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else if ch == '>' && in_tag {
            in_tag = false;
            let t = tag_buf.trim().to_ascii_lowercase();
            let name = t
                .split(|c: char| c.is_whitespace() || c == '/')
                .find(|s| !s.is_empty())
                .unwrap_or("");
            let is_close = t.starts_with('/');
            if let Some(skip) = skip_tag {
                if is_close && name == skip {
                    skip_tag = None;
                }
                continue;
            }
            if !is_close && matches!(name, "pre" | "svg" | "button" | "clipboard-copy") {
                if !t.ends_with('/') {
                    skip_tag = Some(match name {
                        "pre" => "pre",
                        "svg" => "svg",
                        "button" => "button",
                        _ => "clipboard-copy",
                    });
                }
                continue;
            }
            if !is_close && matches!(name, "h1" | "h2" | "h3" | "h4") {
                if !text.ends_with('\n') && !text.is_empty() {
                    text.push('\n');
                }
                let level = name.as_bytes()[1] - b'0';
                for _ in 0..level {
                    text.push('#');
                }
                text.push(' ');
            } else if !is_close && name == "li" {
                if !text.ends_with('\n') && !text.is_empty() {
                    text.push('\n');
                }
                text.push_str("- ");
            } else if (is_close && matches!(name, "p" | "li" | "h1" | "h2" | "h3" | "h4"))
                || name == "br"
            {
                text.push('\n');
            }
        } else if in_tag {
            if tag_buf.len() < 48 {
                tag_buf.push(ch);
            }
        } else if skip_tag.is_none() {
            text.push(ch);
        }
    }
    let decoded = text
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    clean_release_notes(&decoded)
}

async fn fetch_multi_version_notes(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    target_version: &str,
) -> Option<String> {
    let target = Version::parse(target_version.trim_start_matches(['v', 'V'])).ok()?;
    let base = endpoints.api_url.strip_suffix("/latest")?;
    let list_url = Url::parse(&format!("{base}?per_page=10")).ok()?;
    if !is_allowed_url(&list_url, endpoints) {
        return None;
    }
    let resp = tokio::time::timeout(
        Duration::from_secs(4),
        client
            .get(list_url)
            .header("Accept", "application/vnd.github+json")
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = read_bounded_bytes(resp, MAX_MANIFEST_BYTES).await.ok()?;
    let list: Vec<GitHubRelease> = serde_json::from_slice(&bytes).ok()?;
    let mut matched: Vec<(Version, String)> = Vec::new();
    for rel in list {
        if rel.draft || (rel.prerelease && current.pre.is_empty()) {
            continue;
        }
        let Some(ver) = parse_version_allowed(&rel.tag_name, current) else {
            continue;
        };
        if ver > target {
            continue;
        }
        let cleaned = clean_release_notes(rel.body.as_deref().unwrap_or_default());
        if !cleaned.is_empty() {
            matched.push((ver, cleaned));
        }
    }
    if matched.is_empty() {
        return None;
    }
    matched.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let merged = merge_multi_version_notes(&matched);
    (!merged.is_empty()).then_some(merged)
}

fn is_multi_version_jump(current: &Version, target_version: &str) -> bool {
    let Ok(target) = Version::parse(target_version.trim_start_matches(['v', 'V'])) else {
        return false;
    };
    target.major > current.major
        || target.minor > current.minor
        || target.patch > current.patch.saturating_add(1)
}

pub(super) async fn sync_live_github_notes(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    cand: &mut Candidate,
) {
    if is_multi_version_jump(current, &cand.version)
        && let Some(multi) =
            fetch_multi_version_notes(client, endpoints, current, &cand.version).await
    {
        cand.notes = multi;
        return;
    }
    let Some(page_url_str) = cand.release_url.as_deref() else {
        return;
    };
    let Ok(page_url) = Url::parse(page_url_str) else {
        return;
    };
    if !is_allowed_url(&page_url, endpoints) {
        return;
    }
    let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(4), client.get(page_url).send()).await
    else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    let is_html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    if !is_html {
        return;
    }
    if let Ok(bytes) = read_bounded_bytes(resp, MAX_MANIFEST_BYTES).await {
        let html = String::from_utf8_lossy(&bytes);
        let live_notes = extract_notes_from_release_html(&html);
        if !live_notes.is_empty() {
            cand.notes = live_notes;
        }
    }
}

pub(super) async fn resolve_candidate(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
    debug: bool,
) -> Result<Option<Candidate>, String> {
    match resolve_from_manifest(client, endpoints, current, kind, mac_signed, debug).await {
        Ok(Some(mut cand)) => {
            sync_live_github_notes(client, endpoints, current, &mut cand).await;
            Ok(Some(cand))
        }
        Ok(None) => Ok(None),
        Err(err)
            if err == "manifest_missing"
                || err == "manifest_invalid"
                || err == "update_network" =>
        {
            match resolve_from_github_api(client, endpoints, current, kind, mac_signed, debug).await {
                Ok(Some(mut cand)) => {
                    if is_multi_version_jump(current, &cand.version)
                        && let Some(multi) =
                            fetch_multi_version_notes(client, endpoints, current, &cand.version)
                                .await
                    {
                        cand.notes = multi;
                    }
                    Ok(Some(cand))
                }
                Ok(None) => Ok(None),
                Err(_) => {
                    resolve_from_web_fallback(client, endpoints, current, kind, mac_signed, debug)
                        .await
                }
            }
        }
        Err(err) => Err(err),
    }
}
