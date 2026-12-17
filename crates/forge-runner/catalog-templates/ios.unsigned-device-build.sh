#!/bin/bash
set -euo pipefail
# ios.unsigned-device-build —— iphoneos SDK 编译链路验证，**不签名**，产物不可安装。
# （target 语义见 docs/design/18-iOS远程构建实施与验证计划.md §7.2）
#
# 【本文件同时承担两个角色，看清再改】
#  1. 作为 wrapper 被执行：跑 forge_run_unsigned_device_build()，即 iphoneos/unsigned 构建。
#  2. 作为 helper 库被 source：`ios.device-build.sh` 委托它（同一个构建、打开签名开关），
#     `ios.simulator-build.sh` source 它取 §7.2 的运行前断言 helper（只用函数，不跑构建）。
#     角色 2 成立靠的是文件末尾那个 `BASH_SOURCE[0] = $0` 守卫——**被 source 时只导出函数体
#     以外的东西都不执行**。所以新增顶层语句一律放进那个执行体函数，放在顶层会污染 source 方。
#
# 为什么共享而不是各复制一份（设计文档 §7.2 的原话：两者「共享同一套编译参数基线，签名相关
# flag 是唯一差异，**不是两套独立命令**」）：同一条链接/架构/断言修复只会落到你当时在修的那一个
# 文件，另一个原样留着旧逻辑，而 diff 里"另一个文件一行没动"看起来完全正常——审查、编译、测试
# 三层全都看不见。
#
# 为什么这个洞在"委托 / source 已注册 wrapper"这个方案下是补住的：这几个文件都是 catalog 认领的
# **已注册 wrapper**，改它 → 它自己的 digest 变 → catalog revision 变 → factsHash 变 → 下一次
# job 在 exec/native_plan.rs:137 的 selected_facts_hash 校验处当场被拒。
# ⚠️ 反过来，把 helper 抽进一个没被认领的 `_common.sh` 就**没有**这个保证——它不在 revision 里，
#    改了静默无声。这正是"看起来更干净"的那个写法，别这么写。
#
# ⚠️ 被 source 的代价是**文件间耦合**：simulator/device 两个 wrapper 现在依赖本文件同在
#    catalog_dir。少一个文件的现象是构建期当场报错（消息里写了要放哪个），不是静默降级。
#    crates/forge-runner/deploy-macos-native/init.sh 用通配部署全部模板，正常部署路径不会缺。
#
# 【machine-specific】root 是网易 Mac 当前的源码落点，换机器必须改成那台机器的真实路径。
#
# ⚠️ 本文件里 **变量引用一律写 ${VAR}**，不是风格问题：/bin/bash 3.2（macOS 自带，也就是这里的
#    解释器）在 UTF-8 locale 下会把紧跟裸 `$VAR` 的全角标点首字节吞进变量名，报 unbound variable。
#    实测 `/bin/bash -eu -c 'mode=off; echo "x: $mode（y）"'` → `mode\xef: unbound variable`。
#    C locale 下不触发——所以"我在终端里跑过没事"不成立，而 §6.5 规定 runner 用的正是 UTF-8 locale。
#    本文件初版有 4 处这种写法，其中 2 处落在断言的**成功**分支上，也就是说一次完全正常的构建
#    会死在第一条通过的断言上。扫描办法：
#      perl -CSD -ne 'print if /\$[A-Za-z_][A-Za-z0-9_]*[^\x00-\x7F]/' <各 wrapper>
#    （下面打印取值一律走 printf 的 %s 实参，就是为了让这个坑没有再犯的机会。）

# ============================================================================
# 共享断言 helper（被 source 时只有这一段生效）
# ============================================================================
# 约定：每个 forge_expect_* 收 (settings_text, key, expected)，返回 0/1，**不读也不写全局**
# ——这样另一个 wrapper source 之后可以拿它测自己那套参数，而两个 wrapper 测的是同一份逻辑。

# 每次出现输出一行「所属块<TAB>取值」。块名取自 xcodebuild 自己打的
# `Build settings for action build of target X:` 头；没有头时记 <无块名>。
# 带上块名的理由：多 target scheme 下只报"取值有 2 个"，排查会退化成"不知道被哪块卡住"。
forge_setting_occurrences() { # settings key
  printf '%s\n' "$1" | awk -v k="$2" '
    /^Build settings for action/ { blk = $0; sub(/^.*of target /, "", blk); sub(/:$/, "", blk); next }
    { line = $0; sub(/^[ \t]+/, "", line); i = index(line, " = ")
      if (i > 0 && substr(line, 1, i - 1) == k)
        printf "%s\t%s\n", (blk == "" ? "<无块名>" : blk), substr(line, i + 3) }
  '
}

