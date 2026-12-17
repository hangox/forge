//! 本机主机信息——目前只有 hostname 一个。
//!
//! 【为什么单独一个模块】这个函数原来私有在 `cli/run.rs` 里，只喂 `/v1/builds` 的
//! `submittedByHostname`。2026-08-26 发现 Endpoint 绑定（`network/manager_binding.rs`）
//! 也需要同一个值去填 `label`，出现了第二个消费方——按仓库"重复代码抽到统一的地方引用"
//! 的约定提到这里，而不是复制一份（复制的那份迟早会跟这份分叉：一个读 `HOSTNAME` 环境
//! 变量、一个不读，然后同一台机器在两个页面上显示成两个名字）。

use anyhow::{Context, Result};

/// 本机 hostname。**纯展示字段**：可伪造、可撞名，只给人看，永不参与鉴权/调度/workspace
/// 定位（`docs/design/15` §三 决策 B）。
///
/// 取值顺序**按平台分叉**：
///
/// - **macOS**：`scutil --get LocalHostName` → `ComputerName` → 回落到下面的通用路径。
/// - **其它平台**：`HOSTNAME` 环境变量 → `hostname` 命令。
///
/// 【为什么 macOS 要单独一条路】`hostname` 命令返回的是 `gethostname()`，而 macOS 的
/// `configd` 会**从 DHCP 拿主机名去覆盖它**（DHCP option 12 / 反向 DNS）——换个网络，
/// 同一台机器的 `hostname` 就变了。这不是理论风险：2026-09-03 排查提交归属时，
/// 生产库里同一台物理机在**同一天内**出现了两个不同的 `submittedByHostname`，
/// 于是"这个构建是谁提交的"这个问题在页面上答错了。
///
/// `LocalHostName`（系统设置 → 通用 → 共享里那个名字）是用户显式设的，DHCP 碰不到它，
/// 所以它才是"这台机器叫什么"的稳定答案。本机实测三者的差异：
///
/// ```text
/// hostname 命令              = dev-mbp-01.local   ← 会随网络变
/// scutil --get LocalHostName = dev-mbp-01         ← 稳定，用这个
/// scutil --get ComputerName  = 光的 MacBook Pro M5    ← 稳定，但含空格/中文
/// ```
///
/// ⚠️ 两条给消费方的约束，从上面这张表直接来：
/// 1. **不要假设这个值长得像一个 DNS label**——`ComputerName` 兜底时可能带空格和中文。
///    它是展示字段，不是主机名，不要拿去拼 URL、当文件名、或做 `==` 之外的解析。
/// 2. **同一台机器的历史记录会有两种写法**（改动之前提交的记录带 `.local`，之后的不带）。
///    页面上因此可能出现 `dev-mbp-01` 和 `dev-mbp-01.local` 两行——**它们是同一台
///    机器**。旧数据不回填（纯展示字段，回填的风险大于收益），所以这个混排是长期状态。
///
/// 【为什么 macOS 上 `scutil` 排在 `HOSTNAME` 环境变量前面】环境变量优先本来是为容器准备的
/// （容器里 `hostname` 命令不一定存在，而 Docker 基本总会注入 `HOSTNAME`）。但 macOS 上如果
/// shell 导出了 `HOSTNAME`，它的值同样来自那个会被 DHCP 改掉的 `gethostname()`——**放在前面
/// 就等于把刚绕开的坑又踩回去**。macOS 不跑我们的容器，所以这里让 `scutil` 先走。
///
/// 【调用方注意】**失败不该阻断主流程**。这是展示字段，读不到 hostname 就少一条可读信息，
/// 不该让一次构建提交或一次 Endpoint 绑定整个失败——两个现有调用点都是 warn 后继续。
pub fn hostname() -> Result<String> {
    #[cfg(target_os = "macos")]
    if let Some(value) = macos::stable_hostname() {
        return Ok(value);
    }

    if let Ok(value) = std::env::var("HOSTNAME")
        && !value.trim().is_empty()
    {
        return Ok(value.trim().to_string());
    }
    let output = std::process::Command::new("hostname")
        .output()
        .context("读取本机 hostname 失败")?;
    let value = String::from_utf8(output.stdout).context("hostname 输出不是 UTF-8")?;
    let value = value.trim().to_string();
    if value.is_empty() {
        anyhow::bail!("本机 hostname 为空")
    }
    Ok(value)
}

