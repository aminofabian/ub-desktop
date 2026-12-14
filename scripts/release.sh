#!/usr/bin/env bash
# ── Kiosk Desktop — one-command release ────────────────────────────────────────
# Builds the Windows installer (and optionally macOS), uploads it to GitHub
# Releases, and republishes the site's download manifest so the homepage
# download button serves the new build.
#
# Usage (run from the repo root):
#   bash desktop/scripts/release.sh                 # Windows installer only
#   bash desktop/scripts/release.sh --macos         # Windows + macOS (host arch)
#   bash desktop/scripts/release.sh --no-upload     # build + stage, skip upload
#   bash desktop/scripts/release.sh --prerelease    # test release: tills don't see it
#   bash desktop/scripts/release.sh --no-updater    # no auto-update artifacts (avoid)
#
# Auto-update (docs/desktop/AUTO_UPDATE.md) — required unless --no-updater:
#   TAURI_SIGNING_PRIVATE_KEY=~/.tauri/kiosk-updater.key   path to (or content of)
#                                   the updater signing key — never commit it
#   TAURI_SIGNING_PRIVATE_KEY_PASSWORD=…                    its password
#   tauri-cli 2.12+ (signs the version into each .sig; tills reject unsigned versions)
#   The release gets kiosk-desktop-<v>-windows-x86_64-update.exe + latest.json and
#   is created as a draft, then published, so tills never see a half upload.
#
# Env overrides:
#   GITHUB_REPO=owner/repo          default: detected from the frontend git remote
#   RELEASE_VERSION=0.0.2           default: desktop/src-tauri/tauri.conf.json
#   WEBVIEW2_INSTALLER_PATH=/path   pre-downloaded WebView2 installer
#
# Windows code signing (optional — removes the SmartScreen "Run anyway" step):
#   WINDOWS_SIGN_PFX_PATH=/path/cert.pfx   path to a code-signing certificate (PKCS#12)
#   WINDOWS_SIGN_PFX_PASSWORD=secret       password for that .pfx (omit if no password)
#   WINDOWS_SIGN_TIMESTAMP_URL=url         RFC3161 timestamp server (default: DigiCert)
#   When set, every PE file is signed (staged JRE/MariaDB, app exe, uninstaller,
#   installer) and the finished installer is unpacked and checked — the
#   Microsoft Store rejects installers containing unsigned PE files.
#   ALLOW_REPLACE_RELEASE_ASSETS=1          re-upload into an existing tag (never
#                                           for a version submitted to the Store)
#
# Prerequisites (one-time):
#   brew install nsis llvm lld bun
#   rustup target add x86_64-pc-windows-msvc
#   cargo install cargo-xwin --locked
#   gh auth login                    (only needed for the upload step)
set -euo pipefail

# makensis (3.12 and 3.13, Homebrew arm64) aborts with std::bad_alloc on the
# first `Exch` it compiles when no locale is set — the "out of memory" NSIS
# failure seen on 2026-12-03/04. A UTF-8 locale avoids it.
if [ -z "${LC_ALL:-}${LANG:-}" ]; then
  export LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
DESKTOP="$ROOT/desktop"
SRC="$DESKTOP/src-tauri"
FRONTEND="$ROOT/frontend"
BACKEND="$ROOT/backend"

BUILD_MACOS=0
DO_UPLOAD=1
WITH_UPDATER=1
PRERELEASE=0
for arg in "$@"; do
  case "$arg" in
    --macos) BUILD_MACOS=1 ;;
    --no-upload) DO_UPLOAD=0 ;;
    --no-updater) WITH_UPDATER=0 ;;
    --prerelease) PRERELEASE=1 ;;
    -h|--help)
      sed -n '2,41p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "unknown argument: $arg" >&2; exit 1 ;;
  esac
done

CONF_VERSION="$(python3 -c "import json; print(json.load(open('$SRC/tauri.conf.json'))['version'])")"
VERSION="${RELEASE_VERSION:-$CONF_VERSION}"
if [ -n "${RELEASE_VERSION:-}" ] && [ "$RELEASE_VERSION" != "$CONF_VERSION" ]; then
  echo "  bumping tauri.conf.json version: $CONF_VERSION → $RELEASE_VERSION"
  python3 - "$SRC/tauri.conf.json" "$RELEASE_VERSION" <<'PY'
