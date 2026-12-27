#!/usr/bin/env bash
set -e
keychain="$RUNNER_TEMP/flick-signing.keychain-db"
keychain_password=$(uuidgen)
printf '%s' "$MACOS_CERTIFICATE_P12" | base64 --decode > "$RUNNER_TEMP/certificate.p12"
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$RUNNER_TEMP/certificate.p12" -k "$keychain" -f pkcs12 \
  -P "$MACOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign -T /usr/bin/security
rm -f "$RUNNER_TEMP/certificate.p12"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" "$keychain" > /dev/null
# shellcheck disable=SC2046 # one existing keychain per word, as in package-macos.yml
security list-keychains -d user -s "$keychain" $(security list-keychains -d user | tr -d '"')
echo "FLICK_CODESIGN_KEYCHAIN=$keychain" >> "$GITHUB_ENV"
