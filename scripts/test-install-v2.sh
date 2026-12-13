#!/bin/sh
# Offline unit & end-to-end tests for scripts/install-v2.sh release version discovery.
# Verifies:
#   1. Stable v2.* returned by /releases/latest is preferred over newer v2 prereleases.
#   2. When /releases/latest returns v0.2.0 (v1), falls back to /releases?per_page=20,
#      skips drafts and incomplete releases, and selects newest compatible v2 prerelease (v2.0.0-rc.4).
#   3. When /releases/latest returns HTTP 404, falls back cleanly (also tests single-line JSON).
#   4. Explicit OF_VERSION=... bypasses release discovery and installs the requested tag.
#   5. Fails cleanly when no compatible v2 release exists.
set -eu

SCRIPT_DIR=$(CDPATH= cd "$(dirname "$0")" && pwd -P)
INSTALLER="${SCRIPT_DIR}/install-v2.sh"

OS=$(uname -s | tr "[:upper:]" "[:lower:]")
ARCH=$(uname -m)
case "$OS" in
  linux)  OS_TAG="linux" ;;
  darwin) OS_TAG="darwin" ;;
  *) echo "test-install-v2: unsupported OS $OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64)  ARCH_TAG="x86_64" ;;
  aarch64|arm64) ARCH_TAG="aarch64" ;;
  *) echo "test-install-v2: unsupported arch $ARCH" >&2; exit 1 ;;
esac
TARGET="${OS_TAG}-${ARCH_TAG}"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/of-install-v2-test.XXXXXX")
trap "rm -rf \"$TMP\"" EXIT

# Build fake release archives and SHA256SUMS for multiple versions.
FIXTURES="${TMP}/fixtures"
mkdir -p "$FIXTURES"

make_release() {
  ver="$1"
  rdir="${FIXTURES}/${ver}"
  tree="${rdir}/tree/of-v2-${ver}-${TARGET}"
  mkdir -p "${tree}/bin" "${tree}/packages" "${tree}/docs"
  for b in of-rs of-hook of-server; do
    printf "#!/bin/sh\necho \"%s %s\"\n" "$b" "$ver" > "${tree}/bin/${b}"
    chmod 0755 "${tree}/bin/${b}"
  done
  archive="of-v2-${ver}-${TARGET}.tar.gz"
  tar -C "${rdir}/tree" -czf "${rdir}/${archive}" "of-v2-${ver}-${TARGET}"
  if command -v sha256sum >/dev/null 2>&1; then
    sum=$(sha256sum "${rdir}/${archive}" | awk "{ print \$1 }")
  else
    sum=$(shasum -a 256 "${rdir}/${archive}" | awk "{ print \$1 }")
  fi
  printf "%s  %s\n" "$sum" "$archive" > "${rdir}/SHA256SUMS"
}

make_release "v2.0.0"
make_release "v2.0.0-rc.4"
make_release "v2.0.0-rc.3"

# Stub curl that serves MOCK_LATEST_FILE, MOCK_RELEASES_FILE, and local release fixtures.
MOCK_BIN="${TMP}/mock-bin"
mkdir -p "$MOCK_BIN"
cat <<MOCKCURL > "${MOCK_BIN}/curl"
#!/bin/sh
set -eu
out=""
url=""
while [ \$# -gt 0 ]; do
  case "\$1" in
    -o) out="\$2"; shift 2 ;;
    -*) shift ;;
    *)  url="\$1"; shift ;;
  esac
done

case "\$url" in
  */releases/latest)
    if [ -n "\${MOCK_CALL_LOG:-}" ]; then echo "latest" >> "\$MOCK_CALL_LOG"; fi
    if [ "\${MOCK_LATEST_STATUS:-200}" != "200" ]; then
      exit 22
    fi
    cat "\$MOCK_LATEST_FILE"
    ;;
  */releases\\?per_page=20)
    if [ -n "\${MOCK_CALL_LOG:-}" ]; then echo "releases" >> "\$MOCK_CALL_LOG"; fi
    cat "\$MOCK_RELEASES_FILE"
    ;;
  */releases/download/*/*)
    rest=\${url#*/releases/download/}
    ver=\${rest%%/*}
    file=\${rest#*/}
    src="\${MOCK_FIXTURES}/\${ver}/\${file}"
    if [ ! -f "\$src" ]; then
      exit 22
    fi
    if [ -n "\$out" ]; then
      cp "\$src" "\$out"
    else
      cat "\$src"
    fi
    ;;
  *)
    echo "mock curl: unexpected URL: \$url" >&2
    exit 99
    ;;