import json, sys
p, v = sys.argv[1], sys.argv[2]
cfg = json.load(open(p))
cfg["version"] = v
json.dump(cfg, open(p, "w"), indent=2, ensure_ascii=False)
PY
fi
# Keep the crate version in lockstep — kiosk.log prints CARGO_PKG_VERSION, so
# a stale Cargo.toml makes every support log claim the wrong release.
CARGO_VERSION="$(python3 -c "
import re
src = open('$SRC/Cargo.toml').read()
m = re.search(r'^version = \"([^\"]+)\"', src, re.M)
print(m.group(1) if m else '')")"
if [ -n "$CARGO_VERSION" ] && [ "$CARGO_VERSION" != "$VERSION" ]; then
  echo "  bumping Cargo.toml version: $CARGO_VERSION → $VERSION"
  python3 - "$SRC/Cargo.toml" "$VERSION" <<'PY'
import re, sys
p, v = sys.argv[1], sys.argv[2]
src = open(p).read()
src = re.sub(r'^(version\s*=\s*)\"[^\"]+\"', r'\g<1>"' + v + '"', src, count=1, flags=re.M)
open(p, 'w').write(src)
PY
fi
RELEASE_TAG="desktop-v$VERSION"
GH_REPO="${GITHUB_REPO:-$(git -C "$FRONTEND" remote get-url origin 2>/dev/null | sed -nE 's#.*github.com[:/]([^/]+/[^/.]+)(\.git)?$#\1#p')}"

say() { printf "\n\033[1m── %s ──\033[0m\n" "$1"; }
die() { echo "error: $*" >&2; exit 1; }

echo "══ Kiosk Desktop release v$VERSION ══"
echo "  tag:   $RELEASE_TAG"
echo "  repo:  ${GH_REPO:-(not detected — set GITHUB_REPO for the upload step)}"
echo ""

# ── Preflight ──────────────────────────────────────────────────────────────
say "Preflight"
for tool in bun curl python3 unzip java cargo cargo-xwin; do
  command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool"
done
command -v gh >/dev/null 2>&1 || echo "  (gh CLI not found — upload + republish will be skipped)"
if [ -n "${WINDOWS_SIGN_PFX_PATH:-}" ]; then
  command -v osslsigncode >/dev/null 2>&1 || die "WINDOWS_SIGN_PFX_PATH is set but osslsigncode is missing — install with: brew install osslsigncode"
  echo "  code-signing: enabled ($WINDOWS_SIGN_PFX_PATH)"
else
  echo "  code-signing: disabled (set WINDOWS_SIGN_PFX_PATH to sign the installer)"
fi
if [ "$WITH_UPDATER" = 1 ]; then
  [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] \
    || die "TAURI_SIGNING_PRIVATE_KEY is not set — tills could not verify this release. See docs/desktop/AUTO_UPDATE.md (or pass --no-updater)."
  UPDATER_PUBKEY="$(python3 -c "import json,sys; print(json.load(open(sys.argv[1])).get('plugins',{}).get('updater',{}).get('pubkey','').strip())" "$SRC/tauri.windows.conf.json")"
  [ -n "$UPDATER_PUBKEY" ] \
    || die "plugins.updater.pubkey is empty in src-tauri/tauri.windows.conf.json — paste the public key first (docs/desktop/AUTO_UPDATE.md)."
  # Tills require the version inside the signature (requireSignedVersion);
  # tauri-cli only writes it from 2.12.
  CLI_VERSION="$(cargo tauri --version 2>/dev/null | awk '{print $2}')"
  python3 -c "import sys; v=[int(x) for x in sys.argv[1].split('.')[:2]]; sys.exit(0 if v>=[2,12] else 1)" "${CLI_VERSION:-0.0}" \
    || die "tauri-cli ${CLI_VERSION:-?} is too old to sign the version into the update — run: cargo install tauri-cli --version '~2.12' --locked"
  # Tills read the endpoint baked into the build; publishing latest.json to
  # any other repo would reach no till.
  UPDATER_REPO="$(python3 -c "import json,re,sys; e=json.load(open(sys.argv[1]))['plugins']['updater']['endpoints'][0]; m=re.match(r'https://github.com/([^/]+/[^/]+)/releases/', e); print(m.group(1) if m else '')" "$SRC/tauri.windows.conf.json")"
  if [ -n "$UPDATER_REPO" ] && [ -n "$GH_REPO" ] && [ "$UPDATER_REPO" != "$GH_REPO" ]; then
    die "this release would go to $GH_REPO but tills read updates from $UPDATER_REPO (tauri.windows.conf.json) — unset GITHUB_REPO or fix the endpoint"
  fi
  echo "  auto-update: enabled (tauri-cli $CLI_VERSION)"
