#!/bin/bash
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd -P)
archive=${1:?Usage: archive-mac.sh Parcel.xcarchive build-number}
build=${2:?Missing build number}
identity=${PARCEL_SIGNING_IDENTITY:?Set an Apple Development signing identity}
[[ "$build" =~ ^[1-9][0-9]*$ && "$archive" == *.xcarchive && ! -e "$archive" ]]
(
    cd "$src/../.."
    symbols=()
    for crate in parcel-app parcel-core parcel-torrent parcel-network; do
        symbols+=(--config "profile.release.package.$crate.debug=\"line-tables-only\"")
    done
    MACOSX_DEPLOYMENT_TARGET=12.3 cargo tauri build --ci --no-sign --bundles app \
        --target universal-apple-darwin -- --locked "${symbols[@]}"
)
input="$src/../../target/universal-apple-darwin/release/bundle/macos/Parcel.app"
app="$archive/Products/Applications/Parcel.app"
mkdir -p "$archive/Products/Applications"
ditto "$input" "$app"
plist="$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$build" "$plist"
plutil -replace CFBundleSupportedPlatforms -json '["MacOSX"]' "$plist"
plutil -replace LSApplicationCategoryType -string public.app-category.utilities "$plist"
cp "$src/../PrivacyInfo.xcprivacy" "$app/Contents/Resources/"
export PARCEL_DSYMS="$archive/dSYMs"
mkdir "$PARCEL_DSYMS"
xcrun dsymutil "$app/Contents/MacOS/$(plutil -extract CFBundleExecutable raw "$plist")" -o "$PARCEL_DSYMS/Parcel.app.dSYM"
bash "$src/Controls/build-macos.sh" embed "$app" "$identity"
bash "$src/MacShare/build.sh" "$app/Contents/PlugIns" "$identity" "" "$build"
for ext in "$app"/Contents/PlugIns/*.appex; do
    test "$(basename "$ext" .appex)" = "$(plutil -extract CFBundleExecutable raw "$ext/Contents/Info.plist")"
done
codesign --force --options runtime --sign "$identity" --entitlements "$src/MacStore.entitlements" "$app"
codesign --verify --strict --deep "$app"
team=$(codesign -dv "$app" 2>&1 | sed -n 's/^TeamIdentifier=//p')
[[ "$team" =~ ^[A-Z0-9]{10}$ ]]
python3 - "$archive" "$team" "$identity" <<'PY'
import datetime, pathlib, plistlib, subprocess, sys

archive = pathlib.Path(sys.argv[1])
app = pathlib.Path("Applications/Parcel.app")
contents = archive / "Products" / app / "Contents"
info = plistlib.loads((contents / "Info.plist").read_bytes())
binary = contents / "MacOS" / info["CFBundleExecutable"]
archs = subprocess.check_output(["lipo", "-archs", binary], text=True).split()
props = {k: info[k] for k in ("CFBundleIdentifier", "CFBundleShortVersionString", "CFBundleVersion")}
props.update(ApplicationPath=str(app), Architectures=archs, Team=sys.argv[2], SigningIdentity=sys.argv[3])
now = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)
meta = dict(ArchiveVersion=2, CreationDate=now, Name="Parcel", SchemeName="Parcel", ApplicationProperties=props)
(archive / "Info.plist").write_bytes(plistlib.dumps(meta))
PY
