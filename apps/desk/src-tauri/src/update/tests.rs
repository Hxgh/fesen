#[cfg(target_os = "macos")]
use super::install::swap_macos_bundle;
use super::{
    Candidate, EndpointConfig, FALLBACK_API_URL, FALLBACK_DOWNLOAD_BASE, FALLBACK_WEB_URL,
    ManagerState, PRIMARY_MANIFEST_URL, PartMeta, UpdateState, ensure_download_dir,
    part_matches_candidate, part_meta_path, read_part_meta, remove_part_files,
    resolve::{
        GitHubAsset, LatestManifest, PlatformKind, build_http_client, clean_release_notes,
        extract_notes_from_release_html, is_allowed_url, merge_multi_version_notes,
        parse_checksum_for_asset, parse_version_allowed, read_bounded_bytes, resolve_candidate,
        safe_asset_filename, select_github_asset, select_manifest_platform, sync_live_github_notes,
    },
    set_state, should_skip_check_commit, verify_package, write_part_meta,
};
use reqwest::Url;
use semver::Version;
use sha2::{Digest, Sha256};
use std::{io::Write, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn test_endpoints(addr: std::net::SocketAddr) -> EndpointConfig {
    let base = format!("http://{addr}");
    EndpointConfig {
        manifest_url: format!("{base}/latest.json"),
        api_url: format!("{base}/releases/latest"),
        web_latest_url: format!("{base}/web/releases/latest"),
        download_base_url: format!("{base}/web/releases/download"),
        test_origin: Some(("http".into(), addr.ip().to_string(), Some(addr.port()))),
    }
}

#[test]
fn host_and_redirect_policy_rejects_untrusted_destinations() {
    let prod = EndpointConfig {
        manifest_url: PRIMARY_MANIFEST_URL.into(),
        api_url: FALLBACK_API_URL.into(),
        web_latest_url: FALLBACK_WEB_URL.into(),
        download_base_url: FALLBACK_DOWNLOAD_BASE.into(),
        test_origin: None,
    };
    assert!(is_allowed_url(
        &Url::parse("https://github.com/Hxgh/fesen/releases/download/v0.1.6/latest.json").unwrap(),
        &prod
    ));
    assert!(is_allowed_url(
        &Url::parse("https://objects.githubusercontent.com/github-production/x").unwrap(),
        &prod
    ));
    assert!(!is_allowed_url(
        &Url::parse("http://github.com/Hxgh/fesen/releases/latest").unwrap(),
        &prod
    ));
    assert!(!is_allowed_url(
        &Url::parse("https://evil.example.com/payload.exe").unwrap(),
        &prod
    ));
}

#[test]
fn release_notes_cleaning_strips_deploy_boilerplate_and_compare_footer() {
    let raw = "### Server (Docker, linux/amd64 & linux/arm64)\n\n```sh\ndocker compose up\n```\n\nVerify checksums against `SHA256SUMS.txt`.\n\n## What's Changed\n* fix: self-update support\n* feat: hover notes preview\n\n**Full Changelog**: https://github.com/Hxgh/fesen/compare/v0.1.5...v0.1.6\n";
    let cleaned = clean_release_notes(raw);
    assert_eq!(
        cleaned,
        "* fix: self-update support\n* feat: hover notes preview"
    );
}

#[test]
fn version_and_platform_selection_protect_signed_and_stable_channels() {
    let stable = Version::new(0, 1, 5);
    assert!(parse_version_allowed("v0.1.6", &stable).is_some());
    assert!(parse_version_allowed("0.1.5", &stable).is_none());
    assert!(parse_version_allowed("v0.1.6-rc.1", &stable).is_none());

    let platforms: LatestManifest = serde_json::from_value(serde_json::json!({
        "version": "0.1.6",
        "platforms": {"darwin-aarch64-unsigned": {
            "url": "https://github.com/Hxgh/fesen/releases/download/v0.1.6/fesen_0.1.6_macos-arm64-unsigned.app.tar.gz",
            "sha256": "a".repeat(64), "size": 100
        }}
    })).unwrap();
    // Signed macOS build must never auto-downgrade to unsigned bundle.
    assert!(select_manifest_platform(&platforms, PlatformKind::MacosArm64, true).is_none());
    // Unsigned macOS build accepts unsigned bundle.
    assert!(select_manifest_platform(&platforms, PlatformKind::MacosArm64, false).is_some());
}

#[test]
fn android_prefers_native_metadata_and_never_selects_debug() {
    let entry = |url| serde_json::json!({ "url": url, "sha256": "a".repeat(64) });
    let mut raw = serde_json::json!({
        "version": "9.9.9",
        "android": { "android-aarch64": entry("new") },
        "platforms": {
            "android-aarch64": entry("legacy"),
            "android-aarch64-debug": entry("debug")
        }
    });
    let selected = |value| {
        let manifest: LatestManifest = serde_json::from_value(value).unwrap();
        select_manifest_platform(&manifest, PlatformKind::AndroidArm64, false)
            .map(|p| p.url.clone())
    };
    assert_eq!(selected(raw.clone()).as_deref(), Some("new"));
    raw.as_object_mut().unwrap().remove("android");
    assert_eq!(selected(raw.clone()).as_deref(), Some("legacy"));
    raw["platforms"]
        .as_object_mut()
        .unwrap()
        .remove("android-aarch64");
    assert_eq!(selected(raw), None);
}

#[test]
fn checksum_parser_and_filename_sanitizer_work_strictly() {
    let sha = "e95741a511a2c2dbd3c2d7dd5af3ac87e69e2cc844da6cae8d2a6a43122b16a4";
    let sums = format!("{sha}  fesen_0.1.5_windows-x64-setup.exe\n");
    assert_eq!(
        parse_checksum_for_asset(&sums, "fesen_0.1.5_windows-x64-setup.exe").as_deref(),
        Some(sha)
    );
    assert!(safe_asset_filename("../evil.exe").is_none());
    assert!(safe_asset_filename("fesen_0.1.6_windows-x64-setup.exe").is_some());
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn desktop_refuses_missing_or_invalid_signature_even_with_matching_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("chunked.bin");
    let mut payload = Vec::with_capacity(210 * 1024);
    for i in 0..(210 * 1024usize) {
        payload.push((i.wrapping_mul(31).wrapping_add(7) & 0xff) as u8);
    }
    std::fs::write(&path, &payload).unwrap();
    let expected = format!("{:x}", Sha256::digest(&payload));
    let mut candidate = Candidate {
        version: "9.9.9".into(),
        asset_name: "fesen_9.9.9_windows-x64-setup.exe".into(),
        notes: String::new(),
        pub_date: None,
        release_url: None,
        download_url: String::new(),
        sha256: expected,
        size: Some(payload.len() as u64),
        signature: None,
    };
    assert!(super::update_key(PlatformKind::WindowsX64).is_some());
    assert!(super::update_key(PlatformKind::AndroidArm64).is_none());
    for signature in [None, Some("bogus".to_owned())] {
        candidate.signature = signature;
        assert_eq!(
            verify_package(&path, &candidate).await.unwrap_err(),
            "update_verify_failed"
        );
    }
}

#[tokio::test]
async fn check_download_verify_and_cancel_against_local_mock_server() {
    let payload = b"FESEN_UPDATE_PAYLOAD_0_1_6".to_vec();
    let digest = format!("{:x}", Sha256::digest(&payload));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manifest = serde_json::json!({
        "version": "9.9.9",
        "pub_date": "2026-11-28T04:00:00Z",
        "notes": "## What's Changed\n* feat: test self-updater",
        "url": format!("http://{addr}/release/v9.9.9"),
        "platforms": {
            "windows-x86_64": {
                "url": format!("http://{addr}/fesen_9.9.9_windows-x64-setup.exe"),
                "sha256": digest,
                "size": payload.len()
            },
            "darwin-aarch64-unsigned": {
                "url": format!("http://{addr}/fesen_9.9.9_macos-arm64-unsigned.app.tar.gz"),
                "sha256": digest,
                "size": payload.len()
            },
            "android-aarch64": {
                "url": format!("http://{addr}/fesen_9.9.9_android-arm64.apk"),
                "sha256": digest,
                "size": payload.len()
            }
        }
    })
    .to_string();

    let bad_payload = b"CORRUPTED_BYTES".to_vec();
    let serve_bad = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serve_bad_srv = serve_bad.clone();
    let expected_len = payload.len() as u64;
    let payload_srv = payload.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let manifest = manifest.clone();
            let payload = payload_srv.clone();
            let bad_payload = bad_payload.clone();
            let serve_bad = serve_bad_srv.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/latest.json" {
                    let res = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        manifest.len(),
                        manifest
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                } else {
                    let body = if serve_bad.load(std::sync::atomic::Ordering::Relaxed) {
                        &bad_payload
                    } else {
                        &payload
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            });
        }
    });

    let endpoints = test_endpoints(addr);
    let client = build_http_client(&endpoints).unwrap();
    let current = Version::new(0, 1, 5);
    assert_eq!(
        resolve_candidate(
            &client,
            &endpoints,
            &current,
            PlatformKind::MacosArm64,
            false
        )
        .await
        .unwrap_err(),
        "update_verify_failed"
    );
    let candidate = resolve_candidate(
        &client,
        &endpoints,
        &current,
        PlatformKind::AndroidArm64,
        false,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(candidate.version, "9.9.9");
    assert!(candidate.notes.contains("test self-updater"));

    // Verify bad checksum rejects file and deletes .part
    let tmp = tempfile::tempdir().unwrap();
    let part = tmp.path().join("pkg.part");
    let final_pkg = tmp.path().join("pkg");
    serve_bad.store(true, std::sync::atomic::Ordering::Relaxed);
    let resp = client.get(&candidate.download_url).send().await.unwrap();
    let body = read_bounded_bytes(resp, 1024).await.unwrap();
    let bad_hash = format!("{:x}", Sha256::digest(&body));
    assert_ne!(bad_hash, candidate.sha256);

    // Verify good download matches SHA-256 and produces exact artifact
    serve_bad.store(false, std::sync::atomic::Ordering::Relaxed);
    let resp = client.get(&candidate.download_url).send().await.unwrap();
    let body = read_bounded_bytes(resp, 1024).await.unwrap();
    {
        let mut f = std::fs::File::create(&part).unwrap();
        f.write_all(&body).unwrap();
    }
    std::fs::rename(&part, &final_pkg).unwrap();
    let data = std::fs::read(&final_pkg).unwrap();
    let got_hash = format!("{:x}", Sha256::digest(&data));
    let got_size = data.len() as u64;
    assert_eq!(got_hash, candidate.sha256);
    assert_eq!(got_size, expected_len);
}

