// 状态页：进程/启动方式/Manager/心跳 + 开机自启（一键授权安装，P2）+ 环境自检 + 启停按钮。
// 信息层级按设计稿；控件用 macOS 原生。
import SwiftUI

struct StatusView: View {
    @ObservedObject var status: StatusModel
    @State private var confirmingStop = false
    @State private var confirmingRestart = false
    /// 一键授权安装：进行中标志 + 失败错误（失败时展示手动兜底命令）。
    @State private var installing = false
    @State private var installError: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                paneHeader

                infoGrid

                autostartSection

                if !status.strays.isEmpty {
                    strayAlert
                }

                if status.dualRunning {
                    dualRunAlert
                }

                envSection

                actionButtons
            }
            .padding(22)
            .frame(maxWidth: 640, alignment: .leading)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .navigationTitle("状态")
        .alert("操作失败", isPresented: Binding(
            get: { status.lastActionError != nil },
            set: { if !$0 { status.lastActionError = nil } }
        )) {
            Button("好", role: .cancel) {}
        } message: {
            Text(status.lastActionError ?? "")
        }
        .confirmationDialog(stopConfirmText, isPresented: $confirmingStop, titleVisibility: .visible) {
            Button("停止", role: .destructive) { Task { await status.stopRunner() } }
            Button("取消", role: .cancel) {}
        }
        .confirmationDialog(stopConfirmText, isPresented: $confirmingRestart, titleVisibility: .visible) {
            Button("重启", role: .destructive) { Task { await status.restartRunner() } }
            Button("取消", role: .cancel) {}
        }
    }

    private var paneHeader: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text("状态").font(.headline)
            Text(status.runnerName).font(.caption).foregroundStyle(.secondary)
        }
    }

    private var infoGrid: some View {
        Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 7) {
            GridRow {
                Text("进程").foregroundStyle(.secondary)
                Text(processText).monospaced()
            }
            GridRow {
                Text("启动方式").foregroundStyle(.secondary)
                Text(launchModeText).monospaced()
            }
            GridRow {
                Text("Manager").foregroundStyle(.secondary)
                Text(status.managerHost).monospaced()
            }
            GridRow {
                Text("心跳").foregroundStyle(.secondary)
                Text(status.heartbeat).monospaced()
            }
        }
        .font(.system(size: 13))
    }

    private var processText: String {
        if let p = status.processInfo {
            return "PID \(p.pid) · uid \(p.uid) · 已运行 \(p.elapsed)"
        }
        switch status.launchdState {
        case .loadedNotRunning: return "已装载，进程未在跑（可能在被拉起/被 throttle）"
        default: return "未运行"
        }
    }

    private var launchModeText: String {
        switch status.launchdState {
        case .notLoaded: return "—（未装载为 launchd 服务）"
        case .running(_, let domain): return "launchd（\(domain) 托管）"
        case .loadedNotRunning(let domain): return "launchd（\(domain) 已装载，进程未在跑）"
        }
    }

    /// 开机自启（P2）：system 域 LaunchDaemon + UserName，不需要开自动登录（零登录已实证）。
    /// 一键授权安装：点击 → 弹系统授权框（osascript with administrator privileges）→
    /// 装好 → 状态刷新。取消静默、失败给手动兜底命令（一键是快捷方式，不是唯一入口）。
    private var autostartSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 16) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("开机自动启动").font(.system(size: 13, weight: .semibold))
                    Text("装成 system 域 LaunchDaemon（带 UserName）：重启后 runner 自动拉起，不需要登录——零登录实测已证明可行。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if systemEnabled {
                    Label("已启用", systemImage: "checkmark.circle.fill")
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.green)
                } else if installing {
                    ProgressView().controlSize(.small)
                } else {
                    Button("安装开机自启") { runInstall() }
                        .buttonStyle(.borderedProminent)
                }
            }

            if let error = installError {
                VStack(alignment: .leading, spacing: 6) {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .textSelection(.enabled)
                    Text("手动兜底（一键是快捷方式，不是唯一入口）：")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    ForEach(LaunchdInstaller.installCommands(), id: \.self) { cmd in
                        Text(cmd)
                            .font(.system(size: 12, design: .monospaced))
                            .textSelection(.enabled)
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
            }

            // 常驻的手动安装入口（默认收起）：主动想走命令行、不愿让 App 拿管理员权限的人
            // 不必等失败、也不必翻 README——产品层平权。命令与一键安装共用 installCommands()，
            // 不另写一份（两个真相源会隐蔽分叉）。
            DisclosureGroup {
                VStack(alignment: .leading, spacing: 6) {
                    Text("如果你不想让 App 请求管理员权限，可以自己执行（与一键安装同一条命令）：")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    ForEach(LaunchdInstaller.installCommands(), id: \.self) { cmd in
                        Text(cmd)
                            .font(.system(size: 12, design: .monospaced))
                            .textSelection(.enabled)
                    }
                }
                .padding(.top, 4)
            } label: {
                Text("手动安装（不弹授权框）")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(13)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
    }

    /// system 域是否已托管（幂等判断的依据，状态页 3s 一拍自动刷新）。
    private var systemEnabled: Bool {
        if case .running(_, let domain) = status.launchdState, domain == LaunchdService.systemServiceTarget {
            return true
        }
        return false
    }

    /// 一键授权安装：install() 里做幂等检测 → 生成 plist → osascript 授权执行 → 验证 running。
    /// 取消 = 静默回到原状态（用户的选择，不是错误）；失败 = 报错 + 展示手动兜底命令。
    private func runInstall() {
        guard !installing else { return }
        installError = nil
        installing = true
        Task {
            let outcome = await LaunchdInstaller.install()
            installing = false
            switch outcome {
            case .alreadyEnabled, .success:
                await status.refresh()
            case .canceled:
                break
            case .failed(let msg):
                installError = msg
            }
        }
    }

    private var strayAlert: some View {
        Label {
            VStack(alignment: .leading, spacing: 3) {
                Text("检测到不归 launchd 管的 forge-runner 进程").fontWeight(.semibold)
                ForEach(status.strays) { s in
                    Text("PID \(s.pid) · \(s.command)").font(.caption).monospaced()
                }
                Text("两个同名 runner 会互相抢隧道/顶 epoch。先手动停掉它（kill <PID>），再用本 App 启动。")
                    .font(.caption)
            }
        } icon: {
            Image(systemName: "exclamationmark.triangle.fill")
        }
        .font(.system(size: 13))
        .foregroundStyle(.orange)
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 10))
    }

    /// 两域各跑一个 runner（双跑冲突）：两个都披着 launchd 的皮，流浪守卫抓不到，这里单独
    /// 红字告警。触发场景：点「启动」时 system 域瞬时查不到（网络/权限抖动）→ 落到 gui 域
    /// bootstrap → 双跑互抢隧道/顶 epoch。
    private var dualRunAlert: some View {
        Label {
            VStack(alignment: .leading, spacing: 3) {
                Text("检测到两个 launchd 托管域同时跑着 forge-runner").fontWeight(.semibold)
                Text("gui 域和 system 域各一份，两个 runner 会互抢隧道/顶 epoch。停掉其中一个（system 域用：sudo launchctl bootout system/\(AppPaths.launchdLabel)）。")
                    .font(.caption)
            }
        } icon: {
            Image(systemName: "exclamationmark.triangle.fill")
        }
        .font(.system(size: 13))
        .foregroundStyle(.red)
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.red.opacity(0.1), in: RoundedRectangle(cornerRadius: 10))
    }

    private var envSection: some View {
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                Text("环境").font(.system(size: 13, weight: .semibold))
                if status.envChecking {
                    ProgressView().controlSize(.small)
                } else {
                    Button {
                        Task { await status.refreshEnvChecks() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .buttonStyle(.borderless)
                    .help("重新检测")
                }
            }
            FlowChips(items: status.envChecks)
            ForEach(status.envChecks.filter { !$0.ok }) { item in
                Text("→ \(item.guidance)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var actionButtons: some View {
        HStack(spacing: 8) {
            switch status.launchdState {
            case .notLoaded:
                Button("启动 runner") { Task { await status.startRunner() } }
                    .buttonStyle(.borderedProminent)
            case .running, .loadedNotRunning:
                Button("重启 runner") { confirmingRestart = true }
                Button("停止") { confirmingStop = true }
            }
            Button("在 Finder 中显示") {
                NSWorkspace.shared.activateFileViewerSelecting([AppPaths.forgeHome])
            }
        }
    }

    /// §53：停 runner 前必须确认 manager 侧无活跃 job——syncing 阶段在本机没有任何痕迹，
    /// 本机检测（进程/xcodebuild）看不见它。
    private var stopConfirmText: String {
        var text = "停止前请到 manager 侧确认这台机器没有正在跑的 job：syncing 阶段的 job 在本机没有任何痕迹，这里检测不到它。"
        if status.xcodebuildRunning {
            text = "⚠️ 本机检测到 xcodebuild 正在运行，很可能有构建正在进行。\n\n" + text
        }
        return text
    }
}

/// 环境自检 chips（通过绿 / 未通过红）。
struct FlowChips: View {
    let items: [EnvCheckItem]

    var body: some View {
        // 简单换行布局：逐个排，宽度按内容。用 LazyVGrid 自适应列。
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 130), spacing: 7, alignment: .leading)], alignment: .leading, spacing: 7) {
            ForEach(items) { item in
                HStack(spacing: 5) {
                    Image(systemName: item.ok ? "checkmark" : "xmark")
                        .font(.system(size: 9, weight: .bold))
                    Text(item.label).font(.system(size: 12))
                }
                .padding(.horizontal, 9)
                .padding(.vertical, 4)
                .foregroundStyle(item.ok ? Color.green : Color.red)
                .background(
                    (item.ok ? Color.green : Color.red).opacity(0.12),
                    in: RoundedRectangle(cornerRadius: 6))
                .help(item.raw.trimmingCharacters(in: .whitespacesAndNewlines))
            }
        }
    }
}
