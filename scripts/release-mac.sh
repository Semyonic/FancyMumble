#!/bin/bash
# Build the Mac app (Apple Silicon) for the pushed commit and add it to the
# release that GitHub makes of it.  Run it right after the push: it builds while
# GitHub does, and uploads once the release is out.
#
#   scripts/release-mac.sh
#
# Needs ~/.tauri/fancymumble (update key and code signing certificate) and their
# passwords in the login keychain.  Losing the update key means that installed
# apps accept no further update; another certificate means that macOS asks
# everybody for the microphone again.
set -euo pipefail
cd "$(dirname "$0")/.."

repo=Semyonic/FancyMumble
keys=~/.tauri/fancymumble
identity=2A84114FE313158F7946AB4F95D90B89A1C14F44
# Python installs an `xattr` that breaks bundling.
export PATH="/usr/bin:/bin:$PATH" CMAKE_POLICY_VERSION_MINIMUM=3.5

fail() { echo "error: $*" >&2; exit 1; }
password() { security find-generic-password -a fancymumble -s "$1" -w; }

[ "$(uname -m)" = arm64 ] || fail "needs an Apple Silicon Mac"
[ -z "$(git status --porcelain)" ] || fail "commit your changes first"
commit=$(git rev-parse HEAD)
[ "$(jq -r .plugins.updater.pubkey crates/mumble-tauri/tauri.conf.json)" = "$(cat "$keys/updater.key.pub")" ] ||
  fail "apps would refuse this update: $keys does not belong to the key in tauri.conf.json"

run=
for _ in {1..10}; do # it takes a moment to show up after the push
  run=$(gh run list -R $repo --workflow windows-installer.yml --commit "$commit" -L 1 --json databaseId,number -q '.[] | "\(.databaseId) \(.number)"')
  [ -z "$run" ] || break
  sleep 3
done
[ -n "$run" ] || fail "GitHub does not build $commit, is it pushed?"
read -r run_id number <<<"$run"
version=$(jq -r .version crates/mumble-tauri/tauri.conf.json | cut -d. -f1,2).$number
echo "== FancyMumble $version for Mac, commit ${commit:0:8}"

work=$(mktemp -d)
keychain="$work/signing.keychain-db"
search_list=$(security list-keychains -d user | tr -d '"')
restore() {
  # shellcheck disable=SC2086
  security list-keychains -d user -s $search_list
  security delete-keychain "$keychain" 2>/dev/null || true
  rm -r "$work"
}
trap restore EXIT
keychain_password=$(openssl rand -hex 16)
security create-keychain -p "$keychain_password" "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$keys/codesign.p12" -k "$keychain" -P "$(password 'FancyMumble code signing')" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
# codesign only finds an untrusted certificate through the search list.
# shellcheck disable=SC2086
security list-keychains -d user -s "$keychain" $search_list

# Not by the build script of the app, which hangs when CARGO_TARGET_DIR is set.
(cd crates/signal-bridge && env -u CARGO_TARGET_DIR cargo build --release)
mkdir -p crates/mumble-tauri/signal-bridge
cp crates/signal-bridge/target/release/libsignal_bridge.dylib crates/mumble-tauri/signal-bridge/

target=${CARGO_TARGET_DIR:-$PWD/target}
(
  cd crates/mumble-tauri
  TAURI_SIGNING_PRIVATE_KEY=$(cat "$keys/updater.key") \
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD=$(password 'FancyMumble updater key') \
  SKIP_SIGNAL_BRIDGE=1 CARGO_TARGET_DIR=$target \
    cargo tauri build --bundles app --config \
    "{\"version\":\"$version\",\"bundle\":{\"createUpdaterArtifacts\":true,\"macOS\":{\"signingIdentity\":\"$identity\"}}}"
)

app="$target/release/bundle/macos/FancyMumble.app"
codesign --verify --deep --strict "$app"
codesign --verify -R "=identifier \"com.fancymumble.app\" and certificate leaf = H\"$identity\"" "$app"
[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")" = "$version" ] || fail "wrong version in the app"
file="FancyMumble_${version}_aarch64.app.tar.gz"
cp "$app.tar.gz" "$work/$file"
jq -n --arg version "$version" --arg notes "$(git log -1 --format=%s)" --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --arg url "https://github.com/$repo/releases/download/v$version/$file" --arg signature "$(cat "$app.tar.gz.sig")" \
  '{version: $version, notes: $notes, pub_date: $date, platforms: {"darwin-aarch64": {url: $url, signature: $signature}}}' \
  > "$work/latest-mac.json"

echo "== built, waiting for the tests and the Windows build on GitHub"
gh run watch "$run_id" -R $repo --interval 15 --exit-status >/dev/null || fail "the build on GitHub failed, nothing was uploaded"
[ "$(gh release view "v$version" -R $repo --json targetCommitish -q .targetCommitish)" = "$commit" ] || fail "v$version is not this commit"
# The list last: apps must not be sent to a file that is not there yet.
gh release upload "v$version" "$work/$file" -R $repo
gh release upload "v$version" "$work/latest-mac.json" -R $repo
echo "== published: https://github.com/$repo/releases/tag/v$version"
