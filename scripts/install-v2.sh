#!/bin/sh
# One-command installer for Organic Framework v2 prebuilt binaries (`of-rs`, `of-hook`, `of-server`)
# and pure-Lua Bench packages. Verifies SHA256SUMS, stages on the target filesystem, and swaps
# atomically with rollback on failure.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/organic-framework/organic-framework/main/scripts/install-v2.sh | sh
#   OF_VERSION=v2.0.0 OF_V2_DIR="$HOME/of-v2" sh install-v2.sh
set -eu

REPO="${OF_REPO:-organic-framework/organic-framework}"
DEST_RAW="${OF_V2_DIR:-$HOME/of-v2}"
BIN_DIR_RAW="${OF_BIN_DIR:-$HOME/.local/bin}"
VERSION="${OF_VERSION:-latest}"

OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)
case "$OS" in
  linux)  OS_TAG="linux" ;;
  darwin) OS_TAG="darwin" ;;
  *) echo "install-v2: unsupported OS: $OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64)  ARCH_TAG="x86_64" ;;
  aarch64|arm64) ARCH_TAG="aarch64" ;;
  *) echo "install-v2: unsupported architecture: $ARCH" >&2; exit 1 ;;
esac
TARGET="${OS_TAG}-${ARCH_TAG}"
case "$TARGET" in
  linux-x86_64|linux-aarch64|darwin-aarch64) ;;
  *) echo "install-v2: no prebuilt release binary for ${TARGET} (supported: linux-x86_64, linux-aarch64, darwin-aarch64)" >&2; exit 1 ;;
esac

# Parse a GitHub release object or JSON array of release objects and print the first
# non-draft tag_name matching ^v2\. that publishes both the target archive and SHA256SUMS.
select_v2_release() {
  awk -v target="$1" '
    function finish_bare(    v) {
      if (cur_key == "draft" && val_buf == "true") {
        is_draft = 1
      }
      val_buf = ""
    }
    function check_obj(obj,    i, ch, in_s, esc_s, d, ad, str_buf, expect_key, after_colon, asset) {
      in_s = 0; esc_s = 0; d = 0; ad = 0
      str_buf = ""; cur_key = ""; val_buf = ""
      expect_key = 1; after_colon = 0
      tag_val = ""; is_draft = 0
      for (i = 1; i <= length(obj); i++) {
        ch = substr(obj, i, 1)
        if (in_s) {
          if (esc_s) {
            if (d == 1 && ad == 0) str_buf = str_buf ch
            esc_s = 0
          } else if (ch == "\\") {
            esc_s = 1
          } else if (ch == "\"") {
            in_s = 0
            if (d == 1 && ad == 0) {
              if (expect_key) {
                cur_key = str_buf
                expect_key = 0
              } else if (after_colon && cur_key == "tag_name") {
                tag_val = str_buf
              }
              str_buf = ""
            }
          } else if (d == 1 && ad == 0) {
            str_buf = str_buf ch
          }
        } else {
          if (ch == "\"") {
            in_s = 1
            str_buf = ""
          } else if (ch == "{") {
            d++
            if (d == 1) { expect_key = 1; after_colon = 0; cur_key = ""; val_buf = "" }
          } else if (ch == "}") {
            if (d == 1 && ad == 0 && after_colon) finish_bare()
            d--
          } else if (ch == "[") {
            ad++
          } else if (ch == "]") {
            ad--
          } else if (d == 1 && ad == 0) {
            if (ch == ":") {
              after_colon = 1
              val_buf = ""
            } else if (ch == ",") {
              if (after_colon) finish_bare()
              expect_key = 1
              after_colon = 0
              cur_key = ""
              val_buf = ""
            } else if (after_colon && ch !~ /[ \t\r\n]/) {
              val_buf = val_buf ch
            }
          }
        }
      }
      if (is_draft || tag_val !~ /^v2\./) return ""
      asset = "\"of-v2-" tag_val "-" target ".tar.gz\""
      if (index(obj, asset) == 0 || index(obj, "\"SHA256SUMS\"") == 0) return ""
      return tag_val
    }
    BEGIN { in_str = 0; esc = 0; depth = 0; obj = ""; found = "" }
    {
      line = $0 "\n"
      for (i = 1; i <= length(line); i++) {
        if (found != "") next
        ch = substr(line, i, 1)
        if (in_str) {
          if (depth >= 1) obj = obj ch
          if (esc) {
            esc = 0
          } else if (ch == "\\") {
            esc = 1
          } else if (ch == "\"") {
            in_str = 0
          }
        } else {
          if (ch == "\"") {
            in_str = 1
            if (depth >= 1) obj = obj ch
          } else if (ch == "{") {
            depth++
            if (depth == 1) obj = "{"
            else obj = obj "{"
          } else if (ch == "}") {
            if (depth >= 1) obj = obj "}"
            depth--
            if (depth == 0 && obj != "") {
              found = check_obj(obj)
              obj = ""
              if (found != "") {
                print found
                exit 0
              }
            }
          } else if (depth >= 1) {
            obj = obj ch
          }
        }
      }
    }
  '
}