# 取某 setting 的**唯一**取值。0 个（没回读到）或多个不一致都判失败，并把全部出现位置连块名打出来。
# 为什么"多个"也判失败：多 target 取值不一致时"断言它等于某值"这句话没有意义，
# 静默取第一个才是这里最该避免的错——它会随 xcodebuild 的输出顺序漂移。
forge_single_value() { # settings key
  local occ uniq n m
  occ="$(forge_setting_occurrences "$1" "$2")"
  uniq="$(printf '%s\n' "$occ" | cut -f2- | sed '/[^ ]/!d' | sort -u)"
  n="$(printf '%s\n' "$occ" | sed '/[^ ]/!d' | wc -l | tr -d ' ')"
  m="$(printf '%s\n' "$uniq" | grep -c . || true)"
  if [ "$n" = 0 ]; then
    printf '  [MISS] %s 没有被回读到（-showBuildSettings 的输出里没有这个 key）\n' "$2" >&2
    return 1
  fi
  if [ "$m" != 1 ]; then
    printf '  [MISS] %s 在 %s 处出现、取值有 %s 种（期望恰好 1 种）。逐条「块 <TAB> 取值」:\n' "$2" "$n" "$m" >&2
    printf '%s\n' "$occ" | sed 's/^/         /' >&2   # 原样列出，不做分隔符加工
    return 1
  fi
  printf '%s\n' "$uniq"
}

forge_expect_eq() { # settings key expected
  local got
  got="$(forge_single_value "$1" "$2")" || return 1
  if [ "$got" = "$3" ]; then
    printf '  [OK] %s = %s\n' "$2" "$got"
    return 0
  fi
  printf '  [MISS] %s 期望 [%s]，实际 [%s]\n' "$2" "$3" "$got" >&2
  return 1
}

forge_expect_re() { # settings key regex —— 先要求单值，再匹配
  local got
  got="$(forge_single_value "$1" "$2")" || return 1
  if printf '%s\n' "$got" | grep -Eq "$3"; then
    printf '  [OK] %s = %s（匹配 %s）\n' "$2" "$got" "$3"
    return 0
  fi
  printf '  [MISS] %s = [%s] 不匹配 %s\n' "$2" "$got" "$3" >&2
  return 1
}

# 纯字符串前缀，不进正则：路径里的 / 和 . 不值得为它做一轮转义。
forge_expect_prefix() { # settings key prefix
  local got
  got="$(forge_single_value "$1" "$2")" || return 1
  if [ "${got#"$3"}" != "$got" ]; then
    printf '  [OK] %s = %s（在 %s 下）\n' "$2" "$got" "$3"
    return 0
  fi
  printf '  [MISS] %s = [%s]，不在前缀 [%s] 下\n' "$2" "$got" "$3" >&2
  return 1
}

