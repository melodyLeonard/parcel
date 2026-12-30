#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
identity=${PARCEL_SIGNING_IDENTITY:--}
team=${APPLE_DEVELOPMENT_TEAM:-}
cargo tauri build --bundles app --ci
app=target/release/bundle/macos/Parcel.app
bash src-tauri/system/Controls/build-macos.sh embed "$app" "$identity"
bash src-tauri/system/MacShare/build.sh "$app/Contents/PlugIns" "$identity" "$team"
file=$(mktemp)
trap 'rm -f "$file"' EXIT
plutil -create xml1 "$file"
plutil -insert 'com\.apple\.security\.device\.camera' -bool YES "$file"
if [[ -n $team && $identity != "-" ]]; then
    [[ $team =~ ^[A-Z0-9]{10}$ ]]
    plutil -insert 'com\.apple\.security\.application-groups' -json "[\"$team.dev.parcel.transfer.shared\"]" "$file"
fi
codesign --force --options runtime --sign "$identity" --entitlements "$file" "$app"
codesign --verify --strict --deep "$app"
