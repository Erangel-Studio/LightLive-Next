#!/usr/bin/env bash
# Verify the app exactly as it will be archived. This is a read-only gate:
# never repair or replace an existing signature, and never launch the app.
set -euo pipefail

app="${1:?Usage: verify-macos-bundle.sh APP_PATH EXPECTED_VERSION [adhoc|certificate]}"
expected_version="${2:?Expected release version is required}"
signature_kind="${3:?Expected signature kind (adhoc or certificate) is required}"
case "$signature_kind" in adhoc|certificate) ;; *) echo "::error::Invalid signature kind" >&2; exit 1 ;; esac

source_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
plist="$app/Contents/Info.plist"
source_plist="$source_dir/Info.plist"
expected_entitlements="$source_dir/Entitlements.plist"
identifier="studio.erangel.lightlive"

fail() { echo "::error::$*" >&2; exit 1; }
plist_value() { /usr/libexec/PlistBuddy -c "Print :$2" "$1"; }

test -d "$app" || fail "App bundle missing: $app"
plutil -lint "$plist" "$source_plist" "$expected_entitlements"

test "$(plist_value "$plist" CFBundleIdentifier)" = "$identifier" || fail "Unexpected CFBundleIdentifier"
test "$(plist_value "$plist" CFBundleShortVersionString)" = "$expected_version" || fail "Unexpected bundle version"
exe="$(plist_value "$plist" CFBundleExecutable)"
case "$exe" in ""|*/*|.|..) fail "Invalid bundle executable name" ;; esac
test -x "$app/Contents/MacOS/$exe" || fail "Bundle executable missing"
for key in NSMicrophoneUsageDescription NSAudioCaptureUsageDescription; do
    value="$(plist_value "$plist" "$key")"
    expected="$(plist_value "$source_plist" "$key")"
    test -n "$expected" && test "$value" = "$expected" || fail "Missing or unexpected signed Info.plist usage description: $key"
done

# Verify the signature (including the sealed Info.plist and nested binaries)
# BEFORE inspecting the signature metadata. An invalid existing certificate
# signature must not fall through to an ad-hoc re-sign.
codesign --verify --deep --strict --verbose=2 "$app"
metadata="$(codesign -d --verbose=4 "$app" 2>&1)"
grep -Fxq "Identifier=$identifier" <<< "$metadata" || fail "Code signature identifier does not match bundle"
grep -Eq '^Info.plist entries=[1-9][0-9]*$' <<< "$metadata" || fail "Info.plist not bound to code signature"
grep -Eq '^CodeDirectory .*flags=.*runtime' <<< "$metadata" || fail "Hardened runtime not enabled"

if [[ "$signature_kind" == "adhoc" ]]; then
    grep -Fxq 'Signature=adhoc' <<< "$metadata" || fail "Expected explicit ad-hoc signature"
    echo "::warning::Ad-hoc signed app is not Developer ID signed/notarized; Gatekeeper may require explicit user approval"
else
    if grep -Fxq 'Signature=adhoc' <<< "$metadata"; then
        fail "Configured certificate signing unexpectedly fell back to ad-hoc"
    fi
    grep -Eq '^Authority=.+$' <<< "$metadata" || fail "Expected certificate-backed signature"
fi

entitlements="$(mktemp -t lightlive-entitlements)"
trap 'rm -f -- "$entitlements"' EXIT
# Recent codesign emits a human-readable dictionary by default; force XML.
# The colon form supports older macOS toolchains.
if ! codesign -d --xml --entitlements - "$app" > "$entitlements"; then
    codesign -d --entitlements :- "$app" > "$entitlements"
fi
plutil -lint "$entitlements"
test "$(plist_value "$entitlements" 'com.apple.security.device.audio-input')" = "true" || fail "Signed audio-input entitlement is missing or false"
test "$(plist_value "$expected_entitlements" 'com.apple.security.device.audio-input')" = "true" || fail "Source audio-input entitlement is missing or false"

echo "Verified $identifier $expected_version ($signature_kind), sealed Info.plist and microphone entitlement"
