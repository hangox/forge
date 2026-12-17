// F2 配置：表单 ↔ runner.toml。
// 平权架构：配置文件是唯一真相源，App 只是它的一个编辑器——人在界面上填、或 AI 通过
// SSH 手改，改的是同一个文件。所以：
// - 读取对任何 runner.toml 生效（不区分"谁写的"）
// - 写入走 TomlLineEditor 行级替换：手写的注释和 App 不认识的字段**原样保留**
// - 写入前自动备份到 runner.toml.bak
// 字段集对齐 crates/forge-runner/src/config.rs（manager.url/bootstrap_key、
// runner.name/http_url/workspace_root/executor_kind、native.catalog_dir/canary_execution）。
import Foundation

struct RunnerFormData: Equatable {
    var managerURL: String = ""
    var runnerName: String = RunnerFormData.defaultRunnerName
    var bootstrapKey: String = ""
    var iosSourcePath: String = ""
    /// manager/client 回连本机的入站 HTTP 地址。默认用 mDNS 主机名——
    /// 🔴 架构红线（CLAUDE.md）：不要填 Tailscale/ZeroTier 覆盖网地址，
    /// 现网那条 100.96.65.106 是已记录的技术债，不能照抄。
    var httpURL: String = RunnerFormData.defaultHTTPURL

    static var hostName: String {
        ProcessInfo.processInfo.hostName // 形如 "mac-runner-01.local"
    }

    static var defaultRunnerName: String {
        let base = hostName.hasSuffix(".local") ? String(hostName.dropLast(".local".count)) : hostName
        return "\(base)-native"
    }

    static var defaultHTTPURL: String { "http://\(hostName):7979" }

    /// 校验：返回第一条错误；nil = 通过。
    func validationError() -> String? {
        let url = managerURL.trimmingCharacters(in: .whitespaces)
        guard url.hasPrefix("http://") || url.hasPrefix("https://") else {
            return "Manager 地址必须以 http:// 或 https:// 开头"
        }
        guard !runnerName.trimmingCharacters(in: .whitespaces).isEmpty else {
            return "Runner 名称不能为空"
        }
        guard !bootstrapKey.trimmingCharacters(in: .whitespaces).isEmpty else {
            return "Bootstrap Key 不能为空"
        }
        let src = iosSourcePath.trimmingCharacters(in: .whitespaces)
        guard !src.isEmpty else { return "iOS 源码路径不能为空" }
        var isDir: ObjCBool = false
        guard FileManager.default.fileExists(atPath: src, isDirectory: &isDir), isDir.boolValue else {
            return "iOS 源码路径不存在或不是目录：\(src)"
        }
        let http = httpURL.trimmingCharacters(in: .whitespaces)
        guard http.hasPrefix("http://") || http.hasPrefix("https://") else {
            return "HTTP 地址必须以 http:// 开头"
        }
        // 架构红线：覆盖网地址禁止写进注册信息（100.64.0.0/10 是 Tailscale 的 CGNAT 段，
        // 即 100.64.x – 100.127.x）。现网 runner.toml 里那条 100.96.65.106 是已记录的技术债。
        if let host = URL(string: http)?.host {
            let octets = host.split(separator: ".").compactMap { Int($0) }
            if octets.count == 4, octets[0] == 100, (64...127).contains(octets[1]) {
                return "HTTP 地址不能用 Tailscale 覆盖网地址（架构红线：拔掉覆盖网系统必须还能跑）。用局域网主机名或 IP。"
            }
        }
        return nil
    }
}

enum RunnerToml {
    static var backupURL: URL { AppPaths.forgeHome.appendingPathComponent("runner.toml.bak") }

    /// 全新文件的模板（仅当 runner.toml 不存在时使用；已存在的文件永远走行级编辑）。
    static func render(_ f: RunnerFormData) -> String {
        """
        # 本文件由「Forge Runner 助手」生成，也可以手工编辑（App 与命令行平权）：
        # App 只改自己认识的那几行，手写的注释和额外字段会原样保留；
        # App 每次写入前会自动备份到 runner.toml.bak。

        [manager]
        url = \(TomlLineEditor.quoted(f.managerURL.trimmingCharacters(in: .whitespaces)))
        # 仅首次注册用；注册成功后凭 workspace_root 下 runner-state.json 的 token。
        bootstrap_key = \(TomlLineEditor.quoted(f.bootstrapKey.trimmingCharacters(in: .whitespaces)))

        [runner]
        name = \(TomlLineEditor.quoted(f.runnerName.trimmingCharacters(in: .whitespaces)))
        http_url = \(TomlLineEditor.quoted(f.httpURL.trimmingCharacters(in: .whitespaces)))
        workspace_root = \(TomlLineEditor.quoted(AppPaths.wsDir.path))
        executor_kind = "macos-native"

        [native]
        catalog_dir = \(TomlLineEditor.quoted(AppPaths.catalogDir.path))
        # native payload 真正 spawn 的硬门（config.rs：默认 false 拒绝注册/领活）。
        canary_execution = true
        """
    }

