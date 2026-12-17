// P1 逻辑验证 harness：直接编译 App 的 Foundation-only 服务源文件并驱动之。
// 纪律（§㊺）：每项都先打印原始事实，再打印结论；只读本机，不写 ~/forge-native。
import Foundation

func section(_ t: String) { print("\n===== \(t) =====") }
var failures = 0
func verdict(_ pass: Bool, _ name: String) {
    if !pass { failures += 1 }
    print("[\(pass ? "OK" : "FAIL")] \(name)")
}

// ── 1. 🔴 平权硬约束：行级编辑保留手写注释与未知字段 ─────────────────
section("行级编辑：手写注释/未知字段/行尾注释/值内含# 全保留（硬约束验证）")
let handwritten = """
# 这是 SSH 上手写的配置，有人味儿的注释不能被工具吃掉
# 部署于 2026-08-30，问题找 forge-builder

[manager]
url = "https://old.example.com" # 生产地址，别乱改
bootstrap_key = "bk_old"

[runner]
name = "old-name"
workspace_root = "/Users/forge-builder/forge-native/ws"
workspace_uid = 501  # App 不认识这个字段，必须原样保留
labels = ["ios", "canary"]

[limits]
# 手工调过的限额，有过一次 413 事故
max_sync_bytes = "4GiB"

[iroh]
mode = "prefer"
url_probe = "https://x.example.com/#frag" # 值里有 #，不是注释
"""
var newForm = RunnerFormData()
newForm.managerURL = "https://new.example.com"
newForm.runnerName = "new-name"
newForm.bootstrapKey = "bk_new"
newForm.iosSourcePath = "/tmp"
newForm.httpURL = "http://test.local:7979"
let updated = try! RunnerToml.updatedContent(existing: handwritten, form: newForm)
print("--- 更新后全文（原始事实）---")
print(updated)
print("--- 断言 ---")

// 逐行 diff：管理键之外的行必须逐字节等序保留。
let managedKeys = ["url", "bootstrap_key", "name", "http_url", "workspace_root", "executor_kind", "catalog_dir", "canary_execution"]
func isManagedLine(_ line: String) -> Bool {
    guard let eq = line.firstIndex(of: "=") else { return line.trimmingCharacters(in: .whitespaces) == "[native]" }
    let key = line[..<eq].trimmingCharacters(in: .whitespaces)
    // url_probe 含 "url" 前缀但不是管理键——必须精确匹配
    return managedKeys.contains(String(key))
}
let beforeOther = handwritten.components(separatedBy: "\n").filter { !isManagedLine($0) }
let afterOther = updated.components(separatedBy: "\n").filter { !isManagedLine($0) }
// 追加 [native] 新段会按设计带来 2 个空行（段前分隔 + 末尾换行）——除此之外，
// 非管理行必须逐字节等序保留。
let beforeNonEmpty = beforeOther.filter { !$0.isEmpty }
let afterNonEmpty = afterOther.filter { !$0.isEmpty }
print("  原始事实：非管理行 before=\(beforeOther.count) 行 after=\(afterOther.count) 行（差值应恰为 2 个空行）")
verdict(beforeNonEmpty == afterNonEmpty, "非空的非管理行逐字节等序保留（注释/未知字段/顺序）")
verdict(afterOther.count - beforeOther.count == 2, "空行仅多出追加段的 2 个分隔（无其它空行变动）")
verdict(updated.contains("url = \"https://new.example.com\" # 生产地址，别乱改"),
        "url 已更新且行尾注释原样保留")
verdict(updated.contains("workspace_uid = 501  # App 不认识这个字段，必须原样保留"),
        "未知字段 workspace_uid 连同注释与双空格原样保留")
verdict(updated.contains("url_probe = \"https://x.example.com/#frag\" # 值里有 #，不是注释"),
        "值内含 # 的行未被破坏")
verdict(updated.contains("max_sync_bytes = \"4GiB\""), "未知 section [limits] 原样保留")
verdict(updated.contains("name = \"new-name\""), "name 已更新")
// http_url 原文件没有 → 必须追加在 [runner] section 内（[limits] 之前）
if let runnerRange = updated.range(of: "[runner]"), let limitsRange = updated.range(of: "[limits]") {
    let runnerBlock = updated[runnerRange.upperBound..<limitsRange.lowerBound]
    verdict(runnerBlock.contains("http_url = \"http://test.local:7979\""), "缺失的 http_url 追加进 [runner] 段内")
    verdict(runnerBlock.contains("executor_kind = \"macos-native\""), "缺失的 executor_kind 追加进 [runner] 段内")
} else {
    verdict(false, "找不到 [runner]/[limits] 段")
}
verdict(updated.contains("[native]") && updated.contains("canary_execution = true"),
        "缺失的 [native] 段整段追加")
