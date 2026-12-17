// 主窗口：左侧栏（状态/部署/日志）+ 右侧对应面板 + 标题栏状态徽章。
// 布局与信息层级按设计稿（artifact 3fe8c9ce）执行：设计稿定的是信息架构和文案，
// 视觉按 macOS 原生控件走，不照抄网页配色。
import SwiftUI
import AppKit

enum Pane: String, CaseIterable, Identifiable {
    case status = "状态"
    case deploy = "部署"
    case logs = "日志"

    var id: String { rawValue }

    var systemImage: String {
        switch self {
        case .status: "gauge.medium"
        case .deploy: "shippingbox"
        case .logs: "text.alignleft"
        }
    }
}

struct ContentView: View {
    @State private var pane: Pane? = .status
    @StateObject private var status = StatusModel()
    @StateObject private var deployEngine = DeployEngine()
    @StateObject private var formStore = DeployFormStore()
    @StateObject private var tailer = LogTailer()
    /// 日志页过滤框的状态提到这里，让标题栏徽章点击后能「切到日志页 + 填好 WARN 过滤」。
    @State private var logFilter = ""

    var body: some View {
        NavigationSplitView {
            List(selection: $pane) {
                Section("本机") {
                    ForEach(Pane.allCases) { p in
                        Label(p.rawValue, systemImage: p.systemImage).tag(p)
                    }
                }
            }
            .navigationSplitViewColumnWidth(min: 150, ideal: 170, max: 220)
        } detail: {
            switch pane ?? .status {
            case .status:
                StatusView(status: status)
            case .deploy:
                DeployView(store: formStore, engine: deployEngine)
            case .logs:
                LogsView(tailer: tailer, filter: $logFilter)
            }
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                badgeView
            }
        }
        .onAppear {
            status.start()
            tailer.start()
        }
    }

    /// 标题栏徽章（设计稿三态：运行中 · 由 launchd 托管 / 部署中 · 第 N 步，共 5 步 /
    /// 运行中 · N 条警告；补充已停止/流浪进程两个真实会出现的状态）。
    private var badge: (text: String, isWarn: Bool) {
        if deployEngine.isRunning {
            return ("部署中 · 第 \(deployEngine.currentStepNumber) 步，共 \(deployEngine.steps.count) 步", true)
        }
        switch status.launchdState {
        case .running:
            if !status.strays.isEmpty { return ("检测到手动进程", true) }
            if tailer.warnCount > 0 { return ("运行中 · \(tailer.warnCount) 条警告", true) }
            return ("运行中 · 由 launchd 托管", false)
        case .loadedNotRunning:
            return ("已装载 · 进程未在跑", true)
        case .notLoaded:
            if !status.strays.isEmpty { return ("手动进程在跑 · 未被 launchd 托管", true) }
            return ("已停止", true)
        }
    }

    private var badgeView: some View {
        let b = badge
        return Button {
            pane = .logs
            logFilter = tailer.warnCount > 0 ? "WARN" : ""
        } label: {
            HStack(spacing: 6) {
                Circle()
                    .frame(width: 6, height: 6)
                Text(b.text)
                    .font(.system(size: 11.5, weight: .medium))
            }
            .foregroundStyle(b.isWarn ? Color.orange : Color.green)
            .padding(.horizontal, 9)
            .padding(.vertical, 3)
            .background((b.isWarn ? Color.orange : Color.green).opacity(0.12), in: Capsule())
        }
        .buttonStyle(.plain)
        .help(tailer.warnCount > 0 ? "点击查看日志（已过滤 WARN）" : "点击查看日志")
        .onHover { hovering in
            if hovering {
                NSCursor.pointingHand.push()
            } else {
                NSCursor.pop()
            }
        }
    }
}
