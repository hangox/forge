---
name: forge
description: >-
  forge 远程构建。处理 Android Gradle 或 iOS Xcode 工程的远程编译、打包、拉取产物；当用户说“远程构建”“编译一下”“打个包”“跑 Gradle”“构建 iOS”“xcodebuild”“simulator”“真机包”或希望不占本机资源地构建时使用。
---

# forge 远程构建

使用 forge 将构建与产物收集卸载到远程 runner；Android 与 iOS 走同一条路径——`forge run` 将真实构建命令原样透传到远端机器执行（Android 用 `./gradlew`，iOS 用 `xcodebuild`），不再区分受控的具名 iOS target。iOS 构建需在命令末尾把目录型产物打包成单文件（见下文「iOS」一节）。

## 🔴 第一动作：本机检查与宿主适配进度指引（读任何工程文件之前，目标 30 秒内）

用户提出构建后，**最先执行下面两步**——不要先去读 config、`.forge/recipe.md`、`settings.gradle` 或翻工程目录（先读工程会让等待实时入口的用户白等约 2 分钟）。

**第 1 步**：一条命令同时确认 CLI、过版本闸门、获取 UI 链接：

```bash
command -v forge && forge --version && forge ui --no-open
```

- 必须带 `--no-open`：只获取并复用本机常量 URL，不要自动弹出系统浏览器。
- `forge --version` **必须排在 `forge ui --no-open` 之前**；版本不达标或 `--version` 非零退出 ⇒ **到此停止：不给链接、不发起构建**，转「前置检查」第 2 条引导升级（不可“跳过链接先构建”，详细事故原因见 `references/version-gate-and-history.md`）。

**第 2 步：按当前宿主环境决定进度展示方式**（不假定单一宿主）：

1. **Antigravity（当前会话注册有 forge 插件的 MCP 工具 `show_progress`）**：
   - 在运行 `forge run` **之前**调用一次 `show_progress`（传当前工作区目录作为 `cwd` 参数，无需其他必填项），自动在右侧 `Forge Build` 面板打开或刷新当前工程优先的实时进度视图（含详情跳转链接）。
   - **调用成功后，不要再把固定本机 URL 重复贴在回复里**；确认即将发起构建即可。若工具不可用或调用失败，退回下面第 3 项输出文字链接。
2. **Claude Code ≥ 2.1.290**：
   - 在 shell 中检查 `echo "$CLAUDE_CODE_EXECPATH"`，仅当路径末段能明确解析出 `X.Y.Z` 且 `>= 2.1.290` 时生效；变量缺失、末段非版本号或解析不确定一律走第 3 项。
   - **不要再贴构建页面链接**：Claude Code 输入框上方 `forge` band 会显示实时进度，且 band 上 job id 可直接点击直达详情；确认会发起构建即可。
3. **Codex、Claude Code 低于 2.1.290、或宿主/版本不确定**：
   - **必须先将 `forge ui --no-open` 输出的固定 URL 原样显示在用户可见回复中，再运行构建命令**（严禁只写在思考过程里）：

   > 构建页面（本机固定地址，现在就能打开）：http://127.0.0.1:<端口>/?t=…
   > 我马上发起构建，页面上会出现这次构建的实时进度。

## 前置检查（完成对应进度指引后执行）

1. 运行 `forge status` 检查工程配置（存在性只认 `command -v forge`，版本只认 `forge --version`；**严禁用 `forge run --help` / `forge capabilities` 等探测支持情况**，见 `references/version-gate-and-history.md`）。
2. 🔴 **版本闸门**（复用第 1 步 `forge --version` 输出，不重复执行）：必须出现 `forge v<X.Y.Z>` 且 **≥ 0.10.0** 才允许构建：
   - **失败 / `< 0.10.0` / 无 `v` 前缀兜底（如 `0.1.0-unknown`）** → 停止构建，引导升级：`bash <skill 目录>/install-forge.sh`（联网装最新版），或对已装 `0.9.8+` 的机器执行 `forge update`；Windows 用同目录 `install-forge.ps1`。
   - **干净开发构建**（`vX.Y.Z-<N>-g<sha>`，**不含 `-dirty`**）→ 取 `<tag>` 的 `X.Y.Z` 作为下限，只要 `>= 0.10.0` 直接放行。
   - **带 `-dirty` 的开发构建**（`…-dirty`）→ 下限不可信，先问用户再继续。