// 幂等：同一表单再写一遍，全文不变
let twice = try! RunnerToml.updatedContent(existing: updated, form: newForm)
verdict(twice == updated, "幂等：重复写入零变化")
// 读回：写进去的值能被 loadForm 的底层读出
verdict(TomlLineEditor.value(in: updated, section: "manager", key: "url") == "https://new.example.com",
        "读回 url 正确")
verdict(TomlLineEditor.value(in: updated, section: "runner", key: "http_url") == "http://test.local:7979",
        "读回 http_url 正确")

// ── 1.5 安全阀：吃不准的结构必须拒绝写入，不写坏文件 ─────────────────
section("安全阀：跨行数组 / 多行字符串 / 值含 # （team-lead 追加用例）")

// A. 跨行数组（非管理键）：正确处理——数组逐字节保留，其它键照常改。
let multilineArray = """
[manager]
url = "https://old.example.com"
bootstrap_key = "bk"

[runner]
name = "n"
allowed_targets = [
  "ios.preflight",
  "ios.simulator-build",
]
"""
do {
    let out = try RunnerToml.updatedContent(existing: multilineArray, form: newForm)
    let arrayKept = out.contains("allowed_targets = [\n  \"ios.preflight\",\n  \"ios.simulator-build\",\n]")
    print("  原始事实（跨行数组段落更新后）：")
    print(out.components(separatedBy: "\n").filter { $0.contains("allowed") || $0.contains("ios.") || $0 == "]" }.joined(separator: "\n"))
    verdict(arrayKept, "A. 非管理键的跨行数组逐字节保留，写入成功")
    verdict(out.contains("name = \"new-name\""), "A. 同 section 其它键照常更新")
} catch {
    verdict(false, "A. 非管理键跨行数组不应触发拒绝：\(error.localizedDescription)")
}

// B. 管理键被写成跨行数组：必须明确拒绝（不写出截断的坏文件）。
let managedAsArray = """
[manager]
url = [
  "https://a.example.com",
]
bootstrap_key = "bk"
"""
do {
    _ = try RunnerToml.updatedContent(existing: managedAsArray, form: newForm)
    verdict(false, "B. 管理键为数组时必须拒绝，实际却写成功了")
} catch {
    print("  原始事实（拒绝信息）：\(error.localizedDescription)")
    verdict(error is TomlEditError, "B. 管理键为跨行数组 → 明确拒绝（TomlEditError）")
}

// C. 多行字符串（\"\"\"）存在：必须拒绝——块内的行可能长得像 key = value。
let multilineString = """
[manager]
url = "https://old.example.com"
bootstrap_key = \"\"\"
url = "看起来像一行配置，其实是字符串内容"
\"\"\"
"""
do {
    _ = try RunnerToml.updatedContent(existing: multilineString, form: newForm)
    verdict(false, "C. 含多行字符串必须拒绝，实际却写成功了")
} catch {
    print("  原始事实（拒绝信息）：\(error.localizedDescription)")
    verdict(error is TomlEditError, "C. 多行字符串 → 明确拒绝（TomlEditError）")
}

// D. App 写入的值本身含 #（如密码/路径带 #）：不被当注释截断，读回一致。
var hashForm = newForm
hashForm.bootstrapKey = "pa#ss#word"
hashForm.httpURL = "http://test.local:7979"
let hashOut = try! RunnerToml.updatedContent(existing: handwritten, form: hashForm)
let hashLine = hashOut.components(separatedBy: "\n").first { $0.contains("bootstrap_key") } ?? "<未找到>"
print("  原始事实（写入含 # 的值后该行）：\(hashLine)")
verdict(hashLine == "bootstrap_key = \"pa#ss#word\"", "D. 写入含 # 的值整行正确")
verdict(TomlLineEditor.value(in: hashOut, section: "manager", key: "bootstrap_key") == "pa#ss#word",
        "D. 含 # 的值读回一致（未被当注释截断）")