else
  echo "  ⚠ auto-update: DISABLED (--no-updater) — tills will not be offered this version"
fi
[ -f "$BACKEND/gradlew" ] || die "backend/gradlew not found"
[ -d "$FRONTEND" ] || die "frontend/ not found"
# License key bake check — warn (not fail) so a dev/trial-only build can still ship.
if grep -Eq '^app\.desktop\.license\.public-key=\$\{APP_DESKTOP_LICENSE_PUBLIC_KEY:\}$' \
    "$BACKEND/src/main/resources/application-desktop.properties" 2>/dev/null; then
  echo "  ⚠ desktop license public key is NOT baked — shipped tills will be trial-only."
  echo "    Run once: bash backend/scripts/generate-license.sh bootstrap"
fi
echo "  ok."

# ── 1. Frontend static export ──────────────────────────────────────────────
# The JAR bundles this into its classpath, so it must be built BEFORE bootJar.
say "1/7  Frontend static export"
(cd "$FRONTEND" && bun run build:desktop)
[ -d "$FRONTEND/out" ] || die "frontend/out missing after build"

# ── 2. Backend bootJar ─────────────────────────────────────────────────────
# `clean` is deliberate: a stale jar (e.g. an old checkout or a cached
# bootJar) previously shipped in a Windows installer. Rebuild from scratch so
# the jar always matches the backend sources at HEAD.
say "2/7  Backend JAR (includes the UI + desktop profile)"
(cd "$BACKEND" && ./gradlew clean bootJar -Pdesktop=true --no-daemon)
echo "  backend HEAD: $(git -C "$BACKEND" log -1 --format='%h %cd' --date=short 2>/dev/null || echo 'n/a')"
JAR="$(ls -1t "$BACKEND/build/libs"/kiosk-desktop-*.jar 2>/dev/null | head -1)"
[ -n "$JAR" ] || die "kiosk-desktop bootJar not produced"
echo "  jar: $JAR ($(stat -f '%Sm' "$JAR" 2>/dev/null || echo 'unknown mtime'))"

# ── 3. WebView2 installer for offline installs ─────────────────────────────
say "3/7  WebView2 installer"
WB="$SRC/bundle/windows/MicrosoftEdgeWebview2Setup.exe"
if [ ! -f "$WB" ]; then
  mkdir -p "$(dirname "$WB")"
  if [ -n "${WEBVIEW2_INSTALLER_PATH:-}" ] && [ -f "$WEBVIEW2_INSTALLER_PATH" ]; then
    echo "  copying WEBVIEW2_INSTALLER_PATH → $WB"
    cp "$WEBVIEW2_INSTALLER_PATH" "$WB"
  else
    echo "  downloading the WebView2 bootstrapper (verified link, ~2 MB)…"
    curl -fL --retry 3 -o "$WB" "https://go.microsoft.com/fwlink/p/?LinkId=2124703" \
      || die "download failed. Download the Evergreen Standalone Installer from" \
             "https://developer.microsoft.com/microsoft-edge/webview2/ and save it as $WB"
  fi
fi
WB_SIZE="$(wc -c < "$WB")"
file "$WB" | grep -qi "PE32" || die "$WB is not a Windows PE executable"
if [ "$WB_SIZE" -lt 52428800 ]; then
  echo "  ⚠ WARNING: $WB is only $(du -h "$WB" | cut -f1) — that's the tiny online"
  echo "    bootstrapper, not the ~127 MB standalone installer. The installer will"
  echo "    still work on machines that already have WebView2 (Win10/11 do), but a"
  echo "    fully offline install needs the 'Evergreen Standalone Installer' from"
  echo "    https://developer.microsoft.com/microsoft-edge/webview2/ saved as $WB"
fi
echo "  ok ($(du -h "$WB" | cut -f1))."