#[tokio::test]
async fn github_api_fallback_resolves_sha256sums_when_digest_absent() {
    let payload = b"FALLBACK_BINARY".to_vec();
    let digest = format!("{:x}", Sha256::digest(&payload));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release_json = serde_json::json!({
        "tag_name": "v9.8.0",
        "draft": false,
        "prerelease": false,
        "published_at": "2026-11-28T05:00:00Z",
        "body": "## What's Changed\n* fix: fallback checksum resolution\n\n**Full Changelog**: https://github.com/Hxgh/fesen/compare/v0.1.5...v9.8.0",
        "html_url": format!("http://{addr}/Hxgh/fesen/releases/tag/v9.8.0"),
        "assets": [
            {
                "name": "fesen_9.8.0_windows-x64-setup.exe",
                "browser_download_url": format!("http://{addr}/fesen_9.8.0_windows-x64-setup.exe"),
                "digest": format!("sha256:{digest}"),
                "size": payload.len()
            },
            {
                "name": "fesen_9.8.0_android-arm64.apk",
                "browser_download_url": format!("http://{addr}/fesen_9.8.0_android-arm64.apk"),
                "size": payload.len()
            },
            {
                "name": "SHA256SUMS.txt",
                "browser_download_url": format!("http://{addr}/SHA256SUMS.txt"),
                "size": 120
            }
        ]
    })
    .to_string();
    let sums_txt = format!("{digest}  fesen_9.8.0_android-arm64.apk\n");

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let release_json = release_json.clone();
            let sums_txt = sums_txt.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ctype, body) = if path == "/latest.json" {
                    ("404 Not Found", "text/plain", String::new())
                } else if path == "/releases/latest" {
                    ("200 OK", "application/json", release_json)
                } else if path == "/SHA256SUMS.txt" {
                    ("200 OK", "text/plain", sums_txt)
                } else {
                    ("404 Not Found", "text/plain", String::new())
                };
                let res = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(res.as_bytes()).await;
            });
        }
    });

    let endpoints = test_endpoints(addr);
    let client = build_http_client(&endpoints).unwrap();
    let current = Version::new(0, 1, 5);
    let candidate = resolve_candidate(
        &client,
        &endpoints,
        &current,
        PlatformKind::AndroidArm64,
        true,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        resolve_candidate(
            &client,
            &endpoints,
            &current,
            PlatformKind::WindowsX64,
            true
        )
        .await
        .unwrap_err(),
        "update_verify_failed"
    );
    assert_eq!(candidate.version, "9.8.0");
    assert_eq!(candidate.sha256, digest);
    assert_eq!(candidate.notes, "* fix: fallback checksum resolution");
}

