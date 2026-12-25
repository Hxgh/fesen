#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
root="$PWD"

if [[ -f .env.local ]]; then
  while IFS='=' read -r k v || [[ -n "$k" ]]; do
    [[ "$k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
    v="${v%$'\r'}"
    v="${v%\"}"; v="${v#\"}"
    v="${v%\'}"; v="${v#\'}"
    if [[ -z "${!k+x}" ]]; then
      export "$k=$v"
    fi
  done < .env.local
fi

[[ "$(uname -m)" == "arm64" ]] || { echo "macOS 仅支持 Apple Silicon (arm64)" >&2; exit 2; }

desk="$root/apps/desk"
t="aarch64-apple-darwin"
profile=release
cargo_profile=release
unsigned=false
install_app=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --debug) profile=debug; cargo_profile=dev ;;
    --unsigned) unsigned=true ;;
    --install) install_app=true ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
  shift
done

build=(pnpm -C "$desk" exec tauri build --target "$t" --bundles app --no-sign)
if [[ "$profile" == debug ]]; then build+=(--debug); fi

if $unsigned || [[ -z "${FESEN_SIGN_ID:-}" ]]; then
  sign=(codesign --force --timestamp=none --sign -)
else
  sign=(codesign --force --timestamp --options runtime --sign "$FESEN_SIGN_ID")
fi

export MACOSX_DEPLOYMENT_TARGET=15.0
CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none cargo build --locked -p fesen-core --bin fesen-core --target "$t" --profile "$cargo_profile"
stage="$(mktemp -d "$root/target/netd.XXXXXXXX")"
trap 'rm -rf "$stage"' EXIT
helper="$stage/fesen-netd"
cp "$root/target/$t/$profile/fesen-core" "$helper"
"${sign[@]}" --identifier io.fesen.client.netd "$helper"
FESEN_NETD_SHA256="$(shasum -a 256 "$helper" | awk '{print $1}')"
export FESEN_NETD_SHA256

pnpm -C "$desk" install --frozen-lockfile
"${build[@]}"
app="$desk/src-tauri/target/$t/$profile/bundle/macos/Fesen.app"
mkdir -p "$app/Contents/Helpers" "$app/Contents/Resources"
cp "$helper" "$app/Contents/Helpers/fesen-netd"
cp -R "$desk/native/macos/zh-Hans.lproj" "$desk/native/macos/en.lproj" "$app/Contents/Resources/"
plutil -replace LSHasLocalizedDisplayName -bool true "$app/Contents/Info.plist"
menu_bundle="$app/Contents/Helpers/FesenMenu.app"
menu_contents="$menu_bundle/Contents"
mkdir -p "$menu_contents/MacOS" "$menu_contents/Resources"
cp -R "$desk/native/macos/zh-Hans.lproj" "$desk/native/macos/en.lproj" "$menu_contents/Resources/"
cp "$app/Contents/Info.plist" "$menu_contents/Info.plist"
plutil -replace CFBundleExecutable -string fesen-menu "$menu_contents/Info.plist"
plutil -replace CFBundleIdentifier -string io.fesen.client.menu "$menu_contents/Info.plist"
plutil -replace LSUIElement -bool true "$menu_contents/Info.plist"
plutil -replace NSSupportsAutomaticTermination -bool false "$menu_contents/Info.plist"
plutil -remove CFBundleURLTypes "$menu_contents/Info.plist" 2>/dev/null || true
plutil -remove CFBundleIconFile "$menu_contents/Info.plist" 2>/dev/null || true
swiftc -target arm64-apple-macos15.0 -swift-version 5 -O -module-name FesenMenu \
  "$desk/native/macos/AppLaunch.swift" \
  "$desk/native/macos/Accessory.swift" "$desk/native/macos/MenuBarPreference.swift" "$desk/native/macos/Menu.swift" \
  -o "$menu_contents/MacOS/fesen-menu"

"${sign[@]}" --identifier io.fesen.client "$menu_bundle"
"${sign[@]}" "$app"
[[ "$(shasum -a 256 "$app/Contents/Helpers/fesen-netd" | awk '{print $1}')" == "$FESEN_NETD_SHA256" ]] || {
  echo "网络组件签名后哈希不一致" >&2; exit 1
}
codesign --verify --deep --strict "$app"
signature=$(codesign --display --verbose=2 "$app" 2>&1)
[[ "$signature" == *$'\nIdentifier=io.fesen.client\n'* ]] || { echo "签名标识与应用标识不一致" >&2; exit 1; }

for bin in \
  "$app/Contents/MacOS/fesen" \
  "$menu_bundle/Contents/MacOS/fesen-menu" \
  "$app/Contents/Helpers/fesen-netd"; do
  libs="$(otool -L "$bin")"
  if grep -q '@rpath/libswift' <<< "$libs"; then
    echo "存在未解析的 @rpath/libswift 依赖: $bin" >&2
    exit 1
  fi
  minos="$(otool -l "$bin" | awk '$1 == "minos" { print $2; exit }')"
  if [[ ! "$minos" =~ ^[0-9]+(\.[0-9]+)*$ ]] || [[ "${minos%%.*}" -lt 15 ]]; then
    echo "macOS 最低系统版本不匹配 ($minos < 15.0): $bin" >&2
    exit 1
  fi
done

out_bundle="$root/target/$profile/bundle/macos"
mkdir -p "$out_bundle"
rm -rf "$out_bundle/Fesen.app"
cp -R "$app" "$out_bundle/Fesen.app"

if $install_app; then
  killall fesen fesen-menu 2>/dev/null || true
  rm -rf /Applications/Fesen.app
  cp -R "$out_bundle/Fesen.app" /Applications/Fesen.app
fi

printf '%s\n' "$out_bundle/Fesen.app"
