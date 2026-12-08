#!/usr/bin/env bash
# MoDesk Linux x86_64 deb 构建（cnb 云构建）。
# 复刻 .github/workflows/flutter-build.yml 的 build-rustdesk-linux（x86_64 分支）：
#   bridge(3.22.3) -> vcpkg x64-linux -> libtailcat.so -> build.py --flutter -> deb
# 环境变量（按钮输入 → 流水线 env）：
#   VERSION 版本号（同时写入 MODESK_VERSION，决定二进制内置版本）
#   TAG     可选，非空时流水线会额外创建 Release 并上传 deb
set -euo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

: "${VERSION:?VERSION 未设置}"
export MODESK_VERSION="$VERSION"

# build.rs 生成 src/version.rs，但 target 卷缓存命中时不会重跑 build script；
# 从干净 checkout 构建前先显式生成，避免 rustc 找不到 VERSION/BUILD_DATE。
rust_build_script="$(find target -path '*/release/build/rustdesk-*/build-script-build' -type f -print -quit 2>/dev/null || true)"
if [ -n "$rust_build_script" ]; then
  CARGO_CFG_TARGET_OS="" CARGO_CFG_TARGET_ARCH="" "$rust_build_script" 2>/dev/null || true
else
  cargo build --locked --release -q 2>/dev/null || true
fi
: "${MODESK_VERSION:?}"
test -f src/version.rs || { echo "::error 生成 src/version.rs 失败"; exit 1; }
export VCPKG_ROOT="${VCPKG_ROOT:-/opt/artifacts/vcpkg}"
mkdir -p dist res/tailcat

echo "== 参数：VERSION=$VERSION TAG=${TAG:-}"

echo "==================== 生成 bridge（flutter 3.22.3） ===================="
bash "$REPO_ROOT/.cnb/scripts/gen_bridge.sh"

echo "==================== 准备 vcpkg ===================="
if [ ! -x "$VCPKG_ROOT/vcpkg" ]; then
  git init "$VCPKG_ROOT"
  git -C "$VCPKG_ROOT" remote add origin https://github.com/microsoft/vcpkg.git
  ok=1
  for i in 1 2 3; do
    git -C "$VCPKG_ROOT" fetch --depth 1 origin "$VCPKG_COMMIT_ID" && ok=0 && break
    sleep 10
  done
  [ $ok -eq 0 ] || { echo 'vcpkg fetch failed'; exit 1; }
  git -C "$VCPKG_ROOT" checkout FETCH_HEAD
  "$VCPKG_ROOT/bootstrap-vcpkg.sh" -disableMetrics
fi
# 卷里是 git fetch --depth 1 的浅克隆；vcpkg baseline 引用其它 tree 对象时会
# read-tree 失败。子模块引用要能取到任意历史对象，修复后 vcpkg 才能正常解析版本。
if [ -d "$VCPKG_ROOT/.git/shallow" ] && [ -f "$VCPKG_ROOT/.git/shallow" ]; then
  git -C "$VCPKG_ROOT" fetch --unshallow --tags -q || \
    git -C "$VCPKG_ROOT" fetch --depth=2147483647 --tags -q
fi
"$VCPKG_ROOT/vcpkg" version

echo "==================== vcpkg 依赖（x64-linux） ===================="
"$VCPKG_ROOT/vcpkg" install --triplet x64-linux --x-install-root="$VCPKG_ROOT/installed"

echo "==================== libtailcat.so ===================="
tc="$(mktemp -d)"
(
  cd "$tc"
  go mod init tcbuild
  go get github.com/tailscale/tailcat@v0.7.1-0.20261119042437-c14b171db436
  rm -rf tailcat-diag
  cp -r "$(go env GOMODCACHE)/github.com/tailscale/tailcat@v0.7.1-0.20261119042437-c14b171db436" tailcat-diag
  chmod -R u+w tailcat-diag
  ( cd tailcat-diag && git apply -p2 --ignore-whitespace "$REPO_ROOT/patches/tailcat-embedded-fixes.patch" ) \
    || { echo "::error tailcat patch failed"; exit 1; }
  go mod edit -replace github.com/tailscale/tailcat=./tailcat-diag
  CGO_ENABLED=1 go build -buildmode=c-shared -trimpath -ldflags="-s -w -buildid=" \
    -o "$REPO_ROOT/res/tailcat/libtailcat.so" github.com/tailscale/tailcat/cmd/libtailcat
)
rm -rf "$tc"
ls -l res/tailcat/libtailcat.so

echo "==================== build.py（flutter linux + deb） ===================="
# build.py 在 Ubuntu 上判定 packaging 分支为 deb，产物为仓库根目录的 rustdesk-<cargo version>.deb
python3 build.py --flutter --hwcodec --vram

deb="$(ls -1t rustdesk*.deb ../rustdesk*.deb 2>/dev/null | head -1 || true)"
[ -n "$deb" ] || { echo "::error 未找到 deb 产物"; ls -l; exit 1; }
cp "$deb" "dist/MoDesk-$VERSION-x86_64.deb"

echo "==================== rpm（Fedora） ===================="
pushd "$REPO_ROOT"
HBB="$PWD" rpmbuild ./res/rpm-flutter.spec -bb
shopt -s nullglob
for f in "$HOME"/rpmbuild/RPMS/x86_64/rustdesk*.rpm; do
  cp "$f" "dist/MoDesk-$VERSION-x86_64.rpm"
done
rm -f "$HOME"/rpmbuild/RPMS/x86_64/rustdesk*.rpm
shopt -u nullglob

echo "==================== rpm（openSUSE） ===================="
HBB="$PWD" rpmbuild ./res/rpm-flutter-suse.spec -bb
shopt -s nullglob
for f in "$HOME"/rpmbuild/RPMS/x86_64/rustdesk*.rpm; do
  cp "$f" "dist/MoDesk-$VERSION-x86_64-suse.rpm"
done
shopt -u nullglob
popd

echo "==================== 产物 ===================="
ls -l dist/
sha256sum dist/* | tee dist/sha256sums.txt
