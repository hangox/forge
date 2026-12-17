#!/bin/bash
set -euo pipefail
# ios.device-build —— 签名真机构建，产物是可装真机的 .app（需 Profile 含目标设备 UDID）。
# （target 语义见 docs/design/18-iOS远程构建实施与验证计划.md §7.2）
#
# 【为什么这个脚本里没有 xcodebuild】
# §7.2 明确：`ios.device-build` 与 `ios.unsigned-device-build` **共享同一套编译参数基线，签名
# 相关 flag 是唯一差异，不是两套独立命令**。所以这里不复制第二份命令，只做一件事——把签名开关
# 设成 on，委托给同目录的载体脚本。
#
# 漂移安全性（为什么委托不会造成"改了基线但没人知道"）：载体脚本 ios.unsigned-device-build.sh
# 本身就是 native catalog 认领的已注册 wrapper，内容一变它的 digest 就变 → catalog revision 变
# → factsHash 变 → manager 选中的 assignment 在 exec/native_plan.rs:137 被拒。两个 target 因此
# 不可能各自漂到不同的基线上。
#
# §7.2 要求的**运行前 `-showBuildSettings` 断言**也随委托一并继承：断言写在载体脚本里，
# 两个 target 用的是同一份、同一次执行，不存在"device 那份忘了加断言"这种漂移的可能。
# 断言的具体内容随签名模式变化（on 时回读 CODE_SIGN_STYLE / DEVELOPMENT_TEAM）。
#
# 【运行前提——当前两台候选 runner 都还不满足】
# runner-mac-1/5 上 `security find-identity -v -p codesigning` 是 0 个有效身份，也没装团队
# Provisioning Profile。所以这个 target 注册得上、但一构建就会在签名阶段失败——这是预期的，
# 不是脚本 bug：证书与 Profile 由机器侧签名 inventory（§7.3）单独准备。manager 侧另有
# signing.ready 事实 + project policy 的 allowSigning 两道闸，正常不会把 device job 派给
# 没有签名能力的机器。

carrier="$(cd "$(dirname "$0")" && pwd)/ios.unsigned-device-build.sh"
[ -f "$carrier" ] || {
  echo "缺少同目录载体脚本：$carrier" >&2
  echo "部署 device target 时 ios.unsigned-device-build.sh 必须一起放进 catalog_dir（编译基线在那边）" >&2
  exit 1
}

# 用 /bin/bash 显式起载体，不依赖它的 exec 位——catalog-templates 在库里是 644，`cp` 过去不会
# 自动 +x（deploy-macos-native/init.sh 负责 chmod，但这里不假设那一步做过）。
export IOS_DEVICE_SIGNING_MODE=on
exec /bin/bash "$carrier"