// ─────────────────────────────────────────────
// OS 版本串（2026-09-16 加，任务 4「job 详情页的客户端诊断信息」）
// ─────────────────────────────────────────────

/// 本机操作系统的版本串，例：`"macOS 14.5 (23F79)"` / `"Ubuntu 22.04.3 LTS"`。
///
/// 【定位】跟 `hostname()` **完全同一个哲学**：纯展示字段、best-effort、**失败不阻断任何
/// 主流程**。当前唯一的调用方是构建提交（`/v1/builds` 的 `clientOsVersion`）——读不到系统
/// 版本只是详情页少一行可读信息，**绝不该让一次构建提交失败**。
///
/// 【为什么返回 `Option` 而不是 `Result`】读不到的原因（命令不在、文件不存在、输出不是
/// UTF-8、退出码非零）对调用方**没有任何区别**——四种情况的下一步动作都是"这个字段留空"。
/// 塞进 `Result` 只会逼每个调用点写一句 `.ok()`，同时暗示"这里有个错误值得处置"。
///
/// 【为什么每个平台一个 `#[cfg]` 模块】跟下面 `macos` 模块同一个理由：helper 和测试不会在
/// 别的平台上变成 dead code。本机（macOS）只能真跑通 macOS 那一条分支，所以另一条分支的
/// **判定逻辑全部抽成了下面的纯函数**（`parse_os_release_pretty_name` /
/// `compose_os_version`），它们与平台无关、由单测覆盖；真正碰系统的那几行才是平台绑定的
/// （§㊻：一条从没执行过的路径，第一次执行也是这次改动的一部分）。
///
/// ⚠️ **输出格式刻意不归一化**：两个平台原本给出的串就长得不一样（macOS 带 build 号、Linux
/// 是发行版名），强行统一成某种"标准格式"只会把真信息丢掉。消费方（管理页）把它当**人读的
/// 字符串**渲染，不要解析它。
///
/// ⚠️ **Windows 暂缓**（`docs/client/06-分发与安装.md`），见文件末尾那条说明——这不是遗漏。
pub fn os_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    if let Some(value) = macos::os_version() {
        return Some(value);
    }
    #[cfg(target_os = "linux")]
    if let Some(value) = linux::os_version() {
        return Some(value);
    }
    None
}

/// 从 `/etc/os-release` 的**原文**里取 `PRETTY_NAME=` 的值（如 `Ubuntu 22.04.3 LTS`）。
///
/// 纯函数、不碰文件系统 ⇒ 三个平台都能测（本机 macOS 上也能跑它的单测，不必等到有台
/// Linux 才敢改它）。读文件那一行留在 `linux` 模块里。
///
/// 按 os-release 规范处理这几件事（每条都有对应单测，不是为了显得周全）：
/// - `KEY=VALUE`，值可用 `"` 或 `'` 包裹，也可能不包；
/// - `"…"` 里的 `\"` 是转义的引号（RHEL 系某些字段会这么写）；
/// - 行首 `#` 是注释、空行跳过；
/// - 值为空串（`PRETTY_NAME=""`）⇒ `None`：**空串和"没这个字段"对消费方是同一件事**
///   （这个字段是展示用的，一个空白的"系统版本："比不显示更糟）；
/// - 找不到 `PRETTY_NAME` ⇒ `None`（不拿 `NAME`/`VERSION_ID` 拼一个近似值——那是编的）。
pub fn parse_os_release_pretty_name(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() != "PRETTY_NAME" {
            continue;
        }
        let value = unquote_os_release_value(value.trim());
        return if value.is_empty() { None } else { Some(value) };
    }
    None
}

/// 去掉 os-release 值外面那层引号；不配对时**原样返回**（不猜、不补——一个没配对的引号说明
/// 这份文件不合法，把原文交出去比"修好"它诚实，反正它是给人看的）。
fn unquote_os_release_value(value: &str) -> String {
    if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        // 规范里 `"` 内的 `\"` 是转义引号、`\\` 是转义反斜杠；只处理这两个，其余原样保留
        // （os-release 没有更复杂的转义规则，自己发明一套只会和别的解析器不一致）。
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return inner.to_string();
    }
    value.to_string()
}

