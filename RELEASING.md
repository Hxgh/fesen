# 发布指南

飞弦（Fesen）客户端采用 B+C 混合发布流程，由 `.github/workflows/release.yml` 调度；服务端镜像独立由 `.github/workflows/docker.yml` 管理。版本判定、桌面 Minisign 签名、溯源证明与草稿核验发布复用 `Hxgh/tauri-kit`。升级基座时将两个复用工作流、Android 校验器和 CI 检出地址一起固定到同一完整提交 SHA，并同步两端 `kit/`。

## 版本与演练

1. 在本地更新以下版本（含 `mobile/Cargo.toml` 与对应 `Cargo.lock`），提交后等 CI 通过。流水线不会改写版本文件：
   - `Cargo.toml`（`workspace.package`）及 `Cargo.lock`（`fesen-acl`、`fesen-core`、`fesen-proto`、`fesen-server`）。
   - `apps/desk/package.json`。
   - `apps/desk/src-tauri/Cargo.toml`、`apps/desk/src-tauri/mobile/Cargo.toml`、`apps/desk/src-tauri/Cargo.lock`（`fesen`、`fesen-acl`、`fesen-core`、`fesen-proto`、`tauri-plugin-fesen`）及 `apps/desk/src-tauri/tauri.conf.json`。
2. 稳定版使用 `vX.Y.Z`；预发布（如 `vX.Y.Z-rc.1`）同样校验版本一致性，且不设为 latest。发版前核对上次发布的 APK，确保 Android `versionCode` 严格递增。
3. 手动运行 Release 时默认 `publish_release=false`（仅构建校验，无 Android 凭据时仅验证 debug 包，不上传发布）。
4. 在通过检查的提交创建并推送版本 tag 会触发正式发布。并发发布设 `cancel-in-progress: false`，禁止移动 tag、覆盖草稿或已发布版本。

## 三层信任与凭据

先在 GitHub 启用 Immutable Releases，并保护 `release` Environment（限制可部署 tag/分支并配置审批）。私钥与口令仅存放于该环境 Secrets，不入仓、不打印到日志。

1. **系统首次安装。** Windows 10/11 x64 默认为无 Authenticode 的 NSIS 安装包，可能触发 SmartScreen 提示。macOS 15+ Apple Silicon 默认从内到外 ad-hoc 签名并执行 `codesign --verify --deep --strict`，产物带 `-unsigned`；首次安装拖入「应用程序」，核实来源后在「系统设置 → 隐私与安全性」选择「仍要打开」。
   - 可选 Apple 签名：`APPLE_SIGN_ID`、`APPLE_CERT_P12_BASE64`、`APPLE_CERT_PASSWORD`；可选公证：`APPLE_ID`、`APPLE_APP_PASSWORD`、`APPLE_TEAM_ID`。每组严格 0 或 3 项，公证必须先配置签名。
2. **应用更新。** 桌面端强制 Minisign（`minisign: "required"`），公钥 `apps/desk/src-tauri/update.key.pub` 编译进客户端。仅 `finalize` 显式接收 `TAURI_SIGNING_PRIVATE_KEY` 与 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。下载、缓存复用及安装前均校验文件、SHA-256、签名及版本绑定，失败不降级。
   - Android 13+ ARM64 使用独立长期离线 PKCS12 keystore，无需 Minisign。配置 `ANDROID_KEYSTORE_BASE64`、`ANDROID_KEYSTORE_PASS`、`ANDROID_KEY_ALIAS`、`ANDROID_KEY_PASS`（严格 0 或 4 项；任何公开发布含预发布缺任一项即失败）。
   - 门禁顺序：`zipalign -P 16 -f 4` → `apksigner sign` → `release-android.mjs --build-tools 36.1.0 --require-native-libs`（校验签名证书 SHA-256、包名 `io.fesen.client`、非 debuggable、版本码、ZIP 对齐与 64 位 `.so` 16 KB ELF `PT_LOAD` 对齐），产出 `android-meta.json`。Android 侧载亦受系统开发者验证政策约束。
3. **完整性与溯源。** `meta` 后先跑工作树与源码归档隐私门禁，再并行构建 Windows、macOS 与 Android。`finalize` 验证桌面签名、生成并自校验 `SHA256SUMS.txt` 与 `latest.json`（暂保持 `legacyAndroidInPlatforms: true` 兼容已发老客户端），经 GitHub OIDC 生成溯源证明，仅最终 `publish` 持 `contents: write` 串行上传草稿并核对远端 tag、文件大小与摘要后公开。

## 交付核对

正常公开发布共 9 个附件：Windows NSIS、macOS `.app.tar.gz` 与 `.dmg`、3 份桌面 `.sig`、Android APK，以及 `SHA256SUMS.txt` 与 `latest.json`。下载对应文件后可校验：

```sh
sha256sum -c SHA256SUMS.txt
gh attestation verify FILE --repo Hxgh/fesen --signer-workflow Hxgh/tauri-kit/.github/workflows/release-finalize.yml
gh release verify-asset vX.Y.Z FILE --repo Hxgh/fesen
```

本地构建参考 `AGENTS.md`（Windows `scripts/build-windows.ps1`、macOS `scripts/build-macos.sh`、Android `scripts/build-android.sh`）。
