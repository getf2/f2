#!/bin/sh
# Puts a release that's a draft on GitHub (.lunchbox/workflows/release.yml
# made it) where people get it: the very same files, into the f2-updates R2
# bucket, which https://download.getf2.com serves. The DMG as
# F2-<version>.dmg and as F2.dmg (the latest), and only then appcast.xml,
# which every F2 checks once a day: until that one, nobody gets anything.
# After it there's no way back, but a newer version.
#
#   ./scripts/publish-draft.sh <version> [--check]
#
# With --check it looks at everything, and puts nothing online.
#
# It's for a job (.lunchbox/workflows/publish.yml), on Linux: gh signed in,
# and in R2_KEY and R2_SECRET a key of Cloudflare's for only that bucket (R2 >
# Manage API tokens: Object Read & Write, only f2-updates).
set -eu
cd "$(dirname "$0")/.."
REPO=$PWD

VERSION=${1:-}
VERSION=${VERSION#v}
CHECK=""
[ "${2:-}" = "--check" ] && CHECK=1
BASE_URL=${BASE_URL:-https://download.getf2.com}
R2_BUCKET=${R2_BUCKET:-f2-updates}
R2_URL=${R2_URL:-https://913ea66e4789612e4d55d396e3ffed24.r2.cloudflarestorage.com}
# (What every F2 out there checks an update with: bundle-macos.sh puts it in.)
PUBLIC_KEY=${PUBLIC_KEY:-499BLEWX92dHiOuZWcW/0Ba6/CER2jDBwrORbufu4FU=}

no() { echo "$1" >&2; exit 1; }
case "$VERSION" in
    "" | *[!0-9.]*) no "which version? ./scripts/publish-draft.sh 0.2.5 [--check]" ;;
esac
[ -n "${R2_KEY:-}" ] && [ -n "${R2_SECRET:-}" ] || no "there's no R2_KEY and R2_SECRET: save them as secrets first"

umask 077
DIR=$(mktemp -d)
trap 'rm -rf "$DIR"' EXIT
DMG="F2-$VERSION.dmg"

# (The key comes through a pipe, so it's on no command line. R2 wants that
# header, and curl before 8 doesn't send it by itself.)
r2() {
    NAME=$1
    shift
    printf 'user = "%s:%s"\n' "$R2_KEY" "$R2_SECRET" |
        curl -fsS -K - --aws-sigv4 "aws:amz:auto:s3" -H "x-amz-content-sha256: UNSIGNED-PAYLOAD" \
            "$@" "$R2_URL/$R2_BUCKET/$NAME"
}
put() { r2 "$1" -T "$2" -H "Content-Type: $3" -H "Cache-Control: $4" -o /dev/null; }
# What's between <tag> and </tag>, and in an attribute, of an appcast.
tag() { sed -n "s/.*<$2>\(.*\)<\/$2>.*/\1/p" "$1" | head -1; }
attribute() { sed -n "s/.*[ :]$2=\"\([^\"]*\)\".*/\1/p" "$1" | head -1; }

echo "the bucket…"
r2 appcast.xml -o "$DIR/bucket.xml" || no "that key can't read the bucket $R2_BUCKET"
curl -fsS "$BASE_URL/appcast.xml" -o "$DIR/now.xml"
cmp -s "$DIR/bucket.xml" "$DIR/now.xml" || no "$BASE_URL doesn't serve the bucket $R2_BUCKET"
# (A file that nothing reads, there and gone again: that the key may write,
# before anything's half done.)
echo "a try of scripts/publish-draft.sh" > "$DIR/try"
put publish-try.txt "$DIR/try" text/plain no-store || no "that key can't write to the bucket $R2_BUCKET"
r2 publish-try.txt -X DELETE -o /dev/null

echo "the draft…"
if grep -q "/$DMG\"" "$DIR/now.xml"; then no "F2 $VERSION is already out"; fi
DRAFT=$(gh release view "v$VERSION" --json isDraft --jq .isDraft 2>/dev/null) ||
    no "GitHub has no draft of F2 $VERSION: run the workflow Release first"
[ "$DRAFT" = true ] || no "F2 $VERSION is on GitHub already, and not as a draft"
# (What people run is what's on main.)
COMMIT=$(gh release view "v$VERSION" --json targetCommitish --jq .targetCommitish)
case "$(gh api "repos/{owner}/{repo}/compare/$COMMIT...main" --jq .status)" in
    ahead | identical) ;;
    *) no "that draft was made from $COMMIT, which isn't on main" ;;
esac
gh release download "v$VERSION" --dir "$DIR/draft" --pattern "$DMG" --pattern appcast.xml
[ -f "$DIR/draft/$DMG" ] && [ -f "$DIR/draft/appcast.xml" ] || no "the draft needs $DMG and appcast.xml"
cd "$DIR/draft"

# The appcast, as an F2 out there reads it.
[ "$(attribute appcast.xml url)" = "$BASE_URL/$DMG" ] || no "the appcast isn't about $BASE_URL/$DMG"
[ "$(attribute appcast.xml length)" = "$(wc -c < "$DMG" | tr -d ' ')" ] || no "the appcast isn't about this DMG: another size"
BUILD=$(tag appcast.xml sparkle:version)
LAST=$(tag "$DIR/now.xml" sparkle:version)
[ "$BUILD" -gt "$LAST" ] || no "build $BUILD isn't newer than $LAST, which is out: no F2 would take it"
# (An Ed25519 key is always these twelve bytes, and then itself.)
{
    printf '\060\052\060\005\006\003\053\145\160\003\041\000'
    printf %s "$PUBLIC_KEY" | base64 -d
} > "$DIR/key.der"
attribute appcast.xml sparkle:edSignature | base64 -d > "$DIR/signature"
openssl pkeyutl -verify -pubin -keyform DER -inkey "$DIR/key.der" -rawin -in "$DMG" -sigfile "$DIR/signature" >/dev/null 2>&1 ||
    no "the DMG isn't signed with F2's key: no F2 would take it"
echo "F2 $VERSION ($BUILD), from $COMMIT: signed, and newer than $LAST"

if [ -n "$CHECK" ]; then
    echo "it can go out. Nothing did: that was only a check"
    exit 0
fi

echo "uploading to ${BASE_URL}…"
# (Read back before anything points to it.)
put "$DMG" "$DMG" application/x-apple-diskimage "public, max-age=31536000, immutable"
curl -fsS "$BASE_URL/$DMG" -o "$DIR/back"
cmp -s "$DMG" "$DIR/back" || no "$BASE_URL/$DMG isn't what was uploaded. Nobody was told about it"
put F2.dmg "$DMG" application/x-apple-diskimage "public, max-age=300"
put appcast.xml appcast.xml application/xml no-cache
curl -fsS "$BASE_URL/appcast.xml" | cmp -s - appcast.xml || no "$BASE_URL/appcast.xml isn't the new one yet"
echo "F2 $VERSION is out: $BASE_URL/F2.dmg"

# Its commit gets the tag, and everybody can see it on GitHub. (gh knows
# which repo it's about by the folder it's in.)
cd "$REPO"
gh release edit "v$VERSION" --draft=false --latest \
    --notes "What's new: https://getf2.com/changelog" >/dev/null
echo "and on GitHub, as v$VERSION"
