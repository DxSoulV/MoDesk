#!/usr/bin/env bash
# 生成 flutter-rust-bridge 文件（复刻 .github/workflows/bridge.yml，flutter 3.22.3）。
# 产物：src/bridge_generated{,.io}.rs、flutter/lib/generated_bridge{,.freezed}.dart、
#       flutter/{macos,ios}/Runner/bridge_generated.h
set -euo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

export PATH="/opt/flutter-3.22.3/bin:$PATH"

# 与 bridge.yml 一致：3.22.3 解析需较新的 Dart，先降级 extended_text
sed -i -e 's/extended_text: 14.0.0/extended_text: 13.0.0/g' flutter/pubspec.yaml
(cd flutter && flutter pub get)

~/.cargo/bin/flutter_rust_bridge_codegen \
  --rust-input ./src/flutter_ffi.rs \
  --dart-output ./flutter/lib/generated_bridge.dart \
  --c-output ./flutter/macos/Runner/bridge_generated.h
cp ./flutter/macos/Runner/bridge_generated.h ./flutter/ios/Runner/bridge_generated.h

ls -l \
  src/bridge_generated.rs \
  src/bridge_generated.io.rs \
  flutter/lib/generated_bridge.dart \
  flutter/lib/generated_bridge.freezed.dart \
  flutter/macos/Runner/bridge_generated.h

# bridge 用 3.22.3 的依赖解析生成；APK 构建用 3.24.5 + 原始 pubspec，
# 还原 pubspec/lock（GH 上二者分属不同 job，这里同一工作区需手工还原）。
git checkout -- flutter/pubspec.yaml flutter/pubspec.lock
