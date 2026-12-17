# forge-install-core.ps1 —— forge CLI 安装流程的**唯一一份**实现（函数库，本身不做任何事）
#
# 【为什么存在，以及它为什么必须是"一份"】这条安装链路有两个入口，它们要做的事逐字相同：
#   向某个 manager 下载当前 CLI 压缩包 → 校验 sha256 → 解压 → 新二进制自检 → 停旧 daemon 并
#   等它真的退出 → 原子替换文件与垫片 → 记录来源 → 改用户级 PATH。
# 两个入口是：
#   ① `install-forge.ps1`（Claude Code skill 触发，manager 地址来自当前工程的
#      `.forge/config.toml`）——它**运行时 dot-source** 本文件；
#   ② `manager/web/public/install.ps1`（人从 manager 页面复制命令、下载后执行，manager 地址
#      由人在命令行显式给出）——它**没法** dot-source 一个兄弟文件（用户是把脚本下载到临时
#      文件里再执行的，脚本身边没有第二个文件），所以由构建脚本在构建期把本文件**原样拼进去**。
#   这套拆分与 `install-core.sh` / `install-forge.sh` / `install-sh.entry.sh` **逐条同构**。
#
# 🔴 【硬约束】本文件被 dot-source / 被拼接时**不得有任何顶层可执行语句**——只定义函数。
#   · **不设 `Set-StrictMode`**：那是入口的事（`install-forge.ps1` 里那句"如实说明的例外"
#     解释了它在 dot-source 时会作用于调用方作用域；把它放进这里，等于让一个"库"去改调用方
#     的行为）。与 `install-core.sh` 不设任何 `set` 是同一条。
#   · 不写文件、不退出、不打任何输出。
#   ⚠️ 这条约束**没有自动守卫**：往这里加一句顶层语句，两个入口都会在源头上多跑一次它，
#      而症状取决于那句话是什么。
#
# 【历史】2026-09-15 之前，本文件的内容与 `install-forge.ps1` 是**同一份**（那个文件头写着
#   "为什么不拆成两份"：单文件在插件目录里能自己躺着，拆开只多一条漂移面）。加入 web 入口后
#   那个理由不再完整成立——web 场景下脚本身边同样没有第二个文件，与 bash 的 curl-to-mktemp
#   是同一个物理约束，而 bash 那边早就拆成 core + entry 了。

# ── 通用：输出与失败 ─────────────────────────────────────────────────────────────
# 约定同 install-core.sh 的 forge_note/forge_die：给人看的提示一律走 **stderr**，stdout 留给可能的管道。
# 用 [Console]::Error 而不是 Write-Error：后者在 $ErrorActionPreference='Stop' 下会被当成
# 终止性错误（我们会用它来做"任何一步失败就停"），会把自己的提示变成一次异常。
function Write-ForgeNote {
    param([string]$Message)
    try { [Console]::Error.WriteLine($Message) } catch { Write-Host $Message }
}

# 失败的唯一出口：报清楚"发生了什么 + 下一步做什么"，然后退出。
# 退出码统一 1（与 install-core.sh 一致）——安装器不需要区分 usage/infra，调用方（skill、
# 人或 CI）对这两种情况的动作是同一个：看输出、修好后重来。
function Fail-Forge {
    param([string]$Message)
    Write-ForgeNote ("✕ " + $Message)
    exit 1
}

# ── 步骤 1：平台判定 ─────────────────────────────────────────────────────────────
# 返回 @{ IsWindows; Arch; OsName }
#
# 🔴 **Windows 与否只看 `$IsWindows` 这个只读自动变量，不看任何环境变量。** 理由不是洁癖：
#    环境变量可以被任何一层设置（包括这个安装器自己的测试），而它决定的是"要不要往
#    Windows 的用户环境块里写 PATH""能不能执行 .cmd"这类**真的会改变结果**的分支。
#    一个可以被环境变量改掉的平台判据，等于给"我确认，按 Windows 装"留了一个静默的后门
#    （forge_validate_manager_url 的注释 拒绝加同类开关的同一理由）。$IsWindows 在 PS 5.1 上不存在，
#    那一支退回 %OS%（Windows 自己设的，值固定 Windows_NT）。
function Get-ForgeHostFacts {
    # ⚠️ 局部变量**不能**叫 $isWindows：PowerShell 的变量名大小写不敏感，它会撞上只读的
    #    自动变量 $IsWindows（赋值当场报 "Cannot overwrite variable ... read-only"，
    #    而那句报错在这里是**非终止性**的 ⇒ 赋值失败、代码继续往下跑，靠自动变量本身
    #    恰好把答案兜对了。这种"看起来能跑"的写法必须避开，不是风格问题）。
    $hostIsWindows = $false
    if (Test-Path variable:global:IsWindows) {
        $hostIsWindows = [bool]$IsWindows
    }
    else {
        # Windows PowerShell 5.1 没有 $IsWindows（它是 PS Core 引入的）。%OS% 是 Windows 设的。
        $hostIsWindows = ($env:OS -eq 'Windows_NT')
    }

    # 架构：Windows 上 PROCESSOR_ARCHITECTURE 是**当前进程**的架构，WOW64（32 位 PowerShell
    # 跑在 64 位 Windows 上）时它是 x86，而 PROCESSOR_ARCHITEW6432 才是操作系统架构。
    # 我们要的是后者——装的是给这台机器用的 exe，不是给当前这个 PowerShell 进程用的。
    # 取错方向的后果很具体：会去要一个不存在的 windows-x86 产物，报出"这个平台没有产物"，
    # 而真实原因是"你这个 PowerShell 是 32 位的"（措辞把人指去了错误的方向，install-core.sh
    # 的兜底文案注释记的就是这一类）。
    $rawArch = $null
    if ($env:PROCESSOR_ARCHITEW6432) { $rawArch = $env:PROCESSOR_ARCHITEW6432 }
    elseif ($env:PROCESSOR_ARCHITECTURE) { $rawArch = $env:PROCESSOR_ARCHITECTURE }
    else {
        # 非 Windows 宿主（只有测试会走到这里）：用 .NET 自己报的架构，等价的 uname -m。
        $rawArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    }

    $arch = switch -Regex ($rawArch.ToLowerInvariant()) {
        '^(amd64|x64|x86_64)$' { 'x86_64'; break }
        '^(arm64|aarch64)$' { 'arm64'; break }
        '^(x86|i386|i686)$' { 'x86'; break }
        default { $rawArch.ToLowerInvariant() }
    }

    $osName = if ($hostIsWindows) { 'Windows' } else { [System.Environment]::OSVersion.Platform.ToString() }
    return @{ IsWindows = $hostIsWindows; Arch = $arch; OsName = $osName; RawArch = $rawArch }
}