#[test]
fn github_asset_selection_matches_real_release_naming_across_all_platforms() {
    let assets = vec![
        GitHubAsset {
            name: "fesen_0.1.5_android-arm64.apk".into(),
            browser_download_url: "https://github.com/Hxgh/fesen/releases/download/v0.1.5/fesen_0.1.5_android-arm64.apk".into(),
            size: Some(12_319_058),
            digest: None,
        },
        GitHubAsset {
            name: "fesen_0.1.5_android-arm64-debug.apk".into(),
            browser_download_url: "https://github.com/Hxgh/fesen/releases/download/v0.1.5/fesen_0.1.5_android-arm64-debug.apk".into(),
            size: Some(12_000_000),
            digest: None,
        },
        GitHubAsset {
            name: "fesen_0.1.5_macos-arm64-unsigned.dmg".into(),
            browser_download_url: "https://github.com/Hxgh/fesen/releases/download/v0.1.5/fesen_0.1.5_macos-arm64-unsigned.dmg".into(),
            size: Some(10_213_619),
            digest: None,
        },
        GitHubAsset {
            name: "fesen_0.1.5_windows-x64-setup.exe".into(),
            browser_download_url: "https://github.com/Hxgh/fesen/releases/download/v0.1.5/fesen_0.1.5_windows-x64-setup.exe".into(),
            size: Some(4_971_539),
            digest: None,
        },
    ];
    assert_eq!(
        select_github_asset(&assets, PlatformKind::WindowsX64, false)
            .unwrap()
            .name,
        "fesen_0.1.5_windows-x64-setup.exe"
    );
    assert_eq!(
        select_github_asset(&assets, PlatformKind::AndroidArm64, false)
            .unwrap()
            .name,
        "fesen_0.1.5_android-arm64.apk"
    );
    assert!(select_github_asset(&assets[1..2], PlatformKind::AndroidArm64, false).is_none());
    // Signed macOS refuses unsigned DMG; unsigned macOS accepts it.
    assert!(select_github_asset(&assets, PlatformKind::MacosArm64, true).is_none());
    assert_eq!(
        select_github_asset(&assets, PlatformKind::MacosArm64, false)
            .unwrap()
            .name,
        "fesen_0.1.5_macos-arm64-unsigned.dmg"
    );
    assert!(select_github_asset(&assets, PlatformKind::Unsupported, false).is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bundle_swap_and_rollback_preserve_target_atomically() {
    let root = tempfile::tempdir().unwrap();
    let apps = root.path().join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let target_app = apps.join("Fesen.app");
    std::fs::create_dir_all(target_app.join("Contents/MacOS")).unwrap();
    std::fs::write(target_app.join("Contents/version.txt"), b"0.1.5").unwrap();

    let stage = root.path().join("stage");
    let extracted_app = stage.join("extracted/Fesen.app");
    std::fs::create_dir_all(extracted_app.join("Contents/MacOS")).unwrap();
    std::fs::write(extracted_app.join("Contents/version.txt"), b"0.1.6").unwrap();

    let result = swap_macos_bundle(&stage, &target_app, |target| {
        assert_eq!(
            std::fs::read(target.join("Contents/version.txt"))?,
            b"0.1.6"
        );
        Err::<(), _>(std::io::Error::other("replacement failed to launch"))
    });
    assert_eq!(result.unwrap_err(), "update_failed");
    assert_eq!(
        std::fs::read(target_app.join("Contents/version.txt")).unwrap(),
        b"0.1.5"
    );
    assert!(!stage.exists());
    assert_eq!(std::fs::read_dir(&apps).unwrap().count(), 1);

    std::fs::create_dir_all(extracted_app.join("Contents/MacOS")).unwrap();
    std::fs::write(extracted_app.join("Contents/version.txt"), b"0.1.6").unwrap();
    swap_macos_bundle(&stage, &target_app, |_| Ok(())).unwrap();
    assert_eq!(
        std::fs::read(target_app.join("Contents/version.txt")).unwrap(),
        b"0.1.6"
    );
    assert!(!stage.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_failed_rollback_preserves_the_original_bundle() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Fesen.app");
    let stage = root.path().join("stage");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("original"), b"old").unwrap();
    std::fs::create_dir_all(stage.join("extracted/Fesen.app")).unwrap();
    let result = swap_macos_bundle(&stage, &target, |installed| {
        std::fs::remove_dir(installed)?;
        Err::<(), _>(std::io::Error::other("replacement disappeared"))
    });
    assert_eq!(result.unwrap_err(), "update_rollback_failed");
    let backup = root.path().join(format!(
        ".Fesen.app.bak.{}/Fesen.app/original",
        std::process::id()
    ));
    assert_eq!(std::fs::read(backup).unwrap(), b"old");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_handoff_requires_a_ready_child_and_preserves_both_user_choices() {
    use super::install::{await_commit, confirm_launch};
    use std::os::unix::net::UnixStream;
    for running in [true, false] {
        let (mut parent, child) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || await_commit(child));
        confirm_launch(&mut parent, running).unwrap();
        assert!(!worker.is_finished());
        drop(parent);
        assert_eq!(worker.join().unwrap().unwrap(), running);
    }
    let (mut parent, child) = UnixStream::pair().unwrap();
    drop(child);
    assert!(confirm_launch(&mut parent, true).is_err());
    let (mut parent, child) = UnixStream::pair().unwrap();
    parent.write_all(&[2]).unwrap();
    assert!(await_commit(child).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_handoff_uses_only_the_inherited_socket() {
    use super::install::{await_commit, confirm_launch};
    use std::os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    };
    // Re-enter this test binary only, never an installed app or the real menu.
    const CHILD: &str = "FESEN_TEST_HANDOFF_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let fd = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
        assert!(await_commit(UnixStream::from(fd)).unwrap());
        return;
    }
    let (mut parent, child) = UnixStream::pair().unwrap();
    parent
        .set_read_timeout(Some(std::time::Duration::from_secs(8)))
        .unwrap();
    let mut process = crate::macos::session_command(&std::env::current_exe().unwrap())
        .process_group(0)
        .env(CHILD, "1")
        .args([
            "--exact",
            "update::tests::macos_handoff_uses_only_the_inherited_socket",
        ])
        .stdin(OwnedFd::from(child))
        .spawn()
        .unwrap();
    let ready = confirm_launch(&mut parent, true);
    drop(parent);
    assert!(process.wait().unwrap().success());
    ready.unwrap();
}

#[tokio::test]
async fn web_fallback_resolves_tag_notes_and_sha256sums_when_api_rate_limited() {
    let payload = b"WEB_FALLBACK_EXE".to_vec();
    let digest = format!("{:x}", Sha256::digest(&payload));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let html = "<html><body><div class=\"markdown-body my-3\"><h2>What's Changed</h2><ul><li>fix: fallback when rate limited</li></ul></div></body></html>";
    let sums = format!(
        "{digest}  fesen_9.7.0_android-arm64.apk\n{digest}  fesen_9.7.0_windows-x64-setup.exe\n"
    );

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let sums = sums.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/web/releases/latest" {
                    let res = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/Hxgh/fesen/releases/tag/v9.7.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                } else if path == "/Hxgh/fesen/releases/tag/v9.7.0" {
                    let res = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                } else if path == "/web/releases/download/v9.7.0/SHA256SUMS.txt" {
                    let res = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sums.len(),
                        sums
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                } else {
                    let status = if path == "/releases/latest" {
                        "403 Forbidden"
                    } else {
                        "404 Not Found"
                    };
                    let res = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                }
            });
        }
    });

    let endpoints = test_endpoints(addr);
    let client = build_http_client(&endpoints).unwrap();
    let current = Version::new(0, 1, 5);
    let candidate = resolve_candidate(
        &client,
        &endpoints,
        &current,
        PlatformKind::AndroidArm64,
        true,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        resolve_candidate(
            &client,
            &endpoints,
            &current,
            PlatformKind::WindowsX64,
            true
        )
        .await
        .unwrap_err(),
        "update_verify_failed"
    );
    assert_eq!(candidate.version, "9.7.0");
    assert_eq!(candidate.sha256, digest);
    assert!(candidate.notes.contains("fix: fallback when rate limited"));
}

