#!/bin/bash
set -euo pipefail
# ios.preflight：只检查不构建，但必须往 FORGE_OUTPUT_DIR 写出一份检查报告作为本次 execution 的
# 真实产物——manager 对 succeeded 终态强制要求 manifest（manager/schema/api.ts:306）。
out="${FORGE_OUTPUT_DIR:?missing FORGE_OUTPUT_DIR}"
mkdir -p "$out"
{
  echo "=== xcodebuild ==="
  xcodebuild -version 2>&1
  echo "=== xcode-select ==="
  xcode-select -p 2>&1
  echo "=== iphoneos SDK ==="
  xcrun --sdk iphoneos --show-sdk-version 2>&1
  echo "=== simulator SDK ==="
  xcrun --sdk iphonesimulator --show-sdk-version 2>&1
  echo "=== simulator runtimes ==="
  xcrun simctl list runtimes 2>&1 | head -5
  echo "=== metal toolchain ==="
  xcrun -f metal 2>&1 || echo "metal NOT FOUND"
  echo "=== ruby ==="
  ruby --version 2>&1
  echo "=== cocoapods ==="
  pod --version 2>&1 || echo "pod NOT FOUND"
  echo "=== arch ==="
  uname -m
} > "$out/preflight-report.txt" 2>&1
echo "preflight OK，报告写入 $out/preflight-report.txt"
