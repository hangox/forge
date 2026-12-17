// 部署页：表单（F2）+ 二进制就位（F4）+ 五步部署进度（F3）。
// 平权架构：配置文件是唯一真相源——表单只是它的编辑缓冲区。外部（SSH/编辑器）改了
// runner.toml 时，这里检测到并挂提示条；「重新读取配置文件」随时把缓冲区刷回文件内容；
// 「在编辑器中打开」随时跳出 App 手工接管。App 写入走行级编辑（保留手写注释/未知字段）
// 且写前自动备份——见 RunnerConfig.swift / TomlLineEditor.swift。
import AppKit
import SwiftUI

/// 表单与二进制状态放在 ContentView 层持有，切换页面不丢输入。
@MainActor
final class DeployFormStore: ObservableObject {
    @Published var form = RunnerFormData()
    @Published var binary: BinaryInfo?
    @Published var validationError: String?
    /// 外部变更提示：runner.toml 的 mtime 与上次读取时不一致（且不是 App 自己写的）。
    @Published var externalChangeAt: Date?

    private var loaded = false
    /// 上次从磁盘读取（或 App 自己写入）时文件的 mtime；nil = 当时文件不存在。
    private var knownMtime: Date?
    /// App 自己正在写（部署中），期间的文件变化不算"外部改动"。
    var appWriteInProgress = false
    private var watchTimer: Timer?

    func startWatching() {
        guard watchTimer == nil else { return }
        watchTimer = Timer.scheduledTimer(withTimeInterval: 2.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.checkExternalChange() }
        }
    }

    /// 首次进入部署页：从文件回填表单（对任何 runner.toml 生效，不区分谁写的）。
    func loadOnce() async {
        guard !loaded else { return }
        loaded = true
        reloadFromDisk()
        binary = await BinaryService.inspect()
        startWatching()
    }

    /// 「重新读取配置文件」：表单刷回文件当前内容。
    func reloadFromDisk() {
        if let f = RunnerToml.loadForm() {
            form = f
        }
        knownMtime = currentMtime()
        externalChangeAt = nil
    }

    /// App 自己写完配置后同步水位（不触发外部变更提示），并把表单对齐文件。
    func syncAfterAppWrite() {
        knownMtime = currentMtime()
        externalChangeAt = nil
    }

    func refreshBinary() async {
        binary = await BinaryService.inspect()
    }

    private func currentMtime() -> Date? {
        (try? FileManager.default.attributesOfItem(atPath: AppPaths.runnerToml.path))?[.modificationDate] as? Date
    }

    /// 外部变更比对：runner.toml 的 mtime 与已知水位不一致即置外部变更提示。
    /// didBecomeActive 时立即调它，让「SSH 改完切回窗口马上看到提示」真正生效，
    /// 不再只靠 2s 定时器兜底。
    func checkExternalChange() {
        guard !appWriteInProgress else { return }
        let now = currentMtime()
        guard now != knownMtime else { return }
        externalChangeAt = now
    }
}

