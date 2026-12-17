#Requires -Version 5.1
#
# install-forge.ps1 —— forge CLI 的 **Windows 安装器**（单文件）
#
# ── 它和 install-core.sh 是什么关系：同一个契约的第二个实现，不是它的翻译 ──────────────
# 平台不同，能用的原子操作不同，所以**不能**共用一份实现（Unix 那份靠 `ln -sfn` 换软链，
# Windows 上根本没有软链这一层）。但**契约必须逐条对齐**，否则会出现"两台机器装出来的
# 东西形状不同，而两边都自称装好了"。对齐的是这些（左 = install-core.sh 的行号）：
#
#   forge_download_client   下载：一次 GET `<manager>/v1/client/download/<platform>`，不先查
#                           latest；版本号与 sha256 **都从响应头读**；缺头 ⇒ 宁可不装
#                           （不是"少个信息"，是"这份内容没有可信来源"）。
#   forge_verify_gz         校验：比的是**压缩包本体**的 sha256；之后再做一次 gzip 完整性
#                           检查（sha 已能覆盖它，单独做一次是为了**报错可读**）。
#   forge_lock_acquire      更新锁：拿不到锁**直接放弃**，不排队、不静默等；残留锁文件要
#                           明确报出来（并给出手工删除的命令，不自动删）。
#   forge_atomic_install_file / forge_switch_symlink
#                           原子落文件：先落**同目录**临时文件、确认好了再改名；改完立刻
#                           回读校验（判据是事实，不是"命令返回 0"）。
#   forge_selftest_binary   新二进制自检：必须在**动任何东西之前**跑一次；跑不起来 ⇒
#                           现有安装原样可用。
#   forge_stop_daemon_and_wait
#                           停旧 daemon 并等它**真的退出**（判据是 status 的**文本**，
#                           不是退出码——它对"在跑"和"没在跑"都返回 Success）。
#   forge_write_install_source
#                           provenance：`~/.forge/install-source.toml` 恰好两个字段，
#                           多一个都会让 Rust 侧解析失败，而现象是"文件不存在"。
#
# 🔴 **这里只写函数名、不写行号**：install-core.sh 正被并行修改（写这份文件期间它就被改过
#    一次，行号整体后移 17 行），而行号引用一旦漂移，读者 grep 不到时**无从判断是自己抄错
#    了、还是那个性质已经不存在**（CLAUDE.md §111 记的就是这条）。函数名不会漂。
#
# ── 布局契约（与 crates/forge-client/src/cli/update.rs 共用，**不要各写一套**）──────
#     %LOCALAPPDATA%\Programs\forge\
#     ├── versions\<X.Y.Z>\forge.exe   每个版本一个新文件，**永不覆盖、永不复制**
#     ├── current                       几字节的指针文件，内容是版本号；temp + 改名换掉
#     └── bin\forge.cmd                 固定内容的垫片（shim），读 current 再转发给 exe
#
# 🔴 **为什么是"版本目录 + 指针文件"而不是直接覆盖一个 forge.exe**：Windows 不允许
#    删除/改名/覆盖一个**正在运行的** exe（镜像段锁）。所以"升级"这件事在 Windows 上
#    不能表达成"把新的那个 exe 放过去"，只能表达成"**把指针挪到另一个已经放好的文件**"
#    ——被换掉的只有 `current` 这个几字节的元数据文件，exe 一个字节都不动，正在跑的进程
#    因此完全不受影响。这一段同时也是 `forge update` 当初在 Windows 上被 `self_replace_support_for`
#    拦下的那条理由（update.rs 那三个原因里的 ①）——**该限制已于 2026-09-14 批次 4 解除**，
#    而它之所以能解除，正是靠这套「版本目录 + `current` 指针 + 内容固定的 `bin\forge.cmd` 垫片」：
#    换句话说，下面这段讲的**不是"现在还不能用 forge update"**，而是这套布局当初被设计成这样的
#    动机由来。前提是这台机器上的 forge **是通过本安装器装的**（位置闸门要求恰好跑在
#    `<root>\versions\<版本>\forge.exe` 上）。
#
# ── 为什么不拆成两份（核心 + 入口）────────────────────────────────────────────────
# 那套拆分是给 **bash** 用的：web 上的 install.sh 是 `curl` 到 mktemp 再执行的，脚本身边
# 没有第二个文件，所以只能构建期拼接；插件那份能 source 兄弟文件，于是共用一份核心。
# PowerShell 这里没有这个约束（文件就躺在插件目录里），多拆一份只会多一条**漂移面**：
# 两份里的原子替换一旦演化出不一致的写法，差异只在极短的并发窗口里发作，平时两边都
# "装得好好的"。所以**就一份**。
#
# ── 诚实边界（照 docs/design/34 §5.1/§5.2 写，别把它读成"Windows 已支持"）──────────
# ✅ 本文件里能在任何宿主上被验证的：URL 形态、响应头校验、sha256/gzip 完整性、布局与
#    指针切换、失败不动旧版本、manager 地址政策、平台判定——`scripts/test-forge-installer-ps1.sh`
#    在 macOS + pwsh 上真跑这些。
# ❌ 验证不了的（**只有真 Windows 能验**，见 §5.2 第 9-12 项）：
#    - exe 被"正在运行"锁住时的行为（这条链路在 macOS 上跑的是 shell 脚本，不是 PE）；
#    - 写用户级 PATH（那是一个 Windows 注册表里的用户环境块）；
#    - `bin\forge.cmd` 垫片真的能被 cmd.exe 执行、`%*` 与退出码真的转发得对；
#    - 停旧 daemon 那一整步。

