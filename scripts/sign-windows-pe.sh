#!/usr/bin/env bash
# ── Sign Windows PE files (.exe / .dll) with osslsigncode ─────────────────────
# The Microsoft Store (EXE/MSI route) requires the installer AND every PE file
# inside it to carry an Authenticode signature that chains to the Microsoft
# Trusted Root Program. This helper signs files in place and is used by
# release.sh for: the staged JRE/MariaDB resources, the app exe and NSIS
# uninstaller (via Tauri's bundle.windows.signCommand), and the final installer.
#
# Usage:
#   bash desktop/scripts/sign-windows-pe.sh <file> [<file> …]   sign these files
#   bash desktop/scripts/sign-windows-pe.sh --dir <dir>           sign every unsigned PE under <dir>
#   bash desktop/scripts/sign-windows-pe.sh --check <path> …      report unsigned PEs; exit 1 if any
#
# Env (same names as release.sh):
#   WINDOWS_SIGN_PFX_PATH        PKCS#12 certificate (required to sign)
#   WINDOWS_SIGN_PFX_PASSWORD    its password (optional)
#   WINDOWS_SIGN_TIMESTAMP_URL   RFC3161 timestamp server (default: DigiCert)
#
# Files that already carry a signature are left alone (the Temurin JRE and the
# WebView2 installer ship signed by their vendors), so re-running is safe.
set -euo pipefail

# Prints "signed" or "unsigned" for a PE file, or "notpe" for anything else.
pe_state() {
  python3 -I - "$1" <<'PY'
import struct, sys
try:
    with open(sys.argv[1], "rb") as f:
        head = f.read(4096)
except OSError:
    print("notpe"); sys.exit(0)
if head[:2] != b"MZ" or len(head) < 0x40:
    print("notpe"); sys.exit(0)
off = struct.unpack_from("<I", head, 0x3C)[0]
if off + 24 > len(head) or head[off:off + 4] != b"PE\0\0":
    print("notpe"); sys.exit(0)
opt = off + 24
magic = struct.unpack_from("<H", head, opt)[0]
dd = opt + (96 if magic == 0x10B else 112)
if dd + 8 * 5 > len(head):
    print("notpe"); sys.exit(0)
_va, size = struct.unpack_from("<II", head, dd + 8 * 4)  # IMAGE_DIRECTORY_ENTRY_SECURITY
print("signed" if size > 0 else "unsigned")
PY
}

sign_one() {
  local f="$1"
  case "$(pe_state "$f")" in
    signed)  return 0 ;;
    notpe)   echo "  skip (not a PE file): $f" >&2; return 0 ;;
  esac
  [ -n "${WINDOWS_SIGN_PFX_PATH:-}" ] || { echo "error: WINDOWS_SIGN_PFX_PATH is not set" >&2; exit 1; }
  command -v osslsigncode >/dev/null 2>&1 || { echo "error: osslsigncode missing — brew install osslsigncode" >&2; exit 1; }
  local args=(-pkcs12 "$WINDOWS_SIGN_PFX_PATH" -t "${WINDOWS_SIGN_TIMESTAMP_URL:-http://timestamp.digicert.com}" -h sha256)
  if [ -n "${WINDOWS_SIGN_PFX_PASSWORD:-}" ]; then
    args+=(-pass "$WINDOWS_SIGN_PFX_PASSWORD")
  fi
  # Timestamp servers fail now and then; retry before giving up.
  local tmp="$f.signing" n
  for n in 1 2 3; do
    rm -f "$tmp"
    if osslsigncode sign "${args[@]}" -in "$f" -out "$tmp" >/dev/null; then
      # Keep the original's permissions (tauri-build copies resources read-only).
      chmod u+w "$f" 2>/dev/null || true
      mv "$tmp" "$f"
      return 0
    fi
    sleep $((n * 3))
  done
  rm -f "$tmp"
  echo "error: could not sign $f" >&2
  exit 1
}

pe_files_under() {
  find "$1" -type f \( -iname '*.exe' -o -iname '*.dll' \) -print0
}

case "${1:-}" in
  --dir)
    [ -d "${2:-}" ] || { echo "usage: $0 --dir <dir>" >&2; exit 2; }
    count=0
    while IFS= read -r -d '' f; do
      if [ "$(pe_state "$f")" = "unsigned" ]; then sign_one "$f"; count=$((count + 1)); fi
    done < <(pe_files_under "$2")
    echo "  signed $count file(s) under $2"
    ;;
  --check)
    shift
    unsigned=0
    for p in "$@"; do
      if [ -d "$p" ]; then
        while IFS= read -r -d '' f; do
          [ "$(pe_state "$f")" = "unsigned" ] && { echo "  UNSIGNED: ${f#$p/}"; unsigned=$((unsigned + 1)); }
        done < <(pe_files_under "$p")
      elif [ "$(pe_state "$p")" = "unsigned" ]; then
        echo "  UNSIGNED: $p"; unsigned=$((unsigned + 1))
      fi
    done
    if [ "$unsigned" -gt 0 ]; then echo "  $unsigned unsigned PE file(s)"; exit 1; fi
    echo "  all PE files signed"
    ;;
  ""|-h|--help)
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
    ;;
  *)
    for f in "$@"; do sign_one "$f"; done
    ;;
esac
