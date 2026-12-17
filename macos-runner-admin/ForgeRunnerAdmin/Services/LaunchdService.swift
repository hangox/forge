// F5 启停：runner 交给 launchd 托管，两个必设环境变量（PATH 前置 ruby 3.2.10、
// RUST_LOG=info）固化进 plist，人不可能再漏。
// 与 runner.plist.example 同一 label / 同一语义；区别只有一个：plist 放 ~/forge-native/ 下
// 而不是 ~/Library/LaunchAgents/——后者等于开机自启（F6，P2，等自启方案真机验证定稿）。
//
// label 是身份，domain 只是宿主位置：gui 域 = LaunchAgent（App 日常托管，P1 默认落点），
// system 域 = LaunchDaemon（开机自启，零登录也能拉起，P2 落点）。判「有没有托管 / 谁在
// 跑」必须两个域都看——2026-09-01 真机撞过一个 bug：example-org Mac 的 runner 由 system 域
// LaunchDaemon 托管，旧实现只查 gui 域，于是状态页显示「未装载」、且把那个进程误报成
// 流浪进程（红字警告）。这里 state() / strayProcesses() 都改为两域联合查询。
import Foundation

enum LaunchdState: Equatable {
    case notLoaded
    /// domain 是「实际命中」的那个域（`gui/501` 或 `system`），不是默认域——状态页要显示
    /// 谁在托管，domain 错了会让 D1 那条 sudo 命令也跟着指错域。
    case running(pid: Int32, domain: String)
    /// 已装载但进程不在（KeepAlive 拉起间隙 / 反复崩溃被 throttle）。
    case loadedNotRunning(domain: String)
}

struct StrayProcess: Identifiable, Equatable {
    let pid: Int32
    let command: String
    var id: Int32 { pid }
}

enum LaunchdService {
    static var domain: String { "gui/\(getuid())" }
    static var systemDomain: String { "system" }
    static var serviceTarget: String { "\(domain)/\(AppPaths.launchdLabel)" }
    static var systemServiceTarget: String { "\(systemDomain)/\(AppPaths.launchdLabel)" }
    /// 同一 label 的两个合法宿主，gui 域在前（App 自己的托管域优先用于状态展示）。
    static var allServiceTargets: [String] { [serviceTarget, systemServiceTarget] }

    // MARK: plist

    /// plist 内容不再是 App 手写——统一走 LaunchdInstaller（读构建期嵌入的仓库模板 +
    /// 变量替换），一份模板两域通用：UserName 在 gui 域被忽略。2026-09-01 开发机实测：
    /// 带 UserName 的 plist bootstrap 进 gui 域 exit 0、state=running，与不带 UserName 的
    /// 对照无差异（见 HANDOVER §4.3）。删掉这里手写的 plistContent/xmlEscape 副本，
    /// 防止「两个真相源分叉」——那是 team-lead 反复强调的坑：分叉时不报错。
    static func writePlist() throws {
        try LaunchdInstaller.generatePlist()
    }

    // MARK: 状态

    /// `launchctl print <target>` 的 stdout → 抽取 `pid = N`。纯函数，harness 直接喂
    /// 模拟输出测；两个域的 print 格式一致（都是 `pid = 318` 这种行）。
    static func pidFromPrintOutput(_ stdout: String) -> Int32? {
        guard let line = stdout.components(separatedBy: "\n").first(where: { $0.contains("pid = ") }),
              let pidStr = line.components(separatedBy: "pid = ").last?.trimmingCharacters(in: .whitespaces),
              let pid = Int32(pidStr)
        else { return nil }
        return pid
    }

    /// 从「每个 target 的 launchctl print 结果」推断托管状态（纯函数，harness 可测）。
    /// 输入顺序 = allServiceTargets 顺序；运行中的域优先于「装载但没进程」的域；
    /// 全部 print 失败才 notLoaded。返回值**带命中的域**——状态页显示、D1 的 sudo 命令
    /// 都靠这个域，域错了会让整条链指错。
    static func stateFrom(printResults: [(target: String, ok: Bool, stdout: String)]) -> LaunchdState {
        var loadedNotRunning: String? = nil
        for (target, ok, stdout) in printResults {
            guard ok else { continue }
            if let pid = pidFromPrintOutput(stdout) {
                return .running(pid: pid, domain: target)
            }
            if loadedNotRunning == nil { loadedNotRunning = target }
        }
        if let domain = loadedNotRunning { return .loadedNotRunning(domain: domain) }
        return .notLoaded
    }