[CmdletBinding()]
param(
    # manager 地址。**显式传**时用它；不给时依次看：环境变量 FORGE_MANAGER_URL → 当前工程
    # `.forge/config.toml` 顶层的 manager_url → 产物内置的默认地址（只有 web 形态有，由部署
    # 这台 manager 的人配置）。**不猜一个默认地址兜底**：猜错的症状是"构建打到了另一台 manager
    # 上"，比报错难查得多（install-forge.sh 同一句原文 同一条）。
    # ⚠️ 这里那句"不给时依次看"**不是**靠"值是不是空"实现的：web 形态在本参数上有默认值，
    #    所以"用户给了没有"只能用 `$PSBoundParameters` 判（默认值不进那个字典），见下面调用点。
    #
    # 🔴 **2026-09-14 定案：不提供"默认生产 manager 地址"的 Windows 入口**
    # （`manager/web/installer/install-sh.entry.sh` 那种硬编码生产域名的形态**不做** ps1 版）。
    # 理由：那个形态的前提是"域名是可信来源"，而把生产域名写进一个会被 `iwr | iex` 类方式执行的
    # 脚本里，等于让"从哪装"这件事由一个可被替换的脚本文本决定。ps1 这边一律要求
    # **显式给地址或从工程配置读**——地址来源要么是人的一次显式动作，要么是仓库里那份配置。
    #
    # ⚠️ **2026-09-17 补：上面这条定案只针对【插件入口】，也就是本文件在插件场景下的形态。**
    #    web 产物（`manager/web/public/install.ps1`）在本行下面确实**带着默认值**，但那个默认值
    #    不是脚本文本里预置的常量——它是产物里的一个占位符，由 `manager/web-server/server.mjs`
    #    在响应 `/install.ps1` 时替换成**部署这台 manager 的人**通过环境变量 `FORGE_PUBLIC_URL`
    #    配置的公开地址（常量名见 server.mjs 的 `MANAGER_URL_PLACEHOLDER`；这里刻意不写字面量
    #    ——服务端的替换是全局 split/join，注释里写一份会被一起换掉）。
    #    ⇒ 上面那句"由一个可被替换的脚本文本决定"**仍然成立**：那个地址来自部署这台 manager 的
    #    人的一次显式配置，而不是文本里预置、可以被替换掉的常量。
    #    🔴 **它更不来自请求**：上一版实现按请求的 Host 填，2026-09-17 复核时被换掉——白名单
    #    只能挡住"注入字符"，挡不住"这个值本身来自请求"这件事（判据见 server.mjs 那段注释）。
    #    （本文件被原样拼进 web 产物，所以这段说明在两个场景里读到的都是它——写在这里是为了让
    #    "默认值上面三行有句相反的话"这件事不成立。）
    [string]$ManagerUrl,

    # 🔴 **仅供测试注入**（2026-09-14 定案）：只接受发布平台白名单里的值，日常使用**不要传**
    # ——平台的判定必须走宿主事实。它存在的唯一理由是让 `scripts/test-forge-installer-ps1.sh`
    # 能在 macOS 上把整条链路真跑一遍（详见 Resolve-ForgeReleasePlatform 里那两道检查）。
    #
    # 🔴 这个参数存在的**唯一**理由是：让"下载 → 校验 → 落盘 → 换指针 → 失败不动旧版本"
    #    这一串纯逻辑在**非 Windows 宿主**上也能被真跑到。docs/design/34 §5.1 明写
    #    "Mac 不能替代 Windows exe 更新"，但那只针对 exe 锁定语义；上面那一串跟锁定无关的
    #    部分如果在本机跑不了，就等于**一条都没被跑过**（§5.2 那十几项要等真 Windows 机器）。
    #
    # ⚠️ 传它**不放宽任何校验**：sha256 与 gzip 完整性照做、manager 地址的 https 政策照做，
    #    它只决定"向 manager 要哪一份产物"这一个字符串（并且会被字面量校验，防止它被用来
    #    往 URL 里塞东西）。真实 Windows 上不要传——传了就绕过了"这台机器的架构有没有产物"
    #    这一层判断。
    [string]$Platform
)

