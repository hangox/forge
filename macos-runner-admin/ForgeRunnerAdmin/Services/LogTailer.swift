// F7 日志：轮询式 tail -f runner.log。1 秒一拍读增量、按级别染色、保留最近 800 行；
// 文件被轮转/截断（大小回退）时从头重读。刻意不用 FSEvents/DispatchSource——
// 轮询 1 秒对一个人看的运维日志足够，代码少一半、没有 fd 生命周期坑。
import Foundation

struct LogLine: Identifiable, Equatable {
    enum Level { case info, warn, error, other }
    let id: UUID = UUID()
    let text: String
    let level: Level

    init(text: String) {
        self.text = text
        if text.contains("ERROR") {
            level = .error
        } else if text.contains("WARN") {
            level = .warn
        } else if text.contains("INFO") {
            level = .info
        } else {
            level = .other
        }
    }
}

@MainActor
final class LogTailer: ObservableObject {
    @Published private(set) var lines: [LogLine] = []
    @Published private(set) var fileExists = false
    /// 当前缓冲里的 WARN/ERROR 行数（标题栏徽章用）。
    var warnCount: Int { lines.filter { $0.level == .warn || $0.level == .error }.count }

    private var timer: Timer?
    private var offset: UInt64 = 0
    private let maxLines = 800
    /// 首次打开只回读文件尾部这么多字节，避免整读一个 512MB 的日志文件。
    private let initialTailBytes: UInt64 = 64 * 1024

    func start() {
        guard timer == nil else { return }
        // 首拍从尾部 64KB 开始。
        offset = 0
        if let size = fileSize(), size > initialTailBytes {
            offset = size - initialTailBytes
        }
        poll()
        timer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.poll() }
        }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    private func fileSize() -> UInt64? {
        (try? FileManager.default.attributesOfItem(atPath: AppPaths.runnerLog.path)[.size] as? NSNumber)?.uint64Value
    }

    private func poll() {
        guard let size = fileSize() else {
            fileExists = false
            return
        }
        fileExists = true
        if size < offset {
            // 轮转/截断：从头重读，并清掉旧缓冲（旧内容已不属于当前文件）。
            offset = 0
            lines.removeAll()
        }
        guard size > offset, let handle = try? FileHandle(forReadingFrom: AppPaths.runnerLog) else { return }
        defer { try? handle.close() }
        try? handle.seek(toOffset: offset)
        guard let data = try? handle.readToEnd(), !data.isEmpty else { return }
        offset += UInt64(data.count)
        guard let text = String(data: data, encoding: .utf8) else { return }
        let newLines = text
            .components(separatedBy: "\n")
            .filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
            .map { LogLine(text: $0) }
        guard !newLines.isEmpty else { return }
        lines.append(contentsOf: newLines)
        if lines.count > maxLines {
            lines.removeFirst(lines.count - maxLines)
        }
    }
}
