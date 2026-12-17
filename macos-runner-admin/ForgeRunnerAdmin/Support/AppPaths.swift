// 所有文件系统落点集中在这里——App 无自有状态，这些路径就是它与 runner 部署的全部接口。
// 目录结构与 deploy-macos-native/init.sh 保持一致（bin/catalog/logs/ws）。
import Foundation

enum AppPaths {
    static var home: URL { FileManager.default.homeDirectoryForCurrentUser }

    /// 与 init.sh 的 FORGE_HOME 默认值一致。刻意不做成可配置：多一个可变落点
    /// 就多一处"两个人对同一台机器的理解不一致"的空间。
    static var forgeHome: URL { home.appendingPathComponent("forge-native") }

    static var binDir: URL { forgeHome.appendingPathComponent("bin") }
    static var catalogDir: URL { forgeHome.appendingPathComponent("catalog") }
    static var logsDir: URL { forgeHome.appendingPathComponent("logs") }
    static var wsDir: URL { forgeHome.appendingPathComponent("ws") }

    static var runnerBinary: URL { binDir.appendingPathComponent("forge-runner") }
    static var runnerToml: URL { forgeHome.appendingPathComponent("runner.toml") }
    static var runnerLog: URL { forgeHome.appendingPathComponent("runner.log") }

    /// 手动启动脚本 start.sh：固化 ruby 3.2.10 前置 PATH + RUST_LOG 的「不装 App 也能启动
    /// runner」路线。init.sh 只建目录没拷它（2026-09-01 排查出的断点），App 部署时一并放下，
    /// 保住「App 与命令行平权」——命令行那条路不能缺这个脚本。
    static var startScript: URL { forgeHome.appendingPathComponent("start.sh") }

    /// P1 的 launchd plist 放 forge-native/ 下、bootstrap 进 gui 域做日常托管；
    /// **刻意不放 ~/Library/LaunchAgents/**——放那里等于开机自启（F6，P2），
    /// 而自启方案（LaunchAgent vs LaunchDaemon）还在等真机验证定稿。
    static var launchdPlist: URL { forgeHome.appendingPathComponent("runner.plist") }

    /// 与 runner.plist.example 同 label：接管的是同一个服务身份，不会出现两套并存。
    static let launchdLabel = "com.forge.native-runner"

    static var rubyBinDir: URL { home.appendingPathComponent(".rubies/ruby-3.2.10/bin") }

    /// wrapper 运行所需的 PATH：ruby 3.2.10 必须排最前（pod 的 binstub shebang 是
    /// `#!/usr/bin/env ruby`，PATH 首项是系统 ruby 2.6 时报 GemNotFoundException）。
    /// 与 start.sh / runner.plist.example 固化的是同一条知识。
    static var wrapperPATH: String {
        "\(rubyBinDir.path):/usr/bin:/bin:/usr/sbin:/sbin"
    }
}