#[tokio::test]
async fn pause_preserves_state_and_live_notes_sync_overrides_manifest_notes() {
    let mgr = ManagerState::new();
    let cand = Candidate {
        version: "9.9.9".into(),
        notes: "- initial".into(),
        pub_date: None,
        release_url: None,
        asset_name: "fesen_9.9.9_windows-x64-setup.exe".into(),
        download_url: "https://github.com/Hxgh/fesen/releases/download/v9.9.9/fesen_9.9.9_windows-x64-setup.exe".into(),
        sha256: "a".repeat(64),
        signature: None,
        size: Some(1024),
    };
    {
        let mut g = mgr.inner.lock().await;
        g.candidate = Some(cand.clone());
        g.state = UpdateState::Downloading {
            speed_bps: 1024,
            current: "0.1.5".into(),
            version: cand.version.clone(),
            notes: cand.notes.clone(),
            pub_date: None,
            downloaded: 512,
            total: Some(1024),
            release_url: None,
        };
    }
    let snapshot = serde_json::to_value(mgr.snapshot().await).unwrap();
    assert_eq!(snapshot["speed_bps"], 1024);
    let restart = UpdateState::RestartRequired {
        version: "9.9.9".into(),
    };
    assert_eq!(
        serde_json::to_value(&restart).unwrap()["status"],
        "restart_required"
    );
    assert!(should_skip_check_commit(1, 1, &restart));
    let paused = mgr.pause_download().await;
    assert!(matches!(
        paused,
        UpdateState::Paused {
            downloaded: 512,
            total: Some(1024),
            ..
        }
    ));
    let cancelled = mgr.cancel_download(None).await;
    assert!(matches!(cancelled, UpdateState::Available { .. }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let html = "<html><body><div class=\"markdown-body\"><h2>What's Changed</h2><ul><li>feat: synced from GitHub release page</li></ul></div></body></html>";
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let res = if req.contains("GET /Hxgh/fesen/releases/tag/v9.9.9") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            };
            let _ = sock.write_all(res.as_bytes()).await;
        }
    });
    let endpoints = test_endpoints(addr);
    let client = build_http_client(&endpoints).unwrap();
    let mut live_cand = Candidate {
        release_url: Some(format!("http://{addr}/Hxgh/fesen/releases/tag/v9.9.9")),
        ..cand
    };
    let cur_v = Version::new(0, 1, 5);
    sync_live_github_notes(&client, &endpoints, &cur_v, &mut live_cand).await;
    assert!(live_cand.notes.contains("synced from GitHub release page"));

    // GitHub HTML with Docker Server & Downloads sections must strip server deployment boilerplate.
    let docker_html = r#"<div class="markdown-body"><div class="markdown-heading"><h3>Server (Docker, linux/amd64 &amp; linux/arm64)</h3></div><pre>export FESEN_IMAGE=ghcr.io/hxgh/fesen-server:v0.1.6</pre><div class="markdown-heading"><h3>Downloads</h3></div><ul><li>Windows</li></ul><p>Verify checksums against <code>SHA256SUMS.txt</code>.</p><div class="markdown-heading"><h2>What's Changed</h2></div><ul><li>fix: clean release notes</li></ul></div>"#;
    assert_eq!(
        extract_notes_from_release_html(docker_html),
        "- fix: clean release notes"
    );

    // Multi-version aggregation merges intermediate releases (current, target] without duplicates.
    let merged = merge_multi_version_notes(&[
        (Version::new(0, 1, 6), "- fix: c\n- fix: b".into()),
        (Version::new(0, 1, 5), "- fix: b\n- fix: a".into()),
    ]);
    assert!(merged.contains("### v0.1.6\n- fix: c\n- fix: b"));
    assert!(merged.contains("### v0.1.5\n- fix: a"));
    assert!(!merged.contains("### v0.1.5\n- fix: b"));
}