# 平台判定与"这个平台有没有产物"是**两件事**，这里合在一个函数里只因为它们一起决定
# "接下来向 manager 要哪一份"。三类不支持必须**分得开**（forge_detect_platform 的判据：
# 说错方向的文案会把求助的人指去干一件解决不了他问题的事）：
#   ① 这台机器不是 Windows        → 这个安装器不适用，去用 sh 那份；
#   ② Windows 但架构没有构建目标   → 缺构建目标（补一个 CI target 就能解决）；
#   ③ 平台串本身不合法             → 调用方写错了（只有测试会走到）。
function Resolve-ForgeReleasePlatform {
    param(
        [Parameter(Mandatory)][hashtable]$HostFacts,
        [string]$PlatformOverride
    )

    if ($PlatformOverride) {
        # 🔴 **这是测试注入口，不是日常接口**（2026-09-14 定案）。日常使用一律不传它——平台必须由
        # 下面的宿主事实（`$HostFacts`）判定。它存在的**唯一**理由是让
        # `scripts/test-forge-installer-ps1.sh` 能在 macOS 上把整条链路真跑一遍。
        #
        # 卡两道，缺一不可：
        # ① **白名单**：只接受 manager 认识的那几个发布平台串。形状合法但不在表里的值
        #    （例如 `freebsd-x86_64`）必须被拒——否则这个参数会变成"随便换个串再看看"的入口，
        #    而那样试出来的东西与真装无关。
        # ② **字面量形状**：这个串会被直接拼进 URL 路径（/v1/client/download/<platform>），
        #    带 `/` 或 `..` 的值能把请求打到别的路径上，而它看起来只是"平台名写错了"。
        #    白名单已经覆盖这一条，形状检查留作第二道（将来白名单被放宽时它还在）。
        # ⚠️ **顺序不能反：先形状、后白名单。** 反过来的话，`../../etc/passwd` 这类输入会先撞上
        # 白名单、报出"不在白名单里"，于是那条"这个值会被拼进 URL 路径"的**更准确**的理由
        # 变成不可达（测试用例当场把这一点抓出来了：`平台串带路径` 那条从绿变红）。
        # 顺序对了两条都可达：路径形状 ⇒ 说清注入风险；形状合法但不在表里 ⇒ 说清它是测试注入口。
        if ($PlatformOverride -notmatch '^[a-z0-9][a-z0-9._-]*$') {
            Fail-Forge "平台串不合法：'${PlatformOverride}'（只允许小写字母、数字、点、下划线、连字符）。
  这个值会被直接拼进下载 URL 的路径里（/v1/client/download/<platform>），不接受任何路径字符。"
        }
        $known = @('macos-arm64', 'macos-x86_64', 'linux-x86_64', 'linux-aarch64', 'windows-x86_64')
        if ($PlatformOverride -notin $known) {
            Fail-Forge "平台串 '${PlatformOverride}' 不在发布平台白名单里（$($known -join ' / ')）。
  这个参数是**测试注入口**（只给 scripts/test-forge-installer-ps1.sh 用），不接受任意值：
  日常安装请**不要**传 -Platform，让安装器按当前宿主判定；要装别的平台请去那台机器上用对应的安装器。"
        }
        return $PlatformOverride
    }

    if (-not $HostFacts.IsWindows) {
        Fail-Forge "这个安装器是 **Windows 专用**的（install-forge.ps1），当前宿主是 $($HostFacts.OsName)/$($HostFacts.RawArch)。
  Windows 的安装布局（版本目录 + current 指针 + bin\forge.cmd 垫片）在别的系统上没有对应物，
  硬装出来的东西不会有任何东西去读它。两条出路：
    ① macOS / Linux：用同一个插件目录里的 install-forge.sh（或 manager 上的 install.sh）；
    ② 只是想在这台机器上试一下安装流程：本仓库的 scripts/test-forge-installer-ps1.sh 会用
       -Platform 显式指定产物、在沙箱目录里跑完整条链路（这正是那个参数存在的唯一理由）。"
    }

    switch ($HostFacts.Arch) {
        'x86_64' { return 'windows-x86_64' }
        'arm64' {
            # 不"顺手装个 x64 版（反正在 arm64 Windows 上能靠模拟跑）"：那是一次没人批准的
            # 降级，而且它会一路装到底、什么都不响。诚实的说法是"缺一个构建目标"。
            Fail-Forge "Windows on ARM（arm64）目前没有 forge CLI 产物：CI 只出 windows-x86_64
  （docs/design/34 §4.1/§4.3）。这一条属于**缺一个构建目标**（补一个 CI target 就能解决），
  跟"这个系统压根没支持过"不是同一件事——两条路的下一步动作完全不同。
  🔴 **2026-09-14 定案：不自动退而装 x64**，保持硬失败。理由：那是一次**降级安装**，
  而"装上了但跑在模拟层里"与"真的支持"在用户那边没有区别——他会以为这台机器已经支持，
  直到某个只在 arm64 原生下才暴露的行为出现（进程/文件语义都要过模拟层）。诚实的说法就是
  "缺一个构建目标"，等 CI 补上 `aarch64-pc-windows-msvc` 再放行。"
        }
        'x86' {
            Fail-Forge "32 位 Windows 没有 forge CLI 产物（CI 只出 x86_64 与 arm64）。
  如果你在 64 位 Windows 上看到这一条，多半是用了 32 位的 PowerShell（%PROCESSOR_ARCHITECTURE%
  报的是当前进程的架构）：改用 64 位的 PowerShell 重来。"
        }
        default {
            Fail-Forge "Windows/$($HostFacts.RawArch)：这个架构没有构建目标，也从未在 CI 里构建过。
  ⇒ 先定"要不要支持这个架构"，再谈加构建机——与"缺一个已有的构建目标"不是同一件事。"
        }
    }
}

# ── 步骤 2：manager 地址（发现 + 政策）────────────────────────────────────────────
# 政策与 forge_validate_manager_url 逐条一致，**没有开关**：
#   https                          放行
#   http + 127.0.0.1 / localhost   放行 + 警告（文档明写的本地测试豁免）
#   其余任何明文 http              响亮报错
# 这条链路会把下载来的东西变成 PATH 上的可执行文件，而且以后每次 `forge update` 都沿同一个
# 地址继续拿 ⇒ 明文意味着任何一跳都能换包而**没有任何地方会响**。自建 manager 的出路是给
# 那台机器配 https（内部 CA 也算），不是在这里加一个"我确认"的开关。
function Assert-ForgeManagerUrl {
    param(
        [Parameter(Mandatory)][string]$Url,
        [Parameter(Mandatory)][string]$Where
    )
    if ($Url -match '^https://') { return }
    if ($Url -match '^http://(127\.0\.0\.1|localhost)(:[0-9]+)?(/|$)') {
        Write-ForgeNote "⚠ 明文 http，但地址是本机（${Url}）——按本地开发/自测豁免放行。"
        Write-ForgeNote "  代价：这台机器之后的 forge update 也一直走明文，中途换包不会有任何提示。"
        return
    }
    if ($Url -match '^http://') {
        Fail-Forge "${Where} 给出的 manager 地址是明文 http 且不是本机：${Url}
  安装器会把下载来的东西变成 PATH 上一个可执行文件，之后每次 forge update 都沿同一个地址继续拿。
  明文 http 意味着这条链路任何一跳都能把它换成别的二进制，而**没有任何地方会报警**。
  两条出路：
    ① 给这台 manager 配上 https（内部 CA 签的证书也算）；
    ② 只在本机自测的话，把地址写成 http://127.0.0.1:<端口> 或 http://localhost:<端口>。
  不提供"我确认，继续装"这类开关：这个脚本会被非交互执行（AI/CI 里），任何需要人回话的设计
  要么被绕过、要么把安装变成一次没人看见的静默失败。"
    }
    Fail-Forge "${Where} 里的 manager 地址不是一个 http(s) URL：${Url}"
}

# 路径规范化。**不是洁癖**：macOS 上 `/var` → `/private/var`、企业机器把家目录重定向到别的
# 挂载点（Windows 上则是 8.3 短名、subst 盘、映射的家目录）都会让"字面相等"永远不成立，
# 于是一个本该成立的边界判断整个失效——Rust 侧 `ProjectConfig::discover_with_home` 那条
# 注释记的就是这个（家目录不 canonicalize，原 bug 原样复现）。bash 那侧对应的是
# `cd "$HOME" && pwd -P`。
#
# 🔴 **为什么必须绕"改进程 cwd 再问 .NET"这一圈**：PowerShell **自己不解析**符号链接别名。
#    本机实测：`Set-Location /var/folders` 之后 `(Get-Location).Path` 仍然是 `/var/folders`，
#    `Resolve-Path`、`(Get-Item ...).FullName`、`[IO.Path]::GetFullPath` 也全都一样。
#    而 `$HOME` / `%USERPROFILE%` 里带的往往是别名形式（`/var/...`），进程的 cwd 却是物理
#    形式（`/private/var/...`）⇒ 两边字面不等 ⇒ "到了家目录就停"这条边界**整个失效**，
#    而失效的表现是"把全局配置当成了工程配置"（这个用例真的抓到过一次）。
#    .NET 的 `GetCurrentDirectory` 在 Unix 上就是 `getcwd(2)`，返回的正是物理路径——
#    与 bash 的 `pwd -P` 是同一个动作、同一个理由。Windows 上这一圈是空操作（cwd 是进程内
#    保存的字符串，不会因为进出目录而变化），所以对那边的行为没有影响。
function Get-ForgeCanonicalPath {
    param([Parameter(Mandatory)][string]$Path)
    $full = [System.IO.Path]::GetFullPath($Path)
    if (-not (Test-Path -LiteralPath $full)) { return $full }

    $prev = ''
    try { $prev = [System.IO.Directory]::GetCurrentDirectory() } catch { $prev = '' }
    try {
        # 相对路径在整段里都不会出现（这里进出的是绝对路径），而且无论走哪条分支都会在
        # finally 里把进程 cwd 恢复原样——不在别人背后留下一个被改过的全局状态。
        [System.IO.Directory]::SetCurrentDirectory($full)
        return [System.IO.Directory]::GetCurrentDirectory()
    }
    catch { return $full }
    finally {
        if ($prev) { try { [System.IO.Directory]::SetCurrentDirectory($prev) } catch { } }
    }
}

# 向上找 `.forge/config.toml`，**到用户家目录即停**。语义镜像 config/project.rs 的
# `discover_with_home`，三条一条都不能少（install-forge.sh 的 discover_project_config 记的同一件事）：
#   ① 起点与家目录都用规范化后的路径比较；
#   ② 命中家目录时**先停再看候选** ⇒ `%USERPROFILE%\.forge\config.toml` 本身也不算工程配置
#      （全局配置与工程配置用同一个相对路径、不同的根，混用会把全局配置当工程配置去解析）；
#   ③ 到文件系统根自然终止。
function Find-ForgeProjectConfig {
    param(
        [Parameter(Mandatory)][string]$StartDir,
        [Parameter(Mandatory)][string]$HomeDir
    )
    $homeCanon = Get-ForgeCanonicalPath $HomeDir
    $dir = Get-ForgeCanonicalPath $StartDir
    while ($true) {
        if ($dir -eq $homeCanon) { return $null }
        $candidate = Join-Path (Join-Path $dir '.forge') 'config.toml'
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
        $parent = Split-Path -Parent $dir
        if (-not $parent -or $parent -eq $dir) { return $null }
        $dir = $parent
    }
}