// E. 既有的"值内含 # + 行尾注释"行读回正确。
verdict(TomlLineEditor.value(in: handwritten, section: "iroh", key: "url_probe") == "https://x.example.com/#frag",
        "E. 值内含 # 且带行尾注释的既有行读回正确")

// ── 2. 全新文件走模板 ───────────────────────────────────────────
section("runner.toml 全新渲染（原始输出）")
let fresh = try! RunnerToml.updatedContent(existing: nil, form: newForm)
print(fresh)
verdict(fresh.contains("executor_kind = \"macos-native\"") && fresh.contains("canary_execution = true"),
        "模板含 executor_kind/canary_execution")

// ── 3. 表单校验 ────────────────────────────────────────────────
section("表单校验（原始错误信息 + 结论）")
func checkValidation(_ name: String, _ f: RunnerFormData, expectError: Bool) {
    let err = f.validationError()
    print("  原始：\(err ?? "<无错误>")")
    verdict((err != nil) == expectError, name)
}
checkValidation("完整表单应通过", newForm, expectError: false)
var v = newForm
v.httpURL = "http://100.96.65.106:7979"
checkValidation("Tailscale 地址 100.96.65.106 应被拒（架构红线）", v, expectError: true)
v.httpURL = "http://100.7.1.1:7979"
checkValidation("100.7.1.1（不在 CGNAT 段）不应被覆盖网规则误伤", v, expectError: false)
v.httpURL = "http://100.127.9.9:7979"
checkValidation("100.127.9.9（CGNAT 段上界）应被拒", v, expectError: true)
v = newForm; v.bootstrapKey = "  "
checkValidation("空 bootstrap key 应被拒", v, expectError: true)
v = newForm; v.iosSourcePath = "/nonexistent-dir-fra-xyz"
checkValidation("源码路径不存在应被拒", v, expectError: true)

// ── 4. plist 内容（模板渲染 → plutil -lint）──────────────────────────────
section("launchd plist 内容（模板渲染 + plutil -lint）")
let plistPath = "/tmp/fra-harness-runner.plist"
// plist 真相源 = 仓库模板；renderPlist 是唯一生成入口（start 的 writePlist 与
// generatePlist 都走它，无第二个手写副本——防「两个真相源分叉」，见 HANDOVER §4.3）。
let plistTemplate = try! String(contentsOfFile: "../crates/forge-runner/deploy-macos-native/runner.plist.example", encoding: .utf8)
let plist = LaunchdInstaller.renderPlist(
    template: plistTemplate,
    homePath: "/Users/testuser",
    username: "testuser")
try! plist.write(toFile: plistPath, atomically: true, encoding: .utf8)
let lint = await Shell.run("/usr/bin/plutil", ["-lint", plistPath])
print("  plutil 原始输出：\(lint.trimmedStdout)（exit \(lint.exitCode)）")
verdict(lint.ok, "plutil -lint 通过")
verdict(plist.contains("RUST_LOG") && plist.contains(".rubies/ruby-3.2.10/bin"),
        "plist 固化了 RUST_LOG 与 ruby PATH 两个必设项")
verdict(plist.contains("<key>UserName</key>") && plist.contains("<string>testuser</string>"),
        "plist 含 UserName 键（system 域必需；gui 域实测被忽略、无害）")

// ── 5. 版本探测安全性 ──────────────────────────────────────────
section("版本探测：假旧二进制必须被杀掉且返回 nil（2026-08-28 事故防御）")
let fakeOld = URL(fileURLWithPath: "/tmp/fra-fake-old-runner")
try! """
#!/bin/bash
echo "starting runner (ignoring: $@)"
exec -a fra-fake-old-runner /bin/sleep 1000
""".write(to: fakeOld, atomically: true, encoding: .utf8)
try! FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeOld.path)
let t0 = Date()
let oldVersion = await BinaryService.probeVersion(at: fakeOld)
let elapsed = Date().timeIntervalSince(t0)
try? await Task.sleep(nanoseconds: 500_000_000)
let survivors = await Shell.run("/usr/bin/pgrep", ["-f", "fra-fake-old-runner"])
print("  原始事实：返回=\(oldVersion ?? "nil")，耗时=\(String(format: "%.1f", elapsed))s，" +
      "pgrep 输出=「\(survivors.trimmedStdout)」（exit \(survivors.exitCode)，1=无匹配）")
