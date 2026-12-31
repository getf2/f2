#!/bin/bash
# Once, on your own Mac: makes what a job needs to release F2, and saves it as
# secrets in Lunchbox (lunchboxci.com), where nobody can read it again.
#
#   ./scripts/release-keys.sh [owner/repo]
#
# CERTIFICATE     a new Developer ID certificate, with its key
# SPARKLE_KEY     the key updates are signed with, from your keychain
# APPLE_ID        for Apple's notary, with an app-specific password
# APPLE_PASSWORD
set -euo pipefail
cd "$(dirname "$0")/.."

REPO=${1:-getf2/f2}
TEAM=FTASJZ6Z7N
LOGIN="$HOME/Library/Keychains/login.keychain-db"
# (The one of macOS: what Homebrew's writes, the keychain can't read.)
openssl() { /usr/bin/openssl "$@"; }
step() { printf '\n\033[1m%s\033[0m\n' "$*"; }

command -v lunchbox >/dev/null || { echo "first: curl -fsSL https://lunchboxci.com/api/cli | sh"; exit 1; }
# (Now, and not after you've made a certificate.)
lunchbox secret list --repo "$REPO" >/dev/null

umask 077
DIR=$(mktemp -d)
trap 'rm -rf "$DIR"' EXIT

step "1. A certificate"
# (One folder for both: macOS asks once whether a terminal may use it.)
FOLDER=${FOLDER:-$HOME/Downloads}
REQUEST="$FOLDER/F2.certSigningRequest"
openssl req -new -newkey rsa:2048 -nodes -keyout "$DIR/key.pem" -out "$REQUEST" -subj "/CN=F2 releases" 2>/dev/null
openssl pkey -in "$DIR/key.pem" -pubout > "$DIR/mine.pem"
echo "On the page that opens, choose Developer ID Application, and G2 Sub-CA."
echo "Give it F2.certSigningRequest from your Downloads, and download what you get."
open "https://developer.apple.com/account/resources/certificates/add"
echo "Waiting for it in your Downloads…"
CERTIFICATE=""
while [ -z "$CERTIFICATE" ]; do
    sleep 1
    for FILE in "$FOLDER"/*.cer; do
        # (By its key: whatever it's called, it's the one for this request.)
        if openssl x509 -inform der -in "$FILE" -noout -pubkey 2>/dev/null | cmp -s - "$DIR/mine.pem"; then
            CERTIFICATE=$FILE
        fi
    done
done
openssl x509 -inform der -in "$CERTIFICATE" -out "$DIR/certificate.pem"
if ! openssl x509 -in "$DIR/certificate.pem" -noout -checkend 31536000 >/dev/null; then
    echo "That one is over within a year: Apple made it with the old Sub-CA."
    echo "Revoke it on that page, and run this again with G2 Sub-CA."
    exit 1
fi
# (With Apple's own between it and the root, which a new Mac doesn't have.)
curl -fsS -o "$DIR/apple.cer" https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer
openssl x509 -inform der -in "$DIR/apple.cer" -out "$DIR/apple.pem"
openssl pkcs12 -export -inkey "$DIR/key.pem" -in "$DIR/certificate.pem" -certfile "$DIR/apple.pem" \
    -name "F2 releases" -out "$DIR/certificate.p12" -passout pass:f2
base64 < "$DIR/certificate.p12" > "$DIR/CERTIFICATE"
# (In your keychain too, for releases from this Mac: the ones there now
# are over on 1 February 2027.)
security import "$DIR/certificate.p12" -k "$LOGIN" -P f2 -T /usr/bin/codesign >/dev/null
rm -f "$REQUEST"
echo "Good until $(openssl x509 -in "$DIR/certificate.pem" -noout -enddate | cut -d= -f2). It's in your keychain too."

step "2. Sparkle's key"
KEYS="$(./scripts/sparkle.sh)/bin/generate_keys"
echo "Your Mac asks whether generate_keys may read it: allow it."
"$KEYS" -x "$DIR/SPARKLE_KEY" >/dev/null
# (Every F2 out there only takes updates signed with this one.)
PUBLIC=${PUBLIC_KEY:-499BLEWX92dHiOuZWcW/0Ba6/CER2jDBwrORbufu4FU=}
[ "$("$KEYS" -p)" = "$PUBLIC" ] || { echo "that isn't the key F2 has: nothing is saved"; exit 1; }
echo "It's the one that F2 has."

step "3. Apple's notary"
echo "Make an app-specific password called F2 releases, under Sign-In and Security."
open "https://account.apple.com/account/manage"
while true; do
    read -rp "Your Apple ID: " ID
    read -rsp "The app-specific password (it isn't shown): " SECRET
    echo
    if xcrun notarytool history --apple-id "$ID" --password "$SECRET" --team-id "$TEAM" >/dev/null 2>&1; then break; fi
    echo "Apple doesn't take that. Once more:"
done
printf %s "$ID" > "$DIR/APPLE_ID"
printf %s "$SECRET" > "$DIR/APPLE_PASSWORD"

step "4. Into Lunchbox"
echo "Say yes to all four on the page Agents."
for NAME in CERTIFICATE SPARKLE_KEY APPLE_ID APPLE_PASSWORD; do
    lunchbox secret set "$NAME" --repo "$REPO" --file "$DIR/$NAME" &
    SAVES="${SAVES:-} $!"
done
for SAVE in $SAVES; do wait "$SAVE"; done
step "Done. Nothing of it is left on this Mac but the certificate in your keychain."