# 只认**顶层、单行**的 manager_url。
# TOML 规定顶层键值必须写在第一个表头之前 ⇒ "顶层"可以机械地实现成"扫到第一个 [ 就停"。
# 宽松的全文匹配一定会抓到 `[run]` 里那个同名键（而且抓到的往往根本不是 URL）。
# 多个匹配一律报错、不"取第一个"——取哪个都是猜（install-forge.sh 的 extract_manager_url 同一条）。
function Get-ForgeManagerUrlFromConfig {
    param([Parameter(Mandatory)][string]$Path)

    $raw = New-Object System.Collections.Generic.List[string]
    foreach ($line in [System.IO.File]::ReadAllLines($Path)) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^#') { continue }
        if ($trimmed -match '^\[') { break }
        if ($trimmed -match '^manager_url\s*=') {
            $value = $trimmed.Substring($trimmed.IndexOf('=') + 1).Trim()
            $raw.Add($value)
        }
    }
    if ($raw.Count -eq 0) {
        Fail-Forge "${Path} 里没有顶层的 manager_url——这个工程的配置不完整，无法确定该连哪台 manager。
  加一行（写在文件最开头、任何 [表] 之前）：  manager_url = `"https://forge.example.com`""
    }
    if ($raw.Count -gt 1) {
        Fail-Forge "${Path} 里顶层出现了 $($raw.Count) 个 manager_url，无法判断该用哪个：
$($raw | ForEach-Object { '    ' + $_ } | Out-String)
  这是配置本身有歧义，删到只剩一条再重试。不替你挑一个。"
    }

    $value = $raw[0]
    # 去掉行尾注释（# 之后），再去掉成对的引号——TOML 的字符串必须带引号。
    $value = ($value -replace '\s+#.*$', '').Trim()
    if ($value -match '^"(.*)"$' -or $value -match "^'(.*)'$") {
        $value = $Matches[1]
    }
    else {
        Fail-Forge "${Path} 里的 manager_url 值必须是带引号的字符串，实际写的是：${value}
  TOML 的字符串要写引号： manager_url = `"https://...`""
    }
    if ([string]::IsNullOrWhiteSpace($value)) {
        Fail-Forge "${Path} 里的 manager_url 是空字符串"
    }
    return $value
}

# 解析出这次要用哪个 manager 地址。优先级：显式参数 → 环境变量 → 当前工程配置。
# 第三条找不到时**列两条出路**而不是猜一个默认值（install-forge.sh 那条报错 的原文照搬，
# 因为"地址猜错"这个失败形态比报错坏得多）。
function Resolve-ForgeManagerUrl {
    param(
        [string]$Explicit,
        [string]$EnvValue,
        [Parameter(Mandatory)][string]$HomeDir,
        # 🔴 **产物内置的默认地址**（只有 web 形态有：产物里那个占位符，由 manager-web 按部署
        #    配置的 `FORGE_PUBLIC_URL` 替换）。它**只能当最后的兜底**，必须排在环境变量与
        #    工程配置**之后**。
        #    ⚠️ 它**绝不能**塞进 `$Explicit`：那样它会先被 return，把下面两支全遮掉。
        #    2026-09-17 reviewer 抓到的正是这件事——web 形态下 `FORGE_MANAGER_URL` 被静默忽略，
        #    而文档（本文件下方帮助文本、docs/design/24 §7.1）与 sh 孪生侧都承诺它能覆盖。
        #    区分"用户显式给的"与"param 默认值"的判据见 Invoke-ForgeInstall 的
        #    `$ManagerUrlWasGiven`。
        [string]$Fallback = ''
    )
    if (-not [string]::IsNullOrWhiteSpace($Explicit)) {
        Assert-ForgeManagerUrl -Url $Explicit -Where '参数 -ManagerUrl'
        return $Explicit
    }
    if (-not [string]::IsNullOrWhiteSpace($EnvValue)) {
        Assert-ForgeManagerUrl -Url $EnvValue -Where '环境变量 FORGE_MANAGER_URL'
        return $EnvValue
    }

    $cwd = Get-ForgeCanonicalPath (Get-Location).Path
    $config = Find-ForgeProjectConfig -StartDir $cwd -HomeDir $HomeDir
    if ($config) {
        $url = Get-ForgeManagerUrlFromConfig -Path $config
        Assert-ForgeManagerUrl -Url $url -Where "工程配置 ${config}"
        return $url
    }
    # 三支都落空 ⇒ 才轮到**产物内置的默认地址**（web 形态）。它仍然要过同一条地址校验：
    # 服务端忘了替换时它还是那个占位符，会在这里响亮失败，不会静默装到别的机器上。
    if (-not [string]::IsNullOrWhiteSpace($Fallback)) {
        Assert-ForgeManagerUrl -Url $Fallback -Where '脚本内置的默认地址（部署这台 manager 的人配置的）'
        return $Fallback
    }
    if (-not $config) {
        Fail-Forge "从 ${cwd} 向上（不含家目录本身）都没找到 .forge/config.toml——这里不是一个 forge 工程，
  也没有给 manager 地址。两种下一步，别混：
    ① 你确实站在某个工程里：先给这个工程建 .forge/config.toml（里面必须有顶层的
       manager_url），再重试；
    ② 你只是想装一个 forge 命令行、不针对某个工程：显式把地址传进来：
       -ManagerUrl https://forge.example.com
       或者设环境变量 FORGE_MANAGER_URL。
  不猜一个默认地址兜底：地址猜错的症状是"构建打到了另一台 manager 上"，比报错难查得多。
  （web 形态的产物会带一个由部署配置填的默认地址；能走到这里说明**它也没有**——
    那通常是部署时漏配了，去看这台 manager 的启动日志。）"
    }
}

# ── 步骤 3：布局 ─────────────────────────────────────────────────────────────────
# 目录路径的**唯一**计算点（install-core.sh 那一侧是 `$PREFIX_DIR/lib/forge/<version>` 与
# `$PREFIX_DIR/bin/forge`）。散落在各处的路径拼接是"两个地方对同一个布局有不同理解"的入口，
# 而这种分歧不会报错——它只会让某一步去操作一个不存在的路径。
#
# `%LOCALAPPDATA%` 用环境变量直接取（设计文档 §4.4 写的就是这个字面量），不用
# [Environment]::GetFolderPath('LocalApplicationData')：两者在 Windows 上等价，但后者在
# 非 Windows 宿主上会解析到 `$HOME/.local/share`（实测），于是"Windows 布局"会悄悄落到一个
# unix 路径里——那正是本文件的测试最不该有的东西。
function Get-ForgeInstallLayout {
    param([Parameter(Mandatory)][string]$Root)
    $rootFull = Get-ForgeCanonicalPath $Root
    return @{
        Root        = $rootFull
        VersionsDir = Join-Path $rootFull 'versions'
        CurrentFile = Join-Path $rootFull 'current'
        BinDir      = Join-Path $rootFull 'bin'
        ShimFile    = Join-Path (Join-Path $rootFull 'bin') 'forge.cmd'
        LockFile    = Join-Path $rootFull '.update.lock'
        ExeName     = 'forge.exe'
    }
}