verdict(oldVersion == nil, "旧二进制探测返回 nil")
verdict(survivors.exitCode == 1, "无残留进程（假 runner 已被杀）")

let fakeNew = URL(fileURLWithPath: "/tmp/fra-fake-new-runner")
try! """
#!/bin/bash
echo "forge-runner 0.9.9"
""".write(to: fakeNew, atomically: true, encoding: .utf8)
try! FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeNew.path)
let newVersion = await BinaryService.probeVersion(at: fakeNew)
print("  原始事实：返回=\(newVersion ?? "nil")")
verdict(newVersion == "forge-runner 0.9.9", "新二进制版本解析正确")

// ── 6. EnvCheck / healthz / launchctl（只读）───────────────────
section("EnvCheck 本机实测（原始输出；本机是开发机不是构建机，允许有 ✕）")
for item in await EnvCheck.runAll() {
    let raw = item.raw.trimmingCharacters(in: .whitespacesAndNewlines)
        .replacingOccurrences(of: "\n", with: " ⏎ ")
    print("  \(item.ok ? "✓" : "✕") \(item.label) | raw: \(raw.prefix(140))")
}
section("healthz / launchctl（只读）")
let health = await RunnerHealth.fetch()
print("  healthz 原始事实：\(String(describing: health))，端口=\(RunnerHealth.port())")
verdict(health == nil, "无 runner 时 healthz fetch 返回 nil")
let state = await LaunchdService.state()
print("  launchctl 原始事实：\(state)")

// ── 7. 流浪进程检测双域修复（2026-09-01 真机 bug）────────────────
section("流浪进程检测：system 域托管识别（纯函数，模拟 launchctl print 输出）")

// 真机事实：launchctl print system/com.forge.native-runner 输出含 `pid = 318`；
// 零登录下 gui/uid 域不存在，print 退出 125（域不存在），无输出。
let systemPrintRunning = """
system/com.forge.native-runner = {
	active count = 1
	path = /Library/LaunchDaemons/com.forge.native-runner.plist
	type = LaunchDaemon
	state = running
	pid = 318
	job state = running
}
"""
verdict(LaunchdService.pidFromPrintOutput(systemPrintRunning) == 318,
        "pidFromPrintOutput 从 system 域输出抽到 pid=318")
verdict(LaunchdService.pidFromPrintOutput("state = running\nno pid here\n") == nil,
        "pidFromPrintOutput 无 pid 行返回 nil（loadedNotRunning 形态）")

let pgrepSystemManaged = """
318 /Users/forge-builder/forge-native/bin/forge-runner --config /Users/forge-builder/forge-native/runner.toml
"""
let straysA = LaunchdService.strayPids(pgrepStdout: pgrepSystemManaged, managedPids: [318], ourPid: 99999)
print("  原始事实（a 半边输入）：managedPids=[318]，pgrep 只含 pid 318")
print("  原始事实（a 半边输出）：strays=\(straysA)")
verdict(straysA.isEmpty, "a. system 域托管的 runner 不再被误报为流浪进程")

let pgrepWithStray = """
318 /Users/forge-builder/forge-native/bin/forge-runner --config /Users/forge-builder/forge-native/runner.toml
999 /Users/forge-builder/forge-native/bin/forge-runner --config /Users/forge-builder/forge-native/runner.toml
"""
let straysB = LaunchdService.strayPids(pgrepStdout: pgrepWithStray, managedPids: [318], ourPid: 99999)
print("  原始事实（b 半边输入）：managedPids=[318]，pgrep 含 318 与 999")
print("  原始事实（b 半边输出）：strays=\(straysB)")
verdict(straysB.map(\.pid) == [999], "b. nohup 流浪进程仍然被检测到（只报 999）")

let pgrepZsh = """
777 /bin/zsh -lc export PATH=...; exec .../forge-runner --config ...
"""
let straysC = LaunchdService.strayPids(pgrepStdout: pgrepZsh, managedPids: [], ourPid: 99999)
print("  原始事实（zsh 过滤输出）：strays=\(straysC)")
verdict(straysC.isEmpty, "zsh -lc 包装行仍被过滤（exec 前瞬间的假匹配）")

let straysD = LaunchdService.strayPids(pgrepStdout: pgrepSystemManaged, managedPids: [], ourPid: 318)
print("  原始事实（ourPid 过滤输出）：strays=\(straysD)")
verdict(straysD.isEmpty, "自身 pid 仍被过滤")