/// 从 `reg query <键>` 的**原文**里取某个值。纯函数，三个平台都能测。
///
/// 一行的实际形态（实测形态，不是照文档转述——`reg.exe` 用小写键名、值名与类型之间是
/// 任意个空格，值本身可以含空格/中文/括号）：
///
/// ```text
/// HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion
///     ProductName    REG_SZ    Windows 11 Pro
///     CurrentBuild    REG_SZ    22631
/// ```
///
/// ⚠️ **值名后面必须紧跟空白才算命中**：同一把键下同时存在 `CurrentBuild` 与
/// `CurrentBuildNumber`，只按前缀匹配会把后者当成前者（两者的值还不一样）。
///
/// 🔴 **今天没有任何调用方——这是有意的，不是漏接线**：Windows 支持暂缓
/// （`docs/client/06-分发与安装.md`），所以没有 `#[cfg(target_os = "windows")]` 的
/// `os_version()` 来消费它。保留它是因为**解析逻辑已经完成且被单测覆盖**，而它正是将来补
/// Windows 时唯一需要的东西（见文件末尾那条说明）；删掉的话下次得从头再写一遍，而且很容易
/// 在"值名后必须紧跟空白"这种细节上重蹈覆辙。它是 `pub` 的，所以不会触发 dead_code。
pub fn parse_reg_query_value(raw: &str, name: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(name) else { continue };
        if !rest.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let Some(kind) = rest.split_whitespace().next() else { continue };
        if !kind.starts_with("REG_") {
            continue;
        }
        // 用 `split_once(kind)` 切值，**不要**用 `split_whitespace` 再拼回去：值里可能有
        // 连续空格或制表符，重组会把它压成一个空格（"说了但改了一个字"）。
        let Some((_, value)) = rest.split_once(kind) else { continue };
        let value = value.trim();
        return if value.is_empty() { None } else { Some(value.to_string()) };
    }
    None
}

/// 把「名字」和「build」拼成展示串。两个都拿不到 ⇒ `None`（**不是空串**——空串会让详情页
/// 显示一个空白的"系统："）。
///
/// 只有一半时给那一半，不拼一个残缺的括号（`"macOS ()"` 这种）。调用方负责把 build 那一半
/// 先加上它自己的标签（Windows 传 `"Build 22631"`、macOS 直接传 `"23F79"`）——标签是**平台
/// 知识**，不该跑到这个通用拼接函数里来。
pub fn compose_os_version(name: Option<&str>, build: Option<&str>) -> Option<String> {
    match (name, build) {
        (Some(name), Some(build)) => Some(format!("{name} ({build})")),
        (Some(name), None) => Some(name.to_string()),
        (None, Some(build)) => Some(build.to_string()),
        (None, None) => None,
    }
}

/// macOS 专属取值路径。**整个模块都在 `#[cfg]` 里**，所以它的 helper 和测试不会在 Linux 上
/// 变成 dead code（也就不需要撒 `allow(dead_code)`）。
#[cfg(target_os = "macos")]
mod macos {
    /// 读 `scutil`，按 `LocalHostName` → `ComputerName` 的顺序取第一个可用的。
    ///
    /// 两个都取不到时返回 `None`，交回调用方走通用路径（而不是在这里报错——这是展示字段，
    /// 少一条信息比失败强）。
    pub fn stable_hostname() -> Option<String> {
        pick(&[scutil("LocalHostName"), scutil("ComputerName")])
    }