# ── 步骤 4：跨进程更新锁 ─────────────────────────────────────────────────────────
# 三个入口（安装器、install-core.sh、forge update）可能同时跑。拿不到锁**直接报错退出**，
# 不排队：静默排队会让人以为卡死，而这里的正确动作是人来决定要不要先结束另一次。
# 锁文件内容是 pid，只为**残留判断**用（forge_lock_acquire 的语义）。
function Enter-ForgeInstallLock {
    param([Parameter(Mandatory)][string]$LockFile)

    $dir = Split-Path -Parent $LockFile
    if (-not (Test-Path -LiteralPath $dir)) {
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
    }
    try {
        # CreateNew 等价于 O_CREAT|O_EXCL，是**原子**的"不存在才创建"。
        $stream = [System.IO.File]::Open($LockFile, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
    }
    catch [System.IO.IOException] {
        $stale = ''
        try { $stale = ([System.IO.File]::ReadAllText($LockFile)).Trim() } catch { }
        $stalePid = 0
        $isStale = [int]::TryParse($stale, [ref]$stalePid) -and -not (Get-Process -Id $stalePid -ErrorAction SilentlyContinue)
        if ($isStale) {
            Fail-Forge "锁文件残留（${LockFile}，记录的进程 pid=${stale} 已不存在）——上一次有安装被打断，没来得及清理。
  确认那个 pid 确实不在了之后，手工删掉这个文件再重试：
    Remove-Item -LiteralPath '${LockFile}'
  不自动删：'pid 恰好被别的进程复用'这种情况会被自动清理误伤，而误删的代价是两个安装同时改同一批文件。"
        }
        Fail-Forge "另一次 forge 安装/更新正在进行（pid=$(if ($stale) { $stale } else { '未知' })），本次放弃。等它结束再重试。"
    }

    $writer = New-Object System.IO.StreamWriter($stream)
    $writer.Write("$PID")
    $writer.Flush()
    return @{ Stream = $stream; Writer = $writer; Path = $LockFile; Pid = "$PID" }
}

function Exit-ForgeInstallLock {
    param($Lock)
    if (-not $Lock) { return }
    try { $Lock.Writer.Dispose() } catch { }
    try { $Lock.Stream.Dispose() } catch { }
    # 只删自己拿到的那把锁（内容是本次的 pid），避免把别人的锁删掉。
    try {
        if (([System.IO.File]::ReadAllText($Lock.Path)).Trim() -eq $Lock.Pid) {
            Remove-Item -LiteralPath $Lock.Path -Force -ErrorAction SilentlyContinue
        }
    }
    catch { }
}

# ── 步骤 5：下载（版本号与 sha256 都从响应头读）───────────────────────────────────
# 不先查 latest：少一次往返、少一个 JSON 解析、少一个依赖——"安装"这个动作本身就是要当前最新。
# 用 HttpClient 而不是 Invoke-WebRequest：`-ResponseHeadersVariable` 是 PowerShell 7 才有的，
# 而本文件要能在 Windows 自带的 5.1 上跑；HttpClient 两代都有，并且能显式控制超时。
function Invoke-ForgeDownload {
    param(
        [Parameter(Mandatory)][string]$ManagerUrl,
        [Parameter(Mandatory)][string]$Platform,
        [Parameter(Mandatory)][string]$GzPath
    )

    # PS 5.1 的默认安全协议里可能没有 TLS 1.2（老 .NET 的默认值），加一次是幂等的。
    try {
        $sp = [System.Net.ServicePointManager]::SecurityProtocol
        $sp = $sp -bor [System.Net.SecurityProtocolType]::Tls12
        [System.Net.ServicePointManager]::SecurityProtocol = $sp
    }
    catch { }

    $url = ($ManagerUrl.TrimEnd('/')) + "/v1/client/download/" + $Platform

    # 🔴 **PowerShell 5.1 默认不加载 `System.Net.Http` 程序集**——不补这一步，下面两行
    #    `New-Object System.Net.Http.HttpClient*` 会当场炸：
    #        New-Object : 找不到类型 [System.Net.Http.HttpClientHandler]: 请确认加载了包含该类型的程序集。
    #    而 `install-forge.ps1:1` 的 `#Requires -Version 5.1` 就是设计目标（"零依赖，Windows 自带的
    #    东西就能跑"）⇒ 这条不补，安装器在**每一台真 Windows** 上都走不到下载，而本机测试全绿。
    #
    # 🔴 **真机实测（2026-09-15，gl 宿主机 winTestHost 的 Windows 侧，5.1.26100.9168）**：
    #      · 全新会话里 `"System.Net.Http.HttpClient" -as [type]`        ⇒ `$null`
    #      · `Add-Type -AssemblyName System.Net.Http` 之后               ⇒ 解析得到
    #      · **pwsh 7 上同一个类型直接就有**（`-as [type]` 为真，Add-Type 也照常返回成功）
    #    ⇒ 这也是它为什么能一路潜伏到真机才现形：`scripts/test-forge-installer-ps1.sh` 跑的是
    #      **pwsh**，这条分支在被测引擎上**恒为成立**，结构上测不出来（与 BOM 那条同一个形状）。
    #    ⚠️ 实测扫过本文件用到的**全部 25 个 .NET 类型**：缺的只有 `System.Net.Http` 这一族
    #      （`HttpClient` / `HttpClientHandler` / `HttpCompletionOption` 三个），其余 22 个都解析得到。
    #
    # ⚠️ 放在函数里而不是文件顶层：本文件会被 dot-source / 被构建期拼接，**不允许有任何顶层
    #    可执行语句**（文件头那条硬约束）。用 `-as [type]` 探测是因为它**不抛异常**，
    #    所以"已经加载过"时这一步是纯粹的读操作；`try/catch` 是防"这台机器上真的没有这个程序集"，
    #    那时给出的是"缺依赖"而不是一个 TypeNotFound 堆栈。
    try {
        if ($null -eq ('System.Net.Http.HttpClient' -as [type])) {
            Add-Type -AssemblyName System.Net.Http -ErrorAction Stop
        }
    }
    catch {
        Fail-Forge "这台机器的 PowerShell 里加载不了 System.Net.Http 程序集（当前 $($PSVersionTable.PSVersion)）：
  $($_.Exception.Message)
  forge 的安装器要用它做带响应头读取的 HTTPS 下载（这样版本号与 sha256 才能从响应头拿到）。
  这是 .NET Framework 自带的程序集，正常情况下 `Add-Type -AssemblyName System.Net.Http` 就能加载；
  加载不了说明这台机器的 .NET / PowerShell 安装不完整，请先修好它（或反馈给维护者），
  不要在缺少校验来源的情况下继续安装。"
    }

    $handler = New-Object System.Net.Http.HttpClientHandler
    $client = New-Object System.Net.Http.HttpClient($handler)
    # 总耗时上限（不是速度上限），与 install-core.sh 的 curl `-m 1800` 取同一个宽松值：
    # 卡在一个"看起来像下载失败"的短超时上反而更难排查。
    $client.Timeout = [TimeSpan]::FromMinutes(30)

    $version = ''
    $sha = ''
    $httpCode = 0
    try {
        try {
            # ResponseHeadersRead：先拿到状态行与响应头就返回，body 靠流式落盘，
            # 不把几十 MiB 先读进内存（PS 5.1 的内存里再写一遍是最容易出意外的一种写法）。
            $resp = $client.GetAsync($url, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
        }
        catch [System.Exception] {
            Fail-Forge "下载失败：${url}
  $($_.Exception.Message)
  这一条要能区分三种完全不同的情况，下一步动作也不同：
    ① 域名解析不了 / 连不上 = 这台机器到不了 manager；
    ② 404 = manager 还没有 CLI 分发端点，或 release store 里**还没有这个平台的产物**；
    ③ TLS 证书被拒 = 代理 / 证书链问题。
  如果是自建 manager，确认地址用 -ManagerUrl 传对。"
        }

        try {
            $httpCode = [int]$resp.StatusCode
            if (-not $resp.IsSuccessStatusCode) {
                Fail-Forge "manager 回了 http=${httpCode}：${url}
  ⇒ 404：manager 的版本比这个功能旧（还没有 /v1/client/download 端点），或者这个平台的产物
     还没有发布到 release store 里。两种情况都不是本机的问题。
  ⇒ 429：并发下载数达上限，等几秒重试。
  响应体前几行：$((Get-ForgeResponseExcerpt $resp))"
            }

            $version = Get-ForgeResponseHeader -Response $resp -Name 'X-Forge-Client-Version'
            $sha = Get-ForgeResponseHeader -Response $resp -Name 'X-Forge-Client-Sha256'

            # 🔴 响应头缺失**不是**"少个信息"，是"这份内容根本没有可信来源"。缺头就停，
            #    不要退化成"那就不校验了"——那正是把校验这道防线静默删掉的写法。
            if ([string]::IsNullOrWhiteSpace($version) -or [string]::IsNullOrWhiteSpace($sha)) {
                Fail-Forge "响应头里缺少 X-Forge-Client-Version / X-Forge-Client-Sha256（拿到的：version='${version}' sha256='${sha}'）。
  这说明 ${ManagerUrl} 这台 manager 还不具备 CLI 分发端点（或它前面的某层代理把响应头剥掉了）。
  宁可不装，也不能装一个"以为校验过、其实什么都没校验"的版本。"
            }

            $inStream = $resp.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
            $outStream = [System.IO.File]::Create($GzPath)
            try { $inStream.CopyTo($outStream) }
            finally { $outStream.Dispose(); $inStream.Dispose() }
        }
        finally { $resp.Dispose() }
    }
    finally { $client.Dispose() }

    return @{ Url = $url; HttpCode = $httpCode; Version = $version.Trim(); Sha256 = $sha.Trim().ToLowerInvariant() }
}

# 从响应头取一个值。HttpResponseHeaders 的查找本来就是大小写不敏感的（HTTP 头字段名不区分
# 大小写，manager 写 X-Forge-Client-Sha256，中间层可能回 x-forge-client-sha256）。
function Get-ForgeResponseHeader {
    param(
        [Parameter(Mandatory)]$Response,
        [Parameter(Mandatory)][string]$Name
    )
    $values = $null
    if ($Response.Headers.TryGetValues($Name, [ref]$values)) {
        return @($values)[0]
    }
    # 兜底：本端点把这两个头写在响应头上（client-releases.ts 的 serveClientAsset），
    # 但万一将来有中间层把它挪到 content 头里，这里不至于"看不到"。
    if ($Response.Content -and $Response.Content.Headers.TryGetValues($Name, [ref]$values)) {
        return @($values)[0]
    }
    return ''
}

# 错误响应体只截前几行——manager 的错误体是 JSON `{error, code}`，给用户看的是它说的话，
# 不是几十 KB 的 HTML（404 时前面可能是 SPA 回落页）。
function Get-ForgeResponseExcerpt {
    param([Parameter(Mandatory)]$Response)
    try {
        $text = $Response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        if ($text.Length -gt 400) { $text = $text.Substring(0, 400) + ' …' }
        return $text
    }
    catch { return '(读取响应体失败)' }
}

# ── 步骤 6：校验 ─────────────────────────────────────────────────────────────────
# 比对的是**压缩包本体**的 sha256（manager 记录的也是 .gz 的 hash）。
# 大小写归一：Get-FileHash 返回的是大写十六进制，响应头里可能是任意大小写。
function Assert-ForgeGzSha256 {
    param(
        [Parameter(Mandatory)][string]$GzPath,
        [Parameter(Mandatory)][string]$ExpectedSha256
    )
    $actual = (Get-FileHash -LiteralPath $GzPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $expected = $ExpectedSha256.ToLowerInvariant()
    if ($actual -ne $expected) {
        Fail-Forge "sha256 不匹配，拒绝安装。
    期望（响应头）：${expected}
    实际（本地重算）：${actual}
  这属于"传输被截断 / 被中间层换包 / 文件被单独删过"这一类损坏。不要重试碰运气，也不要有
  "先装上再说"的开关：一旦留一个绕过校验的后门，它会在最不该被绕过的那次被用到。
  已装好的那份**一个字节都没动**（校验在改名之前）。"
    }
    return $actual
}

# gzip 完整性：sha 已经能覆盖它，这里再做一次是为了**报错可读**——损坏的 .gz 如果留到解压
# 那一步，报的是解压器内部的 "unsupported compression method"，会把人导向"manager 是不是坏了"。
#
# 🔴 **不能只靠解压器抛异常**：.NET 的 GzipStream 对**截断**的 .gz 不抛（实测：把一份
#    98890 字节的负载砍掉 40%，它照常返回 58121 字节、不报错）。它的 CRC 与长度校验只在
#    "读到了尾部"时才生效 ⇒ 尾部被截掉时**根本没有校验发生**。所以这里按 `gzip -t` 的原理
#    自己验一次：读 gzip trailer 里的 ISIZE（最后 4 字节，小端，= 解压后长度 mod 2^32），
#    与真正解出来的长度对比。截断 ⇒ 长度对不上 ⇒ 当场失败。
function Assert-ForgeGzIntegrity {
    param(
        [Parameter(Mandatory)][string]$GzPath,
        [Parameter(Mandatory)][string]$ScratchPath   # 解压到哪里（调用方给一个可丢弃的路径）
    )

    $length = (Get-Item -LiteralPath $GzPath).Length
    # 最小合法 .gz = 10 字节头 + 8 字节 trailer（空负载）。比这还短，读 trailer 就是读垃圾。
    if ($length -lt 18) {
        Fail-Forge "gzip 完整性检查没过：${GzPath} 只有 ${length} 字节，连 gzip 的最小长度（18 字节）都不到
  ⇒ 拿到的不是一份完整的压缩包。已装好的那份没有被改动。"
    }

    $tail = New-Object byte[] 8
    $fs = [System.IO.File]::OpenRead($GzPath)
    try {
        $fs.Seek(-8, [System.IO.SeekOrigin]::End) | Out-Null
        $read = 0
        while ($read -lt 8) {
            $n = $fs.Read($tail, $read, 8 - $read)
            if ($n -le 0) { break }
            $read += $n
        }
    }
    finally { $fs.Dispose() }
    $isize = [System.BitConverter]::ToUInt32($tail, 4)

    try {
        $in = [System.IO.File]::OpenRead($GzPath)
        $gz = New-Object System.IO.Compression.GzipStream($in, [System.IO.Compression.CompressionMode]::Decompress)
        $out = [System.IO.File]::Create($ScratchPath)
        try { $gz.CopyTo($out, 81920) }
        finally { $out.Dispose(); $gz.Dispose(); $in.Dispose() }
    }
    catch {
        Remove-Item -LiteralPath $ScratchPath -Force -ErrorAction SilentlyContinue
        Fail-Forge "gzip 完整性检查没过：解压 ${GzPath} 失败。
  解压器的原始报错：$($_.Exception.Message)
  ⇒ 包在传输之后被改坏了（或者 manager 那边的产物本身就是坏的）。已装好的那份没有被改动。"
    }

    $actualLen = (Get-Item -LiteralPath $ScratchPath).Length
    $mod = $actualLen % 4294967296
    if ($mod -ne $isize) {
        Remove-Item -LiteralPath $ScratchPath -Force -ErrorAction SilentlyContinue
        Fail-Forge "gzip 完整性检查没过：**压缩包被截断了**。
  trailer 里记录的原始长度（ISIZE）：${isize}
  实际解压出来的长度：            ${actualLen}
  ⇒ 下载到的字节不完整（.NET 的解压器对这种截断**不报错**，所以必须自己比长度）。
  已装好的那份没有被改动，直接重试即可。"
    }
    return @{ Isize = $isize; Length = $actualLen }
}

# ── 步骤 7：新二进制自检 ─────────────────────────────────────────────────────────
# 🔴 必须在"停旧 daemon / 改任何东西"之前完成：还没确认新的能跑就把旧的停了，是拿一次可用
#    的安装去赌一次不可用的安装。
# 用 System.Diagnostics.Process 而不是 `& $exe`：PowerShell 的流语义（native 命令写 stderr
# 在 $ErrorActionPreference='Stop' 下会变成异常、退出码藏在 $LASTEXITCODE 里）在这里只会
# 制造噪音，而这几样恰好都是判据本身。
function Assert-ForgeBinarySelfTest {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string]$ExpectedVersion
    )

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = '--version'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = $null
    $stdout = ''
    $stderr = ''
    try {
        $proc = [System.Diagnostics.Process]::Start($psi)
        $stdout = $proc.StandardOutput.ReadToEnd()
        $stderr = $proc.StandardError.ReadToEnd()
        if (-not $proc.WaitForExit(30000)) {
            try { $proc.Kill() } catch { }
            Fail-Forge "新二进制自检超时（30s 没有退出）：${ExePath}
  旧版本没有被改动，现在就能正常用。"
        }
    }
    catch {
        Fail-Forge "新二进制自检失败：连启动都没成功。
  原始报错：$($_.Exception.Message)
  旧版本没有被改动，现在就能正常用。这次下载的内容 sha256 是对得上的，所以问题在架构/系统
  不匹配（比如在一台 arm64 机器上装了 x64 包）或二进制本身不是可执行文件，不在传输。"
    }

    $out = (($stdout + $stderr) -replace "`r", '').Trim()
    if ($proc.ExitCode -ne 0) {
        Fail-Forge "新二进制自检失败：--version 退出码 $($proc.ExitCode)。
  输出：$(if ($out) { $out } else { '（无输出）' })
  旧版本没有被改动，现在就能正常用。"
    }

    # 版本号对不上只是**警告**：--version 打印的是 build.rs 注入的原始值（可能是 `v0.9.6`，
    # 也可能是 `0.1.0-unknown` 这种开发兜底），而响应头里是规范化过的 `0.9.6`。
    $expectV = $ExpectedVersion -replace '^v', ''
    if ($out -notmatch [regex]::Escape($expectV)) {
        Write-ForgeNote "⚠ 自检通过，但 --version 打印的是「${out}」，与响应头版本 ${ExpectedVersion} 字面不符（不影响使用，记录下来供排查）"
    }
    Write-ForgeNote "✓ 新二进制可执行：${out}"
    return $out
}

# ── 步骤 8：停旧 daemon，并**等它真的退出** ──────────────────────────────────────
# 只信 `forge daemon stop` 的回执是不够的：daemon 侧是先交出响应、**之后才**发关闭信号，
# 而进程真正退出是另一个 task——"收到 stop 的响应"与"进程已退出"之间没有强保证。
#
# 判据来源是 `forge daemon status` 的**输出文本**（`● daemon 运行中…` / `○ daemon 未运行`），
# ⚠️ **绝不能用退出码**：`status` 对"在跑"和"没在跑"都返回 Success，拿退出码判会永远得出
#    "已经停了"的结论，是一次完美的假通过（forge_stop_daemon_and_wait 记的就是这一条）。
# ⚠️ 两种都没匹配上一律按**还没停**处理（fail-safe），绝不按"已停"处理——措辞改了最坏结果
#    是这次更新放弃，不是把一个没退出的 daemon 的文件换掉。
function Exit-ForgeDaemonAndWait {
    param(
        [Parameter(Mandatory)]$HostFacts,
        [Parameter(Mandatory)][string]$ShimPath,
        [int]$TimeoutSeconds = 30
    )

    $shimDir = Split-Path -Parent $ShimPath
    if (-not $HostFacts.IsWindows) {
        # 本步骤在 Windows 上是"跑 bin\forge.cmd"，非 Windows 宿主上没有 cmd.exe。
        Write-ForgeNote "⚠ 本机跳过：停旧 daemon（原因：本机不是 Windows，bin\forge.cmd 在这里执行不了。
  这一步要验的是 exe 锁定与 cmd 垫片的语义，属于 docs/design/34 §5.2 里"只有真 Windows 能验"的部分）。"
        return
    }
    if (-not (Test-Path -LiteralPath $ShimPath -PathType Leaf)) {
        Write-ForgeNote "（本机没有装过 forge 的垫片，没有旧 daemon 要停）"
        return
    }

    Write-ForgeNote "停掉旧 daemon（覆盖指针后旧 daemon 不会自己换版本，而且它完全不检测版本）..."
    try { & $ShimPath daemon stop *> $null } catch { }
    $waited = 0
    $last = ''
    while ($waited -lt $TimeoutSeconds) {
        try { $last = ((& $ShimPath daemon status *>&1 | Select-Object -First 1) | Out-String).Trim() } catch { $last = '' }
        if ($last -match '未运行') { Write-ForgeNote "✓ 旧 daemon 已退出"; return }
        Start-Sleep -Seconds 1
        $waited += 1
    }
    Fail-Forge "等了 ${TimeoutSeconds}s，旧 daemon 仍然没能确认退出（最后一次 status 输出：「$(if ($last) { $last } else { '（空）' })」）。
  本次安装**中止**：指针没换、exe 没换，当前已装的 forge 保持原样可用。
  请自己确认那个 daemon 进程（必要时结束它）之后重试。不给"跳过等待继续替换"的开关：
  那样只是把这次安装变成一次没人知道的半成功。"
}

# ── 步骤 9：原子落文件与原子换指针 ───────────────────────────────────────────────
# 与 forge_atomic_install_file / forge_switch_symlink 同一条纪律：**先落同目录临时文件、确认好了再改名**，绝不直接
# 写最终路径。同目录是前提——rename(2) 的原子性只在同一卷内成立。
function Set-ForgeCurrentPointer {
    param(
        [Parameter(Mandatory)][string]$CurrentFile,
        [Parameter(Mandatory)][string]$Version
    )
    $dir = Split-Path -Parent $CurrentFile
    if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $tmp = Join-Path $dir ('current.tmp.' + [Guid]::NewGuid().ToString('N').Substring(0, 8))

    # 指针文件**不带尾部换行、不带 BOM**：`bin\forge.cmd` 用 `set /p VAR=<current` 读它，
    # 行尾的 CR 会被一起读进去 ⇒ 版本号变成 "9.9.9`r" ⇒ 拼出来的 exe 路径带一个不可见的
    # 回车 ⇒ 现象是"装好了却调不到"（而 current 里"看着"就是对的）。BOM 同理。
    [System.IO.File]::WriteAllText($tmp, $Version, (New-Object System.Text.UTF8Encoding($false)))

    try {
        # 同目录内的改名：NTFS 上是一次目录项替换（MOVEFILE_REPLACE_EXISTING），不会出现
        # "先删后建"的中间态。这正是"用一个几字节的元数据文件当版本指针"能成立的全部理由。
        Move-Item -LiteralPath $tmp -Destination $CurrentFile -Force -ErrorAction Stop
    }
    catch {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        Fail-Forge "换 current 指针失败：${tmp} → ${CurrentFile}
  原始报错：$($_.Exception.Message)
  当前已装的 forge 保持原样可用（exe 没动、旧指针还在）。"
    }

    # 回读校验：判据是**事实**，不是"Move-Item 返回了成功"。这一条与 install-core.sh 里
    # 软链切换后的 readlink 回读是同一条纪律——命令返回成功而内容不是你以为的那个，
    # 是这类原子操作最典型的失效形态。
    $got = ''
    try { $got = [System.IO.File]::ReadAllText($CurrentFile) } catch { }
    if ($got -ne $Version) {
        Fail-Forge "指针切换后回读不一致：期望「${Version}」，实际「$(if ($got) { $got } else { '（空/读不到）' })」
  立刻停在这里，不要继续往下走。"
    }
    return $got
}

# ── 步骤 10：bin\forge.cmd 垫片 ──────────────────────────────────────────────────
# 这个文件的内容**与版本无关**，所以它永不随升级变化 ⇒ 不会被"正在运行"挡住（cmd.exe 读
# .cmd 是读进内存后执行，不持有独占锁），也因此不必在升级时重写它。这里只在它不存在时写。
#
# 【为什么要有这一层进程】`forge` 这个命令名必须落在 PATH 上的一个**固定路径**里，而真正的
# 可执行文件按版本放在不同的目录里。三条候选中选了垫片：
#   ① 版本目录直接进 PATH：每次升级都要改用户 PATH，而 PATH 改动对**已经开着的**终端无效、
#      也没有可靠的方式广播出去 ⇒ 用户的体感是"升级了，但一半窗口还是旧版本"，且不响。
#   ② 目录 junction 指到当前版本：切换必须"删旧链接 + 建新链接"两步，中间有一个**谁都不
#      指向的窗口**——正是 install-core.sh 拒绝 `ln -sfn` 的同一个理由（只不过这里连一次
#      性的原子替换都做不到：Windows 没有"原子替换一个 junction"的原语）。
#   ③ 垫片（本方案）：垫片是固定内容的小文件，版本信息在 `current` 里；换版本只改 current。
# 代价是每次调用多一层 cmd.exe（约十几毫秒，且它不解析参数、只是原样转发）。对"构建一次
# 跑几十分钟"的用法可以忽略；对高频短命令有影响时，替代路径是直接调
# `%LOCALAPPDATA%\Programs\forge\versions\<版本>\forge.exe`。
#
# ⚠️ 垫片文件内容一律 **ASCII**：cmd.exe 按系统 OEM 代码页读 .cmd，UTF-8 的中文会变成乱码
#    ——而乱码的错误提示比英文提示更糟（它会让人以为安装器坏了）。中文说明留在本文件里。
function Write-ForgeShim {
    param([Parameter(Mandatory)][string]$ShimFile)

    $dir = Split-Path -Parent $ShimFile
    if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }

    $lines = @(
        '@echo off'
        'rem forge CLI shim (install-forge.ps1). Fixed content: it never changes with a version,'
        'rem so an upgrade never has to touch this file. Version comes from ..\current.'
        'setlocal'
        'for %%I in ("%~dp0..") do set "FORGE_ROOT=%%~fI"'
        'if not exist "%FORGE_ROOT%\current" ('
        '  echo forge: version pointer not found: "%FORGE_ROOT%\current" 1>&2'
        '  echo forge: the install looks broken; re-run the installer. 1>&2'
        '  exit /b 1'
        ')'
        'set "FORGE_VERSION="'
        'set /p FORGE_VERSION=<"%FORGE_ROOT%\current"'
        'if not defined FORGE_VERSION ('
        '  echo forge: version pointer is empty: "%FORGE_ROOT%\current" 1>&2'
        '  exit /b 1'
        ')'
        'set "FORGE_EXE=%FORGE_ROOT%\versions\%FORGE_VERSION%\forge.exe"'
        'if not exist "%FORGE_EXE%" ('
        '  echo forge: pointer says %FORGE_VERSION% but "%FORGE_EXE%" is missing. 1>&2'
        '  echo forge: re-run the installer. 1>&2'
        '  exit /b 1'
        ')'
        'rem %* forwards the argument text verbatim; exit /b forwards the exit code.'
        '"%FORGE_EXE%" %*'
        'exit /b %ERRORLEVEL%'
    )
    # 必须是 CRLF：cmd.exe 对 LF-only 的 .cmd 有已知的解析问题（跳行、把下一行接到当前行）。
    $content = (($lines -join "`r`n") + "`r`n")

    if (Test-Path -LiteralPath $ShimFile -PathType Leaf) {
        $existing = ''
        try { $existing = [System.IO.File]::ReadAllText($ShimFile) } catch { }
        if ($existing -ceq $content) {
            Write-ForgeNote "（垫片内容已是最新，未改动：$(Split-Path -Leaf $ShimFile)）"
            return
        }
        Write-ForgeNote "⚠ 垫片内容与当前版本不一致，重写它（旧内容行数 $(($existing -split "`r?`n").Count)，新内容 $($lines.Count) 行）"
    }

    $tmp = Join-Path $dir ('forge.cmd.tmp.' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    [System.IO.File]::WriteAllText($tmp, $content, (New-Object System.Text.UTF8Encoding($false)))
    try { Move-Item -LiteralPath $tmp -Destination $ShimFile -Force -ErrorAction Stop }
    catch {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        Fail-Forge "写垫片失败：${ShimFile}
  原始报错：$($_.Exception.Message)"
    }
    Write-ForgeNote "✓ 垫片就绪：${ShimFile}（内容固定，不随版本变化）"
    return $content
}

# ── 步骤 11：写 provenance（供 forge update 读）───────────────────────────────────
# 只写 24 号 §九.1 那两个字段，**不多加任何东西**：Rust 侧一旦按 deny_unknown_fields 解析，
# 多一个字段就是一次静默的解析失败——而"读不到来源文件"和"这个文件是坏的"在用户眼里是
# 同一个现象。要加字段，两边同一次改。
# 路径：`%USERPROFILE%\.forge\install-source.toml`。用 [Environment]::GetFolderPath 取家目录，
# **不用 $env:USERPROFILE**：Rust 侧 `dirs::home_dir()` 在 Windows 上走的是
# SHGetKnownFolderPath(FOLDERID_Profile)，环境变量改不动它（config/global.rs 记过同一件事）
# ——安装器与 update 必须解析到**同一个文件**，而"两个实现各自认为家目录在哪"这种分歧不会
# 报错，只会表现为"forge update 说找不到安装来源"。
function Get-ForgeHomeDir {
    # ⚠️ 局部变量不能叫 `$home`：PowerShell 变量名大小写不敏感，`$HOME` 是只读自动变量
    #    （Unix 上装的是家目录），赋值当场报 "Cannot overwrite variable HOME because it is
    #    read-only"。同一条坑在 `Get-ForgeHostFacts` 里的 `$isWindows` 上已经踩过一次——
    #    要小心的是**它不总是致命的**：这两处的报错都是非终止性的，赋值失败之后代码会继续
    #    往下跑，并且靠那个自动变量恰好把答案兜对，看起来完全正常。
    $userHome = ''
    try { $userHome = [System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::UserProfile) } catch { }
    if ([string]::IsNullOrWhiteSpace($userHome)) { $userHome = $env:USERPROFILE }
    if ([string]::IsNullOrWhiteSpace($userHome)) {
        Fail-Forge "定位用户主目录失败（GetFolderPath(UserProfile) 与 %USERPROFILE% 都拿不到）。
  安装器要知道把来源文件记到哪，这一步不能猜。"
    }
    return $userHome
}

function Set-ForgeInstallSource {
    param(
        [Parameter(Mandatory)][string]$HomeDir,
        [Parameter(Mandatory)][string]$ManagerUrl
    )
    $dir = Join-Path $HomeDir '.forge'
    if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $file = Join-Path $dir 'install-source.toml'
    $tmp = Join-Path $dir ('install-source.toml.tmp.' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    # 行尾用 **LF**，与 install-core.sh 写出来的字节逐字一致（`cat > tmp <<EOF` 那一段）。
    # TOML 解析对 CRLF 也接受，所以这不是正确性问题——但"两个安装器给同一个文件写出不同
    # 的字节"是一条没有任何好处的漂移面，而两边的对拍（本仓库的测试）正是靠字节相等成立。
    # ⚠️ 垫片 `forge.cmd` 反过来**必须** CRLF：那是给 cmd.exe 读的，不是数据文件。
    $content = "manager_url = `"${ManagerUrl}`"`nchannel = `"stable`"`n"
    # 显式 UTF-8（无 BOM）：PS 5.1 的 Set-Content 默认写 ANSI，而 Rust 侧按 UTF-8 解析。
    # 值恰好都是 ASCII 时两种写法都读得出来，所以这个坑**平时不响**，换一个带中文/日文的
    # 地址或用户名进了路径才会发作——不如一开始就写死编码。
    [System.IO.File]::WriteAllText($tmp, $content, (New-Object System.Text.UTF8Encoding($false)))
    try { Move-Item -LiteralPath $tmp -Destination $file -Force -ErrorAction Stop }
    catch {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        # 非致命：装好的 forge 照常能用，只是以后 forge update 需要显式传地址。
        Write-ForgeNote "⚠ 写 ${file} 失败：$($_.Exception.Message)（forge update 之后需要显式传 manager 地址）"
        return $false
    }
    Write-ForgeNote "✓ 已记录安装来源：${file}（manager_url=${ManagerUrl}，channel=stable）"
    return $true
}

# ── 步骤 12：把 bin 加进用户 PATH ────────────────────────────────────────────────
# 只改**用户级** PATH，不动系统级（那需要管理员，而且会影响这台机器上的所有人）。
# 失败不致命：安装本身已经成功了，只是要手工加一下——与 install-core.sh 只提示不替用户改
# shell 配置是同一个取舍（静默改别人的环境很讨厌，改错了比不改更难查），差别只是 Windows
# 上用户级 PATH 是一个可以安全追加的地方。
function Add-ForgeBinToUserPath {
    param(
        [Parameter(Mandatory)]$HostFacts,
        [Parameter(Mandatory)][string]$BinDir
    )
    if (-not $HostFacts.IsWindows) {
        # 🔴 必须**显式跳过并说明**，不能"试着调一下看会不会报错"：在非 Windows 上
        #    [Environment]::SetEnvironmentVariable(...,'User') **不报错、什么都不做**（实测）。
        #    那种静默无操作会让测试以为这一步验过了，而它一次都没执行过。
        Write-ForgeNote "⚠ 本机跳过：把 $(Split-Path -Leaf $BinDir) 加进用户 PATH（原因：本机不是 Windows。
  它写的是 Windows 注册表里的用户环境块，非 Windows 宿主上这一步没有对应物；
  只有真 Windows 能验，见 docs/design/34 §5.2 第 9 项）。"
        return
    }

    try {
        $current = [System.Environment]::GetEnvironmentVariable('Path', 'User')
        if ($null -eq $current) { $current = '' }
        $entries = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
        $target = $BinDir.TrimEnd('\')
        $already = $false
        foreach ($e in $entries) {
            if ($e.TrimEnd('\').Equals($target, [System.StringComparison]::OrdinalIgnoreCase)) { $already = $true; break }
        }
        if ($already) {
            Write-ForgeNote "✓ 用户 PATH 里已经有 ${BinDir}（未改动）"
            return
        }
        $new = (($entries + $target) -join ';')
        [System.Environment]::SetEnvironmentVariable('Path', $new, 'User')
        # 回读校验：写"成功"而实际上没生效（权限、被组策略锁定、PATH 超长被截断）是这类
        # 注册表操作的典型失效形态，而它的现象与"本来就装好了"完全一样。
        $back = [System.Environment]::GetEnvironmentVariable('Path', 'User')
        if ($back -notlike "*$target*") {
            Write-ForgeNote "⚠ 写了用户 PATH 但回读不到 ${BinDir}——手工加一下：`$env:Path = `"$BinDir;`$env:Path`"（当前会话）"
            return
        }
        Write-ForgeNote "✓ 已把 ${BinDir} 追加到用户 PATH（对**新开的**终端生效；已经开着的终端要重开或手工 export）"
    }
    catch {
        Write-ForgeNote "⚠ 写用户 PATH 失败：$($_.Exception.Message)
  安装本身没有受影响，手工把 ${BinDir} 加进 PATH 即可。"
    }
}

# ── 主流程 ───────────────────────────────────────────────────────────────────────
# 顺序即安全边界（与 install-core.sh 逐条对齐）：**校验在动任何东西之前**，
# **自检在停 daemon 之前**，**所有改名在 daemon 真的退干净之后**。
function Invoke-ForgeInstall {
    param(
        [string]$ManagerUrl,
        # 🔴 **调用方（入口）必须显式告诉这里**：上面那个值是【用户给的】还是【param 默认值】。
        #    两者光看 `$ManagerUrl` 分不出来（默认值也会把值填满），而它们必须走**不同的分支**：
        #    用户给的是"显式地址"（最高优先），param 默认值只能当**最后的兜底**。
        #    漏掉这个区分的后果是实测过的（2026-09-17 reviewer 抓到）：web 形态下
        #    `FORGE_MANAGER_URL` 被**静默忽略**——参数恒非空 ⇒ 环境变量与工程配置两支都走不到，
        #    而文档与 sh 孪生侧（`${FORGE_MANAGER_URL:-默认}`）都承诺它能覆盖。
        #    ⚠️ 判据必须是 `$PSBoundParameters.ContainsKey('ManagerUrl')`：**默认值不进那个字典**
        #       （pwsh 7.3.3 实测：不传时 False、显式传时 True）。用"值是不是空"当判据区分不了。
        [bool]$ManagerUrlWasGiven = $false,
        [string]$Platform
    )

    $hostFacts = Get-ForgeHostFacts
    Write-ForgeNote "forge 安装器（Windows）——宿主 $($hostFacts.OsName)/$($hostFacts.RawArch)，PowerShell $($PSVersionTable.PSVersion)"

    # ① 平台闸门（在下载之前：一个没有产物的平台去请求只会得到一个 404，而 404 的
    #    "没有产物"和"manager 太旧"是两件事，在这里判能给出准确得多的说法）。
    #
    # ⚠️ **顺序与两个 bash 入口不同，这是有意的**：install-forge.sh 与 install-sh.entry.sh
    #    都是"先校验 manager 地址的 scheme、再做平台识别"（两边都是 forge_validate_manager_url
    #    排在 forge_detect_platform 之前）。
    #    那两份是**通用**脚本（在 macOS 上跑就装 macOS 的包），平台识别只决定"要哪一份产物"；
    #    而本文件是 Windows **专用**的，"这台机器是不是 Windows"是它的**身份前提**，不是
    #    一个可以后置的选路问题——后置的后果是：一个在 macOS 上误跑它、又恰好不在任何
    #    forge 工程里的人，会先看到"没找到 .forge/config.toml"（照着提示补上地址之后才被告知
    #    "这是 Windows 安装器"），白跑一轮。**校验的语义一条都没变**（同一条 scheme 政策、
    #    同一条缺头即停），变的只是"先说哪一句"。
    $releasePlatform = Resolve-ForgeReleasePlatform -HostFacts $hostFacts -PlatformOverride $Platform

    # ② manager 地址（含 scheme 政策）。
    $homeDir = Get-ForgeHomeDir
    # 用户显式给的走 `-Explicit`（最高优先）；同一个值若是 param 默认值，则只能走 `-Fallback`（最后兜底）。
    $explicitUrl = if ($ManagerUrlWasGiven) { $ManagerUrl } else { '' }
    $managerUrl = Resolve-ForgeManagerUrl -Explicit $explicitUrl -EnvValue $env:FORGE_MANAGER_URL -HomeDir $homeDir -Fallback $ManagerUrl
    Write-ForgeNote "从 ${managerUrl} 安装 forge（平台 ${releasePlatform}）"

    # ③ 安装根目录。
    $root = $env:LOCALAPPDATA
    if ([string]::IsNullOrWhiteSpace($root)) {
        Fail-Forge "环境变量 LOCALAPPDATA 是空的——安装布局是 %LOCALAPPDATA%\Programs\forge，没它就不知道该装到哪。
  正常 Windows 上它总是有值；拿不到时安装器不猜（猜错的表现是"装到了一个没人会去读的地方"）。"
    }
    $layout = Get-ForgeInstallLayout -Root (Join-Path (Join-Path $root 'Programs') 'forge')
    Write-ForgeNote "安装根目录：$($layout.Root)"

    # ④ 更新锁 + 临时目录（一切退出的路径都要清理）。
    $lock = $null
    $tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ('forge-install-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    $gzPath = $null
    # ⑩ 里那个"落在版本目录里的临时 exe"在这里先声明：自检/等 daemon 都可能失败，
    # 而那些路径是 `Fail-Forge`（直接 exit）——**只有 finally 能保证清理**。
    # ⚠️ 原注写「install-core.sh 那边同样会留下这个临时文件（`forge_selftest_binary` 里 forge_die
    #    之后 `rm -f "$bin_tmp"` 不会执行）」——**该描述已过期，不要再照它推断 unix 侧的行为**：
    #    那边现在先把新二进制落 `staging/<版本>/`，自检失败时由 `forge_selftest_binary` 清掉整只
    #    staging 目录（守卫不放行时会在文案里说明"没有被删"），不会在版本目录里留半截 exe。
    #    这里仍然比它多做一步，是 **PowerShell 侧自己的形态**（`Fail-Forge` 直接 exit，只有 finally
    #    能保证清理），与 unix 侧现在做什么无关——不要因为上面那条过期了就把这段 finally 删掉。
    $tempExe = ''
    $exeCommitted = $false
    try {
        $lock = Enter-ForgeInstallLock -LockFile $layout.LockFile
        $null = New-Item -ItemType Directory -Force -Path $tempDir

        # ⑤ 下载。
        $gzPath = Join-Path $tempDir 'forge-client.gz'
        $meta = Invoke-ForgeDownload -ManagerUrl $managerUrl -Platform $releasePlatform -GzPath $gzPath
        Write-ForgeNote "← $($meta.Url)  http=$($meta.HttpCode)  版本 $($meta.Version)  压缩包 sha256 $($meta.Sha256)"

        # ⑥ 校验（含 gzip 完整性）。到这一步为止**没有碰过任何已装好的文件**。
        $null = Assert-ForgeGzSha256 -GzPath $gzPath -ExpectedSha256 $meta.Sha256
        $scratch = Join-Path $tempDir 'integrity-check.bin'
        $null = Assert-ForgeGzIntegrity -GzPath $gzPath -ScratchPath $scratch
        Remove-Item -LiteralPath $scratch -Force -ErrorAction SilentlyContinue
        Write-ForgeNote "✓ sha256 与 gzip 完整性校验通过"

        # ⑦ 解压到**目标所在目录**的临时文件里（同卷 ⇒ 后面的改名才是原子的）。
        $versionDir = Join-Path $layout.VersionsDir $meta.Version
        $null = New-Item -ItemType Directory -Force -Path $versionDir
        $exePath = Join-Path $versionDir $layout.ExeName
        # 临时名**必须以 .exe 结尾**：Windows 上 PowerShell 不会去执行一个扩展名不认识的文件
        # （`& foo.tmp` 会报"不是可识别的命令"），自检那一步就会变成一条与真实原因无关的失败。
        $tempExe = Join-Path $versionDir ('forge.tmp-' + [Guid]::NewGuid().ToString('N').Substring(0, 8) + '.exe')
        try {
            $in = [System.IO.File]::OpenRead($gzPath)
            $gz = New-Object System.IO.Compression.GzipStream($in, [System.IO.Compression.CompressionMode]::Decompress)
            $out = [System.IO.File]::Create($tempExe)
            try { $gz.CopyTo($out, 81920) }
            finally { $out.Dispose(); $gz.Dispose(); $in.Dispose() }
        }
        catch {
            Remove-Item -LiteralPath $tempExe -Force -ErrorAction SilentlyContinue
            Fail-Forge "解压失败：${gzPath}（已清理临时文件，未对现有安装做任何改动）
  原始报错：$($_.Exception.Message)"
        }
        if (-not $hostFacts.IsWindows) {
            # Windows 上"能不能执行"由 .exe 后缀决定，没有权限位这一层；非 Windows 宿主
            # （只有测试会走到这里）需要一个可执行位才能跑自检。
            & chmod +x $tempExe 2>$null
        }

        # ⑧ 自检（在停 daemon 之前）。
        $null = Assert-ForgeBinarySelfTest -ExePath $tempExe -ExpectedVersion $meta.Version

        # ⑨ 停旧 daemon 并等它真的退出（改名必须在它退干净之后）。
        $null = Exit-ForgeDaemonAndWait -HostFacts $hostFacts -ShimPath $layout.ShimFile

        # ⑩ 落 exe（原子改名）。
        # 🔴 同版本同内容时**不碰那个文件**：它可能正被一个在跑的 forge 进程锁着，而换一个
        #    字节相同的文件本来就没有意义。这条判断也让"重复跑一次安装器"变成一个安全动作。
        $tempSha = (Get-FileHash -LiteralPath $tempExe -Algorithm SHA256).Hash.ToLowerInvariant()
        $existingSha = ''
        if (Test-Path -LiteralPath $exePath -PathType Leaf) {
            $existingSha = (Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash.ToLowerInvariant()
        }
        if ($existingSha -eq $tempSha) {
            Remove-Item -LiteralPath $tempExe -Force -ErrorAction SilentlyContinue
            Write-ForgeNote "✓ $($meta.Version) 的 exe 已经在位且内容逐字节相同——未改动它（可能正在运行的那个文件的锁会挡住改名）"
        }
        else {
            try { Move-Item -LiteralPath $tempExe -Destination $exePath -Force -ErrorAction Stop }
            catch {
                Remove-Item -LiteralPath $tempExe -Force -ErrorAction SilentlyContinue
                Fail-Forge "落 exe 失败：${tempExe} → ${exePath}
  原始报错：$($_.Exception.Message)
  最常见的原因是**这个版本正在被运行**（Windows 不允许覆盖/改名一个正在运行的 exe）。
  关掉正在跑的 forge（含后台 daemon）之后重试；当前指针没有被改动，现在能用的还是原来那个版本。"
            }
        }
        # 到这里临时 exe 的使命结束了（已经改名到最终名，或者同内容被丢弃）。
        # 后面几步失败时 finally 不该再去删它——那时候它可能已经**是**正在被用的那个文件。
        $exeCommitted = $true

        # ⑪ 换指针（只改 current 这一个几字节的文件）+ 垫片。
        $null = Set-ForgeCurrentPointer -CurrentFile $layout.CurrentFile -Version $meta.Version
        $null = Write-ForgeShim -ShimFile $layout.ShimFile

        # ⑫ 记录来源 + PATH。
        $null = Set-ForgeInstallSource -HomeDir $homeDir -ManagerUrl $managerUrl
        Add-ForgeBinToUserPath -HostFacts $hostFacts -BinDir $layout.BinDir

        Write-ForgeNote ""
        Write-ForgeNote "✅ forge v$($meta.Version -replace '^v', '') 装好了（来自 ${managerUrl}）"
        Write-ForgeNote "   命令：$(Join-Path $layout.BinDir 'forge.cmd')（它读 $(Join-Path $layout.Root 'current') 再转发给版本目录里的 exe）"
        Write-ForgeNote "   验证：forge status"
        # 🔴 2026-09-15 更正：这里原来写的是「Windows 上 forge update 还不能替换正在运行的 exe，
        # 见 update.rs」——那是**过期的事实**，`update.rs:982-1003` 明写 2026-09-14（批次 4）起
        # Windows 已经是 `SelfReplaceSupport::Supported`，理由 ①（不能删/改名正在运行的 exe）
        # 正是由本安装器这套「版本目录 + current 指针 + 内容固定的垫片」解决的。
        # 而这是一条**给用户的收尾提示**：说错就等于把人指向一个不存在的下一步。
        # 现在与 sh 版（`manager/web/installer/install-sh.entry.sh`）逐字对齐——包括那个字面量
        # 波浪号：PowerShell **不会**在双引号串里展开 `~`，所以它原样打印成 `~/.forge/...`，
        # 正是 sh 版那句的文本（换成 `$HOME` 反而会打出 `C:\Users\x/.forge/...` 这种混合分隔符）。
        Write-ForgeNote "   之后升级：forge update（地址记在 ~/.forge/install-source.toml）"
        Write-ForgeNote "   看装过哪些版本：Get-ChildItem '$($layout.VersionsDir)'"
        $versions = @()
        try { $versions = @(Get-ChildItem -LiteralPath $layout.VersionsDir -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name) } catch { }
        if ($versions.Count -gt 0) {
            Write-ForgeNote "   当前版本目录（原始事实）：$($versions -join ' ')"
        }
        return 0
    }
    finally {
        # 失败路径（自检没过、等 daemon 超时、落盘失败……）都要把那个临时 exe 收干净：
        # `Fail-Forge` 是直接 exit，只有 finally 会执行。判据是"有没有交代过后事"这个显式
        # 标志，不是"文件还在不在"——落盘失败那条分支自己删过一次，再删一次是 no-op，
        # 但**已经变成正式 exe 之后**绝不能删（那可能就是正在被运行的那份）。
        if ((-not $exeCommitted) -and $tempExe) {
            Remove-Item -LiteralPath $tempExe -Force -ErrorAction SilentlyContinue
        }
        if ($tempDir) { Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue }
        Exit-ForgeInstallLock -Lock $lock
    }
}