let straysE = LaunchdService.strayPids(pgrepStdout: pgrepWithStray, managedPids: [], ourPid: 99999)
print("  原始事实（无托管输出）：strays=\(straysE)")
verdict(straysE.map(\.pid) == [318, 999], "无任何 launchd 托管时，全部进程都算流浪（退化回单域也正确）")

// 真机 b 半边数据对拍（runner-deploy 2026-09-01 实测：零登录 + bootout system 后 nohup 起）。
// 🔴 PPID 陷阱：nohup 后父 bash 退出、进程被 launchd 收养 ⇒ 流浪进程 PPID=1，与 launchd
// 托管进程的 PPID=1 完全相同——PPID 区分不了两者。判据只能是 launchctl print 的退出码
// （托管=0+running；流浪=113 无此服务 / 125 零登录域不存在）。strayPids 从不接收 PPID
// （只接收 pgrep 的 pid+command、managedPids、ourPid），结构上就不可能用 PPID 做判据。
// 这条用例把真机形态锁成回归锚点：相对路径命令 + 空 managedPids → 必须报流浪。
let realStrayPgrep = "2928 ./bin/forge-runner --config runner.toml"
let realStrays = LaunchdService.strayPids(pgrepStdout: realStrayPgrep, managedPids: [], ourPid: 99999)
print("  原始事实（真机 b 半边：pgrep=「2928 ./bin/forge-runner --config runner.toml」、两域 launchctl print 均非 0 ⇒ managedPids=[]）")
print("  原始事实（strays 输出）：strays=\(realStrays)")
verdict(realStrays.map(\.pid) == [2928], "真机 b 半边：PPID=1 的 nohup 流浪进程（相对路径命令）被正确识别")

// ── 8. 开机自启安装文案（sudo 命令展示，P2）────────────────
section("开机自启安装文案：两条 sudo 命令完整可复制 + 为什么 sudo + 之后发生什么")
let installCmds = LaunchdInstaller.installCommands()
print("  原始事实（命令）：")
installCmds.forEach { print("    \($0)") }
verdict(installCmds.count == 2, "恰好两条命令（cp + bootstrap），不多不少")
verdict(installCmds[0].hasPrefix("sudo cp ") && installCmds[0].contains("/Library/LaunchDaemons/com.forge.native-runner.plist")
        && installCmds[0].contains("/runner.plist"),
        "第 1 条：sudo cp 到 /Library/LaunchDaemons/<label>.plist，源路径完整（不让人拼）")
verdict(installCmds[1].hasPrefix("sudo launchctl bootstrap system ") && installCmds[1].contains("/Library/LaunchDaemons/com.forge.native-runner.plist"),
        "第 2 条：sudo launchctl bootstrap system <plist>，完整可复制")
print("  原始事实（whySudo）：\(LaunchdInstaller.whySudo)")
verdict(LaunchdInstaller.whySudo.contains("/Library/LaunchDaemons"),
        "为什么需要 sudo：点明写系统级目录")
print("  原始事实（whatHappensAfter）：\(LaunchdInstaller.whatHappensAfter)")
verdict(LaunchdInstaller.whatHappensAfter.contains("重启") && LaunchdInstaller.whatHappensAfter.contains("不需要") && LaunchdInstaller.whatHappensAfter.contains("零登录"),
        "之后发生什么：点明重启后自动拉起、不需登录，并引用零登录实证")
let display = LaunchdInstaller.displayText()
verdict(display.contains("sudo cp") && display.contains("sudo launchctl bootstrap system"),
        "完整展示文案包含两条命令")