    /// 已有内容上的行级更新（纯函数，harness 直接验证它）：只动 App 认识的 8 个键，
    /// 其余行——注释、未知字段、未知 section、空行、顺序——一个字节不变。
    /// 遇到行级编辑吃不准的结构（多行字符串/数组值等）抛 TomlEditError，拒绝写入。
    static func updatedContent(existing: String?, form f: RunnerFormData) throws -> String {
        guard let text = existing, !text.trimmingCharacters(in: .whitespaces).isEmpty else {
            return render(f)
        }
        let sets: [(section: String, key: String, value: String)] = [
            ("manager", "url", TomlLineEditor.quoted(f.managerURL.trimmingCharacters(in: .whitespaces))),
            ("manager", "bootstrap_key", TomlLineEditor.quoted(f.bootstrapKey.trimmingCharacters(in: .whitespaces))),
            ("runner", "name", TomlLineEditor.quoted(f.runnerName.trimmingCharacters(in: .whitespaces))),
            ("runner", "http_url", TomlLineEditor.quoted(f.httpURL.trimmingCharacters(in: .whitespaces))),
            ("runner", "workspace_root", TomlLineEditor.quoted(AppPaths.wsDir.path)),
            ("runner", "executor_kind", TomlLineEditor.quoted("macos-native")),
            ("native", "catalog_dir", TomlLineEditor.quoted(AppPaths.catalogDir.path)),
            ("native", "canary_execution", "true"),
        ]
        var out = text
        for s in sets {
            out = try TomlLineEditor.settingValue(in: out, section: s.section, key: s.key, tomlValue: s.value)
        }
        return out
    }

    /// 写入：读现文件 → 行级更新（先算后备份：拒绝写入时原文件与备份都不动）→
    /// 备份 → 原子写回 + 0600。
    static func write(_ f: RunnerFormData) throws {
        try FileManager.default.createDirectory(at: AppPaths.forgeHome, withIntermediateDirectories: true)
        let existing = try? String(contentsOf: AppPaths.runnerToml, encoding: .utf8)
        let content = try updatedContent(existing: existing, form: f)
        if existing != nil {
            // 写前备份（滚动单份）：写坏了有退路。
            try? FileManager.default.removeItem(at: backupURL)
            try? FileManager.default.copyItem(at: AppPaths.runnerToml, to: backupURL)
        }
        try content.write(to: AppPaths.runnerToml, atomically: true, encoding: .utf8)
        // bootstrap_key 是凭据，收紧到仅本用户可读。
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: AppPaths.runnerToml.path)
    }

    /// 读取：从任何 runner.toml 提取 App 认识的字段回填表单（不区分谁写的——平权）。
    /// 文件不存在返回 nil。
    static func loadForm() -> RunnerFormData? {
        guard let raw = try? String(contentsOf: AppPaths.runnerToml, encoding: .utf8) else { return nil }
        var f = RunnerFormData()
        f.managerURL = TomlLineEditor.value(in: raw, section: "manager", key: "url") ?? ""
        f.bootstrapKey = TomlLineEditor.value(in: raw, section: "manager", key: "bootstrap_key") ?? ""
        f.runnerName = TomlLineEditor.value(in: raw, section: "runner", key: "name") ?? RunnerFormData.defaultRunnerName
        f.httpURL = TomlLineEditor.value(in: raw, section: "runner", key: "http_url") ?? RunnerFormData.defaultHTTPURL
        // iOS 源码路径不在 toml 里，从已部署 wrapper 的 root= 行回读。
        if let wrapper = try? String(contentsOf: AppPaths.catalogDir.appendingPathComponent("ios.simulator-build.sh"), encoding: .utf8),
           let range = wrapper.range(of: #"(?m)^root=(.*)$"#, options: .regularExpression) {
            f.iosSourcePath = String(wrapper[range].dropFirst("root=".count)).trimmingCharacters(in: .whitespaces)
        }
        return f
    }

    /// 状态页展示用：manager 主机名。
    static func managerHost() -> String? {
        guard let raw = try? String(contentsOf: AppPaths.runnerToml, encoding: .utf8),
              let url = TomlLineEditor.value(in: raw, section: "manager", key: "url"),
              let host = URL(string: url)?.host
        else { return nil }
        return host
    }
}
