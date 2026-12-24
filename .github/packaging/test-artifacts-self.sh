#!/usr/bin/env bash
# Check that artifact metadata validation rejects common naming and header regressions.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DIST="${1:?usage: test-artifacts-self.sh <distribution directory> <version>}"
VERSION="${2:?usage: test-artifacts-self.sh <distribution directory> <version>}"
FILE_VERSION="${3:-$VERSION}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

for case_name in renamed missing wrong-version; do
  mkdir -p "$WORK/$case_name"
  # Hard links keep the large archives from being copied three times.
  # The one package whose metadata is rewritten is unlinked first, so its directory entry is new.
  for artifact in "$DIST"/*.tar.gz "$DIST"/*.deb "$DIST"/*.rpm; do
    ln -L -- "$artifact" "$WORK/$case_name/${artifact##*/}" 2>/dev/null \
      || cp -- "$artifact" "$WORK/$case_name/"
  done
done

mv "$WORK/renamed/yorishiro-ce-${FILE_VERSION}-amd64.deb" "$WORK/renamed/renamed.deb"
rm "$WORK/missing/yorishiro-ee-${FILE_VERSION}-arm64.tar.gz"
dpkg-deb -R "$WORK/wrong-version/yorishiro-ce-${FILE_VERSION}-amd64.deb" "$WORK/control"
sed -i "s/^Version: .*/Version: ${VERSION}.wrong-version/" "$WORK/control/DEBIAN/control"
rm "$WORK/wrong-version/yorishiro-ce-${FILE_VERSION}-amd64.deb"
dpkg-deb -b "$WORK/control" "$WORK/wrong-version/yorishiro-ce-${FILE_VERSION}-amd64.deb" >/dev/null

for case_name in renamed missing wrong-version; do
  if "$REPO/.github/packaging/test-artifacts.sh" "$WORK/$case_name" "$VERSION" "$FILE_VERSION" >/dev/null 2>&1; then
    echo "artifact verification unexpectedly accepted $case_name" >&2
    exit 1
  fi
done

echo "artifact negative cases: rejected renamed, missing, and wrong-version packages"
