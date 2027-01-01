#!/usr/bin/env bash
# Linux 容器构建 iOS 脚本骨架：搭配 docker/ios-linux/ 三包分层镜像使用。
# 请按项目实际工具链（Swift Build / x86Sim 等）替换下方编译命令段。
set -euo pipefail

test "$(uname -s)" = Linux

mode="${1:?用法: build-ios-sim-linux.sh <simulator|device>}"
out="$PWD/forge-output"
mkdir -p "$out"

# 跨作业缓存卷默认挂载在 /ic（见 .forge/config.toml 中 [[tasks.*.cache]]）
cache_root="${FORGE_IOS_CACHE_DIR:-/ic}"
mkdir -p "$cache_root"

case "$mode" in
    simulator)
        echo "TODO: 在此接入 Linux x86_64 模拟器编译命令，并将产物归档到 $out/app-sim-x86_64.app.tar" >&2
        exit 2
        ;;
    device)
        echo "TODO: 在此接入 Linux arm64 真机无签名归档命令，并将产物归档到 $out/app-device-arm64.xcarchive.tar" >&2
        exit 2
        ;;
    *)
        echo "不支持的模式: $mode（仅支持 simulator 或 device）" >&2
        exit 2
        ;;
esac
