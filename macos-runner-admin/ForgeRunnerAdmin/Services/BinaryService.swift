// F4 二进制就位：检测已有 bin/forge-runner / 从文件选择器导入，展示 大小·sha256·版本。
// 🔴 版本探测的防御（2026-08-28 事故背景）：旧二进制会静默吞掉未知参数（含 --version）
// 直接以 runner 身份完整启动、抢占正主隧道。所以 --version 一律在**空临时目录**里执行
// ——旧二进制在那里找不到 runner.toml 会自己报错退出；再叠加 5 秒超时强杀兜底。
import CryptoKit
import Foundation

struct BinaryInfo: Equatable {
    let exists: Bool
    let sizeBytes: Int64
    let sha256: String
    /// nil = 探测不到（可能是旧版二进制或非 forge-runner）。
    let version: String?

    var summaryLine: String {
        guard exists else { return "未就位——选择 cargo build --release -p forge-runner 的产物导入" }
        let mb = String(format: "%.1f MB", Double(sizeBytes) / 1_048_576)
        let shortSha = String(sha256.prefix(8))
        let v = version.map { " · \($0)" } ?? " · 版本未知（可能是旧版二进制）"
        return "\(AppPaths.runnerBinary.path) · \(mb) · \(shortSha)…\(v)"
    }
}

enum BinaryService {
    static func inspect() async -> BinaryInfo {
        let path = AppPaths.runnerBinary
        let fm = FileManager.default
        guard fm.isExecutableFile(atPath: path.path) || fm.fileExists(atPath: path.path) else {
            return BinaryInfo(exists: false, sizeBytes: 0, sha256: "", version: nil)
        }
        let size = (try? fm.attributesOfItem(atPath: path.path)[.size] as? Int64) ?? 0
        let sha = await Task.detached(priority: .utility) { () -> String in
            guard let data = try? Data(contentsOf: path, options: .mappedIfSafe) else { return "" }
            return SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
        }.value
        let version = await probeVersion(at: path)
        return BinaryInfo(exists: true, sizeBytes: size, sha256: sha, version: version)
    }

    /// 在空临时目录里跑 --version（防旧二进制变常驻进程，见文件头）。
    static func probeVersion(at binary: URL) async -> String? {
        let tmp = FileManager.default.temporaryDirectory
            .appendingPathComponent("fra-version-probe-\(UUID().uuidString)")
        do {
            try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        } catch { return nil }
        defer { try? FileManager.default.removeItem(at: tmp) }

        let r = await Shell.run(binary.path, ["--version"], currentDirectory: tmp, timeout: 5)
        // 新二进制：退出 0 并打印 "forge-runner x.y.z"。
        // 旧二进制：要么因未知参数拒绝启动（也可能打印错误退出 2），要么在空目录里
        // 因缺 runner.toml 报错退出——两种都不会给出版本行。
        guard r.ok, r.trimmedStdout.hasPrefix("forge-runner ") else { return nil }
        return r.trimmedStdout
    }

    /// 导入：拷到 bin/forge-runner（原子替换，原有的先备份为 forge-runner.bak-admin）+ chmod 755。
    /// runner 正在跑时替换文件本身是安全的（unlink+copy），但要重启才生效——由调用方提示。
    static func importBinary(from source: URL) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: AppPaths.binDir, withIntermediateDirectories: true)
        let dest = AppPaths.runnerBinary
        if fm.fileExists(atPath: dest.path) {
            let backup = AppPaths.binDir.appendingPathComponent("forge-runner.bak-admin")
            try? fm.removeItem(at: backup)
            try fm.moveItem(at: dest, to: backup)
        }
        try fm.copyItem(at: source, to: dest)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dest.path)
    }
}