    /// 两个域是否**各自都有 pid**（双跑冲突）。两个同名 runner 同时被 launchd 托管会互抢
    /// 隧道/顶 epoch（2026-08-28 事故形态的变体），但都披着 launchd 的皮——`stateFrom`
    /// 只报第一个 running、`managedPids` 把两个 pid 都当「自己人」排除 ⇒ 流浪守卫按设计
    /// 抓不到。必须单独判。纯函数，harness 可测。
    static func hasDualRunning(printResults: [(target: String, ok: Bool, stdout: String)]) -> Bool {
        var runningCount = 0
        for (_, ok, stdout) in printResults {
            guard ok else { continue }
            if pidFromPrintOutput(stdout) != nil { runningCount += 1 }
        }
        return runningCount >= 2
    }

    /// 两域双跑的异步查询（StatusModel 刷新时调）。
    static func dualRunning() async -> Bool {
        var results: [(target: String, ok: Bool, stdout: String)] = []
        for target in allServiceTargets {
            let r = await Shell.run("/bin/launchctl", ["print", target])
            results.append((target, r.ok, r.stdout))
        }
        return hasDualRunning(printResults: results)
    }

    /// 两个域联合查询：任一域 running 即 running；任一域 loaded 但无 pid 即 loadedNotRunning；
    /// 两个域都 print 失败（未装载）才 notLoaded。零登录时 gui/uid 域根本不存在
    /// （launchctl print 直接退出 125），system 域仍在——这是本方法要覆盖的形态。
    static func state() async -> LaunchdState {
        var results: [(target: String, ok: Bool, stdout: String)] = []
        for target in allServiceTargets {
            let r = await Shell.run("/bin/launchctl", ["print", target])
            results.append((target, r.ok, r.stdout))
        }
        return stateFrom(printResults: results)
    }

    /// 两个域各自报出的托管 pid（running 才有 pid）。strayProcesses 用它排除自己人。
    private static func managedPids() async -> Set<Int32> {
        var pids = Set<Int32>()
        for target in allServiceTargets {
            let r = await Shell.run("/bin/launchctl", ["print", target])
            guard r.ok else { continue }
            if let pid = pidFromPrintOutput(r.stdout) {
                pids.insert(pid)
            }
        }
        return pids
    }

    /// 检测不归 launchd 管的 forge-runner 进程（nohup 手动起的旧部署）。
    /// 两个同名 runner 会互相抢隧道/顶 epoch（2026-08-28 事故形态），部署/启动前必须拦。
    /// 现场取两域的托管 pid 而不是依赖 StatusModel 回填的旧状态（顺手修掉 §6 第 2 条）。
    static func strayProcesses() async -> [StrayProcess] {
        let managed = await managedPids()
        let r = await Shell.run("/usr/bin/pgrep", ["-fl", "forge-runner"])
        guard r.exitCode == 0 else { return [] } // pgrep 无匹配退出码 1
        return strayPids(pgrepStdout: r.stdout, managedPids: managed,
                         ourPid: ProcessInfo.processInfo.processIdentifier)
    }

    /// 纯分类器：pgrep 输出 → 流浪进程列表。排除 launchd 托管 pid、自身、zsh 包装行。
    /// 抽出来是为了 harness 能用模拟输出测（a 半边：system 域托管的不算流浪；
    /// b 半边：nohup 起的仍然算）。
    static func strayPids(pgrepStdout: String, managedPids: Set<Int32>, ourPid: Int32) -> [StrayProcess] {
        pgrepStdout
            .components(separatedBy: "\n")
            .compactMap { line -> StrayProcess? in
                let trimmed = line.trimmingCharacters(in: .whitespaces)
                guard !trimmed.isEmpty else { return nil }
                let parts = trimmed.split(separator: " ", maxSplits: 1)
                guard let pid = Int32(parts[0]) else { return nil }
                let cmd = parts.count > 1 ? String(parts[1]) : ""
                if pid == ourPid { return nil }
                if managedPids.contains(pid) { return nil }
                // zsh -lc 包装行也会被 pgrep -f 匹配到（exec 前瞬间），按命令名过滤掉。
                if cmd.hasPrefix("/bin/zsh") { return nil }
                return StrayProcess(pid: pid, command: cmd)
            }
    }