    /// `sw_vers -productVersion`（如 `14.5`）+ `-buildVersion`（如 `23F79`）
    /// ⇒ `"macOS 14.5 (23F79)"`。
    ///
    /// 两条命令都是 best-effort，任一条失败就只给另一半——连 `-productVersion` 都拿不到时
    /// 会退化成裸 build 号 `"23F79"`：稀疏，但那是当时真的知道的东西，不编。
    pub fn os_version() -> Option<String> {
        let product = lookup("sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}"));
        let build = lookup("sw_vers", &["-buildVersion"]);
        super::compose_os_version(product.as_deref(), build.as_deref())
    }

    /// 跑一条"取值"命令，取 stdout trim 后的内容。**这个形状在本仓库出现了三次**
    /// （scutil 取主机名、sw_vers 取系统版本的两条），所以抽成一个——复制三份的下场是
    /// 某天只有一份学会了处理"退出码非零但 stdout 有内容"这种情况，另外两份保持原样，
    /// 而三个调用点在页面上长得一模一样（§67 同一个动作的 N 个调用点）。
    ///
    /// 判据是这里定的，两个调用点共用：**退出码非零 ⇒ `None`**（`scutil --get` 在 key 未
    /// 设置时把 "not set" 写到 stderr 并非零退出；`sw_vers` 不在时同理），stdout trim 后
    /// 为空也 ⇒ `None`。
    fn lookup(program: &str, args: &[&str]) -> Option<String> {
        let output = std::process::Command::new(program).args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let value = String::from_utf8(output.stdout).ok()?;
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }

    /// `scutil --get <key>`。
    ///
    /// ⚠️ **"key 未设置"这条分支我没能在真机上实证**——本机 `LocalHostName` 和
    /// `ComputerName` 都是设了的，要造出未设置态得改系统设置（不在本次改动的授权范围内）。
    /// 所以判定逻辑被抽成了调用方 `pick` 那个纯函数，**那些分支由单测覆盖**，不依赖"我恰好
    /// 有一台没设名字的 Mac"。（§㊻：一条从没执行过的路径，第一次执行也是这次改动的一部分。）
    fn scutil(key: &str) -> Option<String> {
        lookup("scutil", &["--get", key])
    }

    /// 从候选里取第一个非空的。纯函数，`stable_hostname` 的全部判定逻辑都在这里，
    /// 好让"未设置 / 空串 / 只有空白"这些真机上造不出来的情况能被测到。
    fn pick(candidates: &[Option<String>]) -> Option<String> {
        candidates
            .iter()
            .flatten()
            .map(|value| value.trim())
            .find(|value| !value.is_empty())
            .map(str::to_string)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pick_prefers_the_first_candidate_when_it_is_available() {
            // LocalHostName 在前 ⇒ 即使 ComputerName 也有值，也不该用它。
            let picked = pick(&[
                Some("dev-mbp-01".into()),
                Some("光的 MacBook Pro M5".into()),
            ]);
            assert_eq!(picked.as_deref(), Some("dev-mbp-01"));
        }

        #[test]
        fn pick_falls_through_to_computer_name_when_local_host_name_is_not_set() {
            // `scutil --get LocalHostName` 在 key 未设置时非零退出 ⇒ scutil() 给 None。
            // 这条分支在本机造不出来，所以在这里测。
            let picked = pick(&[None, Some("光的 MacBook Pro M5".into())]);
            assert_eq!(picked.as_deref(), Some("光的 MacBook Pro M5"));
        }

        #[test]
        fn pick_returns_none_when_every_candidate_is_missing() {
            // 两个都取不到 ⇒ None ⇒ 调用方回落到 HOSTNAME/hostname 通用路径。
            // 这是"macOS 上 scutil 整个不可用"时必须还能拿到名字的那条保障。
            assert_eq!(pick(&[None, None]), None);
        }

        #[test]
        fn pick_treats_blank_output_as_missing_and_keeps_looking() {
            // scutil 退出码为 0 但吐出空串/纯空白：不能当成"名字就是空的"，
            // 否则 submittedByHostname 会变成一个空字符串——比 null 更糟，
            // 页面会显示成一个空白的"提交自 "而不是「未记录」。
            let picked = pick(&[
                Some("   ".into()),
                Some("\n".into()),
                Some("fallback".into()),
            ]);
            assert_eq!(picked.as_deref(), Some("fallback"));
        }

        #[test]
        fn pick_trims_the_value_it_returns() {
            // scutil 的 stdout 带尾随换行；scutil() 已经 trim 过一次，这里再保证一次——
            // 带空白的 hostname 会在页面上排版错乱，且跟自己的 trim 版本 `!=`。
            let picked = pick(&[Some("  dev-mbp-01\n".into())]);
            assert_eq!(picked.as_deref(), Some("dev-mbp-01"));
        }
    }
}

