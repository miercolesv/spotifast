#!/usr/bin/env bash
# Make this repository's own update signing key.
#
# Writes the public half to assets/update-public-key.hex, which builds embed
# to check each update's checksums.txt.sig, and stores the private half as
# the repository secret SPOTIFAST_UPDATE_SIGNING_KEY, which the release
# workflow signs checksums.txt with. The private key exists only in a
# private temporary folder while this runs, unless a backup path is given.
#
# Usage: packaging/new-update-signing-key.sh [OWNER/REPO] [BACKUP.pem]
# Needs openssl and a signed-in gh. Run it from the repository's root, then
# commit assets/update-public-key.hex. Releases made before that commit, or
# without the secret, are refused by builds that carry the new key.
set -euo pipefail

repo="${1:-miercolesv/spotifast}"
backup="${2:-}"
public="assets/update-public-key.hex"

if [ ! -f "$public" ]; then
    echo "Run this from the repository's root (no $public here)." >&2
    exit 1
fi
for tool in openssl gh; do
    command -v "$tool" >/dev/null || { echo "$tool is required." >&2; exit 1; }
done
if [ -n "$backup" ] && [ -e "$backup" ]; then
    echo "$backup already exists; choose another backup path." >&2
    exit 1
fi

umask 077
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

openssl genpkey -algorithm ed25519 -out "$work/key.pem"
# The last 32 bytes of the DER public key are the raw Ed25519 key, which
# native-packages and the updater read as 64 hex digits.
key_hex="$(openssl pkey -in "$work/key.pem" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n')"
if [ "${#key_hex}" -ne 64 ]; then
    echo "Unexpected public key length; nothing was changed." >&2
    exit 1
fi

gh secret set SPOTIFAST_UPDATE_SIGNING_KEY --repo "$repo" < "$work/key.pem"
printf '%s' "$key_hex" > "$public"
if [ -n "$backup" ]; then
    cp "$work/key.pem" "$backup"
    echo "Private key backed up to $backup. Keep it somewhere safe and offline."
fi

echo "Stored SPOTIFAST_UPDATE_SIGNING_KEY in $repo and wrote $public."
echo "Commit $public and release from that commit; earlier builds keep the old key."
