#!/bin/bash
set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd -P)
swift=$(xcrun --sdk macosx --find swiftc)
toolchain=${swift%/usr/bin/swiftc}
sdk=$(xcrun --sdk macosx --show-sdk-path)
flags=(-sdk "$sdk" -parse-as-library -O -whole-module-optimization -swift-version 5)

if [[ ${1:-} == host ]]; then
    arch=${CARGO_CFG_TARGET_ARCH:?}
    object="${OUT_DIR:?}/OpenParcelIntent.o"
    "$swift" "${flags[@]}" -target "${arch/aarch64/arm64}-apple-macos12.3" \
        -module-name Parcel -c "$src/OpenParcelIntent.swift" -o "$object"
    echo "cargo:rerun-if-changed=$src/OpenParcelIntent.swift"
    echo "cargo:rerun-if-changed=$src/build-macos.sh"
    for arg in "$object" "-L$toolchain/usr/lib/swift/macosx" -L/usr/lib/swift -Wl,-rpath,/usr/lib/swift -Wl,-weak_framework,AppIntents; do
        echo "cargo:rustc-link-arg-bin=parcel-app=$arg"
    done
    exit 0
fi

if [[ ${1:-} != embed || ! -f ${2:-}/Contents/Info.plist ]]; then
    echo "Usage: $0 host | embed Parcel.app [signing-identity]" >&2
    exit 2
fi

app=$(cd "$2/Contents" && pwd -P)
property() { plutil -extract "$1" raw "$app/Info.plist"; }
host="$app/MacOS/$(property CFBundleExecutable)"
if ! LC_ALL=C grep -aqF OpenParcelIntent "$host"; then
    echo "Rebuild Parcel with the OpenParcelIntent host object before embedding controls." >&2
    exit 1
fi
bundle=$(property CFBundleIdentifier)
archs=$(xcrun lipo -archs "$host")
xcode=$(xcodebuild -version | awk '/Build version/{ print $3 }')
tmp=$(mktemp -d "${TMPDIR:-/tmp}/parcel-controls.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
ext="$tmp/ParcelControls.appex/Contents"
mkdir -p "$tmp/Resources" "$ext/MacOS" "$ext/Resources"
echo '["AppEnum","AppIntent"]' > "$tmp/protocols.json"
flags+=(-Xfrontend -const-gather-protocols-file -Xfrontend "$tmp/protocols.json")

extract() {
    local module=$1 version=$2 identifier=$3 binary=$4 output=$5
    shift 5
    printf '%s\n' "$@" > "$tmp/files"
    echo "$tmp/$module.swiftconstvalues" > "$tmp/values"
    xcrun appintentsmetadataprocessor --toolchain-dir "$toolchain" --module-name "$module" \
        --sdk-root "$sdk" --xcode-version "$xcode" --platform-family macOS \
        --deployment-target "$version" --target-triple "${archs%% *}-apple-macos$version" \
        --bundle-identifier "$identifier" --binary-file "$binary" --output "$output" \
        --source-file-list "$tmp/files" --swift-const-vals-list "$tmp/values" \
        --compile-time-extraction --deployment-aware-processing --no-app-shortcuts-localization
    plutil -extract actions.OpenParcelIntent.openAppWhenRun raw \
        "$output/Metadata.appintents/extract.actionsdata" | grep -qx true
}

intent="$src/OpenParcelIntent.swift"
"$swift" "${flags[@]}" -target "${archs%% *}-apple-macos12.3" -module-name Parcel \
    -emit-const-values-path "$tmp/Parcel.swiftconstvalues" -c "$intent" -o "$tmp/intent.o"
extract Parcel 12.3 "$bundle" "$host" "$tmp/Resources" "$intent"

slices=()
for arch in $archs; do
    "$swift" "${flags[@]}" -target "$arch-apple-macos26.0" -module-name ParcelControls \
        -application-extension -gline-tables-only -c \
        -emit-const-values-path "$tmp/ParcelControls.swiftconstvalues" \
        "$intent" "$src/ParcelControls.swift" -o "$tmp/$arch.o"
    "$swift" -sdk "$sdk" -target "$arch-apple-macos26.0" -application-extension \
        -Xlinker -e -Xlinker _NSExtensionMain "$tmp/$arch.o" -o "$tmp/$arch"
    slices+=("$tmp/$arch")
done
xcrun lipo -create "${slices[@]}" -output "$ext/MacOS/ParcelControls"
if [[ -n ${PARCEL_DSYMS:-} ]]; then
    xcrun dsymutil "$ext/MacOS/ParcelControls" -o "$PARCEL_DSYMS/ParcelControls.appex.dSYM"
fi
extract ParcelControls 26.0 "$bundle.controls" "$ext/MacOS/ParcelControls" \
    "$ext/Resources" "$intent" "$src/ParcelControls.swift"

plist="$ext/Info.plist"
cp "$src/Info.plist" "$plist"
plutil -replace CFBundleExecutable -string ParcelControls "$plist"
plutil -replace CFBundleName -string ParcelControls "$plist"
plutil -replace CFBundleIdentifier -string "$bundle.controls" "$plist"
plutil -replace CFBundleVersion -string "$(property CFBundleVersion)" "$plist"
plutil -replace CFBundleShortVersionString -string "$(property CFBundleShortVersionString)" "$plist"
plutil -insert LSMinimumSystemVersion -string 26.0 "$plist"
plutil -insert CFBundleSupportedPlatforms -json '["MacOSX"]' "$plist"

codesign --force --options runtime --entitlements "$src/Controls.entitlements" \
    --sign "${3:--}" "$tmp/ParcelControls.appex"
mkdir -p "$app/Resources" "$app/PlugIns"
ditto "$tmp/Resources/Metadata.appintents" "$app/Resources/Metadata.appintents"
ditto "$tmp/ParcelControls.appex" "$app/PlugIns/ParcelControls.appex"
codesign --verify --strict "$app/PlugIns/ParcelControls.appex"
