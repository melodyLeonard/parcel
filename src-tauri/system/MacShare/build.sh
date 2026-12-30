#!/bin/sh
set -eu
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh output-directory [identity [team-id]]}
identity=${2:--}
team=${3:-}
mkdir -p "$out"
work=$(mktemp -d "$out/.MacShare.XXXXXX")
trap 'rm -rf "$work"' EXIT
name=dev.parcel.transfer.share.appex
bundle="$work/$name"
contents="$bundle/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
cp "$src/Info.plist" "$contents/Info.plist"
cp "$src/Share.entitlements" "$work/Share.entitlements"
cp "$src/../../icons/icon.icns" "$contents/Resources/"
version=$(plutil -extract version raw -o - "$src/../../tauri.conf.json")
plutil -insert CFBundleShortVersionString -string "$version" "$contents/Info.plist"
plutil -insert CFBundleVersion -string "$version" "$contents/Info.plist"

if [ -n "$team" ] && [ "$identity" != "-" ]; then
    case "$team" in *[!A-Z0-9]*) echo "Invalid team ID" >&2; exit 1 ;; esac
    group="$team.dev.parcel.transfer.shared"
    plutil -insert ParcelShareGroup -string "$group" "$contents/Info.plist"
    plutil -insert 'com\.apple\.security\.application-groups' -json "[\"$group\"]" "$work/Share.entitlements"
fi

for arch in arm64 x86_64; do
    xcrun --sdk macosx swiftc -target "$arch-apple-macosx12.3" -O -application-extension \
        -parse-as-library -module-name ParcelShare -Xlinker -application_extension \
        -Xlinker -e -Xlinker _NSExtensionMain \
        "$src"/*.swift -o "$work/$arch"
done
xcrun lipo -create "$work/arm64" "$work/x86_64" -output "$contents/MacOS/ParcelShare"
codesign --force --sign "$identity" --options runtime --entitlements "$work/Share.entitlements" "$bundle"
codesign --verify --strict "$bundle"
rm -rf "$out/$name"
mv "$bundle" "$out/$name"
