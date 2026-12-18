#!/bin/bash
# Builds the public installer: target-dist/release/bundle/nsis/newrecord_<version>_x64-setup.exe
# - UI files minified (no comments) into target-dist/ui, which the installer's app embeds;
# - no debug info or symbols, and no build-machine paths in the exe.
# Run from WSL in the repo. Builds on Windows (cargo, Node and the Tauri CLI through npx).
set -euo pipefail
cd "$(dirname "$0")/.."
REPO_WIN='E:\dev\league-recorder'
DIST=target-dist
rm -rf "$DIST/ui"
mkdir -p "$DIST"
cp -r app/ui "$DIST/ui"
npx --yes esbuild@0.24.2 app/ui/app.js --minify --legal-comments=none --log-level=warning --outfile="$DIST/ui/app.js" --allow-overwrite
npx --yes esbuild@0.24.2 app/ui/app.css --minify --legal-comments=none --log-level=warning --outfile="$DIST/ui/app.css" --allow-overwrite
python3 - "$DIST/ui/index.html" <<'EOF'
import re, sys
p = sys.argv[1]
s = open(p, encoding='utf-8').read()
s = re.sub(r'<!--.*?-->', '', s, flags=re.S)
open(p, 'w', encoding='utf-8').write(s)
EOF
# Relative to app\ (tauri.conf.json's folder): the exe embeds this path.
cat > "$DIST/tauri.dist.json" <<EOF
{ "build": { "frontendDist": "../$DIST/ui" } }
EOF
cat > "$DIST/build.bat" <<EOF
@echo off
cd /d $REPO_WIN\\app
set CARGO_TARGET_DIR=$REPO_WIN\\$DIST
set CARGO_PROFILE_RELEASE_DEBUG=false
set CARGO_PROFILE_RELEASE_STRIP=symbols
set "RUSTFLAGS=--remap-path-prefix=$REPO_WIN=newrecord --remap-path-prefix=%USERPROFILE%=~"
rem Low priority and 6 jobs: the build must leave the PC usable.
set CARGO_BUILD_JOBS=6
start /belownormal /wait /b cmd /c npx --yes @tauri-apps/cli@2 build --bundles nsis --config $REPO_WIN\\$DIST\\tauri.dist.json
EOF
for i in 1 2 3 4 5; do
  out=$(cmd.exe /c "$REPO_WIN\\$DIST\\build.bat" 2>&1) && rc=0 || rc=$?
  grep -q UtilAcceptVsock <<<"$out" && [ $rc -ne 0 ] && { sleep 2; continue; }
  break
done
echo "$out" | grep -E "error|warning|Finished|Built|bundle|setup\.exe" | grep -v "^\s*$" | tail -20
exit $rc