    /// 两个域里当前「装载了」的那个 target（running / loadedNotRunning 都算装载），没有则 nil。
    /// start/stop/restart 要对「装着 runner 的那个域」操作，而不是永远对 gui 域——system 域
    /// 托管的 runner 也必须 stop/restart 到正确的域上（非 root 时 bootout/kickstart system
    /// 会权限失败，那是 P2 的权限问题，错误会如实弹出，不是对着错误的域空操作）。
    /// running 优先于 loadedNotRunning（万一 gui 空挂 + system 在跑，必须选中 system）。
    private static func loadedTarget() async -> (target: String, state: LaunchdState)? {
        var notRunning: String? = nil
        for target in allServiceTargets {
            let r = await Shell.run("/bin/launchctl", ["print", target])
            guard r.ok else { continue }
            if let pid = pidFromPrintOutput(r.stdout) {
                return (target, .running(pid: pid, domain: target))
            }
            if notRunning == nil { notRunning = target }
        }
        if let target = notRunning { return (target, .loadedNotRunning(domain: target)) }
        return nil
    }

    // MARK: 启停

    /// 对「装着 runner 的那个域」执行 launchctl 动作；若目标是 system 域且失败（App 非 root、
    /// 权限不足），失败信息里追加一条可直接贴终端的 sudo 命令——§㉞：说清楚下一步，别只报
    /// "操作失败"让人第一反应是"App 坏了"。
    private static func runLaunchctl(_ args: [String], target: String, verb: String, sudoAction: String) async -> ShellResult {
        let r = await Shell.run("/bin/launchctl", args)
        guard !r.ok, target == systemServiceTarget else { return r }
        return r.appendingStderr("runner 由 system 域 LaunchDaemon 托管，\(verb)需要管理员权限，请直接敲：sudo launchctl \(sudoAction) system/\(AppPaths.launchdLabel)")
    }

    /// 启动：plist 重写（幂等，配置以文件系统为准）→ 已在任一个域装载则 kickstart 那个域，
    /// 否则 bootstrap 进 gui 域（App 自己的托管域）。
    static func start() async -> ShellResult {
        do { try writePlist() } catch {
            return ShellResult(exitCode: -1, stdout: "", stderr: "写入 plist 失败：\(error.localizedDescription)", timedOut: false)
        }
        if let (target, state) = await loadedTarget() {
            switch state {
            case .running, .loadedNotRunning:
                return await runLaunchctl(["kickstart", "-k", target], target: target, verb: "重启", sudoAction: "kickstart -k")
            case .notLoaded:
                break // 不可达：loadedTarget 只在 ok 时返回
            }
        }
        return await Shell.run("/bin/launchctl", ["bootstrap", domain, AppPaths.launchdPlist.path])
    }

    /// 停止 = bootout（KeepAlive=true 下 kill 会被立刻拉起，必须 bootout）。
    /// 对着「装着 runner 的那个域」bootout，不是永远 bootout gui 域。
    static func stop() async -> ShellResult {
        guard let (target, _) = await loadedTarget() else {
            return ShellResult(exitCode: 0, stdout: "服务未装载，无需停止", stderr: "", timedOut: false)
        }
        return await runLaunchctl(["bootout", target], target: target, verb: "停止", sudoAction: "bootout")
    }

    static func restart() async -> ShellResult {
        if let (target, _) = await loadedTarget() {
            return await runLaunchctl(["kickstart", "-k", target], target: target, verb: "重启", sudoAction: "kickstart -k")
        }
        return await start()
    }
}
