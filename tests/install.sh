#!/bin/sh
# Exercise the real installer against the archive built by this runner, offline.
set -eu
cd "$(dirname "$0")/.."
archive=$(basename "$1")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HUX_INSTALL_DIR="$tmp/install path" PATH="$tmp:$PATH" FIXTURE="$tmp/$archive"
cp "dist/$archive" "$FIXTURE"
cp "dist/$archive.sha256" "$FIXTURE.sha256"
cat >"$tmp/curl" <<'EOF'
#!/bin/sh
set -eu
for arg in "$@"; do
  case "$arg" in
    https://github.com/wbunting/hux/releases/latest/download/*) file=${arg##*/} ;;
  esac
done
case "$file" in
  "${FIXTURE##*/}"|"${FIXTURE##*/}.sha256") cp "${FIXTURE%/*}/$file" "$arg" ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$tmp/curl"
sh site/install
"$HUX_INSTALL_DIR/hux" --version
printf 'corrupt' >> "$FIXTURE"
if sh site/install 2>"$tmp/error"; then
  echo 'Installer accepted a corrupt archive' >&2
  exit 1
fi
grep -F 'checksum mismatch' "$tmp/error"
"$HUX_INSTALL_DIR/hux" --version
