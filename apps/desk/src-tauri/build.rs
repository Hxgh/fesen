fn main() {
    println!("cargo:rerun-if-env-changed=FESEN_NETD_SHA256");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    if let Ok(raw) = std::fs::read_to_string("tauri.conf.json")
        && let Some(ver) = raw.lines().find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("\"version\"")?;
            let after_colon = rest.trim_start().strip_prefix(':')?;
            let after_quote = after_colon.trim_start().strip_prefix('"')?;
            let end = after_quote.find('"')?;
            Some(&after_quote[..end])
        })
        && !ver.is_empty()
    {
        println!("cargo:rustc-env=FESEN_APP_VERSION={ver}");
    }
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let host = "../native/macos/Host.swift";
        let launch = "../native/macos/AppLaunch.swift";
        let preference = "../native/macos/MenuBarPreference.swift";
        let physical = "../../core/native/macos/PhysicalNetwork.swift";
        let header = "../../core/native/macos/Core.h";
        for input in [host, launch, preference, physical, header] {
            println!("cargo:rerun-if-changed={input}");
        }
        println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
        let min_macos = std::env::var("MACOSX_DEPLOYMENT_TARGET").ok();
        let min_major = min_macos
            .as_deref()
            .and_then(|v| v.split('.').next())
            .and_then(|v| v.parse::<u32>().ok());
        assert!(
            min_major.is_some_and(|major| major >= 15),
            "macOS builds require MACOSX_DEPLOYMENT_TARGET >= 15.0 to match Swift arm64-apple-macos15.0 (got {:?})",
            min_macos
        );
        let out =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("fesen-host.o");
        assert_eq!(
            std::env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
            Ok("aarch64"),
            "macOS only targets Apple Silicon (arm64)"
        );
        let status = std::process::Command::new("swiftc")
            .args([
                "-swift-version",
                "5",
                "-target",
                "arm64-apple-macos15.0",
                "-O",
                "-whole-module-optimization",
                "-parse-as-library",
                "-import-objc-header",
                header,
                "-emit-object",
                host,
                launch,
                preference,
                physical,
                "-o",
            ])
            .arg(&out)
            .status()
            .expect("swiftc is required for macOS");
        assert!(
            status.success(),
            "the macOS host did not compile"
        );
        let library = out.with_file_name("libfesen_host.a");
        assert!(
            std::process::Command::new("xcrun")
                .args(["libtool", "-static", "-o"])
                .arg(&library)
                .arg(&out)
                .status()
                .expect("could not compile macOS host")
                .success()
        );
        println!(
            "cargo:rustc-link-search=native={}",
            out.parent().unwrap().display()
        );
        println!("cargo:rustc-link-lib=static=fesen_host");
        // The Swift object carries its system-framework autolink declarations.
        println!("cargo:rustc-link-search=native=/usr/lib/swift");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=icons/icon.ico");
    }
    tauri_build::build();
}
