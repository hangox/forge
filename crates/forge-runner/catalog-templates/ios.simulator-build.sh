#!/bin/bash
set -euo pipefail
# ios.simulator-build：无签名 arm64 模拟器构建。架构跟随安装它的 client（FORGE_SIMULATOR_HOST_ARCH）。
# arm64 命令 = justfile build-debug-arm-sim 展开（arch-investigator 2026-08-30 实测 BUILD SUCCEEDED）。
# 产物复制到 $FORGE_OUTPUT_DIR（runner 的 execution-scoped staging）。
#
# 【本文件 source 同目录的 ios.unsigned-device-build.sh，只为拿 §7.2 的运行前断言 helper】
# 共享而不是复制的理由（以及为什么必须是"已注册 wrapper"之间共享）写在那个数组的头注释里。
# 载体脚本靠 BASH_SOURCE 守卫保证"被 source 时一行执行体都不跑"。
# ⚠️ 代价是文件间耦合：本文件现在要求载体脚本同在 catalog_dir。缺文件时下面会当场报错并指名
#    要放哪个，不会静默降级成"没有前置断言的旧形态"。
#
# ⚠️ 变量引用一律 ${VAR}：/bin/bash 3.2 在 UTF-8 locale 下会把紧跟裸 `$VAR` 的全角标点首字节
#    吞进变量名（unbound variable）。C locale 不触发，所以"我本机跑过没事"不算证据。
#
# 【machine-specific】root 是网易 Mac 当前的源码落点，换机器必须改成那台机器的真实路径。

catalog_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
carrier="$catalog_dir/ios.unsigned-device-build.sh"
if [ ! -f "$carrier" ]; then
  printf '缺少共享 helper 载体：%s\n' "$carrier" >&2
  echo "ios.simulator-build.sh 的运行前断言 helper 在那个文件里（同目录部署，见 catalog-templates/README.md）。" >&2
  exit 1
fi
# shellcheck source=./ios.unsigned-device-build.sh
. "$carrier"

root=/Users/forge-builder/ios-build/a/b/c/d/acme-app
out="${FORGE_OUTPUT_DIR:?missing FORGE_OUTPUT_DIR}"
scheme=acme_iOS
arch="${FORGE_SIMULATOR_HOST_ARCH:-arm64}"

# 参数集与前置断言共用同一个数组：断言与 build 之间才有证明关系（两个分支各自一套，见下）。
# 下面两组 token 与本次改动前逐字一致（用 stub 捕获 argv 比对过，见提交说明）。
declare -a base_args
derived=""
want_archs=""
if [ "$arch" = "x86_64" ]; then
  derived="$root/acme_iOS-build-temp/DerivedData"
  want_archs=x86_64
  base_args=(
    -workspace "$root/acme_iOS/acme_iOS.xcworkspace"
    -scheme "$scheme"
    -configuration Debug
    -sdk iphonesimulator
    -destination "generic/platform=iOS Simulator"
    -derivedDataPath "$derived"
    CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=
    ARCHS=x86_64 ONLY_ACTIVE_ARCH=YES EXCLUDED_ARCHS=arm64
    "EXCLUDED_ARCHS[sdk=iphonesimulator*]=arm64"
    DEBUG_INFORMATION_FORMAT=dwarf
  )
else
  derived="$root/acme_iOS-build-temp/DerivedData-arm64"
  want_archs=arm64
  # arm64：硬依赖 PODS_PODFILE_DIR_PATH + LIBRARY_SEARCH_PATHS 三覆盖（NEPSDK/Lame/AmrCodec）。
  # ⚠️ 这条 PATH 下**跑不到 pod 也能构建成功**，前提是本轮不做协议级源码同步（docs/design/18 §8.5.4）：
  #    Pods 是预置在工程里、由 PODS_PODFILE_DIR_PATH 指过去，构建期压根不跑 `pod install`。
  #    ⇒ 等 P2 把 Pods 纳入构建期，"pod 在 job 环境里可用"必须重新成为模拟器目标的门槛，
  #       不能因为"现在不需要"就把它永久摘掉。（方向正确的修复会让人停止追问它的边界——见 05 号纪实。）
  # LIBRARY_SEARCH_PATHS 里 \$(inherited) 必须转义——让 xcodebuild 收到字面 $(inherited)（追加工程
  # 原有搜索路径，含 Pods 的 libs），而不是被 bash 当命令替换展开（上次失败根因：丢 $(inherited)
  # 后 Pods 的 LIBRARY_SEARCH_PATHS 被整段覆盖，ld 找不到 -lCCCoreBizLib）。
  base_args=(
    -workspace "$root/acme_iOS/acme_iOS.xcworkspace"
    -scheme "$scheme"
    -configuration Debug
    -sdk iphonesimulator
    -destination "generic/platform=iOS Simulator"
    -derivedDataPath "$derived"
    CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=
    ARCHS=arm64 VALID_ARCHS=arm64 ONLY_ACTIVE_ARCH=YES EXCLUDED_ARCHS=
    DEBUG_INFORMATION_FORMAT=dwarf
    "PODS_PODFILE_DIR_PATH=$root/acme_iOS/.pure-arm-sim-overrides/pod-lock"
    "LIBRARY_SEARCH_PATHS=$root/acme_iOS/.pure-arm-sim-overrides/NEPSDK/debug $root/acme_iOS/.pure-arm-sim-overrides/Lame $root/acme_iOS/.pure-arm-sim-overrides/AmrCodec/lib \$(inherited)"
  )