/// Linux 专属取值路径。跟 `macos` 模块同一个理由整个 `#[cfg]` 掉：`os_version()` 里那两行
/// 读文件的代码在别的平台上没有意义。
///
/// 【为什么读文件而不是跑命令】`/etc/os-release` 是 freedesktop 定义的**标准文件**，主流
/// 发行版（Debian/Ubuntu/RHEL/Fedora/Alpine/Arch…）都提供它；而 `lsb_release` 在很多精简
/// 镜像里根本没装（跑它会得到一个"命令不存在"，与"取不到版本"同形）。解析逻辑在
/// `super::parse_os_release_pretty_name`（纯函数，全平台可测），这里只负责把文件读出来。
#[cfg(target_os = "linux")]
mod linux {
    /// 按规范先读 `/etc/os-release`，它不存在时退到 `/usr/lib/os-release`（os-release 规范
    /// 明确写了这个回退顺序：`/etc` 那份是给管理员覆盖用的，可能不存在）。
    ///
    /// ⚠️ 两个都读不到 ⇒ `None`。**不用 `uname` 之类去兜底**——`uname -r` 给的是内核版本
    /// （`6.8.0-85-generic`），那不是"什么发行版"，拿它填进 `clientOsVersion` 会让人以为
    /// 自己看到的是发行版版本，属于"说了但说错了"。
    pub fn os_version() -> Option<String> {
        let raw = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .ok()?;
        super::parse_os_release_pretty_name(&raw)
    }
}

// ⚠️ **这里原本有一个 `#[cfg(target_os = "windows")] mod windows`（2026-09-16 删除）**。
//
// 【为什么删】它**从来不会被任何 CI target 编译**：本仓库没有 `--target *-pc-windows-*` 的
// 构建 job，而 `docs/client/06-分发与安装.md:17` 写着「Windows：暂缓，有真实需求再做」。
// 一段没被编译过的代码，真正的害处不是"占地方"，是它让「看起来支持了」和「真的支持了」
// 变得无法区分——reviewer 在 freeze 前正是靠"没有任何东西会编译它"这一点发现的。
//
// 【需要支持 Windows 时怎么补】照上面 `macos` / `linux` 两个模块的模式写一个
// `#[cfg(target_os = "windows")] mod windows`：判定逻辑已经是平台无关的纯函数
// （`parse_reg_query_value` / `compose_os_version`，本文件顶部，由单测覆盖），
// 到时候只差 `Command::new("reg").args(["query", …])` 那几行胶水。
// ⚠️ 前提是那个移植先做完（Windows 上 client 今天**编不过**：`daemon/server.rs:17` 无条件用
// `UnixListener`，见 `.gitlab-ci.yml:668-674`），否则新写的这一段会落进同一个坑。

#[cfg(all(test, target_os = "macos"))]
mod macos_wiring {
    /// **接线测试**：证明 `hostname()` 在 macOS 上真的用了 `LocalHostName`，而不是 `hostname`
    /// 命令那个会随 DHCP 变的值。
    ///
    /// 【为什么单独要这条】上面 `macos::tests` 那 5 个测试全都只测纯函数 `pick`——
    /// **一个把 `scutil` 整个忽略、直接 `return None` 的 `stable_hostname()` 能通过它们全部**
    /// （§㊸：有没有一个更笨的实现也能通过我这条验收？有 ⇒ 那条验收还不成立）。
    /// 它们证明的是"选择逻辑对"，证明不了"选择逻辑被接上了"。
    ///
    /// 【为什么它在别人的 Mac 上不会假失败】断言是**有条件的**：只有当这台机器真的设了
    /// `LocalHostName` 时才断言，没设就自己跳过并打印原因。所以它在 CI 的 macOS runner
    /// （runner-mac-1/5）和任何开发机上都成立，不依赖某一台机器的具体名字。
    #[test]
    fn hostname_prefers_local_host_name_over_the_dhcp_mutable_hostname_command() {
        let Ok(output) = std::process::Command::new("scutil")
            .arg("--get")
            .arg("LocalHostName")
            .output()
        else {
            println!("跳过：scutil 不可用");
            return;
        };
        let local_host_name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success() || local_host_name.is_empty() {
            println!("跳过：这台机器没设 LocalHostName（scutil 非零退出或输出为空）");
            return;
        }

        // §㊺：先打原始事实，再打结论——探针坏了才看得出来。
        let actual = super::hostname().expect("hostname() 在能读到 LocalHostName 时不该失败");
        let hostname_cmd = std::process::Command::new("hostname")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        println!(
            "LocalHostName={local_host_name:?}  hostname命令={hostname_cmd:?}  hostname()={actual:?}"
        );

        assert_eq!(
            actual, local_host_name,
            "hostname() 应当返回 LocalHostName；返回了别的值说明 macOS 分支没被走到（             `#[cfg]` 掉了？顺序反了？）"
        );
    }