# ── 4. Stage Windows resources (JRE + MariaDB + jar + config) ──────────────
say "4/7  Stage Windows resources"
bash "$DESKTOP/scripts/prepare-windows-resources.sh"
# The Microsoft Store requires every PE inside the installer to be signed. The
# MariaDB winx64 zip ships unsigned binaries (the Temurin JRE is already
# signed), so sign whatever is unsigned before NSIS packs it.
if [ -n "${WINDOWS_SIGN_PFX_PATH:-}" ]; then
  echo "  signing staged resources…"
  bash "$SCRIPT_DIR/sign-windows-pe.sh" --dir "$SRC/Resources-windows"
  bash "$SCRIPT_DIR/sign-windows-pe.sh" --check "$SRC/Resources-windows"
fi

# ── 5. Build the Windows installer (cross-compile) ─────────────────────────
say "5/7  Windows installer (cargo-xwin cross-build)"
# tauri-build copies the resources (JRE/MariaDB/jar) into the target tree
# preserving their read-only permissions, so the NEXT build fails with EACCES
# trying to overwrite them. Clear the stale copies first — this bites every
# second build after the first. The cross-compiled Windows target uses
# target/<triple>/<profile>/resources; native macOS uses target/<profile>/.
rm -rf \
  "$SRC"/target/*/debug/build/resources \
  "$SRC"/target/*/release/build/resources \
  "$SRC"/target/*/debug/resources \
  "$SRC"/target/*/release/resources 2>/dev/null || true
if [ "$(uname)" = "Darwin" ]; then
  LLVM_BIN="$(brew --prefix llvm 2>/dev/null)/bin"
  LLD_BIN="$(brew --prefix lld 2>/dev/null)/bin"
  export PATH="${LLVM_BIN:+$LLVM_BIN:}${LLD_BIN:+$LLD_BIN:}$PATH"
fi
TAURI_BUILD_ARGS=(--runner cargo-xwin --target x86_64-pc-windows-msvc)
if [ -n "${WINDOWS_SIGN_PFX_PATH:-}" ]; then
  # Tauri calls this for the app exe, the NSIS uninstaller and the installer.
  SIGN_CONF="$(python3 -c 'import json,sys; print(json.dumps({"bundle":{"windows":{"signCommand":{"cmd":"bash","args":[sys.argv[1],"%1"]}}}}))' "$SCRIPT_DIR/sign-windows-pe.sh")"
  TAURI_BUILD_ARGS+=(--config "$SIGN_CONF")
fi
if [ "$WITH_UPDATER" = 1 ]; then
  # Also builds bundle/nsis-updater/*-setup.exe (same app, WebView2 left out —
  # tills already have it) and signs it with TAURI_SIGNING_PRIVATE_KEY → .sig.
  TAURI_BUILD_ARGS+=(--config '{"bundle":{"createUpdaterArtifacts":true}}')
fi
(cd "$SRC" && cargo tauri build "${TAURI_BUILD_ARGS[@]}")
WIN_EXE="$(ls -t "$SRC"/target/x86_64-pc-windows-msvc/release/bundle/nsis/*_"$VERSION"_*-setup.exe 2>/dev/null | head -1)"
[ -n "$WIN_EXE" ] && [ -f "$WIN_EXE" ] || die "Windows installer not produced"
echo "  → $WIN_EXE"

# Sign the installer when a PKCS#12 certificate is provided. This is what makes
# SmartScreen show the publisher instead of "More info → Run anyway". Runs after
# the NSIS bundle is produced so the normalized/uploaded artifact is signed.
if [ -n "${WINDOWS_SIGN_PFX_PATH:-}" ]; then
  say "Signing the Windows installer (osslsigncode)"
  # Tauri's signCommand normally signed it already; this is a no-op then.
  bash "$SCRIPT_DIR/sign-windows-pe.sh" "$WIN_EXE"
  echo "  signed → $WIN_EXE"
  # Store certification rejects the installer if any PE inside it is
  # unsigned — unpack it and check every file before anything is uploaded.
  SEVENZ="$(command -v 7zz || command -v 7z || true)"
  if [ -n "$SEVENZ" ]; then
    CHECK_DIR="$(mktemp -d)"
    "$SEVENZ" x -y -o"$CHECK_DIR" "$WIN_EXE" >/dev/null
    bash "$SCRIPT_DIR/sign-windows-pe.sh" --check "$WIN_EXE" "$CHECK_DIR" \
      || die "unsigned files inside the installer (listed above) — the Microsoft Store would reject it"
    rm -rf "$CHECK_DIR"
  else
    echo "  ⚠ 7zz not found (brew install sevenzip) — could not check the files inside the installer"
  fi
