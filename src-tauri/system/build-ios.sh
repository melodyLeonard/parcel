#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${APPLE_DEVELOPMENT_TEAM:?Set the Apple signing team}"
[[ "$APPLE_DEVELOPMENT_TEAM" =~ ^[A-Z0-9]{10}$ ]]
if [[ ! -d src-tauri/gen/apple ]]; then cargo tauri ios init --ci; fi
sed "s/\$(APPLE_DEVELOPMENT_TEAM)/$APPLE_DEVELOPMENT_TEAM/g" src-tauri/ios.yml > src-tauri/gen/apple/project.yml
(cd src-tauri/gen/apple && xcodegen generate --spec project.yml)
cargo tauri ios build "$@"