// ── 9. generatePlist 变量替换（假模板只在 harness，不进 App Resources）────────────────
section("generatePlist 变量替换：结构正确内容占位的假模板 → 当前用户")
let fakeTemplate = """
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.forge.native-runner</string>
    <key>UserName</key>
    <string>forge-builder</string>
    <key>ProgramArguments</key>
    <array>
        <string>/bin/zsh</string>
        <string>-lc</string>
        <string>export PATH="/Users/forge-builder/.rubies/ruby-3.2.10/bin:/usr/bin:/bin:/usr/sbin:/sbin"; export RUST_LOG="info"; exec /Users/forge-builder/forge-native/bin/forge-runner --config /Users/forge-builder/forge-native/runner.toml</string>
    </array>
    <key>WorkingDirectory</key>
    <string>/Users/forge-builder/forge-native</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/Users/forge-builder/forge-native/runner.log</string>
    <key>StandardErrorPath</key>
    <string>/Users/forge-builder/forge-native/runner.log</string>
</dict>
</plist>
"""
let rendered = LaunchdInstaller.renderPlist(template: fakeTemplate, homePath: "/Users/testuser", username: "testuser")
print("--- 渲染后全文（原始事实）---")
print(rendered)
verdict(!rendered.contains("forge-builder"), "替换后无残留 forge-builder（用户名/路径都换干净）")
verdict(rendered.contains("<string>testuser</string>"), "UserName 替换为当前用户")
verdict(rendered.contains("/Users/testuser/.rubies/ruby-3.2.10/bin"),
        "ProgramArguments 里 ruby 路径整体替换（先长串后短串的顺序正确）")
verdict(rendered.contains("exec /Users/testuser/forge-native/bin/forge-runner"),
        "exec 二进制路径替换")
verdict(rendered.contains("<string>com.forge.native-runner</string>"),
        "Label 不含 forge-builder，不被误替换")
let renderedPath = "/tmp/fra-rendered-runner.plist"
try! rendered.write(toFile: renderedPath, atomically: true, encoding: .utf8)
let renderedLint = await Shell.run("/usr/bin/plutil", ["-lint", renderedPath])
print("  plutil 原始输出：\(renderedLint.trimmedStdout)（exit \(renderedLint.exitCode)）")
verdict(renderedLint.ok, "渲染后的 plist 通过 plutil -lint（结构没被替换破坏）")
verdict(LaunchdInstaller.renderPlist(template: fakeTemplate, homePath: "/Users/testuser", username: "testuser") == rendered,
        "渲染幂等：同一模板同一用户两次结果一致")

// 顺序锁（fable 变异测试发现）：homePath 与 username 都是 testuser 时，先长后短/先短后长
// 两种顺序恰好同结果，反转变异测不出来。用 homePath 不在 /Users/ 下的值，让顺序反转的
// 错误实现产出「路径仍是 /Users/testuser」的错值，当场被这条断言拦下（§㊸ 更笨的实现）。
let orderRendered = LaunchdInstaller.renderPlist(template: fakeTemplate, homePath: "/var/custom", username: "testuser")
print("  原始事实（顺序锁：homePath=/var/custom 渲染后，含 /var/custom 路径=\(orderRendered.contains("/var/custom/.rubies/ruby-3.2.10/bin"))、含 /Users/ 残留=\(orderRendered.contains("/Users/"))")
verdict(orderRendered.contains("/var/custom/.rubies/ruby-3.2.10/bin"),
        "顺序锁：路径整体替换成 /var/custom（先长后短）")
verdict(!orderRendered.contains("/Users/"),
        "顺序锁：无 /Users/ 残留——若先短后长，路径会错成 /Users/testuser 被本条拦下")
verdict(orderRendered.contains("<string>testuser</string>"),
        "顺序锁：UserName 仍替换成 testuser（短串替换在长串之后仍生效）")

// 真模板对拍：直接读仓库 runner.plist.example（构建期嵌入的就是它），断言「结果里不含
// forge-builder」——漏替换当场响，不用等到部署到别人机器上才发现（team-lead 明确要求的判据）。
// ⚠️ 注释块里有一处主机名 mac-runner-01 也会被整体替换成 <新用户>deMac-mini——那是
// 注释、无功能影响；判据取「不含 forge-builder」这种字符串级最强形态，注释连带替换是接受的代价。
let realTemplatePath = "../crates/forge-runner/deploy-macos-native/runner.plist.example"
if let realTemplate = try? String(contentsOfFile: realTemplatePath, encoding: .utf8) {
    let realRendered = LaunchdInstaller.renderPlist(template: realTemplate, homePath: "/Users/testuser", username: "testuser")
    let hangoxBefore = realTemplate.components(separatedBy: "forge-builder").count - 1
    let hangoxAfter = realRendered.components(separatedBy: "forge-builder").count - 1
    print("  原始事实（真模板 forge-builder 出现次数）：替换前 \(hangoxBefore) → 替换后 \(hangoxAfter)")
    verdict(!realRendered.contains("forge-builder"), "真模板渲染后不含 forge-builder（7 处值 + 注释裸用户名全部换干净）")
    verdict(realRendered.contains("<string>testuser</string>") && realRendered.contains("/Users/testuser/.rubies/ruby-3.2.10/bin"),
            "真模板 7 处值替换正确（UserName + ruby 路径为代表）")
    let realPath = "/tmp/fra-rendered-real-runner.plist"
    try! realRendered.write(toFile: realPath, atomically: true, encoding: .utf8)
    let realLint = await Shell.run("/usr/bin/plutil", ["-lint", realPath])
    print("  plutil 原始输出：\(realLint.trimmedStdout)（exit \(realLint.exitCode)）")
    verdict(realLint.ok, "真模板渲染后通过 plutil -lint")
} else {
    print("  原始事实：找不到真模板 \(realTemplatePath)")
    verdict(false, "真模板必须在仓库 macos-runner-admin/ 下可读——harness 要在仓库里跑")
}