else
  echo "  (unsigned — SmartScreen will prompt 'More info → Run anyway')"
fi

# ── Updater artifact + signature check ─────────────────────────────────────
UPD_EXE=""
UPD_SIG=""
if [ "$WITH_UPDATER" = 1 ]; then
  BUNDLE_DIR="$SRC/target/x86_64-pc-windows-msvc/release/bundle"
  # Only nsis-updater/: with the offline WebView2 installer, Tauri builds a
  # separate updater installer there. (The nsis/ one may be re-signed below,
  # which would break its .sig.) `_<v>_` anchors the version: 0.0.2 ≠ 0.0.26.
  # `|| true`: under `set -o pipefail` a glob with no match would end the
  # script here silently, before `die` can say why.
  UPD_EXE="$(ls -t "$BUNDLE_DIR"/nsis-updater/*_"$VERSION"_*-setup.exe 2>/dev/null | head -1 || true)"
  # tauri-cli 2.12 (offline WebView2 mode included) writes no nsis-updater/:
  # the signed nsis/ installer is the update. Usable only when it was not
  # Authenticode-signed after Tauri signed it, which would break its .sig.
  if [ -z "$UPD_EXE" ] && [ -z "${WINDOWS_SIGN_PFX_PATH:-}" ]; then
    UPD_EXE="$(ls -t "$BUNDLE_DIR"/nsis/*_"$VERSION"_*-setup.exe 2>/dev/null | head -1 || true)"
  fi
  [ -n "$UPD_EXE" ] && [ -f "$UPD_EXE.sig" ] || die "updater artifact or its .sig not produced in $BUNDLE_DIR/nsis-updater (or nsis/)"
  UPD_SIG="$UPD_EXE.sig"
  # The .sig is base64 of a minisign file; its trusted comment must name this
  # version or every till rejects the update (requireSignedVersion).
  python3 - "$UPD_SIG" "$VERSION" <<'PY2' || die "the update signature does not carry version $VERSION — upgrade tauri-cli to 2.12+"
import base64, sys
text = base64.b64decode(open(sys.argv[1]).read().strip()).decode()
comment = next((l for l in text.splitlines() if l.startswith("trusted comment:")), "")
fields = comment[len("trusted comment:"):].strip().split("\t")
sys.exit(0 if ("version:" + sys.argv[2]) in fields else 1)
PY2
  echo "  updater: $(basename "$UPD_EXE") ($(du -h "$UPD_EXE" | cut -f1)), signature names v$VERSION"
fi

# ── 6. macOS installer (optional) ──────────────────────────────────────────
MAC_DMG=""
if [ "$BUILD_MACOS" = 1 ]; then
  say "6/7  macOS app + dmg (host arch — aarch64)"
  [ "$(uname)" = "Darwin" ] || die "--macos requires building on macOS"
  # Same EACCES trap as the Windows step, but tauri-build stages the macOS
  # copies directly under target/release/{jre,mariadb,jar} and copies them
  # (read-only) into the crate's build output dir — clear all of them so this
  # (and the next) build can overwrite the read-only files.
  rm -rf "$SRC"/target/release/jre "$SRC"/target/release/mariadb \
    "$SRC"/target/release/jar \
    "$SRC"/target/release/build/kiosk-desktop-*/out \
    "$SRC"/target/release/bundle/dmg 2>/dev/null || true
  # A previous failed DMG attempt can leave its rw.* temp image mounted
  # (hdiutil then can't unmount the next attempt: "Resource busy"). Detach
  # any strays before bundling.
  for v in /Volumes/dmg.*; do
    [ -d "$v" ] && hdiutil detach "$v" -force >/dev/null 2>&1 || true
  done
  (cd "$SRC" && cargo tauri build)
  MAC_DMG="$(ls -t "$SRC"/target/release/bundle/dmg/*.dmg 2>/dev/null | head -1)"
  [ -n "$MAC_DMG" ] && [ -f "$MAC_DMG" ] || die "macOS dmg not produced"
  echo "  → $MAC_DMG"
  # Sign the .app (hardened runtime) + notarize/staple the .dmg when a
  # Developer ID is configured. Unsigned builds still work for local testing.
  if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
    APP_PATH="$(ls -d "$SRC"/target/release/bundle/macos/*.app 2>/dev/null | head -1 || true)"
    bash "$SCRIPT_DIR/sign-and-notarize-macos.sh" "$MAC_DMG" ${APP_PATH:+"$APP_PATH"}
  else
    echo "  code-signing: disabled (set APPLE_SIGNING_IDENTITY to sign + notarize the dmg)"
  fi