3. 从 `cwd` 向上查找 `.forge/config.toml`，确认存在 `name` 与 `token`。缺失说明工程尚未接入，停止构建并说明缺口（第 2 步已发出的链接仍有效，无需收回）。重装 CLI 还需顶层 `manager_url`：若仅缺 `manager_url`，已装 CLI 仍可正常构建，但本机无法重装新 CLI，照实说明即可。
4. **`command -v forge` 失败（CLI 不存在）**：不给链接，引导联网安装（插件不再携带二进制）：
   - **macOS / Linux**：在接入工程目录运行 `bash <skill 目录>/install-forge.sh`，或传 `FORGE_MANAGER_URL=https://… bash <skill 目录>/install-forge.sh`；从 `manager_url` 下载并校验 sha256 后安装到 `~/.local`（不需 sudo；非本机明文 http 会被拒绝）。
   - **Windows（PowerShell）**：执行 `powershell -ExecutionPolicy Bypass -File <skill 目录>\install-forge.ps1`；地址仅认工程 `.forge/config.toml` 的 `manager_url` 或 `$env:FORGE_MANAGER_URL`（二者皆空明确报错，不猜默认地址），装到 `%LOCALAPPDATA%\Programs\forge\`，后续可用 `forge update`。真机未验证边界见 `references/version-gate-and-history.md`。

## 工程说明书（`.forge/recipe.md`）

从 `.forge/config.toml` 所在目录读取 **`.forge/recipe.md`**（无 `config.toml` 时不要找 recipe；也不要从 `CLAUDE.md`、`AGENTS.md`、`GEMINI.md` 或 `toml` 注释里拼命令）。

- **有 recipe**：按用户意图对照「意图」节使用前置 / 远端命令 / 拉回后步骤；**以 recipe 为准**，里面写明的整条命令视为工程授权，原样执行（即使包含下表未列出的参数）。
- **没有 recipe**：
  - Android 日常 `assemble*`、iOS 模拟器：走下文通用段。
  - **真机可安装包 / 签名 / IPA**：**立即停止**。提示用户工程尚未编写 `.forge/recipe.md`，不得自行拼签名命令或改跑不可安装的包充数。

⚠️ 密钥环与签名放远端还是本机属于工程自己的方案，写在 recipe 里；**不要把单台 runner 签不了写成全局做不到**。

## 发起构建（第 3 步）

- 远程构建入口只有显式子命令 `run`：`forge run ./gradlew …` 或 `forge run xcodebuild …`（禁止省略 `run` 的旧写法）。
- 命令退出码 `0` = 成功，产物默认自动拉取，向用户报告本机产物路径；非 `0` = 失败，如实报告阶段与失败原因，**不要静默重试或长时间调试而不给用户文字反馈**；若失败不是明确的业务代码编译/测试错误（例如 forge 链路、同步、连接、超时、拉取、runner/镜像/租约/中继异常，退出码 `3`/`4`，或日志为空、原因不明），**立即按「失败上报（`forge report`）」先上报诊断包，再把失败原因与 `reportId` 一并回报用户**。
- **为什么第 2 步必须先于第 3 步**：shell 工具会阻塞到 `forge run` 结束才返回输出；构建耗时数分钟，先暴露进度面板或本机 URL（`127.0.0.1`），用户才看得见排队、同步、编译、日志、产物路径与重跑入口。
- daemon 管理：需要时 `forge ui` 会自动拉起 `forge daemon`；不想常驻可执行 `forge daemon stop`。

## 🔴 失败上报（forge report）

遇到 forge 自身链路异常或原因不明的失败时，主动执行 `forge report` 上传本机诊断包（含客户端 tracing 日志、各次调用元数据与连通性自诊断结论），让排查者无需登录本机即可定位问题。

### 何时上报（触发边界）

| 情况 | 是否上报 | 说明 |
|---|---|---|
| forge 链路 / 基础设施 / 调度 / runner 故障 | **必须立即上报** | 提交失败、连不上 manager/runner、502/ECONNRESET 网关断连、连接或同步卡住/超时、日志流异常中断、`forge pull` 失败、daemon 异常、runner/镜像/租约/中继类失败码、退出码 `3`（基础设施异常）或 `4`（资源暂不可用持续异常）；**在重试、切换终端或切机绕过之前先上报留存现场**，无需先问用户 |
| 原因不明的构建失败 | **必须立即上报** | 无明确源码编译/测试报错、构建日志为空或 0 字节、异常中止 |
| 用户明确要求上报或导出诊断 | **必须立即上报** | 用户提到上报错误、反馈问题、上传诊断包等 |
| 明确的业务代码编译 / 测试失败 | 不自动上报 | Gradle / Swift / `xcodebuild` 已给出清晰源码/依赖/测试报错，且 forge 链路本身正常（除非用户主动要求） |
| 本地前置拦截或用户主动取消 | 不自动上报 | 未安装 CLI、版本低于 `0.10.0`、工程未接入缺少 `.forge/config.toml`、用户 Ctrl+C（退出码 `130`）、明显参数拼写错 |

### 上报命令（必须在含 `.forge/config.toml` 的工程目录下执行）

- **已有 `jobId`**（构建已提交，含后续 `forge pull` 等阶段失败）：
  ```bash
  forge report <jobId>
  ```
  自动汇总该 `jobId` 下各次客户端调用日志并挂在该 job 上；若 manager 不认识该 `jobId`，CLI 会自动退化为不挂 `jobId` 重传。
- **未拿到 `jobId`**（提交前即失败、连接或状态异常等）：
  ```bash
  forge report
  ```
  自动选取本地最新一份客户端日志并附带连通性自诊断上传。

### 回报与防刷屏约束

- **必须原样回报**：把 CLI 输出的 **`reportId`**、对应 **`jobId`**（如有）以及**连通性自诊断结论**明确写进给用户的回复（严禁只写在思考过程里）。
- **无 `jobId` 必提醒**：若报告未挂在 `jobId` 上（无 `jobId` 或发生退化重传），必须提醒用户 **`reportId` 是排查者找回该报告的唯一凭据**，请转交排查者。
- **上报本身失败时**：如实转述报错原因与 CLI 提示的本地日志保留路径，不要静默吞掉或死循环重试。
- **同一次失败只上报一次**：不要在重试循环中反复执行 `forge report`。

## 先识别工程，再选路径

| 发现 | 走法 | 不做什么 |
|---|---|---|
| `settings.gradle`、`build.gradle`、`gradlew` | Android Gradle | 不用远程 `install*` task |
| `.xcworkspace`、`.xcodeproj` 或 `Podfile` | iOS（走 `forge run`，与 Android 同一路径） | 不在本机执行 `xcodebuild` |
| 两类文件同时存在 | 先问用户要构建哪一端 | 不根据目录名猜测 |

## Android

1. 读取 `settings.gradle` 与 module 的 Gradle 配置，按用户意图选择具体 `:module:assemble<Flavor>Debug` task；多 flavor 时先确认，不要默认 `assembleDebug` 全量构建。
2. 远程只执行 `assemble*`，绝不执行 `install*`。需装机时在产物拉回后本机运行 `adb install`。
3. 产物 glob：APK 用 `**/build/outputs/**/*.apk`，AAR 用 `**/build/outputs/**/*.aar`；多 flavor 收窄到目标 flavor 目录防覆盖。
4. 发起示例：

```bash
forge run ./gradlew :module:assembleFlavorDebug --no-daemon
```

## iOS

1. 读取 workspace/project、`Podfile` 及现有配置中的 scheme/target，结合工程实际构造 `xcodebuild` 命令（recipe 已覆盖的意图不重写）。
2. 用户未明确目标时**必须先确认**：本机模拟器、真机可安装包、或仅编译链路验证。
   - **真机可安装 / 签名 / IPA**：严格走 `.forge/recipe.md`；缺失则停止。
3. 通用路径（仅 recipe 未覆盖时）：
   - **模拟器（日常首选）**：`-sdk iphonesimulator -destination "generic/platform=iOS Simulator"`，`ARCHS` 设成**安装它的这台 Mac** 的实际架构（用 `uname -m` 等实测确认，避免编出能成功却装不进模拟器的错架构包）。
   - **真机编译链路验证（不可安装）**：仅当用户明确只验编译链路、且 recipe 无真机意图时使用 `-sdk iphoneos -destination "generic/platform=iOS" CODE_SIGNING_ALLOWED=NO`，`ARCHS=arm64`，完成后必须明说“产物不可装真机”。
   - 🔴 **命令末尾必须自打包单文件归档**：远端目前只收集文件产物（`.app` / `.xcarchive` 为目录），须用 `ditto -c -k --sequesterRsrc --keepParent <xcodebuild 实际产出路径> <scheme 名>.app.zip` 打成单文件，且确认实际 derived data / `-derivedDataPath` 产出路径后再打包；向用户如实说明此归档步骤。
4. 产物拉取：确认 `.forge/config.toml` 的 `[run].artifacts` 匹配产出的 zip，否则加 `--artifact` 指定本次 glob；拉回后本机先 `ditto -x -k <zip> <目标目录>` 解压再得 `.app`。
5. **不挑机器**：构建调度由 manager 决定，skill 命令不带选机参数；验收新机或单机故障交回运维流程处理。
6. 模拟器安装：

```bash
xcrun simctl install booted <解压后的 .app 路径>
```

   真机安装只按 recipe 的「拉回后」步骤执行。

## 接入方强制规则

**工程说明书只放 `.forge/recipe.md`**（与 `config.toml` 同目录并提交 git），不要写进 `CLAUDE.md`、`AGENTS.md`、`GEMINI.md`、skill description 或配置注释。接入后用全新会话、显式调用 forge skill 验证它会读取 `.forge/recipe.md`。

## 可用 flag（白名单：只用这张表里的）

Android 与 iOS 共用同一套参数：

| flag | 作用 |
|---|---|
| `--replace` | 取消上一条同工程构建并提交最新一次 |
| `--no-pull` | 成功后不自动拉取产物 |
| `--relay` / `--no-relay` | 临时覆盖工程 relay 配置 |
| `--wait-timeout <秒>` | 限制等待前序构建的时长 |
| `--artifact <glob>` | 覆盖这次构建要拉取的产物 glob（如 iOS zip 包） |

- **这张表是严格白名单**：不在表里的 flag 一律不加，也不要从 `forge run --help` 里挑选或凭印象猜测（部分运维/排障 flag 会绕开调度或改默认行为）。
- **两种例外**：① `.forge/recipe.md` 写明的整条命令原样执行；② 用户自己逐字写出某个 flag 时原样照用，并把对应 help 说明告知用户，但不沿用到后续命令。
- **位置要求**：forge 的 flag 必须写在 **`run` 之前**，如 `forge --replace run ./gradlew :app:assembleDebug` 或 `forge --replace run xcodebuild -workspace …`；写在 `run` 之后会被透传成远端工具参数。

## 运行时判断

- 日志流中断 ≠ 构建失败：先 `forge jobs` 查状态，再按 job id 执行 `forge pull <job_id>`。
- 首次同步可能较慢；区分首次全量、正常排队与失败，避免短时间无输出重复提交。
- `forge logs <job_id>` 由 manager 代理 runner 日志；runner 离线后历史日志可能不可取。
- 🔴 **`forge run` 反复超时/卡在“连接 runner”或“同步”，但 `forge --version`/`forge ui` 正常**：先在工程目录执行 `forge report <jobId>`（无 `jobId` 则执行 `forge report`）留存客户端日志与连通性自诊断并回报 `reportId`；很可能是 macOS 本地网络隐私策略落在了长寿命后台进程（旧版 `iTermServer`/`tmux server`）上。之后再只读运行 `bash <skill 目录>/scripts/check-stale-terminal-server.sh` 自动判定，详查步骤与恢复方法见 `references/troubleshooting.md`。
- 怀疑单台 runner 环境异常需排查绕过，或用户明确要求在指定机器上测试时，绕过前先对异常构建执行 `forge report <jobId>` 留存现场，再查阅 `references/troubleshooting.md` 的「单机环境异常绕过与定向机器测试」一节；日常构建保持交由 manager 自动调度。
