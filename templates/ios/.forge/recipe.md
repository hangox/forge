# iOS 工程远程构建说明书（模板）

> 本文件供 Forge Skill 与开发者读取；机器面配置（tags、variants、sync、hooks）以同目录 `config.toml` 为准。

## 意图

| 目标 | 默认标准命令（自动选路） | 显式指定后端 |
|---|---|---|
| 模拟器应用 | `forge run --task ios-sim` | `forge run --task ios-sim --variant macos\|linux` |
| 真机开发签名 IPA | `forge run --task ios-device-ipa` | `forge run --task ios-device-ipa --variant macos\|linux` |
| 未签名真机归档 | `forge run --task ios-device-archive` | `forge run --task ios-device-archive --variant macos\|linux` |

常用检查命令：
- `forge plugin list` / `forge plugin doctor`：核对仓内插件是否正常加载。
- `forge run --task ios-sim --dry-run`：预览选路与产物配置。

## 本机前置（构建机不要做）

1. 若使用 CocoaPods，先在本机完成 `pod install`，确认 `Podfile.lock` 与 `Pods/Manifest.lock` 一致。
2. 确认 `Pods/` 自包含，不含指向本机仓库外缓存目录的符号链接。
3. 证书、私钥与描述文件仅保留在本机钥匙串/系统目录，**严禁放进远端同步目录**。

## 远端构建与回退口径

- 远端始终以 `CODE_SIGNING_ALLOWED=NO` 执行无签名编译/归档。
- 仅在调度提交阶段明确返回无匹配在线节点时自动回退下一个 variant；已分配 job 后的编译、同步或签名失败必须立即停止并查 `forge logs <job_id>`。

## 拉回后与装机

- `ios-device-ipa` 会在产物拉回 Mac 后自动执行插件 `export-dev-ipa` 钩子完成本机开发签名。
- 装真机前先通过 `xcrun devicectl list devices` 现场查询已连接设备，不写死 UDID。
- 模拟器产物使用 `xcrun simctl install <UDID> <app路径>` 与 `xcrun simctl launch <UDID> <bundleId>`。

## 不要做

- 不要把 `CODE_SIGN_IDENTITY`、`.p12`、`.mobileprovision` 传到远端构建机。
- 不要拿模拟器 `.app` 重签装真机。
- 不要忽略作业状态在日志断流时重复提交构建。
