#!/usr/bin/env bash
# Render the Homebrew formula and the stable AUR package for a tagged release.
#
#   packaging/render-release.sh 0.2.0 /path/to/output
#
# Downloads the GitHub source tarball for tag v<version>, pins its SHA-256, and writes:
#   <output>/homebrew/Formula/hux.rb   -> copy into the wbunting/homebrew-hux tap
#   <output>/aur/hux/PKGBUILD          -> push with .SRCINFO to the AUR "hux" repo
#   <output>/aur/hux/.SRCINFO
# The tag must already exist: release checksums are never skipped.
set -euo pipefail

version=${1:?usage: render-release.sh <version> <output-dir>}
out=${2:?usage: render-release.sh <version> <output-dir>}
version=${version#v}
repo_url=https://github.com/wbunting/hux
tarball_url="$repo_url/archive/refs/tags/v$version.tar.gz"

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
curl -fsSL --retry 3 -o "$scratch/source.tar.gz" "$tarball_url"
sha256=$(sha256sum "$scratch/source.tar.gz" | cut -d' ' -f1)

mkdir -p "$out/homebrew/Formula" "$out/aur/hux"

cat >"$out/homebrew/Formula/hux.rb" <<EOF
class Hux < Formula
  desc "Rust TUI, headless CLI, and ACP proxy for native AI coding agents"
  homepage "$repo_url"
  url "$tarball_url"
  sha256 "$sha256"
  license "MIT"
  head "$repo_url.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args(path: "crates/hux-cli"), "--bin", "hux"
    doc.install "config.example.toml"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/hux --version")
    assert_match "[defaults]", shell_output("#{bin}/hux init --toml --stdout")
  end
end
EOF

cat >"$out/aur/hux/PKGBUILD" <<EOF
# Maintainer: Will Bunting
pkgname=hux
pkgver=$version
pkgrel=1
pkgdesc='Rust TUI, headless CLI, and ACP proxy for native AI coding agents'
arch=('x86_64' 'aarch64')
url='$repo_url'
license=('MIT')
depends=('glibc' 'libgcc')
makedepends=('cargo')
conflicts=('hux-git')
source=("\$pkgname-\$pkgver.tar.gz::\$url/archive/refs/tags/v\$pkgver.tar.gz")
sha256sums=('$sha256')

prepare() {
  cd "\$pkgname-\$pkgver"
  cargo fetch --locked
}

build() {
  cd "\$pkgname-\$pkgver"
  CARGO_TARGET_DIR=target cargo build --frozen --release -p hux-cli --bin hux
}

check() {
  cd "\$pkgname-\$pkgver"
  target/release/hux --version
  target/release/hux init --toml --stdout >/dev/null
}

package() {
  cd "\$pkgname-\$pkgver"
  install -Dm755 target/release/hux "\$pkgdir/usr/bin/hux"
  install -Dm644 LICENSE "\$pkgdir/usr/share/licenses/hux/LICENSE"
  install -Dm644 config.example.toml "\$pkgdir/usr/share/doc/hux/config.example.toml"
}
EOF

if command -v makepkg >/dev/null; then
  (cd "$out/aur/hux" && makepkg --printsrcinfo >.SRCINFO)
else
  echo "makepkg not found: generate .SRCINFO on Arch with 'makepkg --printsrcinfo'" >&2
fi

echo "v$version sha256=$sha256"
echo "wrote $out/homebrew/Formula/hux.rb and $out/aur/hux/"
