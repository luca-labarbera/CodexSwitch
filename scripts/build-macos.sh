#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -m)" == arm64 ]] || { echo "Build on an Apple silicon Mac." >&2; exit 1; }
npm --prefix ui run build
cargo build --release --locked -j 4
mkdir -p dist
work=$(mktemp -d "$PWD/target/icon.XXXXXX")
trap 'rm -r "$work"' EXIT
# Let macOS mask the original artwork once, including on the Dock and in Spotlight.
mkdir -p "$work/Switch.icon/Assets" "$work/compiled"
cp packaging/icon.json "$work/Switch.icon/"
cp assets/Icon.png "$work/Switch.icon/Assets/"
xcrun actool "$work/Switch.icon" --compile "$work/compiled" --platform macosx \
  --minimum-deployment-target 13.0 --app-icon Switch \
  --output-partial-info-plist "$work/icon.plist" --output-format human-readable-text
app="$work/Codex Switch.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
ditto ui/dist "$app/Contents/Resources/ui"
cp packaging/Info.plist "$app/Contents/"
for key in CFBundleIconFile CFBundleIconName; do
  plutil -insert "$key" -string "$(plutil -extract "$key" raw "$work/icon.plist")" "$app/Contents/Info.plist"
done
cp "$work/compiled/Switch.icns" "$work/compiled/Assets.car" LICENSE NOTICE.md "$app/Contents/Resources/"
cp target/release/codex-switch "$app/Contents/MacOS/CodexSwitch"
chmod 755 "$app/Contents/MacOS/CodexSwitch"
plutil -lint "$app/Contents/Info.plist"
if [[ -n "${APP_IDENTITY:-}" ]];then
 codesign --force --options runtime --timestamp --sign "$APP_IDENTITY" "$app"
else
 codesign --force --sign - "$app"
fi
codesign --verify --strict --deep "$app"
out="${APP_OUT:-$PWD/target/Codex Switch.app}"
if [[ -d "$out" ]]; then mv "$out" "$work/previous"; fi
mv "$app" "$out"
