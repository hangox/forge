// F1 环境自检：init.sh check 段的 UI 化 + 两项补充（模拟器 runtime、git-lfs）。
// 每项返回"原始探测输出 + 结论 + 修复指引"三件套——MISS 不只说"没装"，要说去哪装。
// pod 的探测用正确 PATH（ruby 3.2.10 前置），顺带消掉 docs/verification/09 已知问题 2
// 那类"在受限 PATH 下误报 pod NOT FOUND"的坑。
import Foundation

struct EnvCheckItem: Identifiable, Equatable {
    let id: String
    /// 通过时 chip 上显示的文案（含版本，如 "Xcode 26.3"）；未通过时显示 "<名称> 未就绪"。
    let label: String
    let ok: Bool
    /// 修复指引（MISS 时给人看）。
    let guidance: String
    /// 原始探测输出（tooltip / 排错用，不经过判断逻辑的原始事实）。
    let raw: String
}

enum EnvCheck {
    static func runAll() async -> [EnvCheckItem] {
        // 逐项串行跑：总共几百毫秒，串行换来输出顺序稳定。
        var items: [EnvCheckItem] = []
        items.append(await checkXcode())
        items.append(checkRuby())
        items.append(await checkCocoaPods())
        items.append(await checkSimulatorRuntime())
        items.append(await checkGitLFS())
        return items
    }

    private static func checkXcode() async -> EnvCheckItem {
        let r = await Shell.run("/usr/bin/xcodebuild", ["-version"])
        let firstLine = r.trimmedStdout.components(separatedBy: "\n").first ?? ""
        let ok = r.ok && firstLine.hasPrefix("Xcode")
        return EnvCheckItem(
            id: "xcode",
            label: ok ? firstLine : "Xcode 未就绪",
            ok: ok,
            guidance: "安装 Xcode 并执行 sudo xcode-select -s /Applications/Xcode.app",
            raw: r.stdout + r.stderr)
    }

    private static func checkRuby() -> EnvCheckItem {
        let rubyPath = AppPaths.rubyBinDir.appendingPathComponent("ruby").path
        let ok = FileManager.default.isExecutableFile(atPath: rubyPath)
        return EnvCheckItem(
            id: "ruby",
            label: ok ? "Ruby 3.2.10" : "Ruby 3.2.10 未就绪",
            ok: ok,
            guidance: "用 ruby-install 安装 ruby 3.2.10 到 ~/.rubies（不是系统自带的 2.6）",
            raw: ok ? rubyPath : "\(rubyPath) 不存在或不可执行")
    }

    private static func checkCocoaPods() async -> EnvCheckItem {
        let podPath = AppPaths.rubyBinDir.appendingPathComponent("pod").path
        let r = await Shell.run(podPath, ["--version"], environment: ["PATH": AppPaths.wrapperPATH, "HOME": AppPaths.home.path])
        let ok = r.ok && !r.trimmedStdout.isEmpty
        return EnvCheckItem(
            id: "pod",
            label: ok ? "CocoaPods \(r.trimmedStdout)" : "CocoaPods 未就绪",
            ok: ok,
            guidance: "在 ruby 3.2.10 下安装：~/.rubies/ruby-3.2.10/bin/gem install cocoapods -v 1.16.2",
            raw: r.stdout + r.stderr)
    }

    private static func checkSimulatorRuntime() async -> EnvCheckItem {
        // 只读列举（与 ios.preflight.sh 相同的探测），不 boot 任何设备。
        let r = await Shell.run("/usr/bin/xcrun", ["simctl", "list", "runtimes"])
        let iosLine = r.stdout
            .components(separatedBy: "\n")
            .first { $0.contains("iOS") && $0.contains("com.apple.CoreSimulator.SimRuntime") }
        // 行形如 "iOS 26.0.1 (26.0.1 - 23A400) - com.apple.CoreSimulator.SimRuntime.iOS-26-0"
        let version = iosLine?.components(separatedBy: " (").first ?? ""
        let ok = r.ok && !version.isEmpty
        return EnvCheckItem(
            id: "simruntime",
            label: ok ? "模拟器 \(version)" : "iOS 模拟器 runtime 未就绪",
            ok: ok,
            guidance: "Xcode → Settings → Components 安装 iOS 模拟器 runtime",
            raw: r.stdout + r.stderr)
    }

    private static func checkGitLFS() async -> EnvCheckItem {
        // git-lfs 可能装在 Homebrew 或 /usr/local，显式给全 PATH 探测。
        let path = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        let r = await Shell.run("/usr/bin/env", ["git-lfs", "version"], environment: ["PATH": path])
        // 输出形如 "git-lfs/3.5.1 (GitHub; darwin arm64; go 1.21.7)"
        let version = r.trimmedStdout.components(separatedBy: " ").first ?? ""
        let ok = r.ok && version.hasPrefix("git-lfs/")
        return EnvCheckItem(
            id: "gitlfs",
            label: ok ? version.replacingOccurrences(of: "/", with: " ") : "git-lfs 未安装",
            ok: ok,
            guidance: "从 GitHub Release 下载安装 git-lfs（工程依赖大文件）",
            raw: r.stdout + r.stderr)
    }
}