// ── 7.5 域信息断言（stateFrom 纯函数）────────────────
section("域信息：state() 返回「实际命中的域」——值对但域错会被这条拦下")
let guiTarget = LaunchdService.serviceTarget
let sysTarget = LaunchdService.systemServiceTarget
let pid3000out = "state = running\n\tpid = 3000\njob state = running\n"

// 真机形态：system 命中（pid 3000）、gui miss（零登录 exit 125）→ 域必须是 system。
let sysHit = LaunchdService.stateFrom(printResults: [
    (guiTarget, false, ""),
    (sysTarget, true, pid3000out),
])
print("  原始事实（system 命中/gui miss）→ \(sysHit)")
verdict(sysHit == .running(pid: 3000, domain: sysTarget),
        "真机形态：system 命中返回域=\(sysTarget)，不是 gui")

// 反向：gui 命中、system miss → 域必须是 gui。
let guiHit = LaunchdService.stateFrom(printResults: [
    (guiTarget, true, pid3000out),
    (sysTarget, false, ""),
])
verdict(guiHit == .running(pid: 3000, domain: guiTarget),
        "gui 命中返回域=\(guiTarget)")

// 两域都 miss → notLoaded。
let bothMiss = LaunchdService.stateFrom(printResults: [
    (guiTarget, false, ""),
    (sysTarget, false, ""),
])
verdict(bothMiss == .notLoaded, "两域都 miss → notLoaded")

// system 装载但无 pid（loadedNotRunning）→ 域也要带 system。
let sysLoadedNoPid = LaunchdService.stateFrom(printResults: [
    (guiTarget, false, ""),
    (sysTarget, true, "state = waiting\n"),
])
verdict(sysLoadedNoPid == .loadedNotRunning(domain: sysTarget),
        "system 装载但无 pid → loadedNotRunning(domain=system)")

// 两域双跑冲突（D7）：两个域都 running → hasDualRunning=true；单域/无域 → false。
let bothRunning = LaunchdService.hasDualRunning(printResults: [
    (guiTarget, true, pid3000out),
    (sysTarget, true, pid3000out),
])
verdict(bothRunning == true, "两域都 running → hasDualRunning=true（要告警）")
let singleRunning = LaunchdService.hasDualRunning(printResults: [
    (guiTarget, false, ""),
    (sysTarget, true, pid3000out),
])
verdict(singleRunning == false, "只有 system running → hasDualRunning=false（正常）")
let noneRunning = LaunchdService.hasDualRunning(printResults: [
    (guiTarget, false, ""),
    (sysTarget, false, ""),
])
verdict(noneRunning == false, "两域都无 pid → hasDualRunning=false")

// ── 7.6 一键授权安装：命令拼接（含空格转义）+ 三终态分类（纯函数）────────────────
section("一键授权安装：命令拼接（含空格转义）+ 成功/取消/失败三终态分类")

// 命令拼接：路径含空格必须被双引号包住，否则 shell 拆词。
let spaceCmd = LaunchdInstaller.installShellCommand(source: "/tmp/my dir/a.plist", destination: "/Library/LaunchDaemons/x y.plist")
print("  原始事实（含空格路径的命令）：\(spaceCmd)")
verdict(spaceCmd.contains("\"/tmp/my dir/a.plist\"") && spaceCmd.contains("\"/Library/LaunchDaemons/x y.plist\""),
        "路径含空格 → 命令里双引号包住（shell 拆词安全）")
verdict(spaceCmd.contains("&& launchctl bootstrap system"),
        "cp 与 bootstrap 两步在同一条命令")

