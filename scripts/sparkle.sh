#!/bin/sh
# Sparkle, once: its release, checked against the hash it was vetted with,
# into target/. Says which folder it's in.
set -eu
cd "$(dirname "$0")/.."

VERSION=2.10.0
SHA256=c2bf58aa8387266ac179357b1415d6f2635f044da8be41042af32425dae6da0c
SPARKLE="target/sparkle-$VERSION"

if [ ! -d "$SPARKLE/Sparkle.framework" ]; then
    mkdir -p target/sparkle-dl "$SPARKLE"
    curl -sSL -o "target/sparkle-dl/Sparkle-$VERSION.tar.xz" \
        "https://github.com/sparkle-project/Sparkle/releases/download/$VERSION/Sparkle-$VERSION.tar.xz"
    echo "$SHA256  target/sparkle-dl/Sparkle-$VERSION.tar.xz" | shasum -a 256 -c - >/dev/null
    tar -xf "target/sparkle-dl/Sparkle-$VERSION.tar.xz" -C "$SPARKLE"
fi
echo "$SPARKLE"