fi

# ── 7. Move stale loose installers aside ───────────────────────────────────
# The publish script also scans desktop/*.{exe,dmg,msi}; move old loose
# artifacts away so only fresh bundle output is published. (In particular the
# old hollow 2.6 MB Kiosk Desktop_0.0.1_aarch64.dmg must never be republished.)
say "7/7  Prepare publish"
STALE="$DESKTOP/.cache/stale-installers"
mkdir -p "$STALE"
for f in "$DESKTOP"/*.exe "$DESKTOP"/*.dmg "$DESKTOP"/*.msi; do
  [ -f "$f" ] && { mv "$f" "$STALE/"; echo "  moved stale $(basename "$f") → .cache/stale-installers/"; }
done

# Upload under the NORMALIZED names that the download manifest references
# (pack:desktop-downloads renames bundle output to
# kiosk-desktop-<version>-<os>-<arch>.<ext>). Uploading the raw bundle name
# (e.g. Kiosk_0.0.1_x64-setup.exe) made the manifest URL 404 before.
WIN_NORM="$(dirname "$WIN_EXE")/kiosk-desktop-$VERSION-windows-x86_64.exe"
cp "$WIN_EXE" "$WIN_NORM"
echo "  normalized → $(basename "$WIN_NORM")"
ASSETS=("$WIN_NORM")
if [ -n "$MAC_DMG" ]; then
  MAC_NORM="$(dirname "$MAC_DMG")/kiosk-desktop-$VERSION-macos-aarch64.dmg"
  cp "$MAC_DMG" "$MAC_NORM"
  echo "  normalized → $(basename "$MAC_NORM")"
  ASSETS+=("$MAC_NORM")
fi
if [ "$WITH_UPDATER" = 1 ]; then
  [ -n "$GH_REPO" ] || die "can't detect GITHUB_REPO — latest.json needs the download URL"
  UPD_NORM="$(dirname "$UPD_EXE")/kiosk-desktop-$VERSION-windows-x86_64-update.exe"
  cp "$UPD_EXE" "$UPD_NORM"
  LATEST_JSON="$(dirname "$UPD_EXE")/latest.json"
  python3 - "$LATEST_JSON" "$VERSION" "$UPD_SIG" \
    "https://github.com/$GH_REPO/releases/download/$RELEASE_TAG/$(basename "$UPD_NORM")" <<'PY2'
import json, sys, datetime
out, version, sig_path, url = sys.argv[1:5]
manifest = {
    "version": version,
    "notes": f"Kiosk Desktop v{version}",
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": {
        "windows-x86_64": {"signature": open(sig_path).read().strip(), "url": url},
    },
}
json.dump(manifest, open(out, "w"), indent=2)
PY2
  echo "  updater → $(basename "$UPD_NORM") + latest.json"
  ASSETS+=("$UPD_NORM" "$LATEST_JSON")
fi

if [ "$DO_UPLOAD" = 0 ]; then
  echo ""
  echo "── --no-upload: built + staged, not published ──"
  echo "  Upload manually with:"
  printf '    gh release create %s --draft' "$RELEASE_TAG"
  [ "$PRERELEASE" = 1 ] && printf ' --prerelease'
  for a in "${ASSETS[@]}"; do printf ' "%s"' "$a"; done
  echo ""
  echo "    gh release edit $RELEASE_TAG --draft=false   # publish once every asset is up"
  echo "  then republish:"
  if [ -n "$GH_REPO" ]; then
    echo "    (cd frontend && DESKTOP_DOWNLOAD_BASE_URL=https://github.com/$GH_REPO/releases/download/$RELEASE_TAG bun run pack:desktop-downloads)"
  else
    echo "    (cd frontend && DESKTOP_DOWNLOAD_BASE_URL=https://github.com/<owner>/<repo>/releases/download/$RELEASE_TAG bun run pack:desktop-downloads)"
  fi
  echo ""
  echo "══ Done (no upload). ══"
  exit 0
fi

[ -n "$GH_REPO" ] || die "can't detect GITHUB_REPO — set it or use --no-upload"
command -v gh >/dev/null 2>&1 || die "gh CLI not installed (or use --no-upload)"
gh auth status >/dev/null 2>&1 || die "gh is not authenticated (or use --no-upload)"

# ── Upload to GitHub Releases ──────────────────────────────────────────────
say "Uploading to GitHub Releases ($GH_REPO @ $RELEASE_TAG)"
NOTES="Kiosk Desktop v$VERSION — the offline-first POS.

- One installer ships the POS, database, and Java runtime — nothing else to install.
- Fully offline: bundles MariaDB, a JRE, and the WebView2 runtime.
- ${#ASSETS[@]} platform installer(s): ${ASSETS[*]}"
if gh release view "$RELEASE_TAG" --repo "$GH_REPO" >/dev/null 2>&1; then
  # The Microsoft Store downloads the installer from this release URL and
  # requires the file behind a submitted URL never to change. Replacing an
  # existing asset is therefore opt-in: bump the version instead.
  # Updater assets are never replaced: a till may already be downloading the
  # installer that latest.json's signature describes.
  if [ "$WITH_UPDATER" = 1 ]; then
    if [ "$(gh release view "$RELEASE_TAG" --repo "$GH_REPO" --json isDraft -q .isDraft 2>/dev/null)" = "true" ]; then
      die "a DRAFT $RELEASE_TAG exists (an earlier run stopped mid-upload; tills cannot see drafts). Delete it on GitHub, then run again."
    fi
    die "release $RELEASE_TAG already exists. Auto-update assets are never replaced — bump the version (RELEASE_VERSION=…)."
  fi
  if [ "${ALLOW_REPLACE_RELEASE_ASSETS:-0}" != "1" ]; then
    die "release $RELEASE_TAG already exists. Its installer URL may already be submitted to the Microsoft Store, where the file must never change. Bump the version (RELEASE_VERSION=…), or set ALLOW_REPLACE_RELEASE_ASSETS=1 if this version was never submitted."
  fi
  gh release upload "$RELEASE_TAG" "${ASSETS[@]}" --repo "$GH_REPO" --clobber
  echo "  release existed — uploaded ${#ASSETS[@]} asset(s)."
else
  # Draft first: a draft is invisible to releases/latest, so tills cannot
  # fetch a latest.json whose installer is still uploading.
  CREATE_ARGS=(--repo "$GH_REPO" --title "Kiosk Desktop v$VERSION" --notes "$NOTES" --draft)
  [ "$PRERELEASE" = 1 ] && CREATE_ARGS+=(--prerelease)
  gh release create "$RELEASE_TAG" "${ASSETS[@]}" "${CREATE_ARGS[@]}"
  if [ "$PRERELEASE" = 1 ]; then
    gh release edit "$RELEASE_TAG" --repo "$GH_REPO" --draft=false
    echo "  pre-release published (production tills do not see it)."
  else
    gh release edit "$RELEASE_TAG" --repo "$GH_REPO" --draft=false --latest
    echo "  release published."
  fi
fi
RELEASE_URL="https://github.com/$GH_REPO/releases/download/$RELEASE_TAG"

if [ "$PRERELEASE" = 1 ]; then
  echo ""
  echo "══ Pre-release v$VERSION published — the homepage manifest was NOT changed. ══"
  echo "  Test it:  on a test till set KIOSK_UPDATE_ENDPOINT=$RELEASE_URL/latest.json"
  echo "            then Settings → Desktop → Updates (docs/desktop/AUTO_UPDATE.md)."
  echo "  Roll out: gh release edit $RELEASE_TAG --repo $GH_REPO --prerelease=false --latest"
  echo "            then: (cd frontend && DESKTOP_DOWNLOAD_BASE_URL=$RELEASE_URL bun run pack:desktop-downloads)"
  exit 0
fi

# ── Republish the download manifest (homepage button) ──────────────────────
say "Republishing the site download manifest"
(cd "$FRONTEND" && DESKTOP_DOWNLOAD_BASE_URL="$RELEASE_URL" bun run pack:desktop-downloads)

echo ""
echo "══ Done! ══"
echo "  Release:   https://github.com/$GH_REPO/releases/tag/$RELEASE_TAG"
echo "  Manifest:  frontend/public/downloads/desktop/manifest.json (now points at the release)"
echo ""
echo "  Next steps:"
echo "   1. Commit the manifest (and any small installers) in the frontend repo and deploy."
echo "   2. The homepage button then downloads the new installer directly."
echo "   3. Sign the Windows installer for SmartScreen if you haven't (bundle > windows > signCommand)."