    /// **接线测试**：证明 `os_version()` 在 macOS 上真的走通了 `sw_vers` 那条路，而不是
    /// 一个只会 `return None` 的空实现。
    ///
    /// 【为什么必须单独有这条】`super::parser_tests` 里那些断言只测纯函数（给定的原文怎么解
    /// 析）——**一个把 `sw_vers` 整个忽略、直接 `return None` 的 `macos::os_version()` 能通过
    /// 它们全部**（§㊸：有没有一个更笨的实现也能通过我这条验收？有 ⇒ 那条验收还不成立）。
    /// 断言方式与上面 hostname 那条同源：先打原始事实（两个 `sw_vers` 的真实输出）再打结论，
    /// 探针坏了才看得出来。
    ///
    /// 【为什么它不会在别人的 Mac 上假失败】`sw_vers` 是 macOS 自带的（`/usr/bin/sw_vers`），
    /// 不依赖任何可选项；断言只要求"结果以 `macOS ` 开头且含 `-productVersion` 的输出"，
    /// 不写死具体版本号。
    #[test]
    fn os_version_actually_shells_out_to_sw_vers_on_macos() {
        let product = std::process::Command::new("sw_vers").arg("-productVersion").output().ok();
        let product = product
            .as_ref()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if product.is_empty() {
            println!("跳过：这台机器上 sw_vers -productVersion 没给出可用的输出");
            return;
        }

        let actual = super::os_version();
        let product_part = format!("macOS {product}");
        println!("sw_vers -productVersion={product:?}  os_version()={actual:?}");
        assert!(
            actual
                .as_deref()
                .is_some_and(|v| v == product_part || v.starts_with(&format!("{product_part} ("))),
            "os_version() 应当以 `macOS <sw_vers -productVersion>` 为主体（build 号拿得到就带在括号里），实际 {actual:?}"
        );
    }
}

// ─────────────────────────────────────────────
// 平台无关的解析函数测试
//
// 【为什么单独一个模块、而不是塞进 macos/linux 各自的 `#[cfg(test)]`】
// 下面测的是**纯函数**——给定一段原文，解析出什么。它们跟平台无关，所以：
//   - 在本机（macOS）上就能覆盖 Linux 那条分支的判定逻辑（`/etc/os-release` 的解析）；
//   - 不依赖"我手边恰好有一台 Ubuntu"，也不依赖 CI 里恰好有那种机器；
//   - `parse_reg_query_value`（Windows 注册表解析）今天没有调用方（Windows 支持暂缓），
//     它**只由这里的单测驱动**——这正是保留它的方式：逻辑有覆盖，不需要靠一段编译不到的
//     胶水代码来"证明它能用"。
// 这正是把判定逻辑从 `#[cfg(target_os = …)]` 模块里提出来（做成 top-level `pub fn`）的
// 全部理由：**平台绑定的只剩真正碰系统的那几行**，那几行由 `macos_wiring::os_version_*`
// 那条接线测试兜住。
// ─────────────────────────────────────────────
#[cfg(test)]
mod parser_tests {
    use super::*;

    // ── /etc/os-release ──

    #[test]
    fn os_release_takes_pretty_name_from_a_real_ubuntu_file() {
        // 真实 Ubuntu 24.04 的形态（键的顺序、注释、引号都照抄）。
        let raw = "\
PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"
NAME=\"Ubuntu\"
VERSION_ID=\"24.04\"
VERSION=\"24.04.1 LTS (Noble Numbat)\"
VERSION_CODENAME=noble
ID=ubuntu
ID_LIKE=debian
HOME_URL=\"https://www.ubuntu.com/\"
SUPPORT_URL=\"https://help.ubuntu.com/\"
BUG_REPORT_URL=\"https://bugs.launchpad.net/ubuntu/\"
PRIVACY_POLICY_URL=\"https://www.ubuntu.com/legal/terms-and-policies/privacy-policy\"
UBUNTU_CODENAME=noble
LOGO=ubuntu-logo
";
        assert_eq!(parse_os_release_pretty_name(raw).as_deref(), Some("Ubuntu 24.04.1 LTS"));
    }