esac
MOCKCURL
chmod 0755 "${MOCK_BIN}/curl"

# Case 1: /releases/latest returns stable v2.0.0 -> MUST prefer v2.0.0 over newer prerelease v2.1.0-rc.1.
cat <<JSON > "${TMP}/latest-v2.json"
{
  "tag_name": "v2.0.0",
  "draft": false,
  "prerelease": false,
  "body": "Handles \"draft\": true safely in release notes",
  "assets": [
    { "name": "of-v2-v2.0.0-${TARGET}.tar.gz" },
    { "name": "SHA256SUMS" }
  ]
}
JSON
cat <<JSON > "${TMP}/releases-with-rc.json"
[
  {
    "tag_name": "v2.1.0-rc.1",
    "draft": false,
    "prerelease": true,
    "assets": [
      { "name": "of-v2-v2.1.0-rc.1-${TARGET}.tar.gz" },
      { "name": "SHA256SUMS" }
    ]
  },
  {
    "tag_name": "v2.0.0",
    "draft": false,
    "prerelease": false,
    "assets": [
      { "name": "of-v2-v2.0.0-${TARGET}.tar.gz" },
      { "name": "SHA256SUMS" }
    ]
  }
]
JSON

C1_LOG="${TMP}/c1.log"
PATH="${MOCK_BIN}:${PATH}" \
  MOCK_FIXTURES="$FIXTURES" \
  MOCK_LATEST_FILE="${TMP}/latest-v2.json" \
  MOCK_RELEASES_FILE="${TMP}/releases-with-rc.json" \
  MOCK_CALL_LOG="$C1_LOG" \
  OF_V2_DIR="${TMP}/c1-dest" \
  OF_BIN_DIR="${TMP}/c1-bin" \
  sh "$INSTALLER" >/dev/null
got1=$("${TMP}/c1-bin/of-rs")
test "$got1" = "of-rs v2.0.0" || { echo "case 1 failed: got $got1" >&2; exit 1; }
if grep -Fq "releases" "$C1_LOG"; then
  echo "case 1 failed: should not query /releases when /releases/latest is valid v2" >&2
  exit 1
fi

# Case 2: /releases/latest returns v0.2.0 (v1) -> MUST fall back to /releases?per_page=20,
#         skip draft v2.0.0-rc.6 and incomplete v2.0.0-rc.5 (missing SHA256SUMS), and pick v2.0.0-rc.4.
cat <<JSON > "${TMP}/latest-v1.json"
{
  "tag_name": "v0.2.0",
  "draft": false,
  "prerelease": false,
  "assets": []
}
JSON
cat <<JSON > "${TMP}/releases-prerelease.json"
[
  {
    "tag_name": "v2.0.0-rc.6",
    "draft": true,
    "prerelease": true,
    "assets": [
      { "name": "of-v2-v2.0.0-rc.6-${TARGET}.tar.gz" },
      { "name": "SHA256SUMS" }
    ]
  },
  {
    "tag_name": "v2.0.0-rc.5",
    "draft": false,
    "prerelease": true,
    "assets": [
      { "name": "of-v2-v2.0.0-rc.5-${TARGET}.tar.gz" }
    ]
  },
  {
    "tag_name": "v2.0.0-rc.4",
    "draft": false,
    "prerelease": true,
    "assets": [
      { "name": "of-v2-v2.0.0-rc.4-${TARGET}.tar.gz" },
      { "name": "SHA256SUMS" }
    ]
  },
  {
    "tag_name": "v2.0.0-rc.3",
    "draft": false,
    "prerelease": true,
    "assets": [
      { "name": "of-v2-v2.0.0-rc.3-${TARGET}.tar.gz" },
      { "name": "SHA256SUMS" }
    ]
  },
  {
    "tag_name": "v0.2.0",
    "draft": false,
    "prerelease": false,
    "assets": []
  }
]
JSON

