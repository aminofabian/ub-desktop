#!/usr/bin/env bash
# Populates desktop/src-tauri/Resources/ with jlink JRE, MariaDB 10.11, bootJar,
# and application-desktop.properties before `cargo tauri build`.
#
# See DESKTOP_INSTALLATION.md §§7–8 and §12.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
RES="$ROOT/desktop/src-tauri/Resources"
BACKEND="$ROOT/backend"
FRONTEND="$ROOT/frontend"

echo "══ Prepare Tauri bundle resources ══"

# The Tauri shell embeds desktop/dist/ into the exe/app at build time and
# shows it while MariaDB + the JVM boot. A missing page means a blank window,
# so materialise it from the committed stub when absent.
if [[ ! -f "$ROOT/desktop/dist/index.html" ]]; then
  mkdir -p "$ROOT/desktop/dist/fonts" "$ROOT/desktop/dist/textures"
  cp "$SCRIPT_DIR/splash-stub.html" "$ROOT/desktop/dist/index.html"
  cp "$FRONTEND/app/fonts/cormorant/cormorant-garamond-latin-400-normal.woff2" \
    "$FRONTEND/app/fonts/cormorant/cormorant-garamond-latin-400-italic.woff2" \
    "$FRONTEND/app/fonts/manrope/manrope-latin-400-normal.woff2" \
    "$FRONTEND/app/fonts/manrope/manrope-latin-600-normal.woff2" \
    "$FRONTEND/app/fonts/geist-mono/geist-mono-latin-400-normal.woff2" \
    "$ROOT/desktop/dist/fonts/"
  cp "$FRONTEND/public/textures/paper-grain.png" "$ROOT/desktop/dist/textures/"
  echo "   splash: copied splash-stub.html + assets -> desktop/dist/"
fi

echo "── 1. Frontend static export ──"
cd "$FRONTEND"
bun run build:desktop

echo "── 2. Backend bootJar + jlink JRE + MariaDB ──"
cd "$BACKEND"
./gradlew bootJar downloadMariaDb jlinkJre -Pdesktop=true --no-daemon

JAR="$(ls -1 "$BACKEND/build/libs"/kiosk-desktop-*.jar 2>/dev/null | head -1)"
if [[ -z "$JAR" || ! -f "$JAR" ]]; then
  echo "error: kiosk-desktop bootJar not found under $BACKEND/build/libs" >&2
  exit 1
fi
# The UI travels inside the JAR. A stale JAR is the classic "my web changes
# aren't on the desktop" bug, so verify the export actually landed before
# spending the Tauri build on it.
if ! unzip -p "$JAR" BOOT-INF/classes/static/index.html | cmp -s - "$FRONTEND/out/index.html"; then
  echo "error: $JAR does not contain the current frontend/out/index.html." >&2
  echo "       Build the UI and JAR together:" >&2
  echo "       cd frontend && bun run build:desktop" >&2
  echo "       cd backend && ./gradlew clean bootJar -Pdesktop=true" >&2
  exit 1
fi
echo "   UI:     jar contains frontend/out/index.html"
if [[ ! -d "$BACKEND/build/jre/bin" ]]; then
  echo "error: jlink JRE missing at $BACKEND/build/jre (check JDK 21+ has jlink)" >&2
  exit 1
fi
if [[ ! -f "$BACKEND/build/mariadb/bin/mariadbd" && ! -f "$BACKEND/build/mariadb/mariadbd" ]]; then
  echo "error: MariaDB binaries missing under $BACKEND/build/mariadb" >&2
  exit 1
fi

echo "── 3. Copy into $RES ──"
rm -rf "$RES/jre" "$RES/mariadb" "$RES/jar"
mkdir -p "$RES/config" "$RES/jar"

cp -Rp "$BACKEND/build/jre" "$RES/jre"
cp "$BACKEND/src/main/resources/application-desktop.properties" "$RES/config/application.properties"
cp "$JAR" "$RES/jar/kiosk.jar"

MB_SRC="$BACKEND/build/mariadb"
mkdir -p "$RES/mariadb"
if [[ -d "$MB_SRC/bin" ]]; then
  cp -Rp "$MB_SRC/bin" "$MB_SRC/lib" "$MB_SRC/share" "$RES/mariadb/"
else
  cp -Rp "$MB_SRC"/* "$RES/mariadb/"
fi

chmod +x "$RES/mariadb"/bin/* 2>/dev/null || chmod +x "$RES/mariadb"/* 2>/dev/null || true
chmod +x "$RES/jre/bin/java" 2>/dev/null || true
# The JRE legal files and MariaDB's auth helper are read-only in the archives.
# Tauri's build script copies resources into the target on every build and
# cannot overwrite a read-only destination, so make the staged copies writable.
chmod -R u+w "$RES/jre" "$RES/mariadb" 2>/dev/null || true

# The copies tauri-build made under target/ keep those read-only bits too.
# Make them writable before the next bundle tries to overwrite them; this is
# the same EACCES guard release.sh applies to the cross-compiled Windows tree.
for d in \
  "$ROOT"/desktop/src-tauri/target/debug/jre \
  "$ROOT"/desktop/src-tauri/target/debug/mariadb \
  "$ROOT"/desktop/src-tauri/target/debug/jar \
  "$ROOT"/desktop/src-tauri/target/release/jre \
  "$ROOT"/desktop/src-tauri/target/release/mariadb \
  "$ROOT"/desktop/src-tauri/target/release/jar \
  "$ROOT"/desktop/src-tauri/target/*/debug/jre \
  "$ROOT"/desktop/src-tauri/target/*/debug/mariadb \
  "$ROOT"/desktop/src-tauri/target/*/debug/jar \
  "$ROOT"/desktop/src-tauri/target/*/release/jre \
  "$ROOT"/desktop/src-tauri/target/*/release/mariadb \
  "$ROOT"/desktop/src-tauri/target/*/release/jar; do
  if [[ -e "$d" ]]; then
    chmod -R u+w "$d" 2>/dev/null || true
  fi
done

echo "   JRE:    $(du -sh "$RES/jre" | cut -f1)"
echo "   MariaDB: $(du -sh "$RES/mariadb" | cut -f1)"
echo "   JAR:    $(du -sh "$RES/jar/kiosk.jar" | cut -f1)"
echo "══ Resources ready for Tauri bundle ══"
