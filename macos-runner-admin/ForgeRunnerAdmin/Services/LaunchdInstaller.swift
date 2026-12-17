// 开机自启安装（P2）：system 域 LaunchDaemon + UserName，不引导用户开自动登录。
//
// 设计意图：零登录实验（2026-09-01）证明「不开自动登录、无 GUI 会话」也能跑真实
// ios.simulator-build ⇒ 自启方案定为 LaunchDaemon（system 域）而非 LaunchAgent+自动登录。
// V1 **不在 App 内提权**——App 只生成 plist 并展示两条 sudo 命令让人贴终端（提权流程的
// 安全代价远大于贴一次命令的成本）。
//
// 文案纪律（team-lead 2026-09-01 定，三条都是防「错了但什么都不响」）：
//   ① 命令整条可复制粘贴，不让人自己拼用户名/路径；
//   ② 说清为什么需要 sudo（写系统级目录）；
//   ③ 说清做完之后会发生什么（重启后 runner 自动起、不需要登录）——这条现在有零登录实证可引。
import Foundation

enum LaunchdInstaller {
    /// system 域里的最终落点。label 与 gui 域相同——身份不变，宿主换到 system。
    static var systemPlistPath: String { "/Library/LaunchDaemons/\(AppPaths.launchdLabel).plist" }

    /// 两条 sudo 命令，每条都完整、可直接复制粘贴。
    /// 源文件是 App 已写好的 ~/forge-native/runner.plist（绝对路径，内容已按当前用户替换，
    /// 不让人自己拼）。命令结构不依赖 plist 模板内容，模板定稿后不用改这里。
    static func installCommands() -> [String] {
        [
            "sudo cp \(AppPaths.launchdPlist.path) \(systemPlistPath)",
            "sudo launchctl bootstrap system \(systemPlistPath)",
        ]
    }

    /// 为什么需要 sudo：写系统级目录 + 注册 system 域服务，普通用户无权。
    static let whySudo = "这两步要写系统级目录 /Library/LaunchDaemons/ 并把服务注册进 system 域，普通用户没有权限，所以必须 sudo。"

    /// 做完之后会发生什么：重启后自动拉起、不需要登录——引用零登录实测，不给空话。
    static let whatHappensAfter = """
    完成后 runner 由 system 域 LaunchDaemon 托管（plist 带 UserName，以当前用户身份运行）：\
    机器重启后 runner 会自动拉起，不需要任何人登录图形界面。\
    2026-09-01 零登录实测：重启后 0 用户、console=root，pid 318 仍被 launchd 拉起，\
    并跑通真实 ios.simulator-build。
    """

    /// 变量替换（纯函数，harness 可测）：把模板里的示例用户名/路径（`forge-builder` / `/Users/forge-builder`）
    /// 换成当前用户的真实值。规则：
    ///   - **先替换长串 `/Users/forge-builder`（路径级）**，再替换短串 `forge-builder`（用户名级，覆盖 UserName
    ///     与注释里的裸用户名）——顺序不能反：先替换短串会把 `/Users/forge-builder` 里的 `forge-builder`
    ///     先吃掉，留下 `/Users/<新用户>` 的错值。
    ///   - homePath 与 username 各自独立传入，不相互推导：万一 home 不在 /Users/ 下，两条
    ///     替换仍各自正确。
    static func renderPlist(template: String, homePath: String, username: String) -> String {
        template
            .replacingOccurrences(of: "/Users/forge-builder", with: homePath)
            .replacingOccurrences(of: "forge-builder", with: username)
    }

    /// 读构建期嵌入的仓库模板 → 按当前用户渲染 → 写到 plist 暂存位置（~/forge-native/runner.plist，
    /// installCommands 的 cp 源）。⚠️ 模板由 pbxproj「Embed wrapper templates」阶段从
    /// crates/forge-runner/deploy-macos-native/ 复制进 App Resources——绝不手写一份 plist、
    /// 也绝不提交假模板（假模板只活在 harness 里）。模板定稿前本方法不会被调用。
    static func generatePlist() throws {
        guard let resourceDir = Bundle.main.resourceURL?.appendingPathComponent("deploy-macos-native") else {
            throw NSError(domain: "fra", code: 4, userInfo: [NSLocalizedDescriptionKey: "App Resources 里没有 deploy-macos-native（构建期嵌入缺失）"])
        }
        let template = try String(contentsOf: resourceDir.appendingPathComponent("runner.plist.example"), encoding: .utf8)
        let rendered = renderPlist(
            template: template,
            homePath: FileManager.default.homeDirectoryForCurrentUser.path,
            username: NSUserName())
        try FileManager.default.createDirectory(at: AppPaths.forgeHome, withIntermediateDirectories: true)
        try rendered.write(to: AppPaths.launchdPlist, atomically: true, encoding: .utf8)
    }

