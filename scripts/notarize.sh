#!/usr/bin/env bash
# Send one macOS artifact to Apple for notarization, then staple the ticket.
#
# Usage: scripts/notarize.sh <path-to-.app-or-.dmg>
#
# Reads ASC_KEY_ID, ASC_ISSUER_ID and ASC_KEY_P8 from the environment.
# A .app is zipped with ditto first, because notarytool does not accept a
# directory. The ticket is stapled to the original path, not to the zip.
#
# The script fails if Apple does not accept the submission. It prints the
# Apple log for that submission before it fails.
set -euo pipefail

ARTIFACT=${1:?usage: notarize.sh <path-to-.app-or-.dmg>}

for var in ASC_KEY_ID ASC_ISSUER_ID ASC_KEY_P8; do
  if [ -z "${!var:-}" ]; then
    echo "notarize.sh: $var is empty" >&2
    exit 1
  fi
done

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

KEY="$WORK/asc.p8"
printf '%s' "$ASC_KEY_P8" > "$KEY"
chmod 600 "$KEY"

UPLOAD="$ARTIFACT"
case "$ARTIFACT" in
  *.app)
    UPLOAD="$WORK/upload.zip"
    ditto -c -k --keepParent "$ARTIFACT" "$UPLOAD"
    ;;
esac

echo "Submitting $ARTIFACT to Apple."
RESULT=$(xcrun notarytool submit "$UPLOAD" \
  --key "$KEY" \
  --key-id "$ASC_KEY_ID" \
  --issuer "$ASC_ISSUER_ID" \
  --wait --timeout 30m --output-format json || true)
echo "$RESULT"

ID=$(printf '%s' "$RESULT" | jq -r '.id // empty' 2>/dev/null || true)
STATUS=$(printf '%s' "$RESULT" | jq -r '.status // empty' 2>/dev/null || true)

if [ "$STATUS" != "Accepted" ]; then
  echo "::error::Apple did not accept $ARTIFACT (status=${STATUS:-none}, id=${ID:-none})."
  echo "notarize.sh: Apple did not accept $ARTIFACT (status=${STATUS:-none})." >&2
  if [ -n "$ID" ]; then
    echo "Apple log for submission $ID:" >&2
    xcrun notarytool log "$ID" \
      --key "$KEY" \
      --key-id "$ASC_KEY_ID" \
      --issuer "$ASC_ISSUER_ID" >&2 || true
  fi
  exit 1
fi

xcrun stapler staple "$ARTIFACT"
xcrun stapler validate "$ARTIFACT"
echo "Stapled $ARTIFACT."
