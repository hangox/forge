# macOS native runner 部署物与"机器专属产物"清单

本目录把所有"只活在网易 Mac 文件系统上、git 里没有、换机器重装就会静默丢失"的东西收敛成模板/脚本。
反向排查口径：**从"零部署一台全新机器需要什么"倒推**，而不是从"git 仓库里有什么"正推。

## 文件

| 文件 | 作用 | 是否机器专属 |
|---|---|---|
| `init.sh` | 建 `~/forge-native/{bin,catalog,logs,ws}` + 部署 wrapper catalog + 前置条件校验 | 幂等，可重复执行 |
| `start.sh` | 手动启动 runner（固化"两个 gem bin 目录都进 PATH、顺序决定命中谁"与 `RUST_LOG=info` 这两条知识） | 否 |
| `runner.plist.example` | launchd 常驻方式（推荐替代手动 start.sh） | 需改用户名/路径 + 🔴 **先读文件里的「装之前先读」注释块** |
| `../catalog-templates/` | native wrapper catalog 脚本模板 | 部署时复制 |

## 机器专属产物全量清单（2026-08-30 排查）

> 每项标注 **已入库 / 已入文档 / 需处理**。

### 1. 环境变量

| 产物 | 现状 | 状态 |
|---|---|---|
| `PATH` 里的 gem bin 目录 | 只存在于 runner 进程 env（`ps eww` 可见），**不在任何 shell profile**（.zshrc/.zprofile/.bash_profile 均无） | ✅ 已固化到 `start.sh` / `runner.plist.example`：**两个目录都塞进去、顺序决定命中谁**——`~/.rubies/ruby-3.2.10/bin`（example-org mac mini 形态）在前，`~/.gem/ruby/2.6.0/bin`（runner-mac-2 与本机形态，系统 ruby + `gem --user-install`）兜后。不做"探测哪个存在"的判断逻辑 |
| CocoaPods | 这台机器上装在 ruby 3.2.10 的 gem 目录；runner-mac-2 上装在系统 ruby 2.6 的 `~/.gem/ruby/2.6.0/bin` | ✅ 判据是"**在 runner 真正会用的 PATH 下 `pod --version` 跑得起来**"，由 `init.sh` 校验；**不比版本号** |

⚠️ **真正的不变量不是"ruby 3.2.10"。** 反证实测过：runner-mac-2 用系统 ruby 2.6.10 + pod 1.11.3
（`~/.gem/ruby/2.6.0/bin`）**真机跑通过 simulator-build**。⇒ 按版本号判会同时产生两种错：好机器判成
`[MISS]`（假红，逼人去装 Homebrew），版本对但 pod 起不来判成 `[OK]`（假绿）。
manager 侧 `native.ts` 的 `buildToolchainReady` 与 runner facts 也都只看命令跑不跑得起来，两侧都不比版本。

实测三台机器的 pod 是三种形态（`head -1` 量的）：example-org mac mini 的
`~/.rubies/ruby-3.2.10/bin/pod` 是 `#!/usr/bin/env ruby`（这台踩过 `GemNotFoundException`）；
runner-mac-2 的 `~/.gem/ruby/2.6.0/bin/pod` 是 `#!/System/Library/.../2.6/usr/bin/ruby`（**不看 PATH 里的 ruby**）；
本机 `/opt/homebrew/bin/pod` 是 `#!/bin/bash` 的 Homebrew 包装。

⇒ 所以不存在"pod 的 shebang 一定按 env 找 ruby"这种不变量，也不存在"哪个目录里一定有 pod"。
    **唯一跨机器成立的判据是：在 job 真正会拿到的那个 PATH 下，把 `pod --version` 跑出返回值。**
    `command -v pod` 找得到不算数（三种形态里有两种是 rc≠0），按版本号判同理判不到"在但起不来"。

### 2. 手工目录与权限

