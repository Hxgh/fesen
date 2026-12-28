use super::{
    Candidate, EndpointConfig, MAX_CHECKSUMS_BYTES, MAX_MANIFEST_BYTES, MAX_PACKAGE_BYTES, REPO,
    current_version_str, update_key,
};
use crate::kit::update_verify::{MAX_SIGNATURE_BYTES, verify_signature_metadata};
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
    #[serde(default)]
    android: HashMap<String, ManifestPlatform>,
    #[serde(default)]
    platforms: HashMap<String, ManifestPlatform>,
}

#[derive(Deserialize)]
pub(super) struct ManifestPlatform {
    pub(super) url: String,
    pub(super) sha256: String,
    pub(super) signature: Option<String>,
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

pub(super) fn is_allowed_url(url: &Url, endpoints: &EndpointConfig) -> bool {
    if url.scheme() == "https" {
        return crate::kit::updater::is_allowed_github_url(url.as_str());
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
    crate::kit::updater::parse_sha256_digest(hex_str)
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
    manifest: &LatestManifest,
    kind: PlatformKind,
    mac_signed: bool,
) -> Option<&ManifestPlatform> {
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
            return manifest
                .android
                .get("android-aarch64")
                .or_else(|| manifest.platforms.get("android-aarch64"));
        }
        PlatformKind::Unsupported => return None,
    };
    keys.iter().find_map(|&key| manifest.platforms.get(key))
}

pub(super) fn select_github_asset(
    assets: &[GitHubAsset],
    kind: PlatformKind,
    mac_signed: bool,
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
        PlatformKind::AndroidArm64 => &["_android-arm64.apk"],
        PlatformKind::Unsupported => return None,
    };
    for suffix in suffixes {
        if let Some(asset) = assets.iter().find(|a| a.name.ends_with(suffix)) {
            return Some(asset);
        }
    }
    None
}

fn atx_heading_info(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    (rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace()))
        .then(|| (hashes, rest.trim()))
}

fn is_fesen_server_heading(trimmed: &str) -> bool {
    atx_heading_info(trimmed)
        .is_some_and(|(_, title)| title.to_ascii_lowercase().starts_with("server (docker"))
}

fn is_notes_heading_title(title: &str) -> bool {
    matches!(
        title.to_ascii_lowercase().as_str(),
        "what's changed" | "whats changed" | "更新内容" | "更新摘要"
    )
}

fn strip_fesen_boilerplate(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut out = Vec::new();
    let mut skip_level: Option<usize> = None;
    let mut in_fence = false;
    for line in normalized.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            if skip_level.is_some() {
                continue;
            }
            out.push(line);
            continue;
        }
        if let Some(level) = skip_level {
            if !in_fence
                && let Some((hashes, title)) = atx_heading_info(t)
                && (hashes <= level || is_notes_heading_title(title))
            {
                skip_level = None;
            } else {
                continue;
            }
        }
        if !in_fence {
            if let Some((hashes, title)) = atx_heading_info(t)
                && title.to_ascii_lowercase().starts_with("server (docker")
            {
                skip_level = Some(hashes);
                continue;
            }
            if t.starts_with("export FESEN_") || t.starts_with("docker compose ") {
                continue;
            }
        }
        out.push(line);
    }
    out.join("\n")
}

pub fn clean_release_notes(raw: &str) -> String {
    let filtered = strip_fesen_boilerplate(raw);
    crate::kit::updater::clean_release_notes(&filtered)
}

pub(super) fn merge_multi_version_notes(releases: &[(Version, String)]) -> String {
    let entries: Vec<(String, String)> = releases
        .iter()
        .map(|(ver, notes)| (format!("v{ver}"), clean_release_notes(notes)))
        .collect();
    crate::kit::updater::merge_release_notes(&entries)
}

pub(super) fn parse_checksum_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    crate::kit::updater::parse_sha256_sums(sums_text, asset_name)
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

fn checked_signature(
    kind: PlatformKind,
    raw: Option<&str>,
    version: &Version,
    name: &str,
) -> Result<Option<String>, String> {
    let Some(key) = update_key(kind) else {
        return Ok(None);
    };
    let sig = raw.filter(|s| s.len() <= MAX_SIGNATURE_BYTES);
    verify_signature_metadata(Some(key), sig, &version.to_string(), name)
        .map_err(|_| "update_verify_failed".to_owned())?;
    Ok(sig.map(str::to_owned))
}

