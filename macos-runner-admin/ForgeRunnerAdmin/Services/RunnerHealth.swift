// runner 自身的 GET /healthz（无鉴权，crates/forge-runner/src/api/healthz.rs）。
// 为什么用它当"注册/心跳成功"的判据而不是抓日志文案：native 心跳**成功路径不打日志**
//（loop_.rs 只在失败时 WARN"native 心跳失败"），而 managerReachable 的唯一写者就是
// 心跳循环最近一次的真实结果——这是 runner 自带的、为此设计的探针，不是我们发明的启发式。
import Foundation

struct HealthzInfo: Equatable {
    let managerReachable: Bool
    let epoch: Int?
    let status: String?
}

enum RunnerHealth {
    /// 入站 HTTP 面端口：App 生成的 runner.toml 不写 bind ⇒ config.rs 默认 0.0.0.0:7979；
    /// 手写配置带 bind 时解析它的端口。
    static func port() -> Int {
        guard let raw = try? String(contentsOf: AppPaths.runnerToml, encoding: .utf8),
              let range = raw.range(of: #"(?m)^bind\s*=\s*".*:(\d+)""#, options: .regularExpression)
        else { return 7979 }
        let line = String(raw[range])
        let digits = line.split(separator: ":").last?.filter(\.isNumber) ?? ""
        return Int(digits) ?? 7979
    }

    /// nil = healthz 不可达（进程没起来 / 端口不对）。
    static func fetch(timeout: TimeInterval = 2) async -> HealthzInfo? {
        guard let url = URL(string: "http://127.0.0.1:\(port())/healthz") else { return nil }
        var request = URLRequest(url: url)
        request.timeoutInterval = timeout
        guard let (data, response) = try? await URLSession.shared.data(for: request),
              (response as? HTTPURLResponse)?.statusCode == 200,
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return HealthzInfo(
            managerReachable: json["managerReachable"] as? Bool ?? false,
            epoch: json["epoch"] as? Int,
            status: json["status"] as? String)
    }
}
