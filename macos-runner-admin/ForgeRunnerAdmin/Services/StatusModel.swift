// F8-lite + 状态页数据源：launchd 状态 / 进程信息 / 流浪进程 / 心跳 / 环境自检。
// 3 秒一拍刷新便宜的部分（launchctl/ps/pgrep/日志水位）；环境自检只在打开时和手动刷新时跑。
// 停止/重启前的确认（§53）：syncing 阶段的 job 在本机没有任何痕迹（构建容器/xcodebuild
// 都还没起），本机检测看不见它——确认框文案必须把这一点说出来，让人去 manager 侧核对。
import Foundation

struct RunnerProcessInfo: Equatable {
    let pid: Int32
    let uid: String
    let elapsed: String
}

@MainActor
final class StatusModel: ObservableObject {
    @Published private(set) var launchdState: LaunchdState = .notLoaded
    @Published private(set) var processInfo: RunnerProcessInfo?
    @Published private(set) var strays: [StrayProcess] = []
    /// 两域各跑一个 runner（双跑冲突）：两个都披着 launchd 的皮，流浪守卫抓不到，要单独告警。
    @Published private(set) var dualRunning = false
    @Published private(set) var heartbeat: String = "—"
    @Published private(set) var managerHost: String = "—"
    @Published private(set) var runnerName: String = "—"
    @Published private(set) var envChecks: [EnvCheckItem] = []
    @Published private(set) var envChecking = false
    /// 本机是否有 xcodebuild 在跑（停止确认框里的额外警示）。
    @Published private(set) var xcodebuildRunning = false
    /// 最近一次启停操作的错误（弹给用户）。
    @Published var lastActionError: String?

    private var timer: Timer?

    func start() {
        guard timer == nil else { return }
        Task { await refresh() }
        Task { await refreshEnvChecks() }
        timer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.refresh() }
        }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    func refresh() async {
        let state = await LaunchdService.state()
        launchdState = state
        dualRunning = await LaunchdService.dualRunning()

        if case .running(let pid, _) = state {
            let r = await Shell.run("/bin/ps", ["-p", "\(pid)", "-o", "uid=,etime="])
            let parts = r.trimmedStdout.split(separator: " ", omittingEmptySubsequences: true)
            if parts.count >= 2 {
                processInfo = RunnerProcessInfo(pid: pid, uid: String(parts[0]), elapsed: String(parts[1]))
            } else {
                processInfo = RunnerProcessInfo(pid: pid, uid: "?", elapsed: "?")
            }
        } else {
            processInfo = nil
        }

        strays = await LaunchdService.strayProcesses()
        xcodebuildRunning = await {
            let r = await Shell.run("/usr/bin/pgrep", ["-x", "xcodebuild"])
            return r.exitCode == 0
        }()

        managerHost = RunnerToml.managerHost() ?? "—"
        runnerName = RunnerToml.loadForm()?.runnerName ?? RunnerFormData.defaultRunnerName

        // 心跳真相优先取 runner 自己的 /healthz（managerReachable 的唯一写者是心跳循环）；
        // healthz 不可达时退回日志 mtime 这个弱证据，并明说它只是"日志还在动"。
        if let health = await RunnerHealth.fetch() {
            let epochText = health.epoch.map { " · epoch \($0)" } ?? ""
            heartbeat = health.managerReachable
                ? "正常（managerReachable）\(epochText)"
                : "失败（managerReachable=false）\(epochText)——看日志 WARN「native 心跳失败」"
        } else if case .running = state {
            heartbeat = "/healthz 不可达 · \(Self.logFreshness())"
        } else {
            heartbeat = "—（runner 未运行）"
        }
    }

    func refreshEnvChecks() async {
        envChecking = true
        envChecks = await EnvCheck.runAll()
        envChecking = false
    }

    /// 弱证据兜底：日志文件 mtime 的新鲜度（healthz 不可达时用，明说它只是"日志还在动"）。
    private static func logFreshness() -> String {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: AppPaths.runnerLog.path),
              let mtime = attrs[.modificationDate] as? Date
        else { return "无日志文件" }
        let seconds = max(0, Int(Date().timeIntervalSince(mtime)))
        switch seconds {
        case 0..<60: return "日志 \(seconds) 秒前有更新"
        case 60..<3600: return "日志 \(seconds / 60) 分钟前有更新"
        default: return "日志 \(seconds / 3600) 小时前有更新"
        }
    }

    // MARK: 启停动作

    func startRunner() async {
        // 流浪进程在场时拒绝启动——双 runner 抢隧道的已知事故形态。
        let strays = await LaunchdService.strayProcesses()
        guard strays.isEmpty else {
            let list = strays.map { "PID \($0.pid)" }.joined(separator: "、")
            lastActionError = "检测到不归 launchd 管的 forge-runner 进程（\(list)）。先手动停掉它再启动，否则两个 runner 会互相抢活。"
            return
        }
        let r = await LaunchdService.start()
        if !r.ok { lastActionError = "启动失败：\(r.failureSummary)" }
        await refresh()
    }

    func stopRunner() async {
        let r = await LaunchdService.stop()
        if !r.ok { lastActionError = "停止失败：\(r.failureSummary)" }
        await refresh()
    }

    func restartRunner() async {
        let r = await LaunchdService.restart()
        if !r.ok { lastActionError = "重启失败：\(r.failureSummary)" }
        await refresh()
    }
}