PATH="${MOCK_BIN}:${PATH}" \
  MOCK_FIXTURES="$FIXTURES" \
  MOCK_LATEST_FILE="${TMP}/latest-v1.json" \
  MOCK_RELEASES_FILE="${TMP}/releases-prerelease.json" \
  OF_V2_DIR="${TMP}/c2-dest" \
  OF_BIN_DIR="${TMP}/c2-bin" \
  sh "$INSTALLER" >/dev/null
got2=$("${TMP}/c2-bin/of-rs")
test "$got2" = "of-rs v2.0.0-rc.4" || { echo "case 2 failed: got $got2" >&2; exit 1; }

# Case 3: /releases/latest returns HTTP 404, single-line compact JSON in /releases?per_page=20.
printf "[{\"tag_name\":\"v2.0.0-rc.5\",\"draft\":true,\"assets\":[{\"name\":\"of-v2-v2.0.0-rc.5-%s.tar.gz\"},{\"name\":\"SHA256SUMS\"}]},{\"tag_name\":\"v2.0.0-rc.4\",\"draft\":false,\"prerelease\":true,\"assets\":[{\"name\":\"of-v2-v2.0.0-rc.4-%s.tar.gz\"},{\"name\":\"SHA256SUMS\"}]}]\n" "$TARGET" "$TARGET" > "${TMP}/releases-compact.json"
PATH="${MOCK_BIN}:${PATH}" \
  MOCK_FIXTURES="$FIXTURES" \
  MOCK_LATEST_STATUS="404" \
  MOCK_RELEASES_FILE="${TMP}/releases-compact.json" \
  OF_V2_DIR="${TMP}/c3-dest" \
  OF_BIN_DIR="${TMP}/c3-bin" \
  sh "$INSTALLER" >/dev/null
got3=$("${TMP}/c3-bin/of-rs")
test "$got3" = "of-rs v2.0.0-rc.4" || { echo "case 3 failed: got $got3" >&2; exit 1; }

# Case 4: Explicit OF_VERSION=v2.0.0-rc.3 bypasses release API discovery completely.
C4_LOG="${TMP}/c4.log"
PATH="${MOCK_BIN}:${PATH}" \
  MOCK_FIXTURES="$FIXTURES" \
  MOCK_CALL_LOG="$C4_LOG" \
  OF_VERSION="v2.0.0-rc.3" \
  OF_V2_DIR="${TMP}/c4-dest" \
  OF_BIN_DIR="${TMP}/c4-bin" \
  sh "$INSTALLER" >/dev/null
got4=$("${TMP}/c4-bin/of-rs")
test "$got4" = "of-rs v2.0.0-rc.3" || { echo "case 4 failed: got $got4" >&2; exit 1; }
if [ -f "$C4_LOG" ]; then
  echo "case 4 failed: explicit OF_VERSION should not query GitHub releases API" >&2
  exit 1
fi

# Case 5: No compatible v2 release exists -> MUST fail cleanly with non-zero exit.
printf "[{\"tag_name\":\"v0.2.0\",\"draft\":false,\"assets\":[]}]\n" > "${TMP}/releases-none.json"
if PATH="${MOCK_BIN}:${PATH}" \
  MOCK_FIXTURES="$FIXTURES" \
  MOCK_LATEST_FILE="${TMP}/latest-v1.json" \
  MOCK_RELEASES_FILE="${TMP}/releases-none.json" \
  OF_V2_DIR="${TMP}/c5-dest" \
  OF_BIN_DIR="${TMP}/c5-bin" \
  sh "$INSTALLER" >/dev/null 2>&1; then
  echo "case 5 failed: expected installer to fail when no v2 release exists" >&2
  exit 1
fi

echo "ALL INSTALL-V2 TESTS PASSED"
