# Forge Runner 助手（macOS）

只装在 iOS 构建机上的本机运维面板：部署 / 启停 / 日志。**它不在关键路径上——删掉
App，runner 照常跑**；所有状态落在文件系统（`~/forge-native/` 下的 runner.toml /
runner.plist / runner.log），App 自己不存任何东西。

## 构建与运行

```bash
cd macos-runner-admin
xcodebuild -project ForgeRunnerAdmin.xcodeproj -scheme ForgeRunnerAdmin -configuration Release build
# 产物在 DerivedData 的 Build/Products/Release/ForgeRunnerAdmin.app，拖到 /Applications 或直接 open
```

构建期会从 `../crates/forge-runner/` 的 `catalog-templates/`（wrapper 脚本）与
`deploy-macos-native/`（start.sh + runner.plist.example）复制模板进 App Resources
（仓库是唯一真相源，找不到会直接构建失败）——**必须在本仓库目录结构内构建**。

## App 与命令行平权（架构约束）

**配置文件是唯一真相源，App 只是它的一个编辑器。** 人在界面上填、或 AI 通过 SSH
手改，改的是同一批文件。App 做的每件事，命令行都有等价做法：

| App 功能 | 命令行等价（AI 走 SSH 时用这条路） |
|---|---|
| 一键部署第 1 步（建目录） | `bash crates/forge-runner/deploy-macos-native/init.sh` |
| 第 2 步（部署 wrapper + 写 root=） | 同上 init.sh + 手改 `~/forge-native/catalog/ios.simulator-build.sh` 的 `root=` 行 |
| 第 3 步（生成 runner.toml） | 手写（字段见 `crates/forge-runner/src/config.rs`，executor_kind = "macos-native"、`[native]` 配 catalog_dir + canary_execution = true） |
| 第 4 步（装 launchd 服务） | 参照 `deploy-macos-native/runner.plist.example`（🔴 先读文件里的注释块）。日常托管 `launchctl bootstrap gui/$UID <plist>`；开机自启（推荐）`sudo cp ~/forge-native/runner.plist /Library/LaunchDaemons/com.forge.native-runner.plist && sudo launchctl bootstrap system /Library/LaunchDaemons/com.forge.native-runner.plist` |
| 第 5 步（确认注册成功） | `curl -s http://127.0.0.1:7979/healthz`，看 `managerReachable` 是否为 true |
| 启动 / 停止 / 重启 | gui 域：`launchctl bootstrap` / `bootout gui/$UID/com.forge.native-runner` / `kickstart -k`；system 域（开机自启，需 sudo）：`sudo launchctl bootout system/com.forge.native-runner` / `sudo launchctl kickstart -k system/com.forge.native-runner`；或 `deploy-macos-native/start.sh`（nohup 方式，注意与 launchd 二选一，双跑会互相抢隧道） |
| 日志 | `tail -f ~/forge-native/runner.log` |

配套约定：

- **App 写 `runner.toml` 走行级编辑**：只改自己认识的 8 个键，手写的注释、不认识的
  字段（如 `[limits]`、`workspace_uid`）、空行与顺序**原样保留**；写入前自动备份到
  `~/forge-native/runner.toml.bak`。
- **例外边界**：wrapper 脚本（catalog/*.sh）**不适用**"保留手改"——它的真相源是仓库
  `catalog-templates/`（../records/verification/09 要求与仓库 sha256 对齐），重新部署会用
  模板覆盖，只有 `root=` 行来自表单。`runner.plist` 同理是生成物，每次启动重写。
- App 检测到 `runner.toml` 被外部改动会挂提示条；「重新读取配置文件」把表单刷回文件
  内容，「在编辑器中打开」随时手工接管。

## 签名：什么时候需要上证书

当前用 **ad-hoc 签名（Sign to Run Locally）**，刻意不做 Developer ID + 公证。这不是
偷懒，是场景判断——公证是给"发给陌生人下载"准备的，每次构建都要上传 Apple 等回执，
内部工具用不上，加进来只是拖慢迭代：

- ✅ **不需要证书的场景**：目标机上 `xcodebuild` 编译、或从别的机器 `scp`/`rsync`
  拷 `.app` 过去——这些通道不打 quarantine 属性，ad-hoc 签名直接能跑。
- ⚠️ **会被 Gatekeeper 拦的场景**：浏览器下载、AirDrop、网盘——这些通道会打
  quarantine 属性，ad-hoc 的 App 会被拦（macOS 15+ 右键打开的旁路也收紧了）。
- 🔧 **真需要那种分发时怎么切**：换成 Developer ID 证书签名 + notarytool 公证即可。
  **这是一个配置切换（改签名身份 + 加一步公证），不是重写**，成本很小；用户有 Apple
  开发者证书可用。

## 当前实现状态

> **这里不维护状态速查**——过期的状态描述比没有更糟：读者会以为自己已经知道、而且没有
> 任何理由怀疑它（"开机自启未启用"这类句子会让下一个人根本不去看自启功能）。
> 当前实现状态（哪些功能已落地、日常启停走哪个域、开机自启怎么装、还剩什么没做）以
> `HANDOVER.md` 的「§0 当前状态速查」与「§4 关键判断」为准；本 README 只保留不随
> 实现演进的静态说明（构建方式、命令行等价、签名边界）。