if [ "$VERSION" = "latest" ]; then
  LATEST_JSON=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null || true)
  RESOLVED=""
  if [ -n "$LATEST_JSON" ]; then
    RESOLVED=$(printf '%s\n' "$LATEST_JSON" | select_v2_release "$TARGET")
  fi
  if [ -z "$RESOLVED" ]; then
    RELEASES_JSON=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases?per_page=20") || {
      echo "install-v2: failed to query release metadata from ${REPO}" >&2
      exit 1
    }
    RESOLVED=$(printf '%s\n' "$RELEASES_JSON" | select_v2_release "$TARGET")
  fi
  if [ -z "$RESOLVED" ]; then
    echo "install-v2: could not find a published v2 release of ${REPO} with asset 'of-v2-<version>-${TARGET}.tar.gz' and SHA256SUMS." >&2
    echo "install-v2: pass an explicit v2 release tag (for example: OF_VERSION=v2.0.0) or inspect https://github.com/${REPO}/releases" >&2
    exit 1
  fi
  VERSION="$RESOLVED"
fi

# Resolve destination and bin directories to absolute paths before creating symlinks.
mkdir -p "$DEST_RAW" "$BIN_DIR_RAW"
DEST=$(CDPATH= cd "$DEST_RAW" && pwd -P)
BIN_DIR=$(CDPATH= cd "$BIN_DIR_RAW" && pwd -P)

ARCHIVE="of-v2-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/of-v2-install.XXXXXX")
STAGE="${DEST}/.install-stage.$$"
PREV="${DEST}/.install-prev.$$"
LINK_BACKUP="${BIN_DIR}/.install-links-prev.$$"
SWAPPED=""
MOVED_DIRS=""
LINKED_NAMES=""

cleanup() {
  rm -rf "$TMP" "$STAGE"
  if [ -n "$SWAPPED" ]; then
    ROLLBACK_FAILED=0
    # Roll back any modified symlinks in BIN_DIR first.
    for name in $LINKED_NAMES; do
      rm -f "${BIN_DIR:?}/${name}.tmp.$$" 2>/dev/null || true
      if [ -e "${LINK_BACKUP}/${name}" ] || [ -L "${LINK_BACKUP}/${name}" ]; then
        if ! mv -f "${LINK_BACKUP}/${name}" "${BIN_DIR}/${name}"; then
          echo "install-v2: rollback failed to restore symlink ${BIN_DIR}/${name}" >&2
          ROLLBACK_FAILED=1
        fi
      else
        if ! rm -f "${BIN_DIR:?}/${name}"; then
          echo "install-v2: rollback failed to remove new symlink ${BIN_DIR}/${name}" >&2
          ROLLBACK_FAILED=1
        fi
      fi
    done
    # Roll back moved/newly created directories if activation failed mid-swap.
    for d in $MOVED_DIRS; do
      if [ -e "${DEST}/${d}" ] || [ -L "${DEST}/${d}" ]; then
        if ! rm -rf "${DEST:?}/${d}"; then
          echo "install-v2: rollback failed to remove staged ${DEST}/${d}" >&2
          ROLLBACK_FAILED=1
          continue
        fi
      fi
      if [ -e "${PREV}/${d}" ] || [ -L "${PREV}/${d}" ]; then
        if ! mv "${PREV}/${d}" "${DEST}/${d}"; then
          echo "install-v2: rollback failed to restore ${DEST}/${d} from ${PREV}/${d}" >&2
          ROLLBACK_FAILED=1
        fi
      fi
    done
    if [ "$ROLLBACK_FAILED" = "0" ]; then
      rm -rf "$PREV" "$LINK_BACKUP"
    else
      echo "install-v2: rollback incomplete; preserving backups at ${PREV} and ${LINK_BACKUP}" >&2
    fi
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

echo "install-v2: downloading ${ARCHIVE} (${VERSION})..."
if ! curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP}/${ARCHIVE}"; then
  echo "install-v2: failed to download '${ARCHIVE}' for release '${VERSION}' (${BASE_URL}/${ARCHIVE})." >&2
  echo "install-v2: verify '${VERSION}' publishes v2 assets (for example: OF_VERSION=v2.0.0) at https://github.com/${REPO}/releases" >&2
  exit 1