struct DeployView: View {
    @ObservedObject var store: DeployFormStore
    @ObservedObject var engine: DeployEngine

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Text("部署").font(.headline)
                    Text("填完点一次，替掉手册里的第 2–4 步").font(.caption).foregroundStyle(.secondary)
                }

                formFields

                binaryRow

                advancedSection

                if store.externalChangeAt != nil {
                    externalChangeBar
                }

                stepsList

                if let summary = engine.summary {
                    Text(summary)
                        .font(.caption)
                        .foregroundStyle(.green)
                        .textSelection(.enabled)
                }
                if let error = store.validationError {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .textSelection(.enabled)
                }

                HStack(spacing: 8) {
                    Button("开始部署") { runDeploy() }
                        .buttonStyle(.borderedProminent)
                        .disabled(engine.isRunning)
                    Button("重新读取配置文件") { store.reloadFromDisk() }
                        .disabled(engine.isRunning)
                    Button("在编辑器中打开") { openInEditor() }
                        .disabled(!FileManager.default.fileExists(atPath: AppPaths.runnerToml.path))
                        .help("用系统默认编辑器打开 runner.toml，随时手工接管（App 与命令行平权）")
                    if engine.isRunning {
                        ProgressView().controlSize(.small)
                    }
                }
            }
            .padding(22)
            .frame(maxWidth: 640, alignment: .leading)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .navigationTitle("部署")
        .task { await store.loadOnce() }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            // 切回窗口时立即比对一次（SSH 改完切回来即刻能看到提示，不用等定时器）。
            // 🔴 之前这里只 objectWillChange.send() 刷视图、没调 checkExternalChange——
            // "立即检测"从没生效过，全靠 2s 定时器兜底（HANDOVER §6.1 已知 bug）。
            if !store.appWriteInProgress { store.checkExternalChange() }
        }
    }

    /// 设计稿文案：「配置文件在 X 分钟前被外部改动过。界面上显示的是文件里的当前内容。」
    private var externalChangeBar: some View {
        Label {
            HStack(spacing: 10) {
                Text("配置文件在\(relativeTime(store.externalChangeAt))被外部改动过。点「重新读取」后，表单即为文件里的当前内容。")
                    .font(.caption)
                Button("重新读取 →") { store.reloadFromDisk() }
                    .buttonStyle(.borderless)
                    .font(.caption.weight(.semibold))
            }
        } icon: {
            Image(systemName: "arrow.triangle.2.circlepath")
        }
        .foregroundStyle(.orange)
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
    }

    private func relativeTime(_ date: Date?) -> String {
        guard let date else { return "刚刚" }
        let seconds = max(0, Int(Date().timeIntervalSince(date)))
        switch seconds {
        case 0..<60: return " \(seconds) 秒前"
        case 60..<3600: return " \(seconds / 60) 分钟前"
        default: return " \(seconds / 3600) 小时前"
        }
    }

    private var formFields: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 14) {
                labeledField("Manager 地址", text: $store.form.managerURL, prompt: "https://…")
                labeledField("Runner 名称", text: $store.form.runnerName, prompt: RunnerFormData.defaultRunnerName)
            }
            VStack(alignment: .leading, spacing: 5) {
                Text("Bootstrap Key").font(.caption).foregroundStyle(.secondary)
                SecureField("", text: $store.form.bootstrapKey, prompt: Text("首次注册用的 bootstrap key"))
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12.5, design: .monospaced))
            }
            VStack(alignment: .leading, spacing: 5) {
                Text("iOS 源码路径 — 会自动写进构建脚本，不用手改")
                    .font(.caption).foregroundStyle(.secondary)
                HStack(spacing: 6) {
                    TextField("", text: $store.form.iosSourcePath, prompt: Text("/path/to/acme-app 源码检出"))
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12.5, design: .monospaced))
                    Button("选择…") { pickSourceDir() }
                }
            }
        }
    }

    private var binaryRow: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("forge-runner 二进制").font(.caption).foregroundStyle(.secondary)
            HStack(spacing: 6) {
                Text(store.binary?.summaryLine ?? "检测中…")
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(store.binary?.exists == true ? .primary : .secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Button("导入…") { pickBinary() }
                    .help("选择 cargo build --release -p forge-runner 的产物；正在跑的 runner 要重启才用上新二进制")
            }
        }
    }

    private var advancedSection: some View {
        DisclosureGroup("高级（自动推导，一般不用改）") {
            VStack(alignment: .leading, spacing: 5) {
                Text("HTTP 地址 — Manager/Client 回连本机的入站地址")
                    .font(.caption).foregroundStyle(.secondary)
                TextField("", text: $store.form.httpURL, prompt: Text(RunnerFormData.defaultHTTPURL))
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12.5, design: .monospaced))
                Text("""
                默认值是本机 mDNS 主机名（\(RunnerFormData.hostName)）：同一局域网内能解析，跨子网通常不通——它比写死覆盖网地址好，但不是万能的。
                🔴 不要填 Tailscale / ZeroTier 覆盖网地址（架构红线：拔掉覆盖网系统必须还能跑）。
                ⚠️ 数据面（产物回传/日志拉取）当前不可用：client 默认 NetworkMode=IrohOnly（Iroh 不通直接报错、不回退 HTTP），而 runner 侧 [iroh] mode="disabled"——两边对不上，HTTP 数据面也不会被 client 走到。本轮不做产物回传，构建不受影响；此字段先填一个诚实的值，等数据面方案定稿后再接入。
                """)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            .padding(.top, 6)
        }
        .font(.system(size: 13))
    }

    private var stepsList: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(engine.steps) { step in
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 10) {
                        stepIcon(step.state)
                            .frame(width: 14)
                        Text(step.title).font(.system(size: 12.5))
                        Spacer()
                        Text(stepMeta(step.state))
                            .font(.system(size: 11.5, design: .monospaced))
                            .foregroundStyle(.secondary)
                    }
                    if case .failed(let message) = step.state {
                        Text(message)
                            .font(.caption)
                            .foregroundStyle(.red)
                            .textSelection(.enabled)
                            .padding(.leading, 24)
                    }
                }
                .padding(.vertical, 8)
                .padding(.horizontal, 13)
                if step.id < engine.steps.count - 1 {
                    Divider()
                }
            }
        }
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
    }

    @ViewBuilder
    private func stepIcon(_ state: DeployStepState) -> some View {
        switch state {
        case .wait:
            Text("·").foregroundStyle(.secondary)
        case .running:
            ProgressView().controlSize(.mini)
        case .done:
            Image(systemName: "checkmark").font(.system(size: 10, weight: .bold)).foregroundStyle(.green)
        case .failed:
            Image(systemName: "xmark").font(.system(size: 10, weight: .bold)).foregroundStyle(.red)
        }
    }

    private func stepMeta(_ state: DeployStepState) -> String {
        switch state {
        case .wait: "等待"
        case .running: "进行中"
        case .done(let meta): meta
        case .failed: "失败"
        }
    }

    private func labeledField(_ label: String, text: Binding<String>, prompt: String) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            TextField("", text: text, prompt: Text(prompt))
                .textFieldStyle(.roundedBorder)
                .font(.system(size: 12.5, design: .monospaced))
        }
    }

    private func runDeploy() {
        if let error = store.form.validationError() {
            store.validationError = error
            return
        }
        store.validationError = nil
        let form = store.form
        store.appWriteInProgress = true
        Task {
            await engine.deploy(form: form)
            store.appWriteInProgress = false
            store.syncAfterAppWrite()
            await store.refreshBinary()
        }
    }

    private func openInEditor() {
        NSWorkspace.shared.open(AppPaths.runnerToml)
    }

    private func pickSourceDir() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = "选择 iOS 工程源码根目录（wrapper 脚本 root= 指向的目录）"
        if panel.runModal() == .OK, let url = panel.url {
            store.form.iosSourcePath = url.path
        }
    }

    private func pickBinary() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.message = "选择 forge-runner 二进制（cargo build --release -p forge-runner 的产物）"
        if panel.runModal() == .OK, let url = panel.url {
            Task {
                do {
                    try BinaryService.importBinary(from: url)
                } catch {
                    store.validationError = "导入二进制失败：\(error.localizedDescription)"
                }
                await store.refreshBinary()
            }
        }
    }
}
