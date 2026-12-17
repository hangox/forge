<div align="center">

<img src="./assets/forge-logo.svg" alt="Forge Logo" width="76" height="76" />

# Forge

**连接不同设备、共享构建算力 —— 让研发硬件采购与云构建成本直降。**

[![Release](https://img.shields.io/badge/release-v0.30.5-2563eb?style=flat-square)](https://github.com/hangox/forge/releases)
[![Rust](https://img.shields.io/badge/Rust-1.91%2B_(2024)-ea580c?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Manager](https://img.shields.io/badge/Manager-Hono_%2B_Drizzle_%2B_SQLite-0284c7?style=flat-square&logo=typescript&logoColor=white)](./manager/)
[![Android Studio Plugin](https://img.shields.io/badge/Android_Studio_Plugin-Native-16a34a?style=flat-square&logo=androidstudio&logoColor=white)](./android-studio-plugin/)
[![Iroh](https://img.shields.io/badge/Data_Plane-Iroh_1.0.3_P2P%2FRelay-7c3aed?style=flat-square)](./third_party/)
[![License](https://img.shields.io/badge/license-Apache--2.0-475569?style=flat-square)](#开源协议)

**简体中文** | [English](./README.en.md)

<br />

<img src="./assets/hero-banner-zh.png" alt="Forge — 共享构建算力 · 硬件成本直降" width="960" />

</div>

---

> [!TIP]
> **主力源码仓与生产部署模板仓**
>
> 本仓库（`forge`）是核心开源引擎源码仓。如需为团队快速落地生产集群，推荐从官方模板仓 **[`forge-workspace`](https://github.com/hangox/forge-workspace)** 开始（`Use this template` + AI `forge-bootstrap` 一键引导）。完整架构原理、配置参考、CLI 手册与运维指南请查阅 **[Forge Wiki](https://github.com/hangox/forge/wiki/Home)**。

## 目录

- [为什么选择 Forge](#为什么选择-forge)
- [系统架构](#系统架构)
- [能力全景速览](#能力全景速览)
- [精选实景预览](#精选实景预览)
- [快速开始](#快速开始)
- [GitHub Wiki 完整导航](#github-wiki-完整导航)
- [开源协议](#开源协议)

## 为什么选择 Forge

1. **省钱降本，告别全员顶配机与昂贵云 CI** — 开发者使用普通轻薄本编码，团队集中共享几台高配 Linux 服务器与 Mac mini 构建机，大幅压缩研发硬件采购与按分钟计费的云端构建开支。
2. **毫秒级同步、可扩展插件体系与 Wi-Fi ↔ 有线无感桥接** — 单文件 `SHA-256` CAS 同步、后台静默预同步、Android APK 差量拉取与 iOS 归档/安装包校验拉取让控制面绝不中转带宽。Forge 通过**可扩展插件体系**保持核心引擎通用零业务硬编码——按需挂接插件兼容各类工程特殊需求（当前已内置 Manager 插件分发、`forge-shim` 与官方 `forge-plugin-git` 服务需 Git 信息的工程，并持续向复杂 Android/iOS 项目定制插件演进）。基于 Iroh `1.0.3`，同网段自动高速 P2P 直连，**Wi-Fi 开发机与有线隔离构建机**由双网自建 Relay 无缝桥接，切网无感且零 VPN/覆盖网依赖。
3. **IDE 与 AI Coding Agent 原生集成** — Android Studio 原生插件沿用熟悉 Run/Debug 与真机 Java 断点；Antigravity、Claude Code、Codex 原生接入实时 MCP 面板、Status Band 与 `.forge/recipe.md` 工程配方。
4. **诚实的适用边界** — 主场是重型多模块工程的**冷构建、全量构建与 CI 级干净隔离**（`docker run --rm`）。追求数秒级单文件热增量微调时，仍推荐本地构建。

| 使用场景 | 推荐方式 | 原因 |
|---|---|---|
| **冷构建、全量构建与切分支** | **Forge 远程构建** | 共享高核 Linux / macOS 构建池，普通开发本保持流畅清凉。 |
| **CI 级干净隔离与可复现** | **Forge 远程构建** | 用完即弃的非 root 容器（`docker run --rm`）杜绝本机环境漂移。 |
| **AI Agent 自动化编测闭环** | **Forge 远程构建** | 原生 MCP / Band 实时进度、自动差量拉包与一键 `forge report` 排障。 |
| **数秒级单文件热增量微调** | **本地构建** | 跳过容器 JVM 冷启动与产物回传开销，本地热缓存更快。 |

## 系统架构

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/arch-forge-zh-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/arch-forge-zh-light.svg" />
    <img src="./assets/arch-forge-zh-light.svg" alt="Forge 系统架构图 —— TypeScript 控制面与 Rust P2P 数据面解耦" width="100%" />
  </picture>
</div>

> 蓝色细虚线承载经由 Manager 的轻量 HTTPS JSON 控制指令；青色粗实线承载 `forge-client` 与 `forge-runner` 之间的高吞吐 CAS 源码块、SSE 实时日志与差量产物数据流。

## 能力全景速览

| 能力域 | 解决什么痛点与核心价值 | 当前已内置能力 | 专题文档 |
|---|---|---|---|
| **同步、网络与插件体系** | 消除全量传源码慢、**Wi-Fi / 有线网段隔离失联**（同网段 P2P + 双网 Relay 桥接，零 VPN/覆盖网），并以插件层隔绝工程差异，保持核心引擎通用零硬编码 | 单文件 `SHA-256` CAS（`0444` 只读池、独立 inode、坏块毫秒自愈）、后台预同步与轻量账本、**插件体系**（Manager `/v1/plugins` + `forge-shim` + 官方 `forge-plugin-git`；持续演进复杂 Android/iOS 项目定制插件）、Iroh `1.0.3` P2P/Relay、Android APK 差量与 iOS `.app`/`.xcarchive`/`.ipa` 校验拉取 | [深度架构与同步原理](https://github.com/hangox/forge/wiki/Architecture-and-Sync) |
| **调度与执行隔离** | 杜绝冷机缓存抖动、多人混用目录污染与失控编译进程拖垮整机 | 按开发机隔离工作空间、粘性优先 + 负载感知调度、`(device, project)` 互斥与租约、非 root 用完即弃 Docker 容器、macOS 原生执行器、硬上限 (`2h`) 与空闲 (`30m`) 双超时保护 | [深度架构与同步原理](https://github.com/hangox/forge/wiki/Architecture-and-Sync) |
| **Android Studio 插件** | 保留移动端开发者原有 Run/Debug 肌肉记忆，无需脱离 IDE 切命令行 | 原生插件：沿用原生 Android App Run/Debug、跟随 Build Variant、多设备与离线 AVD 启动、真机 Java 断点、远端/本地分层结果与 `forge attach` 崩溃恢复 | [IDE 与 AI Agent 生态](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations) |
| **AI Coding Agent** | 让 AI 编测闭环实时可见、不刷屏污染上下文，且严守本地签名凭据边界 | Antigravity 原生插件（`Forge Build` MCP 面板 + `Forge UI` Sidecar）、Claude Code Status Band Hook、Codex 插件、单源 `AGENTS.md` 与 `.forge/recipe.md` 工程配方 | [IDE 与 AI Agent 生态](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations) |
| **CLI 与本机观察台** | 把黑盒远程编译变成直观可视化流程，并支持零信任配对码跨机排障 | 单一 Rust 二进制（`macos-arm64` / `linux-x86_64` / 演进中 `windows-x86_64`）、显式 `forge run`、内嵌 `forge ui`、配对码远程协助 `forge debug connect/info/exec`、`forge report`、手动 `forge update` | [CLI、观察台与排障手册](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory) |
| **管理台与生产运维** | 为平台团队提供集群遥测全览、主动告警与多平台 CLI 自服务分发 | React + shadcn/ui 管理控制台（Dashboard、Jobs、Runners & Telemetry、Relays、Projects、Workspaces、CLI Releases、Reports、支持 Generic JSON / Slack / 飞书 / 钉钉的 Webhooks）与 `ForgeRunnerAdmin.app` | [生产部署与运维工作区](https://github.com/hangox/forge/wiki/Deployment-and-Workspace) |

## 精选实景预览

### 本机构建观察台（`forge ui`）

#### 1. 实景交互演示视频（浅色进入 → 日志过滤 → 差量拉包 → 一键切换暗色）

<div align="center">
  <video src="./assets/client-ui-demo-zh.mp4" controls autoplay muted loop playsinline width="100%"></video>
</div>

> *基于仓库真实预构建产物 `forge ui` 实录（`1440×900`，H.264，100% 脱敏演示数据）。正式推送到 GitHub README 时，将 MP4 文件直接拖入 GitHub 编辑器即可获得官方原生高清视频播放。*

#### 2. ①–⑥ 标注全景图与逐区域功能注解

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/client-ui-zh-dark-annotated.png" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/client-ui-zh-light-annotated.png" />
    <img src="./assets/client-ui-zh-light-annotated.png" alt="Forge 本机构建观察台（forge ui）①–⑥ 功能区标注全景图" width="100%" />
  </picture>
</div>

| 编号与区域 | 核心功能注解 |
|---|---|
| **① 顶栏控制区** | 展示本机身份与 daemon 运行态，提供浅/暗色一键切换、中/英双语切换、排障抽屉、总览与发起构建入口，以及全局进行中/排队任务计数。 |
| **② 左侧多工程与历史构建流** | 按工程/工作区自动分组，支持状态筛选（全部/进行中/失败/成功）、微缩构建健康条、一键重用上次命令或发起新构建，以及历史占用清理与回收站恢复。 |
| **③ 顶部任务头与五阶段耗时卡** | 呈现完整构建命令、Iroh 直连/路由与执行 Runner、一键重跑/改命令重跑，以及 `提交 → 同步 → 排队 → 构建 → 产物` 五阶段耗时拆解。 |
| **④ 实时彩色日志流** | 基于 SSE 实时推送彩色终端日志，支持自动跟随滚动、自动换行、输入关键词实时高亮过滤、一键复制 `build.log` 路径与全屏浏览。 |
| **⑤ 右侧产物与差量拉取卡片** | 展示产物包体体积、**APK 差量拉取节省字节与比例**（如仅传输 `11.6MB`、节省 `172MB`）、`SHA-256` 校验摘要，以及复制路径/打开目录/一键安装/下载按钮。 |
| **⑥ 耗时对比、同步清单与事件时间线** | 对比同目录历史平均耗时、明细展示本次增量同步文件列表（`A`/`M`/`D` 计数与体积）、Runner 运行环境摘要与完整状态流转事件记录。 |

#### 3. ☀️ 浅色 / 🌙 暗色 双主题并排对比

<table>
  <tr>
    <th align="center">☀️ 浅色主题（Light）</th>
    <th align="center">🌙 暗色主题（Dark）</th>
  </tr>
  <tr>
    <td><img src="./assets/client-ui-zh-light.png" alt="Forge 本机构建观察台 — 浅色主题" width="100%" /></td>
    <td><img src="./assets/client-ui-zh-dark.png" alt="Forge 本机构建观察台 — 暗色主题" width="100%" /></td>
  </tr>
</table>

### Antigravity `Forge Build` MCP 面板

通过 `show_progress` MCP App 工具直接在对话侧栏呈现交互式构建进度，既完整洞察远程构建状态，又不刷屏污染 AI 对话上下文：

<div align="center">
  <img src="./assets/antigravity-forge-build-ui.png" alt="Antigravity Forge Build MCP 面板中的五阶段耗时、实时日志与构建历史" width="520" />
</div>

- **五阶段耗时拆解**：实时展示 `提交 → 同步 → 排队 → 构建 → 产物` 各段耗时，一眼区分传输耗时与编译耗时。
- **实时日志流尾随**：在侧栏卡片内流式输出最新构建日志，主对话流保持清爽紧凑。
- **历史构建与产物直达**：汇总近期构建记录与退出状态，一键跳转查看拉回产物或切入完整 `Forge UI` Sidecar 面板。

### Claude Code Mod — AbovePrompt 实时状态条

通过 `forge-cc-plugin/hooks/register.tsx` 在 Claude Code 输入框上方直接挂载紧凑的实时构建状态条，每秒轮询本机 daemon `/api/progress` 快照刷新进度，绝不刷屏污染主对话流：

<div align="center">
  <img src="./assets/claude-code-forge-band.png" alt="Claude Code AbovePrompt 状态条实拍，展示五阶段进度条、可点击 jobId 链接与实时构建日志" width="860" />
</div>

- **会话级精确作用域**：基于 `tool.call` Bash Hook、`.forge/config.toml` 工程匹配与时间窗口只认领本会话发起的构建，避免其他终端或并行任务串屏。
- **五阶段指示与动态底部区**：`同步` 阶段展示已同步量/剩余/速率/ETA，`构建` 阶段切换为最新远端日志尾部，构建结束倒计时 10 秒后自动收起。
- **可点击 `jobId` 直达观察台**：终端内通过 OSC-8 超链接直接一键跳转本机 `forge ui` 对应构建详情页。

### Manager Web 管理控制台

基于 React + shadcn/ui 与 Hono + Drizzle + SQLite 控制面，提供集群吞吐监控、构建深度排障与多通道主动告警：

<table>
  <tr>
    <th align="center">集群总览（<code>/</code>）</th>
    <th align="center">Runner 资源遥测（<code>/runner-telemetry</code>）</th>
  </tr>
  <tr>
    <td><img src="./assets/manager-dashboard-zh.png" alt="Forge Manager Web 集群总览 — 排队等待占比、7 天构建指标、活跃构建与最近任务" width="100%" /></td>
    <td><img src="./assets/manager-telemetry-zh.png" alt="Forge Manager Web Runner 资源遥测 — 跨 Linux 与 macOS 节点的纯读 CPU、内存与核数视图" width="100%" /></td>
  </tr>
</table>

<div align="center">
  <img src="./assets/manager-job-detail-zh.png" alt="Forge Manager Web 构建详情 — 阶段耗时拆解、实时日志流、粘性调度归因与 94% 差量拉包节省" width="100%" />
</div>

<table>
  <tr>
    <th align="center">自建 Iroh Relay 治理（<code>/relays</code>）</th>
    <th align="center">告警通知与 Webhook（<code>/webhooks</code>）</th>
  </tr>
  <tr>
    <td><img src="./assets/manager-relays-zh.png" alt="Forge Manager Web 自建 Iroh Relay 热管理与双网映射" width="100%" /></td>
    <td><img src="./assets/manager-webhooks-zh.png" alt="Forge Manager Web 多通道告警推送 — Slack、飞书与钉钉适配器" width="100%" /></td>
  </tr>
</table>

> 全部 44 项已上线视觉资产、剩余 2 项视频 `MEDIA` 待拍规格与双语拍摄规范详见 Wiki：**[截图与演示素材规范](https://github.com/hangox/forge/wiki/Media-Capture-Guide)**。*（预览包中 `./assets/...` 发布至公开 `forge` 仓根目录时映射为 `./assets/...`。）*

## 快速开始

### 1. 通过 `forge-workspace` 一键部署集群（推荐）

打开 **[`https://github.com/hangox/forge-workspace`](https://github.com/hangox/forge-workspace)**，点击 **`Use this template`** 创建团队私有运维仓并使用 `--recurse-submodules` 克隆；随后在**工作区根目录**打开 **Antigravity**、**Claude Code** 或 **Codex**，直接把下面这段提示词发给 AI，即可自动引导完成体检、Manager/Runner 部署（及按需跨网自建 `iroh-relay`）与 Demo 验收：

```text
请先阅读工作区根目录的 AGENTS.md 并加载 forge-bootstrap Skill，收集我的节点信息写入 machines/ 并执行只读环境体检，确认后依次部署 forge-manager + forge-web 与构建节点（仅在我确认存在隔离网段或纯内网离线需求时再部署自建 iroh-relay），最后跑通 examples/android-demo 完成首次远程构建验收。
```

### 2. 接入工程并跑通首次远程构建

在工程根目录放入一份极简 `.forge/config.toml`（完整字段与 `[tasks.*]` 钩子详解见 **[CLI、观察台与排障手册](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory)**）：

```toml
name = "my-android-app"
manager_url = "https://forge.example.com"
token = "fgp_replace_with_project_token"
tags = ["android-docker"]

[images.build]
source = "registry"
image = "registry.example.com/android-build:jdk17-sdk35"

[run]
image = "build"
artifacts = ["**/build/outputs/apk/debug/**/*.apk"]
```

```bash
# 1. 从你的 Forge Manager 自服务地址安装 CLI
curl -fsSL https://forge.example.com/install.sh | sh

# 2. 校验工程 `.forge/config.toml` 与节点连通状态
forge status

# 3. 卸载编译命令到远端并自动差量拉回校验产物
forge run ./gradlew :app:assembleDebug --no-daemon
```

> 本地源码编译（`Rust 1.91+`、`Node.js 22+`）、协议单一真相源与 Docker 环回集成测试请参阅 **[本地开发与协议契约](https://github.com/hangox/forge/wiki/Development-and-Contributing)**。

## GitHub Wiki 完整导航

| Wiki 专题页 | 内容导览 |
|---|---|
| **[首页 Home](https://github.com/hangox/forge/wiki/Home)** | 按角色（开发者 / 运维 / 贡献者）划分的阅读路线图与组件能力总览 |
| **[深度架构与同步原理](https://github.com/hangox/forge/wiki/Architecture-and-Sync)** | 控制面/数据面职责、构建时序图、SHA-256 CAS、**插件系统（`forge-shim` + `forge-plugin-git`）**、Iroh 跨网拓扑、Android/iOS 产物拉取与调度保护 |
| **[生产部署与运维工作区](https://github.com/hangox/forge/wiki/Deployment-and-Workspace)** | `forge-workspace` 模板、`forge-bootstrap`、Docker/macOS/iOS-on-Linux 执行器、Relay & LNP 排障、管理台与 Webhooks |
| **[CLI、观察台与排障手册](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory)** | 安装升级、`.forge/config.toml` 全量参考、任务与钩子、CLI 命令与退出码、`forge ui`、远程 `forge debug` 与 `forge report` |
| **[IDE 与 AI Agent 生态](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations)** | Android Studio 原生插件、Antigravity MCP 与 Sidecar、Claude Code Band、Codex、`.forge/recipe.md` 与示范工程 |
| **[本地开发与协议契约](https://github.com/hangox/forge/wiki/Development-and-Contributing)** | Rust `1.91+` / Node 环境、Zod → JSON Schema → `forge-proto` 单一真相源、Docker 环回集成测试与双仓发版同步 |
| **[截图与演示素材规范](https://github.com/hangox/forge/wiki/Media-Capture-Guide)** | 已实拍资产台账、剩余 `MEDIA` 待拍清单、双语拍摄规范、脱敏演示数据模板与 `<picture>` 浅暗适配 |

## 开源协议

计划采用 **Apache License 2.0** 协议开源（公开仓库前请在根目录补齐正式 `LICENSE` 文件）。
