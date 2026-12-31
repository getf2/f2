#!/bin/sh
# For a release made by a job (.lunchbox/workflows/release.yml): takes the
# certificate, Sparkle's key and the notary's sign-in out of the job's
# secrets, and puts them in a keychain, where release-macos.sh finds them.
# (scripts/release-keys.sh makes and saves those secrets. The machine, with
# this keychain, is deleted after the job.)
set -eu
cd "$(dirname "$0")/.."

for NAME in CERTIFICATE SPARKLE_KEY APPLE_ID APPLE_PASSWORD; do
    eval "[ -n \"\${$NAME:-}\" ]" || { echo "there's no secret $NAME: run scripts/release-keys.sh"; exit 1; }
done

umask 077
DIR=$(mktemp -d)
trap 'rm -rf "$DIR"' EXIT
KEYCHAIN="$HOME/Library/Keychains/release.keychain-db"
PASSWORD=$(uuidgen)
security create-keychain -p "$PASSWORD" "$KEYCHAIN"
# (Never locked by itself: a release takes longer than its five minutes.)
security set-keychain-settings "$KEYCHAIN"
security unlock-keychain -p "$PASSWORD" "$KEYCHAIN"
security list-keychains -d user -s "$KEYCHAIN" login.keychain-db
security default-keychain -d user -s "$KEYCHAIN"

# (Its password says nothing: the whole file is the secret.)
printf %s "$CERTIFICATE" | base64 -d > "$DIR/certificate.p12"
security import "$DIR/certificate.p12" -k "$KEYCHAIN" -P f2 -T /usr/bin/codesign >/dev/null
# (Apple's own, between a certificate and the root: a new Mac has neither,
# the one until 2027 nor the one after it.)
for CA in DeveloperIDCA DeveloperIDG2CA; do
    curl -fsS -o "$DIR/$CA.cer" "https://www.apple.com/certificateauthority/$CA.cer"
    security import "$DIR/$CA.cer" -k "$KEYCHAIN" >/dev/null 2>&1 || true
done
# (So that codesign uses it without a dialog.)
security set-key-partition-list -S apple-tool:,apple: -s -k "$PASSWORD" "$KEYCHAIN" >/dev/null

printf %s "$SPARKLE_KEY" > "$DIR/sparkle"
"$(./scripts/sparkle.sh)/bin/generate_keys" -f "$DIR/sparkle" >/dev/null

xcrun notarytool store-credentials "${NOTARY_PROFILE:-F2APP}" \
    --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id FTASJZ6Z7N ${NOTARY_FLAGS:-} >/dev/null
echo "signs as: $(security find-identity -v -p codesigning "$KEYCHAIN" | sed -n 's/.*"\(.*\)".*/\1/p' | head -1)"