| 产物 | 现状 | 状态 |
|---|---|---|
| `~/forge-native/{bin,catalog,logs,ws}` | 全部 `forge-builder:staff`（uid 501）手工 `mkdir` | ✅ `init.sh` 重建 |
| `~/forge-native/bin/forge-runner` | 构建产物二进制（27MB），git 不存二进制 | ⚠️ 需文档说明"cargo build 后拷贝到 bin/"，已写进 `start.sh` 缺失提示 |
| `~/forge-native/bin/forge-runner.prev` | 回滚锚点：2026-09-01 部署 WARN 补丁（sha 0cad2892）前替换下来的旧二进制（sha 003de447） | 🔄 临时备份，确认 0cad2892 稳定跑一段时间后可删 |
| `~/forge-native/bin/forge-runner.bak-before-v080` | 回滚锚点：v0.8.0 升级前备份（sha a181c977） | 🔄 临时备份，v0.8.0 稳定后可删 |
| wrapper catalog 的 `.sh`（现 4 个） | 曾只活在这台机器，已入库 | ✅ 见 `../catalog-templates/`；⚠️ 三个 target 之间现在有用法上的耦合（device 委托、simulator source 载体），部署要整套放，见该目录 README |

### 3. Xcode / 签名本地配置

| 产物 | 现状 | 状态 |
|---|---|---|
| `xcode-select -p` | `/Applications/Xcode.app`（Xcode 26.0，默认安装路径，非自定义） | ✅ 默认值，`init.sh` 校验 |
| provisioning profiles | **无**（`~/Library/MobileDevice/Provisioning Profiles/` 不存在） | ✅ 无签名模拟器构建不需要，本清单记录"无需配置" |
| keychain 证书 | 2 个 Apple Development 身份（builder@example.com / Forge Builder） | ⚠️ 只入文档：当前 unsigned 构建不用；若未来做真机签名，证书是个人 Apple ID 签发，**无法脚本重建**，需人工登录 Xcode |

### 4. runner 启动方式

| 产物 | 现状 | 状态 |
|---|---|---|
| 启动方式 | **手动**：`PPID=1`（launchd 收养），但 `launchctl list` 无 forge 条目、无 LaunchAgents plist、shell history 无启动命令 | ✅ 已补 `start.sh`（手动）+ `runner.plist.example`（launchd 推荐） |

### 5. 数据库手动改动

排查了 manager 生产库（forge-ctrl-01，`/home/docker/volumes/forge-manager-data/_data/forge.db`）：

| 表 | 手动改动？ |
|---|---|
| `projects` | 仅 `acme_iOS` 的 policy 字段（`allowed_executor_kinds=["native"]`、`allowed_native_targets=["ios.preflight","ios.simulator-build"]`、`allow_unsigned_native=1`）是**之前明确要求的手动 UPDATE**；其余 4 个项目 policy 全为默认空 |
| `runners` | 6 行全部由注册流程（docker v1 / native v2 register）写入，`executor_kind` 正确 |
| `tokens` | 11 行，全部由 project 创建 / runner 注册流程写入 |
| `relays` | 3 行 `added_by='env-seed'`，是代码内 `relay-list.ts` 的启动种子机制，非手动 |
| 其余表 | 无手动改动痕迹 |

⚠️ 该 UPDATE 曾无 SQL 存档，现已由幂等脚本接管：`manager/scripts/seed-native-policy.ts`
（`npm run seed:native-policy`，只填默认值字段、不覆盖非默认配置，部署后可安全重复执行）。
重新部署时把这一步加进"迁移后必做"清单。

## 已知遗留（不在本次三方合并阻塞范围内，但建议后续处理）

1. **签名证书是个人 Apple ID**：若真机签名进入 P0，需换成团队/企业证书并在文档写明获取方式，当前 2 个个人身份无法脚本化重建。
2. **ruby 3.2.10 安装方式未记录**：`~/.rubies` 是 ruby-install/frum 一类工具产物还是手工编译，未留痕（无 .frum/.ruby-build 目录）。建议补一句"用 ruby-install ruby 3.2.10"到初始化文档。
