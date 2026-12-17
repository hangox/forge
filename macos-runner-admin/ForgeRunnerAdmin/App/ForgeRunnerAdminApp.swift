// Forge Runner 助手：只装在 iOS 构建机上的本机操作面板。
// 设计意图：把散在 deploy-macos-native/ 三个脚本 + 两个必设环境变量 + launchd 装卸
// 这套知识收敛成一个窗口；App 不在关键路径上——删掉它，runner 照常跑。
// 所有状态落在文件系统（runner.toml / plist / 日志），App 自己不存任何东西。
import SwiftUI

@main
struct ForgeRunnerAdminApp: App {
    var body: some Scene {
        WindowGroup("Forge Runner 助手") {
            ContentView()
                .frame(minWidth: 780, minHeight: 540)
        }
        .windowResizability(.contentMinSize)
    }
}
