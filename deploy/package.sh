#!/usr/bin/env bash
# 在开发机上打安装包：dist/predict-preopen-<版本>-<架构>.tar.gz
#
# 用法：deploy/package.sh [x86_64|aarch64]
# 装了 zig 和 cargo-zigbuild 时按 glibc 2.31 编译（Debian 11、Ubuntu 20.04 及以后都能跑），也能给 ARM 机器交叉编译；
# 没装时用本机工具链编译，只能放到系统版本不比本机旧、架构相同的服务器上。
#   装法：pip install ziglang && cargo install --locked cargo-zigbuild
set -euo pipefail
cd "$(dirname "$0")/.."
ARCH=${1:-$(uname -m)}
TARGET=$ARCH-unknown-linux-gnu
if command -v cargo-zigbuild >/dev/null 2>&1; then
  rustup target add "$TARGET" >/dev/null 2>&1 || true
  cargo zigbuild --locked --release --bin predict-preopen --target "$TARGET.2.31"
  BIN=target/$TARGET/release/predict-preopen
else
  [ "$ARCH" = "$(uname -m)" ] || { echo "❌ 给别的架构编译要先装 cargo-zigbuild" >&2; exit 1; }
  echo "⚠️  没有 cargo-zigbuild：这个包只能放到 glibc 不低于 $(getconf GNU_LIBC_VERSION) 的机器上"
  cargo build --locked --release --bin predict-preopen
  BIN=target/release/predict-preopen
fi
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
NAME=predict-preopen-$VERSION-$ARCH
OUT=dist/$NAME
rm -rf "$OUT"
mkdir -p "$OUT"
cp "$BIN" "$OUT/"
# 只打包 Git 里有的文件：顺手放在目录里的 .env 之类绝不能跟着出去
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  git ls-files -z deploy docs README.md tools/lab | xargs -0 cp --parents -t "$OUT"
else
  cp -R deploy docs README.md "$OUT/"
  mkdir -p "$OUT/tools" && cp -R tools/lab "$OUT/tools/"
  find "$OUT" -name '.env' -delete
fi
(cd "$OUT" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum >SHA256SUMS)
tar -C dist --owner=0 --group=0 -czf "dist/$NAME.tar.gz" "$NAME"
(cd dist && sha256sum "$NAME.tar.gz" | tee "$NAME.tar.gz.sha256")
echo "✅ dist/$NAME.tar.gz（$(du -h "dist/$NAME.tar.gz" | cut -f1)）"