    /// 一键授权安装的四种终态。`alreadyEnabled` 只在 install() 幂等检查里产生，
    /// classifyInstallResult 只产生后三种。
    enum InstallOutcome: Equatable {
        case alreadyEnabled
        case success
        case canceled
        case failed(String)
    }

    /// 纯函数：源/目标路径 → shell 命令（路径用双引号包住，含空格安全）。harness 喂含空格
    /// 的路径验证引号。
    static func installShellCommand(source: String, destination: String) -> String {
        "cp \"\(source)\" \"\(destination)\" && launchctl bootstrap system \"\(destination)\""
    }

    /// 本机实际安装要执行的 shell 命令（cp 到 LaunchDaemons + bootstrap system）。
    static func systemInstallShellCommand() -> String {
        installShellCommand(source: AppPaths.launchdPlist.path, destination: systemPlistPath)
    }

    /// AppleScript 字符串转义：先反斜杠、后双引号（顺序不能反，反了会双重转义）。
    static func applescriptString(_ s: String) -> String {
        s.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
    }

    /// 完整 osascript 脚本：`do shell script … with administrator privileges` 弹系统原生
    /// 授权框；try/on error 把结果结构化到 stdout（"success" 或 "error:<errNum>:<errMsg>"），
    /// osascript 自身总 exit 0。⚠️ 授权框弹不弹、用户输不输密码，harness 够不到。
    static func installScript() -> String {
        let cmd = applescriptString(systemInstallShellCommand())
        return """
        try
            do shell script "\(cmd)" with administrator privileges
            return "success"
        on error errMsg number errNum
            return "error:" & errNum & ":" & errMsg
        end try
        """
    }

    /// 纯分类器：把 osascript 原始结果分成三种终态。**-128 = 用户取消**（userCanceledErr），
    /// 是用户的选择、静默回到原状态，不当失败（别用「只要非 0 就当失败」）。
    /// -128 按 `error:<num>:` 前缀精确解析，不用 contains——真失败的 errMsg 里碰巧含
    /// "-128" 会被误判成取消（静默吞错误，方向危险）。
    static func classifyInstallResult(exitCode: Int32, stdout: String, stderr: String) -> InstallOutcome {
        if exitCode == 0 {
            let out = stdout.trimmingCharacters(in: .whitespacesAndNewlines)
            if out == "success" { return .success }
            if out.hasPrefix("error:") {
                let parts = out.components(separatedBy: ":")
                if parts.count >= 2, parts[1] == "-128" { return .canceled }
                return .failed(out)
            }
        }
        let err = stderr.trimmingCharacters(in: .whitespacesAndNewlines)
        return .failed(err.isEmpty ? "退出码 \(exitCode)" : err)
    }

    /// 一键授权安装：幂等检测 → 生成 plist → osascript 授权执行 → 验证真 running。
    /// 「命令返回成功 ≠ 效果达成」——最后一定要 launchctl print 验证（本项目反复踩的坑）。
    static func install() async -> InstallOutcome {
        let current = await LaunchdService.state()
        if case .running(_, let domain) = current, domain == LaunchdService.systemServiceTarget {
            return .alreadyEnabled
        }
        do { try generatePlist() } catch {
            return .failed("生成 plist 失败：\(error.localizedDescription)")
        }
        let r = await Shell.run("/usr/bin/osascript", ["-e", installScript()], timeout: 300)
        switch classifyInstallResult(exitCode: r.exitCode, stdout: r.stdout, stderr: r.stderr) {
        case .success:
            // bootstrap 之后 RunAtLoad spawn 稍慢——给最多 3 次、每次 1 秒的重试窗口，
            // 别在第一个瞬间就秒判 failed（文案无害但吓人）。
            for _ in 0..<3 {
                let after = await LaunchdService.state()
                if case .running(_, let domain) = after, domain == LaunchdService.systemServiceTarget {
                    return .success
                }
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
            return .failed("安装命令已执行，但 \(LaunchdService.systemServiceTarget) 未进入 running——用下方命令手动查")
        case .canceled:
            return .canceled
        case .failed(let msg):
            return .failed(msg)
        case .alreadyEnabled:
            return .alreadyEnabled // 不可达（上面已短路）
        }
    }

    /// 完整展示文案（View 直接用它；拆成三块是为了 harness 能逐块断言）。
    static func displayText() -> String {
        let cmds = installCommands().joined(separator: "\n")
        return """
        \(whySudo)

        请把下面两条命令完整复制到终端执行：
        \(cmds)

        \(whatHappensAfter)
        """
    }
}
