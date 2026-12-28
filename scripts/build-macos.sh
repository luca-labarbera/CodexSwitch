#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -m)" == arm64 ]] || { echo "Build on an Apple silicon Mac." >&2; exit 1; }
npm --prefix ui run build
cargo build --release --locked -j 4
mkdir -p dist
work=$(mktemp -d "$PWD/target/icon.XXXXXX")
trap 'rm -r "$work"' EXIT
icons="$work/AppIcon.iconset"
mkdir -p "$icons"
for n in 16 32 128 256 512;do
 sips -s format png -z "$n" "$n" assets/Icon.png --out "$icons/icon_${n}x${n}.png" >/dev/null
 sips -s format png -z "$((2*n))" "$((2*n))" assets/Icon.png --out "$icons/icon_${n}x${n}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$work/AppIcon.icns"
app="$work/Codex Switch.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
ditto ui/dist "$app/Contents/Resources/ui"
cp packaging/Info.plist "$app/Contents/"
cp "$work/AppIcon.icns" LICENSE NOTICE.md "$app/Contents/Resources/"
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