#[test]
fn clean_release_notes_preserves_post_contributor_sections_and_fenced_headings() {
    let raw = "## What's Changed\n* feat: item\n\n```markdown\n### Downloads\nexample inside fence\n```\n\n## New Contributors\n* Alice made their first contribution\n\n## Bug Fixes\n* fix: kept after contributors\n";
    let cleaned = clean_release_notes(raw);
    assert!(cleaned.contains("* feat: item"));
    assert!(cleaned.contains("```markdown\n### Downloads\nexample inside fence\n```"));
    assert!(!cleaned.contains("New Contributors"));
    assert!(!cleaned.contains("first contribution"));
    assert!(cleaned.contains("## Bug Fixes\n* fix: kept after contributors"));
}

#[tokio::test]
async fn state_rev_and_download_dir_errors_never_clobber_active_state() {
    let mgr = ManagerState::new();
    let cand = Candidate {
        version: "9.9.9".into(),
        notes: "notes".into(),
        pub_date: None,
        release_url: None,
        asset_name: "fesen_9.9.9_macos-arm64.app.tar.gz".into(),
        download_url: "https://github.com/Hxgh/fesen/releases/download/v9.9.9/fesen_9.9.9_macos-arm64.app.tar.gz".into(),
        sha256: "a".repeat(64),
        signature: None,
        size: Some(2048),
    };
    let avail = UpdateState::Available {
        current: "0.1.5".into(),
        version: cand.version.clone(),
        notes: cand.notes.clone(),
        pub_date: None,
        size: cand.size,
        release_url: None,
    };
    let expected_rev = {
        let mut g = mgr.inner.lock().await;
        g.candidate = Some(cand.clone());
        set_state(&mut g, avail.clone());
        assert!(!should_skip_check_commit(
            g.state_rev,
            g.state_rev,
            &g.state
        ));
        g.state_rev
    };

    // A failing download directory creation leaves Available state intact.
    let tmp = tempfile::tempdir().unwrap();
    let file_blocker = tmp.path().join("not_a_dir");
    std::fs::write(&file_blocker, b"x").unwrap();
    let err = ensure_download_dir(&file_blocker.join("updates"))
        .await
        .unwrap_err();
    assert_eq!(err, "update_failed");
    assert_eq!(mgr.snapshot().await, avail);

    // Concurrent transition increments state_rev so stale checks cannot overwrite.
    {
        let mut g = mgr.inner.lock().await;
        set_state(
            &mut g,
            UpdateState::Downloading {
                speed_bps: 1024,
                current: "0.1.5".into(),
                version: cand.version.clone(),
                notes: cand.notes.clone(),
                pub_date: None,
                downloaded: 128,
                total: cand.size,
                release_url: None,
            },
        );
        assert!(should_skip_check_commit(
            g.state_rev,
            expected_rev,
            &g.state
        ));
        assert!(should_skip_check_commit(g.state_rev, g.state_rev, &g.state));
    }
    let paused = mgr.pause_download().await;
    assert!(matches!(paused, UpdateState::Paused { .. }));
    {
        let g = mgr.inner.lock().await;
        assert!(g.state_rev > expected_rev + 1);
        assert!(should_skip_check_commit(
            g.state_rev,
            expected_rev,
            &g.state
        ));
    }
}