    #[test]
    fn os_release_accepts_unquoted_and_single_quoted_values() {
        // 规范允许三种写法都出现（不同发行版/手写覆盖文件里都见过）。
        assert_eq!(
            parse_os_release_pretty_name("PRETTY_NAME=Fedora Linux 40\n").as_deref(),
            Some("Fedora Linux 40")
        );
        assert_eq!(
            parse_os_release_pretty_name("PRETTY_NAME='Alpine Linux v3.20'\n").as_deref(),
            Some("Alpine Linux v3.20")
        );
    }

    #[test]
    fn os_release_skips_comments_blank_lines_and_crlf() {
        // Windows 换行（CRLF）+ 注释 + 空行：`lines()` 已经把 `\r` 留在行尾了，
        // 所以解析必须先 trim 再比较——不 trim 的话 `PRETTY_NAME="x"\r` 那句的值会带一个
        // 尾随 `\r`，页面上看不出来但 `==` 对不上（本仓库 §91 那一族：看起来正常的错值）。
        let raw = "# 这是注释\r\n\r\n  PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"  \r\nID=debian\r\n";
        assert_eq!(
            parse_os_release_pretty_name(raw).as_deref(),
            Some("Debian GNU/Linux 12 (bookworm)")
        );
    }

    #[test]
    fn os_release_returns_none_when_the_field_is_absent_or_empty() {
        // 没有这个键 ⇒ None（**不拿 NAME/VERSION_ID 拼一个近似值**——那是编的）。
        assert_eq!(parse_os_release_pretty_name("NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\n"), None);
        // 空串 ⇒ None。空串与"没这个字段"对消费方是同一件事：详情页上宁可显示「未记录」，
        // 也不要显示一个空白的"系统版本："。
        assert_eq!(parse_os_release_pretty_name("PRETTY_NAME=\"\"\n"), None);
        assert_eq!(parse_os_release_pretty_name(""), None);
    }

    #[test]
    fn os_release_keeps_values_that_contain_equals_and_spaces() {
        // 值里可以出现 `=` 与多个空格：按第一个 `=` 切键值，其余原样。
        assert_eq!(
            parse_os_release_pretty_name("PRETTY_NAME=\"Foo 1.0  (a=b)\"\n").as_deref(),
            Some("Foo 1.0  (a=b)")
        );
    }

    #[test]
    fn os_release_handles_escaped_quotes_inside_a_double_quoted_value() {
        // 规范：`"` 内的 `\"` 是转义引号、`\\` 是转义反斜杠。不处理的话值会带一堆反斜杠。
        assert_eq!(
            parse_os_release_pretty_name("PRETTY_NAME=\"Foo \\\"bar\\\" \\\\ baz\"\n").as_deref(),
            Some("Foo \"bar\" \\ baz")
        );
    }

    #[test]
    fn os_release_does_not_guess_when_quotes_do_not_pair() {
        // 引号不配对 = 这份文件不合法。**原样交出去**比"帮它补一个引号"诚实——
        // 补出来的值可能看起来完全正常，而它并不在这台机器上（§82：编一个让读数好看的
        // 解释，比如实说"这个值可疑"危险得多）。
        assert_eq!(
            parse_os_release_pretty_name("PRETTY_NAME=\"未闭合的引号\n").as_deref(),
            Some("\"未闭合的引号")
        );
    }

    #[test]
    fn os_release_does_not_match_a_key_that_merely_starts_with_pretty_name() {
        // 只认精确的键名：`PRETTY_NAME_X`、`XPRETTY_NAME` 都不算。
        assert_eq!(parse_os_release_pretty_name("PRETTY_NAME_EXTRA=\"nope\"\n"), None);
        assert_eq!(parse_os_release_pretty_name("XPRETTY_NAME=\"nope\"\n"), None);
    }