Set-StrictMode -Version 2.0


# ── 核心实现：与 web 版 install.ps1 共用同一份 ────────────────────────────────────
# 🔴 **本文件不含任何安装逻辑**：下载/校验/自检/停 daemon/换指针/写垫片/改 PATH 全部在
# `install-core.ps1` 里——它与 `manager/web/public/install.ps1`（web 入口，构建期把同一份 core
# 拼进去）**共用同一份实现**。这边运行时 dot-source，那边构建期拼接；差别只在物理约束：
# web 场景下用户是把脚本下到临时文件再执行的，脚本身边没有第二个文件可 dot-source。
#
# ⚠️ 用 `$PSScriptRoot` 而不是相对路径：本文件可能被从任意 cwd 调用（skill 触发时的 cwd 是
#    用户自己的工程目录），相对路径会随 cwd 漂移。
# ⚠️ dot-source 的位置**必须在所有函数与调用序列之前**：本文件被 dot-source 时（测试用的
#    那条路径）也要先跑到这里，否则调用方一个函数都拿不到。
. (Join-Path $PSScriptRoot 'install-core.ps1')

# ── 入口 ─────────────────────────────────────────────────────────────────────────
# 被 **dot-source** 时只定义函数、不执行任何动作（与 install-core.sh 的硬约束第 1 条同义：
# 被 source 时零副作用）。这不是洁癖：测试要单独验平台判定、地址政策这些**纯分支**，
# 而它们每一支都会 exit，只能在一个独立进程里 dot-source 之后单独调用。
#
# ⚠️ 一处**如实说明**的例外：上面那句 `Set-StrictMode -Version 2.0` 在 dot-source 时也会
#    作用于调用方的作用域。它是一个诊断开关（把"读一个不存在的属性"这类静默错误变成报错），
#    不写文件、不退出、不改任何分支结果，所以"零副作用"指的是**不产生动作**；这里不假装它
#    连作用域都不影响——那种"顺带做了点别的事但没人提"的写法正是本仓库反复点名的那一类。
$forgeDotSourced = ($MyInvocation.InvocationName -eq '.') -or ($MyInvocation.Line -match '^\s*\.\s')
if (-not $forgeDotSourced) {
    try {
        # `$null =` 不能省：PowerShell 函数的返回值会直接落到**成功流（stdout）**上，
        # 而本文件的约定是 stdout 留给可能的管道（与 install-core.sh 的 forge_note/die
        # 全走 stderr 同一条）。少了它，这里会往 stdout 打一个孤零零的 `0`。
        # `-ManagerUrlWasGiven` 不能省：`$PSBoundParameters` 只装**用户真的传了**的参数，
        # param 默认值不会进去（pwsh 7.3.3 实测）⇒ 这是"用户给了地址"与"用的是内置默认值"
        # 唯一可靠的区分点（靠"值是不是空"分不出来，默认值会把值填满）。
        $null = Invoke-ForgeInstall -ManagerUrl $ManagerUrl -ManagerUrlWasGiven:$PSBoundParameters.ContainsKey('ManagerUrl') -Platform $Platform
        exit 0
    }
    catch {
        # 走到这里说明是安装器自身的 bug（我们自己的失败路径都走 Fail-Forge，那条直接 exit）。
        # 打全异常信息而不是只打 Message：这一类失败要能被人拿去报 bug。
        Write-ForgeNote "✕ 安装器内部错误（这是 bug，不是你的配置问题）："
        Write-ForgeNote "$($_ | Out-String)"
        exit 1
    }
}
