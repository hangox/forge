// F3 一键部署：五个步骤，替掉手册第 2–4 步。步骤标题沿用设计稿；顺序上
// "安装为 launchd 服务"在"向 Manager 注册"之前——注册是 runner 进程启动后自己做的事，
// 先装服务再启动才是真实顺序（已向 team-lead 报备）。
// 每步失败即停，错误信息带原始输出与下一步指引；全程幂等，重复部署安全。
import Foundation

enum DeployStepState: Equatable {
    case wait
    case running
    case done(meta: String)
    case failed(String)
}

struct DeployStep: Identifiable, Equatable {
    let id: Int
    let title: String
    var state: DeployStepState = .wait
}

@MainActor
final class DeployEngine: ObservableObject {
    @Published var steps: [DeployStep] = DeployEngine.freshSteps()
    @Published var isRunning = false
    /// 部署完成后的总结（成功/失败一句话）。
    @Published var summary: String?

    static func freshSteps() -> [DeployStep] {
        [
            DeployStep(id: 0, title: "建立目录 ~/forge-native/{bin,catalog,logs,ws}"),
            DeployStep(id: 1, title: "部署构建脚本并写入源码路径"),
            DeployStep(id: 2, title: "生成 runner.toml"),
            DeployStep(id: 3, title: "安装为 launchd 服务"),
            DeployStep(id: 4, title: "启动并向 Manager 注册"),
        ]
    }

    var currentStepNumber: Int {
        (steps.firstIndex { $0.state == .running } ?? 0) + 1
    }

    /// 完整部署（五步）。
    func deploy(form: RunnerFormData) async {
        guard !isRunning else { return }
        isRunning = true
        summary = nil
        steps = DeployEngine.freshSteps()
        defer { isRunning = false }

        // 第 1 步：目录
        setState(0, .running)
        do {
            for dir in [AppPaths.binDir, AppPaths.catalogDir, AppPaths.logsDir, AppPaths.wsDir] {
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            }
            setState(0, .done(meta: "完成"))
        } catch {
            fail(0, "创建目录失败：\(error.localizedDescription)")
            return
        }

        // 第 2 步：wrapper 脚本（来自 App Resources 里构建期嵌入的仓库模板）+ root= 改写 + start.sh
        setState(1, .running)
        do {
            let wrapperCount = try deployWrappers(iosSourcePath: form.iosSourcePath)
            try deployStartScript()
            setState(1, .done(meta: "wrapper \(wrapperCount) + start.sh"))
        } catch {
            fail(1, "部署构建脚本失败：\(error.localizedDescription)")
            return
        }

        // 第 3 步：runner.toml
        setState(2, .running)
        do {
            try RunnerToml.write(form)
            setState(2, .done(meta: "完成"))
        } catch {
            fail(2, "写入 runner.toml 失败：\(error.localizedDescription)")
            return
        }

        // 第 4 步：launchd 服务。前置两道闸：二进制在位、无流浪进程。
        setState(3, .running)
        guard FileManager.default.fileExists(atPath: AppPaths.runnerBinary.path) else {
            fail(3, "缺少 \(AppPaths.runnerBinary.path)。先在上方「forge-runner 二进制」选择 cargo build --release -p forge-runner 的产物导入。")
            return
        }
        let strays = await LaunchdService.strayProcesses()
        if !strays.isEmpty {
            let list = strays.map { "PID \($0.pid)（\($0.command)）" }.joined(separator: "、")
            fail(3, "检测到不归 launchd 管的 forge-runner 进程：\(list)。两个同名 runner 会互相抢隧道/顶 epoch。先手动停掉它（kill \(strays.map { String($0.pid) }.joined(separator: " ")))，再重新部署。")
            return
        }
        let startResult = await LaunchdService.start()
        guard startResult.ok else {
            fail(3, "launchctl 启动失败：\(startResult.failureSummary)")
            return
        }
        setState(3, .done(meta: "完成"))

        // 第 5 步：轮询 runner 自己的 GET /healthz，等 managerReachable=true（60 秒窗口）。
        // 不抓日志文案——native 心跳成功不打日志，"注册 native wrapper"又在联通 manager
        // 之前就会打（笨实现能通过的判据，§㊸），healthz 是 runner 为此自带的探针。
        setState(4, .running)
        switch await waitForManagerReachable(timeout: 60) {
        case .reachable(let epoch):
            setState(4, .done(meta: "完成"))
            summary = "部署完成：healthz managerReachable=true" + (epoch.map { " · epoch \($0)" } ?? "")
        case .runnerUpButUnreachable:
            fail(4, "runner 已起来（/healthz 有响应），但 60 秒内没有一次心跳成功（managerReachable=false）。检查 Manager 地址 / Bootstrap Key / 网络——「日志」页里找 WARN「native 心跳失败」看原始错误。")
        case .noResponse:
            fail(4, "60 秒内连不上本机 /healthz（端口 \(RunnerHealth.port())）。runner 进程可能没起来或起了又退——打开「日志」页看最后的报错。")
        }
    }

