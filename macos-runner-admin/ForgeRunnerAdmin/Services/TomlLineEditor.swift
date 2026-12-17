// 行级 TOML 编辑器——「配置文件是唯一真相源，App 只是它的一个编辑器」的落地核心。
// 🔴 硬约束（平权架构）：写配置必须保留手写的注释和不认识的字段。
// 所以不做"解析成对象→改字段→重新序列化"（那会把注释和格式全洗掉且不报错），
// 而是：在指定 section 里找到 `key = value` 那一行，只替换值的部分，
// 保留行首缩进与行尾注释；key 不存在则在 section 末尾追加一行；section 不存在则
// 文件末尾追加。**其余每一行一个字节都不碰。**
import Foundation

/// 行级编辑吃不准的结构——**宁可拒绝写入，也不写出一个坏文件**（写坏 TOML 的后果是
/// runner 起不来，而排查的人不会想到是 App 改的）。拒绝时 UI 引导「在编辑器中打开」。
enum TomlEditError: LocalizedError {
    case unsupportedStructure(String)

    var errorDescription: String? {
        switch self {
        case .unsupportedStructure(let detail):
            return "runner.toml 含行级编辑无法安全处理的结构：\(detail)。已拒绝写入以免写坏文件——请用「在编辑器中打开」手工修改。"
        }
    }
}

enum TomlLineEditor {
    /// 读取：在 section 里找 key，返回去引号后的值；找不到返回 nil。
    static func value(in text: String, section: String, key: String) -> String? {
        let lines = text.components(separatedBy: "\n")
        guard let range = sectionBodyRange(lines: lines, section: section) else { return nil }
        for i in range {
            guard let (_, _, rest) = matchKeyLine(lines[i], key: key) else { continue }
            let (value, _) = splitValueAndTrailing(rest)
            return unquote(value)
        }
        return nil
    }

