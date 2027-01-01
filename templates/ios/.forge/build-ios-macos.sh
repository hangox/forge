#!/usr/bin/env bash
# macOS 原生构建机脚本模板：远端只产出无签名产物，签名永远留在 Mac 发起端。
set -euo pipefail

test "$(uname -s)" = Darwin

# 按实际工程替换以下四个占位变量
WORKSPACE="${APP_WORKSPACE:-MyApp.xcworkspace}"
SCHEME="${APP_SCHEME:-MyApp}"
APP_NAME="${APP_NAME:-MyApp}"
CONFIGURATION="${APP_CONFIGURATION:-Debug}"

if [[ -f Podfile.lock && -f Pods/Manifest.lock ]]; then
    cmp -s Podfile.lock Pods/Manifest.lock || {
        echo 'Podfile.lock 与 Pods/Manifest.lock 不一致，请先在本机同步 Pods。' >&2
        exit 2
    }
fi

out="$PWD/forge-output"
mkdir -p "$out"
work=$(mktemp -d "$out/native.XXXXXXXX")
cleanup() { rm -rf "$work"; }
trap cleanup EXIT

has_artifact_encoding() {
    local list=",${1:-}," token="$2"
    list="${list// /}"
    [[ "$list" == *",$token,"* ]]
}

# 确定性未压缩 tar：配合客户端与构建机的 zstd / 差量传输能力显著降低回传体积。
write_deterministic_tar() {
    python3 - "$1" "$2" <<'PYTAR'
from pathlib import Path
import sys
import tarfile

root = Path(sys.argv[1])
out_path = Path(sys.argv[2])
entries = [root, *sorted(root.rglob('*'))]
with tarfile.open(out_path, 'w') as archive:
    for path in entries:
        archive.add(path, arcname=path.relative_to(root.parent).as_posix(), recursive=False)
PYTAR
}

use_tar=0
if has_artifact_encoding "${FORGE_CLIENT_ARTIFACT_ENCODINGS:-}" zstd \
    && has_artifact_encoding "${FORGE_RUNNER_ARTIFACT_ENCODINGS:-}" zstd; then
    use_tar=1
fi

args=(
    -workspace "$WORKSPACE"
    -scheme "$SCHEME"
    -configuration "$CONFIGURATION"
    -derivedDataPath "$work/DerivedData"
    CODE_SIGNING_ALLOWED=NO
    CODE_SIGNING_REQUIRED=NO
)

mode="${1:?用法: build-ios-macos.sh <simulator|device>}"
case "$mode" in
    simulator)
        xcodebuild build "${args[@]}" \
            -sdk iphonesimulator \
            -destination 'generic/platform=iOS Simulator' \
            ONLY_ACTIVE_ARCH=YES
        src="$work/DerivedData/Build/Products/${CONFIGURATION}-iphonesimulator/${APP_NAME}.app"
        archive_base="app-sim.app"
        ;;
    device)
        src="$work/${APP_NAME}.xcarchive"
        xcodebuild archive "${args[@]}" \
            -sdk iphoneos \
            -destination 'generic/platform=iOS' \
            -archivePath "$src" \
            ARCHS=arm64 \
            ONLY_ACTIVE_ARCH=YES
        archive_base="app-device.xcarchive"
        ;;
    *)
        echo "不支持的模式: $mode（仅支持 simulator 或 device）" >&2
        exit 2
        ;;
esac

rm -f "$out/${archive_base}.tar" "$out/${archive_base}.zip"
if (( use_tar )); then
    write_deterministic_tar "$src" "$work/${archive_base}.tar"
    mv "$work/${archive_base}.tar" "$out/${archive_base}.tar"
else
    ditto -c -k --keepParent "$src" "$work/${archive_base}.zip"
    mv "$work/${archive_base}.zip" "$out/${archive_base}.zip"
fi
