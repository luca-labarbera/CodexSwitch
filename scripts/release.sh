#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
: "${APP_IDENTITY:?Developer ID Application required}" "${INSTALLER_IDENTITY:?Developer ID Installer required}"
[[ "$APP_IDENTITY" == "Developer ID Application: Luca La Barbera (JT996WNDS7)" ]]
[[ "$INSTALLER_IDENTITY" == "Developer ID Installer: Luca La Barbera (JT996WNDS7)" ]]
work=$(mktemp -d "$PWD/target/package.XXXXXX")
trap 'rm -r "$work"' EXIT
mkdir -p "$work/root/Applications" "$work/resources" "$work/image"
APP_OUT="$work/root/Applications/Codex Switch.app" ./scripts/build-macos.sh
cp packaging/*.html "$work/resources/"
pkgbuild --analyze --root "$work/root" "$work/apps.plist"
plutil -replace 0.BundleIsRelocatable -bool NO "$work/apps.plist"
pkgbuild --root "$work/root" --identifier io.github.codexswitch.app --version 1.0.11 --install-location / --component-plist "$work/apps.plist" "$work/payload.pkg"
pkg='Codex-Switch-1.0.11-arm64.pkg'
dmg='Codex-Switch-1.0.11-arm64.dmg'
productbuild --distribution packaging/distribution.xml --resources "$work/resources" --package-path "$work" --sign "$INSTALLER_IDENTITY" --timestamp "$work/image/$pkg"
pkgutil --check-signature "$work/image/$pkg"
cp "$work/image/$pkg" dist/
cp packaging/Start.txt "$work/image/Start Here.txt"
hdiutil create -quiet -volname 'Codex Switch' -fs HFS+ -format UDZO -srcfolder "$work/image" "$work/$dmg"
codesign --timestamp --sign "$APP_IDENTITY" "$work/$dmg"
codesign --verify --strict "$work/$dmg"
mv "$work/$dmg" dist/