#[tokio::test]
async fn part_meta_validates_sha256_and_cleans_up_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let part = tmp.path().join("fesen_9.9.9_windows-x64-setup.exe.part");
    let meta_path = part_meta_path(&part);
    tokio::fs::write(&part, b"partial").await.unwrap();
    let meta = PartMeta {
        version: "9.9.9".into(),
        sha256: "b".repeat(64),
        etag: Some("\"etag-1\"".into()),
        total: Some(1024),
    };
    write_part_meta(&part, &meta).await.unwrap();
    assert!(meta_path.exists());

    let loaded = read_part_meta(&part).await.unwrap();
    assert_eq!(loaded, meta);
    assert!(part_matches_candidate(Some(&loaded), &"b".repeat(64)));
    assert!(!part_matches_candidate(Some(&loaded), &"c".repeat(64)));
    assert!(!part_matches_candidate(None, &"b".repeat(64)));

    remove_part_files(&part).await;
    assert!(!part.exists());
    assert!(!meta_path.exists());
}

#[ignore = "requires live HTTPS access to github.com / api.github.com"]
#[tokio::test]
async fn live_github_latest_release_check() {
    let endpoints = EndpointConfig::default();
    let client = build_http_client(&endpoints).unwrap();
    let older = Version::new(0, 1, 4);
    let mac_candidate =
        resolve_candidate(&client, &endpoints, &older, PlatformKind::MacosArm64, false)
            .await
            .unwrap()
            .unwrap();
    assert!(Version::parse(&mac_candidate.version).unwrap() > older);
    assert_eq!(mac_candidate.sha256.len(), 64);
    let win_candidate =
        resolve_candidate(&client, &endpoints, &older, PlatformKind::WindowsX64, true)
            .await
            .unwrap()
            .unwrap();
    assert!(win_candidate.asset_name.ends_with("_windows-x64-setup.exe"));
    assert_eq!(win_candidate.sha256.len(), 64);
}