fi

# ---- 运行前断言（§7.2「各变体统一验收」；helper 来自载体脚本）--------------------------------
# 模拟器这一路的原始教训就是"BUILD SUCCEEDED 但产物在 Apple Silicon 模拟器上装不上"
# （§7.2 记的 2026-08-30：ARCHS=x86_64 编出的产物 Failed to find matching arch）。
# 事后 lipo 能证明切片对，证明不了这次用的确实是 iphonesimulator SDK / 这条输出路径。
settings="$(xcodebuild "${base_args[@]}" -showBuildSettings)"
fail=0
printf '==> 运行前构建设置断言（target: %s，请求架构: %s）\n' "${FORGE_TARGET:-ios.simulator-build}" "$want_archs"
forge_expect_eq "$settings" PLATFORM_NAME iphonesimulator || fail=1
forge_expect_re "$settings" SDK_NAME '^iphonesimulator[0-9.]*$' || fail=1
forge_expect_eq "$settings" EFFECTIVE_PLATFORM_NAME -iphonesimulator || fail=1
forge_expect_eq "$settings" ARCHS "$want_archs" || fail=1        # 跟随 client 上报的宿主架构，不是编译机
forge_expect_prefix "$settings" BUILD_DIR "$derived" || fail=1
forge_expect_eq "$settings" CODE_SIGNING_ALLOWED NO || fail=1    # 模拟器目标全程不签名（§7.2）
if [ "$fail" != 0 ]; then
  echo "运行前构建设置断言未通过——已放弃构建（模拟器目标装不上的典型形态就是设置错配，不产出比产出好）" >&2
  exit 1
fi

xcodebuild "${base_args[@]}" build

app="$derived/Build/Products/Debug-iphonesimulator/$scheme.app"
[ -d "$app" ] || { printf '未找到产物 %s\n' "$app" >&2; exit 1; }

# ---- 事后校验（与 device 那条对称，leader 批准后补）：产物不能是个空壳 -------------------------
# 为什么必须在构建端挡：client 对"目录根在清单里没有任何后代叶子"是**硬拒**（`b3d9cdc`），而它的
# 文案写"通常是还不支持递归 manifest 的旧 runner"。空壳走到那边会被归因成 runner 版本问题 ——
# 真实原因（产物是空的）只有构建端知道。这正是 §㉞ 那一类：不是沉默，是**说了但说错**，
# 会让人去查 runner 版本而不是查构建。
# 事后第二层（leader 批准，本轮最后一个代码改动）：lipo 断言**产出**的切片。
# 运行前那条只证明 xcodebuild 被要求编某个架构，不证明产出的就是它——§7.2 记的那次
# "x86_64 产物在 Apple Silicon 模拟器上装不上"正落在这两件事中间。
# 一条 lipo 同时盖两格：错切片，以及"主可执行文件压根不是 Mach-O"（lipo 对它 fatal + rc=1）。
# 后者 client 三处都盖不到：架构闸按 target 定（Archive 恒 None）、"整棵没有 Mach-O"的披露判的是
# 全树（有一个 framework 是 Mach-O 就不响）、上面的 `-s` 只管非零字节。contains 判据与 device 同形。
exec_bin="$(/usr/libexec/PlistBuddy -c "Print :CFBundleExecutable" "$app/Info.plist" 2>/dev/null)" || exec_bin=""
if [ -z "$exec_bin" ]; then
  printf '未读到 %s/Info.plist 里的 CFBundleExecutable（产物不成其为 App，拒绝交付）\n' "$app" >&2
  exit 1
fi
if [ ! -s "$app/$exec_bin" ]; then
  # 用 `-s`（存在**且非零字节**）而不是 `-f`：0 字节的 Mach-O 仍然是一个"合法叶子"，会顺利过掉
  # client 的"有没有后代叶子"检查、拉回一个装不上的 App —— 那是同一个"产物为空"问题的另一种形态。
  printf '产物缺少它声明的可执行文件或其为 0 字节：%s/%s（空壳，拒绝交付）\n' "$app" "$exec_bin" >&2
  exit 1
fi
printf 'CFBundleExecutable=%s（%s 字节）\n' "$exec_bin" "$(wc -c < "$app/$exec_bin" | tr -d ' ')"

# `-archs` 读不出即"不是 Mach-O"，单独报一层（把 lipo 原文一并打出来，不只给结论）。
if ! slices="$(lipo -archs "$app/$exec_bin" 2>&1)"; then
  printf 'lipo 读不出架构（主可执行文件不是 Mach-O 就会走到这里）：%s/%s\n  lipo 原文：%s\n' \
    "$app" "$exec_bin" "$slices" >&2
  exit 1
fi
printf '架构切片: %s（本次目标 %s）\n' "$slices" "${want_archs}"
if ! printf '%s\n' "$slices" | tr ' ' '\n' | command grep -qx "${want_archs}"; then
  printf '产物切片不含本次目标要求的 %s（目标架构跟随 client 本机，不是编译机）——拒绝交付\n' "${want_archs}" >&2
  exit 1
fi

mkdir -p "$out"
/usr/bin/ditto "$app" "$out/$scheme.app"
echo "产物已复制到 $out/$scheme.app"
