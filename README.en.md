<div align="center">

<img src="./assets/forge-logo.svg" alt="Forge Logo" width="76" height="76" />

# Forge

**Connect everyday laptops to shared build power — cut workstation & cloud CI hardware costs dramatically.**

[![Release](https://img.shields.io/badge/release-v0.30.5-2563eb?style=flat-square)](https://github.com/hangox/forge/releases)
[![Rust](https://img.shields.io/badge/Rust-1.91%2B_(2024)-ea580c?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Manager](https://img.shields.io/badge/Manager-Hono_%2B_Drizzle_%2B_SQLite-0284c7?style=flat-square&logo=typescript&logoColor=white)](./manager/)
[![Android Studio Plugin](https://img.shields.io/badge/Android_Studio_Plugin-Native-16a34a?style=flat-square&logo=androidstudio&logoColor=white)](./android-studio-plugin/)
[![Iroh](https://img.shields.io/badge/Data_Plane-Iroh_1.0.3_P2P%2FRelay-7c3aed?style=flat-square)](./third_party/)
[![License](https://img.shields.io/badge/license-Apache--2.0-475569?style=flat-square)](#license)

[简体中文](./README.md) | **English**

<br />

<img src="./assets/hero-banner.png" alt="Forge — Share Build Power. Cut Hardware Costs." width="960" />

</div>

---

> [!TIP]
> **Main Engine Repo vs. Production Deployment Template**
>
> This repository (`forge`) holds the core open-source engine. To deploy a production cluster for your team in minutes, start from **[`forge-workspace`](https://github.com/hangox/forge-workspace/blob/main/README.en.md)** (`Use this template` + AI `forge-bootstrap` wizard). For full architecture, configuration, CLI, and operations manuals, explore the **[Forge Wiki](https://github.com/hangox/forge/wiki/Home.en)**.

## Table of Contents

- [Why Forge](#why-forge)
- [System Architecture](#system-architecture)
- [Capabilities at a Glance](#capabilities-at-a-glance)
- [Live Visual Preview](#live-visual-preview)
- [Quick Start](#quick-start)
- [Documentation Wiki](#documentation-wiki)
- [License](#license)

## Why Forge

1. **Slash Workstation & Cloud CI Costs** — Develop on ordinary lightweight laptops while pooling a handful of shared Linux servers and Mac minis. Stop buying maxed-out laptops for every engineer or paying per-minute cloud build bills.
2. **Millisecond Sync, Extensible Plugin System & Seamless Wi-Fi ↔ Wired Networking** — Single-file `SHA-256` CAS sync, silent background pre-sync, Android delta APK pulls, and verified iOS archive/bundle pulls keep the TypeScript Manager out of the data path. Forge's **Plugin System** keeps the core engine business-agnostic — project-specific build needs adapt via on-demand plugins (shipping Manager distribution, `forge-shim`, and official `forge-plugin-git` for Git-aware projects, evolving toward open project plugins for complex Android/iOS workflows). Powered by Iroh `1.0.3`, same-subnet peers use direct QUIC P2P while isolated **Wi-Fi laptops and wired-LAN runners** bridge transparently via a dual-homed self-hosted Relay with zero VPN/overlay lock-in.
3. **Native IDE & AI Coding Agent Experience** — Click standard Run/Debug in the native Android Studio plugin with multi-device install and real-device Java breakpoints, or let Antigravity, Claude Code, and Codex drive remote builds through live MCP panels, Status Bands, and `.forge/recipe.md`.
4. **Honest Architectural Scope** — Forge shines on heavy multi-module **cold builds, full builds, and CI-grade disposable isolation** (`docker run --rm`). For sub-10-second single-file hot incremental edits where a warm local daemon wins, keep building locally.

| Scenario | Recommended | Why |
|---|---|---|
| **Cold / full builds & branch switches** | **Forge Remote** | Shared high-core Linux / macOS runners keep everyday laptops cool and fast. |
| **CI-grade clean isolation** | **Forge Remote** | Disposable non-root containers (`docker run --rm`) guarantee reproducible outputs. |
| **AI Agent build-test loops** | **Forge Remote** | Real builds with live MCP / Band progress, auto-pull, and `forge report` triage. |
| **Sub-10s single-file hot edits** | **Local Build** | Avoids container JVM cold-start & artifact download overhead when local cache is warm. |

## System Architecture

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/arch-forge-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/arch-forge-light.svg" />
    <img src="./assets/arch-forge-light.svg" alt="Forge System Architecture — Decoupled TypeScript Control Plane and Rust P2P Data Plane" width="100%" />
  </picture>
</div>

> Thin dashed blue lines carry lightweight HTTPS JSON control messages via Manager; thick solid cyan lines carry bulk CAS blobs, live SSE logs, and delta artifacts directly between `forge-client` and `forge-runner`.

## Capabilities at a Glance

| Domain | Pain Point Solved & Core Value | Shipped Capabilities | Deep Dive |
|---|---|---|---|
| **Sync, Network & Plugins** | Eliminates slow uploads, **Wi-Fi ↔ wired-LAN isolation** (same-subnet P2P + dual-homed Relay bridge, zero VPN/overlay), and business hardcoding in core engine via on-demand plugins | Single-file `SHA-256` CAS (`0444` immutable pool, independent inodes, self-healing GC), background pre-sync, **Plugin System** (Manager `/v1/plugins` + `forge-shim` + official `forge-plugin-git`; evolving toward custom Android/iOS plugins), Iroh `1.0.3` P2P/Relay, Android delta APK & iOS `.app`/`.xcarchive`/`.ipa` verified pull | [Architecture & Sync](https://github.com/hangox/forge/wiki/Architecture-and-Sync.en) |
| **Scheduling & Isolation** | Prevents cold-machine cache thrashing, cross-developer workspace pollution, and hung build processes | Per-developer isolated workspaces, sticky + load-aware runner selection, `(device, project)` mutex & leases, disposable non-root Docker containers, macOS Native host runner, hard (`2h`) & idle (`30m`) timeouts | [Architecture & Sync](https://github.com/hangox/forge/wiki/Architecture-and-Sync.en) |
| **Android Studio Plugin** | Lets mobile engineers keep standard Run/Debug muscle memory without leaving the IDE | Native plugin: standard Android App Run/Debug, Build Variant tracking, multi-device & offline AVD boot, real-device Java breakpoints, layered status & `forge attach` recovery | [IDE & AI Integrations](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations.en) |
| **AI Coding Agents** | Keeps agent build-test loops fast, observable, and safe without flooding chat context or leaking signing secrets | Antigravity native plugin (`Forge Build` MCP App + `Forge UI` Sidecar), Claude Code Status Band hooks, Codex plugin, single-source `AGENTS.md` & `.forge/recipe.md` build recipes | [IDE & AI Integrations](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations.en) |
| **CLI & Local Observatory** | Turns opaque remote compiles into a visual, zero-trust troubleshootable local workflow | Single Rust binary (`macos-arm64` / `linux-x86_64` / evolving `windows-x86_64`), explicit `forge run`, embedded `forge ui`, pair-code `forge debug connect/info/exec`, `forge report`, manual `forge update` | [Client CLI & Observatory](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory.en) |
| **Console & Production Ops** | Gives platform teams full fleet visibility, proactive alerts, and one-command binary rollout | React + shadcn/ui Manager Web (Dashboard, Jobs, Runners & Telemetry, Relays, Projects, Workspaces, CLI Releases, Reports, Webhooks for Generic JSON / Slack / Feishu / DingTalk) + `ForgeRunnerAdmin.app` | [Deployment & Workspace](https://github.com/hangox/forge/wiki/Deployment-and-Workspace.en) |

## Live Visual Preview

### Local Build Observatory (`forge ui`)

#### 1. Interactive Live Demo (Light → Filter → Delta Pull → Dark Mode Switch)

<div align="center">
  <video src="./assets/client-ui-demo-en.mp4" controls autoplay muted loop playsinline width="100%"></video>
</div>

> *Recorded from the real prebuilt `forge ui` web app (`1440×900`, H.264, 100% sanitized demo data). When publishing to GitHub, drag-and-drop the MP4 directly into your GitHub README editor for native inline HD playback.*

#### 2. Annotated Feature Tour (①–⑥)

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/client-ui-en-dark-annotated.png" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/client-ui-en-light-annotated.png" />
    <img src="./assets/client-ui-en-light-annotated.png" alt="Annotated Forge Local Build Observatory (forge ui) highlighting areas 1 through 6" width="100%" />
  </picture>
</div>

| Area | Feature Annotation |
|---|---|
| **① Top Control Bar** | Local workstation identity & daemon heartbeat, one-click Light/Dark theme switch, EN/ZH locale toggle, Troubleshooting drawer, Overview & Start Build actions, and live active/queued job counters. |
| **② Multi-Project History Sidebar** | Multi-project / workspace grouping, status filter pills (`All` / `In progress` / `Failed` / `Succeeded`), mini build-health strips, one-click reuse/new build triggers, and history cleanup / trash restore. |
| **③ Job Header & 5-Stage Timing Cards** | Full invocation command, Iroh direct/relay route & runner attribution, one-click Rerun / Rerun with edited command, and live `Submit → Sync → Queue → Build → Artifacts` stage breakdown. |
| **④ Live Colorized Log Stream** | Real-time SSE log streaming with auto-follow, line wrap toggle, instant keyword highlight filtering, `build.log` path copy, and fullscreen view. |
| **⑤ Artifacts & Delta Pull Card** | Output package size, **APK delta pull bandwidth saved** (e.g., `11.6 MB` transferred vs. `172 MB` saved), `SHA-256` digest, and Copy Path / Open Folder / Install / Download actions. |
| **⑥ Duration, Sync Diff & Event Timeline** | Duration comparison against workspace average, incremental synced file list (`A`/`M`/`D` counts & bytes), runner environment metadata, and full state-transition event timeline. |

#### 3. ☀️ Light & 🌙 Dark Theme Side-by-Side Comparison

<table>
  <tr>
    <th align="center">☀️ Light Theme</th>
    <th align="center">🌙 Dark Theme</th>
  </tr>
  <tr>
    <td><img src="./assets/client-ui-en-light.png" alt="Forge Local Build Observatory — Light Theme" width="100%" /></td>
    <td><img src="./assets/client-ui-en-dark.png" alt="Forge Local Build Observatory — Dark Theme" width="100%" /></td>
  </tr>
</table>

### Antigravity `Forge Build` MCP Panel

Embedded sidebar progress surface rendered via the `show_progress` MCP App tool — bringing full remote build visibility into AI coding sessions without terminal log spam:

<div align="center">
  <img src="./assets/antigravity-forge-build-ui.png" alt="Antigravity Forge Build MCP Panel showing 5-stage timings, live logs, and recent builds" width="520" />
</div>

- **5-Stage Timing Breakdown**: Tracks `Submit → Sync → Queue → Build → Artifacts` latencies at a glance so you immediately spot sync vs. compile bottlenecks.
- **Live Runner Log Tail**: Streams the latest build output inline while keeping the main AI conversation context compact.
- **Recent History & Artifact Quick Access**: Lists recent project builds with exit status and jumps straight to pulled outputs or the full `Forge UI` Sidecar pane.

### Claude Code Mod — AbovePrompt Status Band

Live remote build telemetry embedded directly above the Claude Code prompt via `forge-cc-plugin/hooks/register.tsx`, updating once per second from the local daemon `/api/progress` snapshot without spamming the chat log:

<div align="center">
  <img src="./assets/claude-code-forge-band.png" alt="Claude Code AbovePrompt Status Band displaying 5-stage progress, clickable jobId link, and live Gradle logs" width="860" />
</div>

- **Session-Scoped Filtering**: Isolates builds launched by the current Claude Code session (`tool.call` Bash hook + `.forge/config.toml` + monotonic launch window) so concurrent builds in other terminals never pollute the band.
- **5-Stage Progress & Dynamic Bottom Slot**: Renders live throughput and ETA summaries during `sync`, switches to the latest runner log tail during `build`, and cleanly collapses 10 seconds after terminal completion.
- **Direct Deep Link & Zero Polling Flood**: Clicking the highlighted `jobId` jumps straight to that build in the local `forge ui` observatory.

### Manager Web Control Plane

Built with React + shadcn/ui on top of Hono + Drizzle + SQLite, giving platform teams live cluster visibility, job deep-dive diagnostics, and proactive multi-channel alerts:

<table>
  <tr>
    <th align="center">Cluster Dashboard (<code>/</code>)</th>
    <th align="center">Runner Telemetry (<code>/runner-telemetry</code>)</th>
  </tr>
  <tr>
    <td><img src="./assets/manager-dashboard-en.png" alt="Forge Manager Web Dashboard — Queue wait, 7-day build metrics, active builds, and recent jobs" width="100%" /></td>
    <td><img src="./assets/manager-telemetry-en.png" alt="Forge Manager Web Runner Telemetry — Pure-read CPU, memory, and logical core metrics across Linux and macOS runners" width="100%" /></td>
  </tr>
</table>

<div align="center">
  <img src="./assets/manager-job-detail-en.png" alt="Forge Manager Web Job Detail — Stage timings, live streamed logs, sticky scheduler decision, and 94% delta APK pull savings" width="100%" />
</div>

<table>
  <tr>
    <th align="center">Self-Hosted Iroh Relays (<code>/relays</code>)</th>
    <th align="center">Webhook Alerts (<code>/webhooks</code>)</th>
  </tr>
  <tr>
    <td><img src="./assets/manager-relays-en.png" alt="Forge Manager Web Relays — Hot-reloaded dual-NIC RelayMap governance" width="100%" /></td>
    <td><img src="./assets/manager-webhooks-en.png" alt="Forge Manager Web Webhooks — Slack, Feishu, and DingTalk alert targets" width="100%" /></td>
  </tr>
</table>

> All 44 captured visual assets, remaining 2 video `MEDIA` capture specs, and bilingual recording rules live in the Wiki: **[Media Capture Guide](https://github.com/hangox/forge/wiki/Media-Capture-Guide.en)**. *(Preview bundle maps `./assets/...` to `./docs/assets/...` in the public `forge` repo.)*

## Quick Start

### 1. Deploy Your Cluster via `forge-workspace` (Recommended)

Open **[`https://github.com/hangox/forge-workspace`](https://github.com/hangox/forge-workspace/blob/main/README.en.md)**, click **`Use this template`** to create your private ops repo, and clone with `--recurse-submodules`. Open the **workspace root** in **Antigravity**, **Claude Code**, or **Codex** and paste this prompt to launch guided preflight checks, Manager/Runner setup (plus an optional self-hosted `iroh-relay` only if subnets are isolated), and demo verification:

```text
Please read AGENTS.md at the workspace root and load the forge-bootstrap skill, collect my target host details into machines/ and run read-only preflight checks, then deploy forge-manager + forge-web and build runners (only deploy a self-hosted iroh-relay if my subnets are isolated or air-gapped), and verify the first remote build using examples/android-demo.
```

### 2. Connect a Project & Run Your First Remote Build

Add a minimal `.forge/config.toml` at your repository root (see full schema & `[tasks.*]` hooks in **[Client CLI & Observatory](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory.en)**):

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
# 1. Install the CLI directly from your Forge Manager instance
curl -fsSL https://forge.example.com/install.sh | sh

# 2. Verify project `.forge/config.toml` and runner connectivity
forge status

# 3. Offload a build command and auto-pull verified artifacts
forge run ./gradlew :app:assembleDebug --no-daemon
```

> Local source development (`Rust 1.91+`, `Node.js 22+`), protocol schema contracts, and Docker loopback tests are documented in **[Development & Contributing](https://github.com/hangox/forge/wiki/Development-and-Contributing.en)**.

## Documentation Wiki

| Wiki Page | What You Will Find |
|---|---|
| **[Home](https://github.com/hangox/forge/wiki/Home.en)** | Role-based reading paths (Developers, Operators, Contributors) & component baseline |
| **[Architecture & Sync](https://github.com/hangox/forge/wiki/Architecture-and-Sync.en)** | Control/data plane contracts, build sequence, SHA-256 CAS, **Plugin System (`forge-shim` + `forge-plugin-git`)**, Iroh cross-subnet topology, Android & iOS artifact pull & scheduling |
| **[Deployment & Workspace](https://github.com/hangox/forge/wiki/Deployment-and-Workspace.en)** | `forge-workspace` template, `forge-bootstrap`, Docker/macOS/iOS-on-Linux runners, Relay & LNP triage, Manager Web & Webhooks |
| **[Client CLI & Observatory](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory.en)** | Installation, `.forge/config.toml` schema, tasks & hooks, full CLI & exit codes, `forge ui`, remote `forge debug` & `forge report` |
| **[IDE & AI Integrations](https://github.com/hangox/forge/wiki/IDE-and-AI-Integrations.en)** | Native Android Studio Plugin, Antigravity MCP & Sidecar, Claude Code Band, Codex, `.forge/recipe.md` & demo projects |
| **[Development & Contributing](https://github.com/hangox/forge/wiki/Development-and-Contributing.en)** | Rust `1.91+` & Node setup, Zod → JSON Schema → `forge-proto` single source of truth, Docker loopback tests & release sync |
| **[Media Capture Guide](https://github.com/hangox/forge/wiki/Media-Capture-Guide.en)** | Captured assets inventory, remaining `MEDIA` capture checklist, bilingual rules, sanitized fixtures & `<picture>` theming |

## License

Intended for open-source release under the **Apache License 2.0** (add the final `LICENSE` file at repository root prior to public publication).
