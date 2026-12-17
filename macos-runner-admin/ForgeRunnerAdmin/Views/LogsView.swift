// 日志页：过滤 + tail 视图 + WARN 提示条。等宽字体、按级别染色、新行自动滚到底。
import SwiftUI

struct LogsView: View {
    @ObservedObject var tailer: LogTailer
    /// 过滤框状态由 ContentView 持有（标题栏徽章点击后要「切到日志页 + 填好 WARN 过滤」）。
    @Binding var filter: String

    private var filteredLines: [LogLine] {
        let key = filter.trimmingCharacters(in: .whitespaces)
        guard !key.isEmpty else { return tailer.lines }
        return tailer.lines.filter { $0.text.localizedCaseInsensitiveContains(key) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text("日志").font(.headline)
                Text("runner.log · 实时").font(.caption).foregroundStyle(.secondary)
            }

            HStack(spacing: 8) {
                TextField("过滤", text: $filter, prompt: Text("过滤：WARN"))
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12.5, design: .monospaced))
                Button("在 Finder 中显示") {
                    NSWorkspace.shared.activateFileViewerSelecting([AppPaths.runnerLog])
                }
            }

            logBody

            if tailer.warnCount > 0 {
                Label {
                    Text("WARN 是排错的第一个入口：runner 可能正常在线、心跳正常，但领不到构建任务。")
                        .font(.caption)
                } icon: {
                    Image(systemName: "info.circle.fill")
                }
                .foregroundStyle(.orange)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
            }
        }
        .padding(22)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .navigationTitle("日志")
    }

    @ViewBuilder
    private var logBody: some View {
        if !tailer.fileExists {
            VStack(spacing: 6) {
                Text("还没有日志文件").foregroundStyle(.secondary)
                Text(AppPaths.runnerLog.path).font(.caption).monospaced().foregroundStyle(.tertiary)
                Text("runner 从未启动过？先去「部署」页完成部署。").font(.caption).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
        } else {
            ScrollViewReader { proxy in
                ScrollView([.vertical, .horizontal]) {
                    LazyVStack(alignment: .leading, spacing: 2) {
                        ForEach(filteredLines) { line in
                            Text(line.text)
                                .font(.system(size: 11.5, design: .monospaced))
                                .foregroundStyle(color(for: line.level))
                                .textSelection(.enabled)
                                .id(line.id)
                        }
                    }
                    .padding(12)
                }
                .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
                .onChange(of: tailer.lines.last?.id) { _, newValue in
                    if let id = newValue, filter.isEmpty {
                        proxy.scrollTo(id, anchor: .bottomLeading)
                    }
                }
                .onAppear {
                    if let id = filteredLines.last?.id {
                        proxy.scrollTo(id, anchor: .bottomLeading)
                    }
                }
            }
        }
    }

    private func color(for level: LogLine.Level) -> Color {
        switch level {
        case .info: .green
        case .warn: .orange
        case .error: .red
        case .other: .secondary
        }
    }
}