fi
if ! curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP}/SHA256SUMS"; then
  echo "install-v2: failed to download SHA256SUMS for release '${VERSION}'." >&2
  exit 1
fi

EXPECTED=$(awk -v f="$ARCHIVE" '$2 == f { print $1 }' "${TMP}/SHA256SUMS")
if [ -z "$EXPECTED" ]; then
  echo "install-v2: ${ARCHIVE} missing from SHA256SUMS" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL=$(sha256sum "${TMP}/${ARCHIVE}" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL=$(shasum -a 256 "${TMP}/${ARCHIVE}" | awk '{ print $1 }')
else
  echo "install-v2: neither sha256sum nor shasum found" >&2
  exit 1
fi
if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "install-v2: SHA-256 mismatch for ${ARCHIVE} (expected ${EXPECTED}, got ${ACTUAL})" >&2
  exit 1
fi

# Stage and verify the full replacement tree on the destination filesystem before touching live files.
mkdir -p "$STAGE"
tar -C "$STAGE" -xzf "${TMP}/${ARCHIVE}"
EXTRACTED="${STAGE}/of-v2-${VERSION}-${TARGET}"
for bin in of-rs of-hook of-server; do
  if [ ! -f "${EXTRACTED}/bin/${bin}" ]; then
    echo "install-v2: archive missing bin/${bin}" >&2
    exit 1
  fi
  chmod 0755 "${EXTRACTED}/bin/${bin}"
done
if [ ! -d "${EXTRACTED}/packages" ] || [ ! -d "${EXTRACTED}/docs" ]; then
  echo "install-v2: archive missing packages/ or docs/" >&2
  exit 1
fi

# Move existing directories aside (same-filesystem atomic rename), then move staged tree in.
mkdir -p "$PREV" "$LINK_BACKUP"
SWAPPED=1
for d in bin packages docs scripts; do
  if [ "$d" = "scripts" ] && [ ! -d "${EXTRACTED}/${d}" ]; then
    continue
  fi
  if [ -e "${DEST}/${d}" ] || [ -L "${DEST}/${d}" ]; then
    mv "${DEST}/${d}" "${PREV}/${d}"
  fi
  MOVED_DIRS="${MOVED_DIRS} ${d}"
  mv "${EXTRACTED}/${d}" "${DEST}/${d}"
done

# Back up existing BIN_DIR entry, atomically replace symlink via temp symlink + mv -f, and track for rollback.
atomic_link() {
  src="$1"
  name="$2"
  dst="${BIN_DIR}/${name}"
  tmp_link="${dst}.tmp.$$"
  if [ -L "$dst" ]; then
    old_target=$(readlink "$dst")
    ln -s "$old_target" "${LINK_BACKUP}/${name}"
  elif [ -e "$dst" ]; then
    cp -p "$dst" "${LINK_BACKUP}/${name}"
  fi
  rm -f "$tmp_link"
  ln -s "$src" "$tmp_link"
  LINKED_NAMES="${LINKED_NAMES} ${name}"
  mv -f "$tmp_link" "$dst"
}
atomic_link "${DEST}/bin/of-rs"     "of-rs"
atomic_link "${DEST}/bin/of-hook"   "of-hook-rs"
atomic_link "${DEST}/bin/of-server" "of-server-rs"
for link in "${BIN_DIR}/of-rs" "${BIN_DIR}/of-hook-rs" "${BIN_DIR}/of-server-rs"; do
  if [ ! -x "$link" ]; then
    echo "install-v2: symlink verification failed for ${link}" >&2
    exit 1
  fi
done

SWAPPED=""
rm -rf "$PREV" "$LINK_BACKUP"

echo "install-v2: installed ${VERSION} (${TARGET}) to ${DEST}"
echo "install-v2: linked of-rs, of-hook-rs, of-server-rs into ${BIN_DIR}"
echo "Next steps:"
echo "  of-rs init --project ~/acme/org --org acme --packages-dir ${DEST}/packages --apply"
if [ "$OS_TAG" = "linux" ]; then
  echo "  of-rs services install --project ~/acme/org --org acme --views-dir ${DEST}/packages/of-views --include-coord --apply --reload"
else
  echo "  of-rs up --project ~/acme/org --org acme --bind 127.0.0.1:7429"
fi
