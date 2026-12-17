// 子进程执行封装。所有外部命令（launchctl / xcodebuild / pgrep …）都走这里：
// 统一超时强杀、stdout/stderr 全量捕获、启动失败不抛异常而是返回带信息的结果
// ——探针纪律（§㊺/§㊽）：调用方拿到的是"原始事实"（完整输出），不是只有一个布尔结论。
import Foundation

struct ShellResult {
    let exitCode: Int32
    let stdout: String
    let stderr: String
    let timedOut: Bool

    var ok: Bool { exitCode == 0 && !timedOut }
    var trimmedStdout: String { stdout.trimmingCharacters(in: .whitespacesAndNewlines) }
    /// 失败时给 UI 用的一句话（带原始输出，不吞信息）。
    var failureSummary: String {
        if timedOut { return "命令超时被强制结束" }
        let err = stderr.trimmingCharacters(in: .whitespacesAndNewlines)
        return err.isEmpty ? "退出码 \(exitCode)" : "退出码 \(exitCode)：\(err)"
    }

    /// 失败时追加一条「下一步该敲什么」的指引（§㉞：说了但没说完下一步动作，比没说更糟——
    /// 用户第一反应会是「App 坏了」）。不改退出码，只在 stderr 末尾追加。
    func appendingStderr(_ extra: String) -> ShellResult {
        ShellResult(exitCode: exitCode, stdout: stdout,
                    stderr: stderr.isEmpty ? extra : stderr + "\n" + extra,
                    timedOut: timedOut)
    }
}

/// 线程安全的小盒子：超时标记会在 killer 队列与主流程之间并发读写。
private final class LockedBox<T> {
    private let lock = NSLock()
    private var value: T
    init(_ value: T) { self.value = value }
    func get() -> T { lock.lock(); defer { lock.unlock() }; return value }
    func set(_ newValue: T) { lock.lock(); defer { lock.unlock() }; value = newValue }
}

enum Shell {
    /// 执行一个命令并等待结束。`executable` 必须是绝对路径——不依赖调用环境的 PATH，
    /// 需要特定 PATH（如 CocoaPods 的 ruby 3.2.10 前置）时通过 `environment` 显式传入。
    @discardableResult
    static func run(
        _ executable: String,
        _ arguments: [String] = [],
        environment: [String: String]? = nil,
        currentDirectory: URL? = nil,
        timeout: TimeInterval = 30
    ) async -> ShellResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let process = Process()
                process.executableURL = URL(fileURLWithPath: executable)
                process.arguments = arguments
                if let environment { process.environment = environment }
                if let currentDirectory { process.currentDirectoryURL = currentDirectory }

                let outPipe = Pipe()
                let errPipe = Pipe()
                process.standardOutput = outPipe
                process.standardError = errPipe
                process.standardInput = FileHandle.nullDevice

                do {
                    try process.run()
                } catch {
                    continuation.resume(returning: ShellResult(
                        exitCode: -1, stdout: "",
                        stderr: "无法启动 \(executable)：\(error.localizedDescription)",
                        timedOut: false))
                    return
                }

                // 超时：先 SIGTERM，2 秒不退再 SIGKILL——版本探测那类"旧二进制会当场变成
                // 常驻 runner"的场景必须保证进程一定被收掉，不能留下抢隧道的孤儿。
                let timedOut = LockedBox(false)
                let killer = DispatchWorkItem {
                    timedOut.set(true)
                    process.terminate()
                    DispatchQueue.global().asyncAfter(deadline: .now() + 2) {
                        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
                    }
                }
                DispatchQueue.global().asyncAfter(deadline: .now() + timeout, execute: killer)

                // 两个管道各用一个阻塞读线程读到 EOF，避免管道写满死锁。
                let group = DispatchGroup()
                let outBox = LockedBox(Data())
                let errBox = LockedBox(Data())
                group.enter()
                DispatchQueue.global().async {
                    outBox.set(outPipe.fileHandleForReading.readDataToEndOfFile())
                    group.leave()
                }
                group.enter()
                DispatchQueue.global().async {
                    errBox.set(errPipe.fileHandleForReading.readDataToEndOfFile())
                    group.leave()
                }

                process.waitUntilExit()
                group.wait()
                killer.cancel()

                continuation.resume(returning: ShellResult(
                    exitCode: process.terminationStatus,
                    stdout: String(data: outBox.get(), encoding: .utf8) ?? "",
                    stderr: String(data: errBox.get(), encoding: .utf8) ?? "",
                    timedOut: timedOut.get()))
            }
        }
    }
}