    /// 写入：返回修改后的全文。tomlValue 是已格式化好的 TOML 值文本（带引号的字符串或裸 true）。
    /// 判据（安全阀）：**我能不能确定这一行就是要改的那个 key**——不确定就抛
    /// TomlEditError 拒绝写入，绝不猜着改。
    static func settingValue(in text: String, section: String, key: String, tomlValue: String) throws -> String {
        // 全局安全阀①：文件里出现多行字符串分隔符（非注释行）时整体拒绝——
        // """…""" 块内的一行可能长得像 `key = value`，行级匹配无法区分（会写出坏文件）。
        for line in text.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            guard !trimmed.hasPrefix("#") else { continue }
            if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                throw TomlEditError.unsupportedStructure("多行字符串（\"\"\" 或 '''）")
            }
        }
        var lines = text.components(separatedBy: "\n")
        guard let bodyRange = sectionBodyRange(lines: lines, section: section) else {
            // section 不存在：文件末尾追加。
            var out = text
            if !out.isEmpty && !out.hasSuffix("\n") { out += "\n" }
            if !out.isEmpty { out += "\n" }
            out += "[\(section)]\n\(key) = \(tomlValue)\n"
            return out
        }
        for i in bodyRange {
            guard let (prefix, assign, rest) = matchKeyLine(lines[i], key: key) else { continue }
            // 安全阀②：管理键的现值是数组/inline table（可能跨行）——行级替换会把
            // 结构截断成坏文件，拒绝。管理的 8 个键都应是标量，这种文件已经不对了，
            // 但"文件不对"更要拒绝而不是猜着改。
            let restTrimmed = rest.trimmingCharacters(in: .whitespaces)
            if restTrimmed.hasPrefix("[") || restTrimmed.hasPrefix("{") {
                throw TomlEditError.unsupportedStructure("键 \(key) 的现值是数组或 inline table")
            }
            // 安全阀③：值为空（`key =` 后面什么都没有）——TOML 本身不合法，说明文件
            // 处于人改到一半的状态，拒绝碰它。
            if restTrimmed.isEmpty {
                throw TomlEditError.unsupportedStructure("键 \(key) 的值为空（文件可能改到一半）")
            }
            let (_, trailing) = splitValueAndTrailing(rest)
            lines[i] = "\(prefix)\(key)\(assign)\(tomlValue)\(trailing)"
            return lines.joined(separator: "\n")
        }
        // key 不存在：插到 section 内容的最后一个非空行之后（保持与下一个 section 之间的空行）。
        var insertAt = bodyRange.lowerBound
        for i in bodyRange where !lines[i].trimmingCharacters(in: .whitespaces).isEmpty {
            insertAt = i + 1
        }
        lines.insert("\(key) = \(tomlValue)", at: insertAt)
        return lines.joined(separator: "\n")
    }

    /// TOML basic string 转义 + 加引号。
    static func quoted(_ s: String) -> String {
        let escaped = s
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        return "\"\(escaped)\""
    }

    // MARK: - 内部

    /// section 头之后、下一个 section 头（或 EOF）之前的行号区间。
    private static func sectionBodyRange(lines: [String], section: String) -> Range<Int>? {
        let headerPattern = "^\\[\(NSRegularExpression.escapedPattern(for: section))\\]\\s*(#.*)?$"
        guard let headerIdx = lines.firstIndex(where: {
            $0.range(of: headerPattern, options: .regularExpression) != nil
        }) else { return nil }
        var end = lines.count
        for i in (headerIdx + 1)..<lines.count where lines[i].range(of: "^\\s*\\[", options: .regularExpression) != nil {
            end = i
            break
        }
        return (headerIdx + 1)..<end
    }

    /// 匹配 `key = rest` 行，返回（行首空白, " = " 原样, 值及其后内容）。
    private static func matchKeyLine(_ line: String, key: String) -> (prefix: String, assign: String, rest: String)? {
        let pattern = "^(\\s*)\(NSRegularExpression.escapedPattern(for: key))(\\s*=\\s*)(.*)$"
        guard let regex = try? NSRegularExpression(pattern: pattern),
              let m = regex.firstMatch(in: line, range: NSRange(line.startIndex..., in: line)),
              let r1 = Range(m.range(at: 1), in: line),
              let r2 = Range(m.range(at: 2), in: line),
              let r3 = Range(m.range(at: 3), in: line)
        else { return nil }
        return (String(line[r1]), String(line[r2]), String(line[r3]))
    }

    /// 把 `rest`（= 号右侧全部内容）切成（值文本, 尾部原样保留段）。
    /// 尾部保留段含值后的空白与行尾注释——这是"保留手写注释"的关键一刀。
    private static func splitValueAndTrailing(_ rest: String) -> (value: String, trailing: String) {
        guard !rest.isEmpty else { return ("", "") }
        var valueEnd: String.Index
        if rest.hasPrefix("\"") {
            // 带引号字符串：扫到闭合引号（尊重 \" 转义）——字符串里的 # 不是注释。
            var idx = rest.index(after: rest.startIndex)
            var escaped = false
            while idx < rest.endIndex {
                let c = rest[idx]
                if escaped {
                    escaped = false
                } else if c == "\\" {
                    escaped = true
                } else if c == "\"" {
                    idx = rest.index(after: idx)
                    break
                }
                idx = rest.index(after: idx)
            }
            valueEnd = idx
        } else if let hashIdx = rest.firstIndex(of: "#") {
            // 裸值 + 行尾注释：值结束于 # 之前的空白起点（空白随注释一起原样保留）。
            var idx = hashIdx
            while idx > rest.startIndex {
                let prev = rest.index(before: idx)
                if rest[prev] == " " || rest[prev] == "\t" { idx = prev } else { break }
            }
            valueEnd = idx
        } else {
            valueEnd = rest.endIndex
        }
        return (String(rest[..<valueEnd]), String(rest[valueEnd...]))
    }

    private static func unquote(_ value: String) -> String {
        let trimmed = value.trimmingCharacters(in: .whitespaces)
        guard trimmed.hasPrefix("\""), trimmed.hasSuffix("\""), trimmed.count >= 2 else { return trimmed }
        let inner = String(trimmed.dropFirst().dropLast())
        return inner
            .replacingOccurrences(of: "\\\"", with: "\"")
            .replacingOccurrences(of: "\\\\", with: "\\")
    }
}
