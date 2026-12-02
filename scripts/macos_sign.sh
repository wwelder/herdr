#!/bin/sh
# Sign macOS herdr binaries with a stable identity, in place.
#
# macOS keeps privacy grants (Screen Recording, Camera, ...) for programs run
# in herdr panes against ~/.local/bin/herdr, the panes' responsible process.
# An ad-hoc (linker) signature is a per-build cdhash, so every update asked
# again. A certificate signature gives a designated requirement that every
# build signed this way matches, so one grant survives updates.
#
# Fork releases: run this on the Mac over both macOS assets after building or
# downloading them and before hashing and uploading them:
#   scripts/macos_sign.sh herdr-macos-aarch64 herdr-macos-x86_64
# The identity must be in the login keychain. Override it with
# HERDR_MACOS_SIGN_IDENTITY; changing it costs every Mac one more grant.
set -eu

# ponytail: Simcast Apple Development cert until Simcast has a Developer ID
# Application cert; then switch here (and notarize) so the grant follows the team.
identity="${HERDR_MACOS_SIGN_IDENTITY:-Apple Development: Boning Gao (5XP523667D)}"
entitlements="$(cd "$(dirname "$0")/.." && pwd)/packaging/macos/herdr.entitlements"

[ "$#" -gt 0 ] || { echo "usage: $0 <herdr binary>..." >&2; exit 2; }
for bin in "$@"; do
  codesign --force --sign "$identity" --identifier dev.herdr.herdr \
    --options runtime --timestamp --entitlements "$entitlements" "$bin"
  codesign --verify --strict "$bin"
  codesign -d -r- "$bin" 2>&1 | sed -n "s|^designated => |$bin: |p"
done