    // ── Windows 注册表（reg query 输出）──

    #[test]
    fn reg_query_distinguishes_current_build_from_current_build_number() {
        // 🔴 这条是本组最重要的一条：同一把键下**同时**存在 `CurrentBuild` 与
        // `CurrentBuildNumber`（实测值可以不同）。按前缀匹配就会取错，而取错之后页面上
        // 显示的是一个看着完全正常的构建号——属于"说了但说错了"。
        let raw = "\
\r
HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\r
    ProductName    REG_SZ    Windows 11 Pro\r
    CurrentBuild    REG_SZ    22631\r
    CurrentBuildNumber    REG_SZ    22631\r
    DisplayVersion    REG_SZ    23H2\r
\r
";
        assert_eq!(parse_reg_query_value(raw, "ProductName").as_deref(), Some("Windows 11 Pro"));
        assert_eq!(parse_reg_query_value(raw, "CurrentBuild").as_deref(), Some("22631"));
        assert_eq!(parse_reg_query_value(raw, "CurrentBuildNumber").as_deref(), Some("22631"));

        // 对照实验（这才是这条测试真正要钉的东西）：把 `CurrentBuild` 那一行删掉、只留
        // `CurrentBuildNumber`，再查 `CurrentBuild` ⇒ **必须是 None，不能是 22631**。
        // 按前缀匹配的实现会在这里返回 22631，而它在上面那三条断言里**全都是绿的**。
        let only_number = raw.replace("    CurrentBuild    REG_SZ    22631\r\n", "");
        assert_eq!(
            parse_reg_query_value(&only_number, "CurrentBuild"),
            None,
            "`CurrentBuild` 不该命中 `CurrentBuildNumber` 那一行（同一把键下两个值都存在，值还可能不同）"
        );
    }

    #[test]
    fn reg_query_keeps_the_whole_value_including_spaces_and_non_ascii() {
        // 值与类型之间是"任意个空白"，值本身可以含空格、括号、中文（中文 Windows 的
        // ProductName 是"Windows 10 专业版"）。**不能用 split_whitespace 重组**——
        // 那会把值里的连续空格压成一个。
        let raw = "    ProductName     REG_SZ     Windows 11  Pro (中文)\r\n";
        assert_eq!(
            parse_reg_query_value(raw, "ProductName").as_deref(),
            Some("Windows 11  Pro (中文)")
        );
    }

    #[test]
    fn reg_query_returns_none_for_missing_or_empty_values() {
        let raw = "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\n    ProductName    REG_SZ    Windows 10 Pro\n";
        assert_eq!(parse_reg_query_value(raw, "CurrentBuild"), None, "这把键的输出里没这个值 ⇒ None");
        assert_eq!(parse_reg_query_value("    ProductName    REG_SZ    \n", "ProductName"), None, "空值 ⇒ None（不是空串）");
        assert_eq!(parse_reg_query_value("", "ProductName"), None);
    }

    #[test]
    fn reg_query_ignores_lines_that_are_not_value_lines() {
        // 键路径那一行、以及"值名后面不是空白"的行都不该被当成命中。
        let raw = "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\n    ProductNameX    REG_SZ    nope\n";
        assert_eq!(parse_reg_query_value(raw, "ProductName"), None);
    }

    // ── 拼接 ──

    #[test]
    fn compose_os_version_covers_all_four_combinations() {
        assert_eq!(compose_os_version(Some("macOS 14.5"), Some("23F79")).as_deref(), Some("macOS 14.5 (23F79)"));
        assert_eq!(compose_os_version(Some("Windows 11 Pro"), Some("Build 22631")).as_deref(), Some("Windows 11 Pro (Build 22631)"));
        // 只有一半时给那一半，**不拼一个残缺的括号**（"macOS 14.5 ()" 比"macOS 14.5"更糟）。
        assert_eq!(compose_os_version(Some("macOS 14.5"), None).as_deref(), Some("macOS 14.5"));
        assert_eq!(compose_os_version(None, Some("23F79")).as_deref(), Some("23F79"));
        // 两个都没有 ⇒ None（**不是空串**——空串会让详情页显示一个空白的"系统："）。
        assert_eq!(compose_os_version(None, None), None);
    }
}