    private enum RegistrationOutcome {
        case reachable(epoch: Int?)
        case runnerUpButUnreachable
        case noResponse
    }

    private func waitForManagerReachable(timeout: TimeInterval) async -> RegistrationOutcome {
        let deadline = Date().addingTimeInterval(timeout)
        var sawHealthz = false
        while Date() < deadline {
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            if let health = await RunnerHealth.fetch() {
                sawHealthz = true
                if health.managerReachable {
                    return .reachable(epoch: health.epoch)
                }
            }
        }
        return sawHealthz ? .runnerUpButUnreachable : .noResponse
    }

    /// 从 App Resources 复制两个 wrapper 到 catalog/，并把 ios.simulator-build.sh 的
    /// root= 行改写为表单里的源码路径。返回部署的脚本数。
    /// ⚠️ 改写会改变 wrapper 内容 ⇒ runner 的 catalog digest / factsHash 会跟着变，
    /// 这是设计内行为（facts 本来就跟内容走），不是异常。
    private func deployWrappers(iosSourcePath: String) throws -> Int {
        guard let resourceDir = Bundle.main.resourceURL?.appendingPathComponent("catalog-templates") else {
            throw NSError(domain: "fra", code: 1, userInfo: [NSLocalizedDescriptionKey: "App Resources 里没有 catalog-templates（构建期嵌入缺失）"])
        }
        let fm = FileManager.default

        // ios.preflight.sh 原样部署。
        let preflightSrc = resourceDir.appendingPathComponent("ios.preflight.sh")
        let preflightDst = AppPaths.catalogDir.appendingPathComponent("ios.preflight.sh")
        let preflightContent = try String(contentsOf: preflightSrc, encoding: .utf8)
        try preflightContent.write(to: preflightDst, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: preflightDst.path)

        // ios.simulator-build.sh：整行替换 root=…（模板里保留的是网易 Mac 的参考值）。
        let buildSrc = resourceDir.appendingPathComponent("ios.simulator-build.sh")
        var buildContent = try String(contentsOf: buildSrc, encoding: .utf8)
        let path = iosSourcePath.trimmingCharacters(in: .whitespaces)
        var replaced = false
        buildContent = buildContent
            .components(separatedBy: "\n")
            .map { line -> String in
                if line.hasPrefix("root=") {
                    replaced = true
                    return "root=\(path)"
                }
                return line
            }
            .joined(separator: "\n")
        guard replaced else {
            // 模板结构变了而 App 没跟上——宁可失败也不部署一个 root 指错的脚本。
            throw NSError(domain: "fra", code: 2, userInfo: [NSLocalizedDescriptionKey: "模板 ios.simulator-build.sh 里找不到 root= 行，模板结构可能已变化，请更新 App"])
        }
        let buildDst = AppPaths.catalogDir.appendingPathComponent("ios.simulator-build.sh")
        try buildContent.write(to: buildDst, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: buildDst.path)

        return 2
    }

    /// start.sh 手动启动脚本：init.sh 只建目录没拷它（2026-09-01 排查的断点），App 部署时
    /// 一并放下，保住「App 与命令行平权」——命令行那条路不能缺这个脚本。脚本内容用
    /// $HOME/$FORGE_HOME，无机器专属值，原样部署不需改写。
    private func deployStartScript() throws {
        guard let resourceDir = Bundle.main.resourceURL?.appendingPathComponent("deploy-macos-native") else {
            throw NSError(domain: "fra", code: 3, userInfo: [NSLocalizedDescriptionKey: "App Resources 里没有 deploy-macos-native（构建期嵌入缺失）"])
        }
        let src = resourceDir.appendingPathComponent("start.sh")
        let dst = AppPaths.startScript
        let content = try String(contentsOf: src, encoding: .utf8)
        try content.write(to: dst, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dst.path)
    }

    private func setState(_ id: Int, _ state: DeployStepState) {
        steps[id].state = state
    }

    private func fail(_ id: Int, _ message: String) {
        steps[id].state = .failed(message)
        summary = nil
    }
}