// 真跑一次证明引号有效：含空格路径的 cp 真的能成（不是只做字符串断言）。
let spaceDir = "/tmp/fra space dir"
try? FileManager.default.createDirectory(atPath: spaceDir, withIntermediateDirectories: true)
try? "src".write(toFile: spaceDir + "/src.plist", atomically: true, encoding: .utf8)
let cpCmd = "cp \"\(spaceDir)/src.plist\" \"\(spaceDir)/dst.plist\""
let cpRun = await Shell.run("/bin/sh", ["-c", cpCmd])
print("  原始事实（含空格 cp 真跑）：exit=\(cpRun.exitCode)，dst 存在=\(FileManager.default.fileExists(atPath: spaceDir + "/dst.plist"))")
verdict(cpRun.exitCode == 0 && FileManager.default.fileExists(atPath: spaceDir + "/dst.plist"),
        "含空格路径 cp 真跑成功（引号有效）")

// 三终态分类。
let okOutcome = LaunchdInstaller.classifyInstallResult(exitCode: 0, stdout: "success", stderr: "")
verdict(okOutcome == LaunchdInstaller.InstallOutcome.success, "分类：exit 0 + stdout=success → success")

let cancelOutcome = LaunchdInstaller.classifyInstallResult(exitCode: 0, stdout: "error:-128:User canceled.", stderr: "")
verdict(cancelOutcome == LaunchdInstaller.InstallOutcome.canceled, "分类：-128 用户取消 → canceled（静默，不当失败）")

// D9：errMsg 里碰巧含 "-128" 但 errNum 不是 -128 的真失败，不能被误判成取消（静默吞错误）。
let d9Outcome = LaunchdInstaller.classifyInstallResult(exitCode: 0, stdout: "error:-1:port -128 conflict", stderr: "")
var d9IsFailed = false
if case .failed = d9Outcome { d9IsFailed = true }
print("  原始事实（D9 分类：errMsg 含 -128 但 errNum=-1）：\(d9Outcome)")
verdict(d9IsFailed, "D9：errNum≠-128 的真失败（errMsg 碰巧含 -128）→ failed，不误判成 canceled")

let failOutcome = LaunchdInstaller.classifyInstallResult(exitCode: 0, stdout: "error:-1:cp: cannot stat", stderr: "")
var failIsFailed = false
if case .failed(let msg) = failOutcome { failIsFailed = msg.contains("cp") }
print("  原始事实（失败分类）：\(failOutcome)")
verdict(failIsFailed, "分类：非 -128 的 error → failed（带原始错误信息）")

var osaFailIsFailed = false
if case .failed = LaunchdInstaller.classifyInstallResult(exitCode: 1, stdout: "", stderr: "execution error") { osaFailIsFailed = true }
verdict(osaFailIsFailed, "分类：osascript 自身非 0 退出 → failed")

let script = LaunchdInstaller.installScript()
verdict(script.contains("do shell script") && script.contains("with administrator privileges") && script.contains("on error"),
        "installScript 含授权执行 + try/on error 结构化返回")

// AppleScript 转义端到端：用不含 admin 的 do shell script（避免弹授权框），验证
// applescriptString 转义后的命令能被 osascript 正确解析并执行（含空格路径）。
// 授权框本身弹不弹是「够不到」的，但转义这层能用无害命令真跑。
let escShell = "echo ok > \"/tmp/fra esc dir/out.txt\""
try? FileManager.default.createDirectory(atPath: "/tmp/fra esc dir", withIntermediateDirectories: true)
let escScript = "do shell script \"\(LaunchdInstaller.applescriptString(escShell))\""
let escRun = await Shell.run("/usr/bin/osascript", ["-e", escScript])
print("  原始事实（osascript 转义端到端）：exit=\(escRun.exitCode)，stdout=「\(escRun.trimmedStdout)」，文件存在=\(FileManager.default.fileExists(atPath: "/tmp/fra esc dir/out.txt"))")
verdict(escRun.exitCode == 0 && FileManager.default.fileExists(atPath: "/tmp/fra esc dir/out.txt"),
        "applescriptString 转义经 osascript 真跑通过（含空格路径，不是只做字符串断言）")

print("\n========== 汇总：\(failures == 0 ? "全部通过" : "\(failures) 项 FAIL") ==========")
exit(failures == 0 ? 0 : 1)