# ============================================================================
# 以下都是本 wrapper 自己的执行体（包在一个**不叫 main** 的函数里，避免 source 方
# 恰好也有 main 时被覆盖）：被 source 时整段不运行
# ============================================================================
forge_run_unsigned_device_build() {
  root=/Users/forge-builder/ios-build/a/b/c/d/acme-app
  out="${FORGE_OUTPUT_DIR:?missing FORGE_OUTPUT_DIR}"
  scheme=acme_iOS
  workspace="$root/acme_iOS/acme_iOS.xcworkspace"
  derived="$root/acme_iOS-build-temp/DerivedData-iphoneos"
  # development 签名基线 Team（docs/design/18 §7.3：以 Xcode target 和
  # ExportOptions-development.plist 一致的 5DUBUKB7F2 为 development 基线；
  # Fastfile 里孤立的 N7NDX66U89 是历史残留，不要照抄）。
  team=5DUBUKB7F2

  # ---- 签名开关：只有 ios.device-build.sh 会把它设成 on --------------------------------
  # 默认 off，且未知值直接失败——「静默按另一种模式构建」是这里唯一能走偏的地方，必须响。
  # 注入风险：runner 侧 env_clear 后只回注 PATH/HOME/FORGE_*（exec/macos_native.rs:217），
  # 外部命令拼不出这个变量，所以 unsigned target 不会被偷偷抬成 signed 产出签名作用域外的产物。
  local mode
  mode="${IOS_DEVICE_SIGNING_MODE:-off}"
  local -a signing_args
  case "$mode" in
    off)
      signing_args=(CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=)
      ;;
    on)
      # 自动签名 + 指定 Team。刻意**不带** -allowProvisioningUpdates：那需要交互式 Apple ID 认证，
      # 在 LaunchDaemon 里会卡在无人应答的登录提示上；缺 Profile 应当当场失败并报出来，
      # 由机器侧预置 Profile（§7.3 的签名 inventory）解决，而不是让构建去线上要。
      signing_args=(CODE_SIGN_STYLE=Automatic DEVELOPMENT_TEAM="$team")
      ;;
    *)
      printf 'IOS_DEVICE_SIGNING_MODE 非法值: %s（只接受 on/off）\n' "$mode" >&2
      exit 1
      ;;
  esac

  # ---- 编译参数基线 --------------------------------------------------------------------
  # 与 ios.simulator-build.sh 的两处关键差异，都是"这里不需要"而不是"那里写错了"：
  #  1. 不带 `.pure-arm-sim-overrides` 那套 PODS_PODFILE_DIR_PATH / LIBRARY_SEARCH_PATHS 覆盖。
  #     那三处覆盖是**专为绕开 Pods 对模拟器切片设的 EXCLUDED_ARCHS=arm64**（§7.2 记录的
  #     2026-08-30 事故：只把 ARCHS 改成 arm64、不清 Pods 预设的排除，全部 target 报
  #     None of the architectures in ARCHS (arm64) are valid）。iphoneos 切片的 Pods 本来就带
  #     arm64，不需要绕；把模拟器专用目录塞进真机构建的搜索路径，反而可能让 ld 先挑到错架构的 .a。
  #     ⇒ 如果真机链路报 `ld: library not found for -lXXX`，再补覆盖，并且**必须**写成
  #       "LIBRARY_SEARCH_PATHS=... \$(inherited)"：反斜杠转义是让 xcodebuild 收到字面
  #       $(inherited)（追加工程原有路径），不转义会被 bash 当命令替换展开掉，Pods 原有搜索路径
  #       被整段覆盖——那是 ios.simulator-build 上一次失败的根因，别在真机路上重犯。
  #  2. 不带 EXCLUDED_ARCHS / VALID_ARCHS / ONLY_ACTIVE_ARCH：generic 目的设备 + ARCHS=arm64
  #     就是要全 arm64 切片，动这三个是模拟器场景的特殊包袱。
  # 参数集只列一处：前置断言（-showBuildSettings）和真正的 build 必须用**同一套**参数，
  # 否则断言测的是另一次构建——参数不同的两次调用之间没有证明关系。
  local -a base_args
  base_args=(
    -workspace "$workspace"
    -scheme "$scheme"
    -configuration Debug
    -sdk iphoneos
    -destination "generic/platform=iOS"
    -derivedDataPath "$derived"
    ARCHS=arm64
    "${signing_args[@]}"
  )

  # ---- 运行前断言（§7.2「各变体统一验收」）------------------------------------------------
  # 为什么必须前置、不能只靠事后 lipo：BUILD SUCCEEDED 只证明"编译过了"，证明不了"用的就是这个
  # SDK、这个架构、输出到这条路径"。§7.2 记的原始教训正是「BUILD SUCCEEDED 的产物依然因架构不匹配
  # 而装不上」。事后 lipo 能证明切片是 arm64，证明不了 SDK/destination 没配错；而 -derivedDataPath
  # 指错时，事后那步 lipo 照样读到一个新产出、架构正确的产物——构建成功、检查也成功，错的没人知道。
  # 顺带把**签名 flag 也回读一遍**：它证明"我以为传下去的那几个 flag 真的进了构建设置"，而不是被
  # 工程里已有的 CODE_SIGNING_ALLOWED 之类静默吃掉。
  # 代价：多跑一次 xcodebuild 参数解析（不编译），大工程约 10–60s。
  local settings fail=0
  settings="$(xcodebuild "${base_args[@]}" -showBuildSettings)"
  printf '==> 运行前构建设置断言（target: %s，签名模式: %s）\n' "${FORGE_TARGET:-ios.unsigned-device-build}" "$mode"

  forge_expect_eq "$settings" PLATFORM_NAME iphoneos || fail=1            # 挡住"其实跑的是模拟器"
  forge_expect_re "$settings" SDK_NAME '^iphoneos[0-9.]*$' || fail=1       # 值带版本号，只断言前缀族
  forge_expect_eq "$settings" EFFECTIVE_PLATFORM_NAME -iphoneos || fail=1
  forge_expect_eq "$settings" ARCHS arm64 || fail=1
  forge_expect_prefix "$settings" BUILD_DIR "$derived" || fail=1            # 产物落在本次指定的 DerivedData
  if [ "$mode" = "off" ]; then
    forge_expect_eq "$settings" CODE_SIGNING_ALLOWED NO || fail=1
  else
    forge_expect_eq "$settings" CODE_SIGN_STYLE Automatic || fail=1
    forge_expect_eq "$settings" DEVELOPMENT_TEAM "$team" || fail=1
  fi
  if [ "$fail" != 0 ]; then
    echo "运行前构建设置断言未通过——已放弃构建（宁可失败，也不产出一个可能装不上的产物）" >&2
    exit 1
  fi

  xcodebuild "${base_args[@]}" build

  local app exec_bin bundle_id
  app="$derived/Build/Products/Debug-iphoneos/$scheme.app"
  [ -d "$app" ] || { printf '未找到产物 %s\n' "$app" >&2; exit 1; }

  # ---- 产物验收（前置断言之后的第二层）：BUILD SUCCEEDED 本身不算通过 ----------------------
  # 前置断言证明的是"这次构建用的是那套设置"，这里证明的是"真实产物确实符合"——两层各挡一半：
  # 设置对但产物被别的步骤改坏 / 产物看着对但构建走错了 SDK，都只有一层能响。
  # 关键事实一律原样打印再判（只打结论不打原始事实，探针坏了也不会响）。
  exec_bin="$(/usr/libexec/PlistBuddy -c "Print :CFBundleExecutable" "$app/Info.plist")"
  bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app/Info.plist")"
  printf '产物: %s\n' "$app"
  # bundle id 只打印、不断言：期望值属于目标工程而不属于本仓库，写死一个猜的值会让正当构建被误杀、
  # 或让"改了 bundle id 的错配置"恰好通过。§7.2 要的是"bundle id 正确"，那一步需要工程侧基线才能落地。
  printf 'CFBundleExecutable=%s  CFBundleIdentifier=%s\n' "$exec_bin" "$bundle_id"
  printf '架构切片: %s\n' "$(lipo -archs "$app/$exec_bin")"
  lipo -archs "$app/$exec_bin" | tr ' ' '\n' | grep -qx arm64 || {
    echo "产物缺少 arm64 切片，不是真机构建" >&2
    exit 1
  }

  if [ "$mode" = "off" ]; then
    # 预期失败：未签名产物 codesign -d 必须报错（§7.2 就是用这个反证"确实没签"）。
    # 反过来若它签名成功，说明 unsigned target 产出了本应由签名 scope token 才能拿到的产物——
    # 这是越权方向，必须让 job 失败，不能因为"构建成功了"就放过。
    if codesign -d "$app" >/dev/null 2>&1; then
      echo "ios.unsigned-device-build 产出了**已签名**产物，该 target 必须未签名——签名开关失效" >&2
      exit 1
    fi
    echo "未签名确认通过（codesign -d 按预期失败）"
  else
    # 真机可安装 = 有真实签名身份 + 带 embedded Profile（后者缺了安装期才会报 0xe800801f 一类错，
    # 与其留给安装端，不如在构建端当场失败）。
    codesign -dvvv "$app" 2>&1 | grep -E '^(Authority|TeamIdentifier)=' || {
      echo "ios.device-build 产物没有签名身份（可能只是 adhoc）" >&2
      exit 1
    }
    [ -f "$app/embedded.provisionprofile" ] || {
      echo "ios.device-build 产物缺少 embedded.provisionprofile，装不上真机" >&2
      exit 1
    }
  fi

  mkdir -p "$out"
  /usr/bin/ditto "$app" "$out/$scheme.app"
  printf '产物已复制到 %s/%s.app\n' "$out" "$scheme"
}

# 执行 vs 被 source 的分岔：runner 直接执行本文件时 $0 与 BASH_SOURCE[0] 同路径 → 跑执行体；
# 别的 wrapper 用 `. ` 引入时两者不同 → 只留下上面那组 forge_* 函数，一行执行体都不跑。
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  forge_run_unsigned_device_build "$@"
fi
