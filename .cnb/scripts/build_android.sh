#!/usr/bin/env bash
# MoDesk Android APK 构建（cnb 云构建）。
# 复刻 .github/workflows/flutter-build.yml 的 android job：
#   vcpkg 依赖 -> cargo-ndk 出 liblibrustdesk.so -> libtailcat c-shared ->
#   jniLibs 组装 -> flutter build apk --split-per-abi（临时 debug 签名）
# 环境变量（按钮输入 → 流水线 env）：
#   ABIS    "aarch64 armv7 x86_64" 的任意组合
#   VERSION 版本号（--build-name）
#   FAT_APK "true" 时在勾满三 ABI 的前提下额外打合并包
set -euo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

# web_trigger 多选按分号传值；也兼容手写逗号分隔的按钮默认值。
ABIS="${ABIS//;/ }"
ABIS="${ABIS//,/ }"
FAT_APK="${FAT_APK:-false}"
: "${ABIS:?ABIS 未设置}"
: "${VERSION:?VERSION 未设置}"
if [ "$FAT_APK" = "true" ] && [ "$(echo $ABIS | wc -w)" -lt 3 ]; then
  echo "FAT_APK=true 但未全选三 ABI，关闭合并包"
  FAT_APK=false
fi

# 二进制里报告给用户的版本号：hbb_common 的 gen_version() 读 MODESK_VERSION
# 覆盖 Cargo.toml（否则 APK 内置版本会是 Cargo.toml 的 1.5.3，与 --build-name 不一致）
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

NDK_LLVM="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
JNILIBS="flutter/android/app/src/main/jniLibs"
mkdir -p dist

# CNB 构建节点直接访问 repo.maven.apache.org 会被限流（429）；
# Gradle init script 把官方仓库映射到国内镜像，不动仓库自带的 android/*.gradle。
export GRADLE_USER_HOME="${GRADLE_USER_HOME:-/root/.gradle}"
mkdir -p "$GRADLE_USER_HOME"
cp "$REPO_ROOT/.cnb/scripts/gradle-mirrors.init.gradle" "$GRADLE_USER_HOME/init.gradle"
echo "== 参数：ABIS=[$ABIS] VERSION=$VERSION FAT_APK=$FAT_APK"

# 与 GH job 相同的两处 sed：加大 gradle JVM；临时 debug 签名
sed -i "s/org.gradle.jvmargs=-Xmx1024M/org.gradle.jvmargs=-Xmx2g/g" \
  flutter/android/gradle.properties || true
sed -i "s/signingConfigs.release/signingConfigs.debug/g" \
  flutter/android/app/build.gradle || true

# build_one <cargo-target> <jni-abi> <flutter-platform> <go-arch> <tailcat-triple> <sysroot-lib> <short-name>
build_one() {
  local target="$1" abi="$2" platform="$3" goarch="$4" triple="$5" syslib="$6" short="$7"
  echo "==================== [$abi] vcpkg 依赖 ===================="
  ./flutter/build_android_deps.sh "$abi"
  echo "==================== [$abi] liblibrustdesk.so ===================="
  rustup target add "$target"
  case "$target" in
    aarch64-linux-android)   ./flutter/ndk_arm64.sh ;;
    armv7-linux-androideabi) ./flutter/ndk_arm.sh ;;
    x86_64-linux-android)    ./flutter/ndk_x64.sh ;;
    *) echo "unsupported target $target"; exit 1 ;;
  esac

  echo "==================== [$abi] libtailcat.so ===================="
  local tcb; tcb="$(mktemp -d)"
  (
    cd "$tcb"
    go mod init tcbuild
    go get github.com/tailscale/tailcat@v0.7.1-0.20261119042437-c14b171db436
    # MoDesk 嵌入式补丁（log_file 解码器 + 安卓 netmon 兜底）
    rm -rf tailcat-diag
    cp -r "$(go env GOMODCACHE)/github.com/tailscale/tailcat@v0.7.1-0.20261119042437-c14b171db436" tailcat-diag
    chmod -R u+w tailcat-diag
    ( cd tailcat-diag \
      && git apply -p2 --ignore-whitespace "$REPO_ROOT/patches/tailcat-embedded-fixes.patch" ) \
      || { echo "::error tailcat patch failed"; exit 1; }
    go mod edit -replace github.com/tailscale/tailcat=./tailcat-diag
    CC="$NDK_LLVM/bin/${triple}-clang" \
      CGO_ENABLED=1 GOOS=android GOARCH="$goarch" \
      go build -buildmode=c-shared -trimpath -ldflags="-s -w -buildid=" \
        -o libtailcat.so github.com/tailscale/tailcat/cmd/libtailcat
    mkdir -p "$REPO_ROOT/$JNILIBS/$abi"
    cp libtailcat.so "$REPO_ROOT/$JNILIBS/$abi/libtailcat.so"
  )
  rm -rf "$tcb"

  echo "==================== [$abi] jniLibs 组装 ===================="
  mkdir -p "$JNILIBS/$abi"
  cp "$NDK_LLVM/sysroot/usr/lib/$syslib/libc++_shared.so" "$JNILIBS/$abi/libc++_shared.so"
  cp "target/$target/release/liblibrustdesk.so" "$JNILIBS/$abi/librustdesk.so"
  ls -l "$JNILIBS/$abi"

  echo "==================== [$abi] flutter build apk ===================="
  ( cd flutter \
    && flutter build apk --release \
         --build-name="$VERSION" --target-platform="$platform" --split-per-abi )
  local srcapk
  case "$abi" in
    arm64-v8a)    srcapk="app-arm64-v8a-release.apk" ;;
    armeabi-v7a)  srcapk="app-armeabi-v7a-release.apk" ;;
    x86_64)       srcapk="app-x86_64-release.apk" ;;
  esac
  mv "flutter/build/app/outputs/flutter-apk/$srcapk" "dist/MoDesk-$VERSION-$short.apk"
  ls -l "dist/MoDesk-$VERSION-$short.apk"
}

for a in $ABIS; do
  case "$a" in
    aarch64)
      build_one aarch64-linux-android arm64-v8a android-arm64 arm64 \
        aarch64-linux-android21 aarch64-linux-android aarch64 ;;
    armv7)
      build_one armv7-linux-androideabi armeabi-v7a android-arm arm \
        armv7a-linux-androideabi21 arm-linux-androideabi armv7 ;;
    x86_64)
      build_one x86_64-linux-android x86_64 android-x64 amd64 \
        x86_64-linux-android21 x86_64-linux-android x86_64 ;;
    *) echo "::error 未知 ABI：$a（可用：aarch64 armv7 x86_64）"; exit 1 ;;
  esac
done

if [ "$FAT_APK" = "true" ]; then
  n=$(echo $ABIS | wc -w)
  if [ "$n" -lt 3 ]; then
    echo "FAT_APK=true 但未全选三 ABI（当前 $n 个），跳过合并包"
  else
    echo "==================== [universal] flutter build apk ===================="
    ( cd flutter && flutter build apk --release --build-name="$VERSION" )
    mv "flutter/build/app/outputs/flutter-apk/app-release.apk" \
       "dist/MoDesk-$VERSION-universal.apk"
    ls -l "dist/MoDesk-$VERSION-universal.apk"
  fi
fi

echo "==================== 产物 ===================="
ls -l dist/
sha256sum dist/*.apk | tee dist/sha256sums.txt