// GitHub fallback assets have detached signatures alongside the installers.
async fn fetch_signature(
    client: &Client,
    endpoints: &EndpointConfig,
    kind: PlatformKind,
    version: &Version,
    name: &str,
    url: &Url,
) -> Result<Option<String>, String> {
    if matches!(kind, PlatformKind::AndroidArm64) {
        return Ok(None);
    }
    let mut sig_url = url.clone();
    sig_url.set_path(&format!("{}.sig", url.path()));
    if !is_allowed_url(&sig_url, endpoints) {
        return Err("update_verify_failed".into());
    }
    let resp = client
        .get(sig_url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|_| "update_network".to_owned())?
        .error_for_status()
        .map_err(|_| "update_verify_failed".to_owned())?;
    let bytes = read_bounded_bytes(resp, MAX_SIGNATURE_BYTES).await?;
    checked_signature(kind, std::str::from_utf8(&bytes).ok(), version, name)
}

async fn resolve_from_manifest(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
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
    let Some(entry) = select_manifest_platform(&manifest, kind, mac_signed) else {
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
    if entry.size.is_some_and(|n| n == 0 || n > MAX_PACKAGE_BYTES)
        || (matches!(kind, PlatformKind::AndroidArm64)
            && !asset_name.ends_with("_android-arm64.apk"))
    {
        return Err("update_verify_failed".into());
    }
    let signature = checked_signature(kind, entry.signature.as_deref(), &next_ver, &asset_name)?;
    let notes = clean_release_notes(manifest.notes.as_deref().unwrap_or_default());
    Ok(Some(Candidate {
        version: next_ver.to_string(),
        notes,
        size: entry.size,
        pub_date: manifest.pub_date,
        release_url: safe_release_page(manifest.url.as_deref(), endpoints),
        asset_name,
        download_url: dl_url.to_string(),
        sha256,
        signature,
    }))
}

async fn resolve_from_github_api(
    client: &Client,
    endpoints: &EndpointConfig,
    current: &Version,
    kind: PlatformKind,
    mac_signed: bool,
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
    let Some(asset) = select_github_asset(&release.assets, kind, mac_signed) else {
        return Ok(None);
    };
    let asset_name = safe_asset_filename(&asset.name).ok_or_else(|| "update_network".to_owned())?;
    let dl_url =
        Url::parse(&asset.browser_download_url).map_err(|_| "update_network".to_owned())?;
    if !is_allowed_url(&dl_url, endpoints) {
        return Err("update_network".to_owned());
    }

    if asset.size.is_some_and(|n| n == 0 || n > MAX_PACKAGE_BYTES) {
        return Err("update_verify_failed".into());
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
        signature: fetch_signature(client, endpoints, kind, &next_ver, &asset_name, &dl_url)
            .await?,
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

    let Some(asset) = select_github_asset(&assets, kind, mac_signed) else {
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
        signature: fetch_signature(client, endpoints, kind, &next_ver, &asset.name, &dl_url)
            .await?,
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
    let extracted = crate::kit::updater::extract_notes_from_release_html(html);
    let mut out: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for line in extracted.lines() {
        let t = line.trim();
        if is_fesen_server_heading(t)
            || t.starts_with("export FESEN_")
            || t.starts_with("docker compose ")
        {
            continue;
        }
        if t.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push("");
            }
        } else {
            blank_run = 0;
            out.push(line);
        }
    }
    while out.last() == Some(&"") {
        out.pop();
    }
    out.join("\n")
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
    let Ok(Ok(resp)) =
        tokio::time::timeout(Duration::from_secs(4), client.get(page_url).send()).await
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
) -> Result<Option<Candidate>, String> {
    match resolve_from_manifest(client, endpoints, current, kind, mac_signed).await {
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
            match resolve_from_github_api(client, endpoints, current, kind, mac_signed).await {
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
                Err(err) if err == "update_verify_failed" => Err(err),
                Err(_) => {
                    resolve_from_web_fallback(client, endpoints, current, kind, mac_signed).await
                }
            }
        }
        Err(err) => Err(err),
    }
}
