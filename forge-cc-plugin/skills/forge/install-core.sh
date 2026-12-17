# forge-install-core.sh —— forge CLI 安装流程的**唯一一份**实现（函数库，本身不做任何事）
#
# 【为什么存在，以及它为什么必须是"一份"】这条安装链路有两个入口，它们要做的事逐字相同：
#   向某个 manager 下载当前 CLI 压缩包 → 校验 sha256 → 解压 → 新二进制自检 → 停旧 daemon 并
#   等它真的退出 → 原子替换文件与软链 → 记录来源。
# 两个入口是：
#   ① 本目录的 `install-forge.sh`（Claude Code skill 触发，manager 地址来自当前工程的
#      `.forge/config.toml`）——它 `source` 本文件；
#   ② `manager/web/public/install.sh`（人自己 `curl` 下来跑；默认 manager 地址**由部署这台
#      manager 的人通过环境变量 `FORGE_PUBLIC_URL` 配置**，manager-web 在响应 `/install.sh` 时
#      替换进产物里的占位符——不是脚本里预置的常量，也**不来自任何请求头**；
#      `FORGE_MANAGER_URL` 仍可覆盖）——它**没法** source 一个兄弟文件：用户是把脚本管道给 `bash` 执行的，脚本身边没有
#      第二个文件。所以 ② 由
#      `scripts/build-web-install-sh.sh` 在构建期把本文件**原样拼进去**。
# ⇒ 物理上只有一份实现。这条设计的判据是 CLAUDE.md 里的统领判据（"假设做这件事的人完全不知道
#   这条纪律，他还会不会犯这个错"）：如果两个脚本各留一份，迟早演化出**不一致的安全性**——
#   比如一侧把原子改名退化成 `ln -sfn` 直改软链，而那个差异只会在"更新时正好有并发调用"
#   的极短窗口里发作，平时两侧都"装得好好的"。把这种演化路径堵死的唯一办法是不存在第二份。
#
# 【本文件的三条硬约束】改这里之前先读完，它们每一个都对应 24 号文档里点名的一次推翻：
#   1. **只定义函数、不执行动作**，被 source 时不得有任何副作用（包括不 `set -e`、不写文件、
#      不打印）。两个入口的参数来源完全不同，动作属于入口，不属于这里。
#   2. **必须 bash 3.2 兼容**——macOS 自带的就是 3.2.57，而 skill 会在每台 mac 开发机上跑。
#      不用关联数组、`mapfile`、`${v,,}`/`${v^^}`、`&>>`。
#   3. **不出现任何 `--长选项` 字样**（含注释）。`scripts/check-skill-flags.sh` 会扫
#      `forge-cc-plugin/` 下全部文件里的 `--[a-z]` 模式，本文件在插件目录里、会随插件分发。
#      curl 一律用短选项（`-f -s -S -L -o -D -m -w`）；`--version` 是本文件唯一被允许的
#      长字样（它是自检要用的 forge 参数，也已在守卫白名单里）。
#
# 【为什么这些步骤的顺序不能换】见 `forge_install_gz_into_prefix` 的注释：
#   自检必须在停 daemon 之前，所有 rename 必须在 daemon 真正退干净之后。
#
# 权威设计文档：docs/design/24-forge-CLI分发迁移至Manager自服务.md §七/§八/§九.3

# ── 通用：输出与工具探测 ─────────────────────────────────────────────────
# 约定：给人看的提示一律走 stderr（stdout 留给可能的管道），失败一律 forge_die。
forge_die() {
  printf '✕ %s\n' "$*" >&2
  exit 1
}

forge_note() {
  printf '%s\n' "$*" >&2
}

forge_have_cmd() {
  command -v "$1" >/dev/null 2>&1
}

# sha256：macOS 是 `shasum -a 256`（`sha256sum` 通常没有），Linux 反过来。两个都要支持——
# 装到 Intel Mac 之外，CI 的 Linux 跑 runner 机器也要能装。
forge_sha256_file() {
  # 只输出 64 位小写十六进制，不带文件名（`sha256sum` 会附 "  -" 之类的尾巴）。
  local out
  if forge_have_cmd sha256sum; then
    out="$(sha256sum "$1" 2>/dev/null | awk '{print $1}')" || out=''
  elif forge_have_cmd shasum; then
    out="$(shasum -a 256 "$1" 2>/dev/null | awk '{print $1}')" || out=''
  else
    forge_die "本机既没有 sha256sum 也没有 shasum，无法校验下载内容的完整性。校验这一步不能跳过——跳过就等于把'有没有被截断/换包'这个问题交给自己看不见。"
  fi
  if [ -z "$out" ]; then
    forge_die "计算 sha256 失败：$1（文件不存在或不可读？）"
  fi
  printf '%s\n' "$out"
}

# 从 curl `-D` 落下来的响应头文件里取一个头部值。
# 大小写不敏感（HTTP 头部字段名不区分大小写，manager 写 `X-Forge-Client-Sha256`、
# Node 的 fetch 层可能回 `x-forge-client-sha256`），并且折叠多行头部（`-D` 输出里每行一条）。
forge_header_value() {
  local file="$1" name="$2"
  awk -v want="$(printf '%s' "$name" | tr 'A-Z' 'a-z')" '
    BEGIN { IGNORECASE = 0 }
    {
      line = $0
      sub(/\r$/, "", line)
      pos = index(tolower(line), want ":")
      if (pos == 1) {
        v = substr(line, length(want) + 2)
        sub(/^[ \t]+/, "", v)
        sub(/[ \t]+$/, "", v)
        print v
        exit
      }
    }
  ' "$file" 2>/dev/null
}

# 版本号规范化（24 号 §六.2）：去掉可选前导 `v`；不是严格 `X.Y.Z` 的一律当"开发构建"。
# shell 侧只需要"能不能比较/取掉 v"这两件事，语义比较本身在 manager 与 forge update 里做。
forge_strip_version_prefix() {
  printf '%s\n' "${1#v}"
}

# ── 步骤 1：平台识别 ─────────────────────────────────────────────────────
# 置 FORGE_PLATFORM。不支持的平台**分两类**说明，不笼统说"不支持"——两类的下一步动作完全不
# 同：一类要加构建机，另一类要移植代码，加机器解决不了。
#
# 🔴 这两类里，"**这个 CPU 架构没有构建目标**"和"**这个平台从未构建过**"也必须分开说
# （2026-09-12 加 linux-aarch64 时收紧）。理由同上面那条：前者是 CI 里少一个 target，
# 加一个构建目标就解决；后者连代码都没在这个 OS 上跑过，得先决定支不支持。**说错方向的
# 文案比不写更费时间**——它会把求助的人指去干一件解决不了他问题的事（本仓库有这类事故）。
# ⇒ 判据：出现新的平台分支时，回头检查这段兜底文案是不是还成立，别让它停在旧结论上。
forge_detect_platform() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os/$arch" in
    Darwin/arm64)
      FORGE_PLATFORM='macos-arm64'
      ;;
    Darwin/x86_64)
      FORGE_PLATFORM='macos-x86_64'
      ;;
    Linux/x86_64)
      FORGE_PLATFORM='linux-x86_64'
      ;;
    # 手机上的 Linux 沙盒（iOS 侧是 iSH = ARM64 上的 Alpine，Android 侧是 PRoot）都是
    # aarch64 + musl 用户态，glibc 那套在里面连解释器都找不到。产物是静态链接的 musl
    # 二进制，跟 linux-x86_64 是两个不能互换的包，所以单列一个发布平台。
    Linux/aarch64)
      FORGE_PLATFORM='linux-aarch64'
      ;;
    # Windows：**shell 入口不支持**，但理由与上面那条兜底文案说的完全不同（2026-09-14 更新）。
    # 这个入口是一段 sh 脚本（`install-forge.sh` / web 的 install.sh），Windows 上要靠
    # Git-Bash/MSYS 之类才能跑，而交付形态应该是**原生 PowerShell 安装器**（装了它，
    # 用户机器上不需要 bash）。⇒ 这是"**入口形态不对**"，不是"代码没移植"。
    #
    # 🔴 **旧文案的错**：这里原本写着"Windows：代码还没移植（daemon 无条件用 Unix 域套接字，
    # 未做具名管道）"——那句话**已经过期**（管道传输在 docs/design/34 批次 1/2 已落地），
    # 而它的方向是错的：会让人以为要去做移植工作，实际要做的是**换一个安装入口**。
    # 这正是本节上面那条纪律说的"说错方向的文案比不写更费时间"，所以这里一并改掉。
    MINGW*|MSYS*|CYGWIN*|Windows*)
      forge_note "暂不支持在 Windows 上跑这个 shell 安装入口（${os}/${arch}）。"
      forge_note "  ⇒ 请改用 Windows 原生安装器：docs/design/34 批次 4 的 PowerShell 安装器"
      forge_note "     （forge-cc-plugin/skills/forge/install-forge.ps1）。"
      forge_note "  注意：这**不是**「forge 不支持 Windows」——client 代码已移植（具名管道 daemon、"
      forge_note "     Job Object 进程监督），这里缺的只是一个装它的 shell 入口。"
      return 1
      ;;
    *)
      forge_note "暂不支持 ${os}/${arch}。"
      case "$os" in
        Linux)
          forge_note "  Linux 的这个 CPU 架构没有构建目标：CI 目前只出 x86_64 与 aarch64 两种 Linux 产物。"
          forge_note "  ⇒ 缺的是构建目标（补一个就能解决），不是代码没移植。"
          ;;
        *)
          forge_note "  这个平台从未构建过：CI 里没有它的构建目标，代码也没在这个系统上验证过。"
          forge_note "  ⇒ 先把「要不要支持这个平台」定下来，再谈加构建机——跟上面那类不是同一件事。"
          ;;
      esac
      return 1
      ;;
  esac
  return 0
}

# ── 步骤 1.5：manager 地址的 scheme 校验 ─────────────────────────────────
# 为什么这条也在共享核心里：两个入口都可能把一次"下载可执行文件 + 记进 install-source.toml
# 供以后 forge update 继续用"的链路指向一台明文 manager，威胁是同一个，政策不该有两份。
# 参数：$1=url  $2=这个值是**从哪来的**（写进报错里，让人知道去改哪儿）
#
# 政策逐字按 docs/design/24 §八.1 那三条，**不提供任何绕过开关**（2026-09-04 team-lead 定）：
#   https                          → 放行
#   http 且 127.0.0.1 / localhost  → 放行 + 警告（文档明写的本地测试豁免，带不带端口都算）
#   其余任何明文 http              → 响亮报错，没有例外
# 曾在这里加过一个 FORGE_ALLOW_INSECURE_MANAGER_URL 开关（默认关），已按要求删掉：那份设计
# 文档是经三轮对抗性评审收敛的，加一个它没有的口子该先走评审，不是实现时顺手决定。
# 自建/内网 manager 确实要支持的话，出路是给那台 manager 配 https（内部 CA 的证书也算）。
forge_validate_manager_url() {
  local url="$1" where="$2"
  case "$url" in
    https://*) return 0 ;;
    http://127.0.0.1|http://127.0.0.1[/:]*|http://localhost|http://localhost[/:]*)
      forge_note "⚠ 明文 http，但地址是本机（${url}）——按本地开发/自测豁免放行。"
      forge_note "  代价：这台机器之后的 forge update 也一直走明文，中途换包不会有任何提示。"
      return 0
      ;;
    http://*)
      forge_die "${where} 给出的 manager 地址是明文 http 且不是本机：${url}
  安装器会把下载来的东西变成 PATH 上一个可执行文件，并且之后每次 forge update 都会沿同一个地址
  继续拿。明文 http 意味着这条链路任何一跳都能把它换成别的二进制，而**没有任何地方会报警**。
  两条出路：
    ① 给这台 manager 配上 https（内部 CA 签的证书也算）；
    ② 只在本机自测的话，把地址写成 http://127.0.0.1:<端口> 或 http://localhost:<端口>。
  不提供'我确认，继续装'这类开关：这个脚本会被非交互执行（AI/CI 里），任何需要人回话的设计
  要么被绕过、要么把安装变成一次没人看见的静默失败。"
      ;;
    *)
      forge_die "${where} 里的 manager 地址不是一个 http(s) URL：${url}"
      ;;
  esac
}

# ── 步骤 2：下载 ─────────────────────────────────────────────────────────
# 直接打 `${manager_url}/v1/client/download/<platform>`，不先查 latest（§七.3：少一次往返、
# 少一个 JSON 解析、少一个 jq 依赖——"安装"这个动作本身就是要当前最新）。
# 版本号与校验值都从响应头读（$FORGE_CLIENT_VERSION / $FORGE_CLIENT_SHA256）。
forge_download_client() {
  local manager_url="$1" out_gz="$2" out_hdr="$3" url http_code
  url="${manager_url%/}/v1/client/download/${FORGE_PLATFORM}"

  # `-m 1800` 是总耗时上限（不是速度上限），取一个宽松值：几十 MiB 走内网很快，但这个仓库的
  # 用户有走 VPN/跨网段的机器，卡在一个"看起来像下载失败"的短超时上反而更难排查。
  # 显式关掉进度条（`-s`）但**保留错误信息**（`-S`）：`-s` 单独用会把"为什么没下到"一起吃掉。
  http_code="$(curl -f -s -S -L -m 1800 -D "$out_hdr" -o "$out_gz" -w '%{http_code}' "$url" 2>&1)" && curl_rc=0 || curl_rc=1
  if [ "$curl_rc" -ne 0 ]; then
    forge_die "下载失败：${url}
  curl 的原始输出（就是上面几行）已经带上了失败原因。这一条要能区分三种完全不同的情况，
  下一步动作也不同：① 域名解析不了/连不上 = 这台机器到不了 manager；② 404 = manager 还没有
  CLI 分发端点（版本比这个功能旧，或 A 批还没部署）；③ TLS 证书被拒 = 代理/证书链问题。
  如果是自建 manager，确认地址用 FORGE_MANAGER_URL 传对。"
  fi

  FORGE_CLIENT_VERSION="$(forge_header_value "$out_hdr" 'X-Forge-Client-Version')"
  FORGE_CLIENT_SHA256="$(forge_header_value "$out_hdr" 'X-Forge-Client-Sha256')"

  # 🔴 响应头缺失**不是**"少个信息"，是"这份内容根本没有可信来源"。缺头就停，不要退化成
  # "那就不校验了"——那正是把校验这道防线静默删掉的写法（本仓库反复强调的"错了但什么都不响"）。
  if [ -z "$FORGE_CLIENT_VERSION" ] || [ -z "$FORGE_CLIENT_SHA256" ]; then
    forge_die "响应头里缺少 X-Forge-Client-Version / X-Forge-Client-Sha256（拿到的：version='${FORGE_CLIENT_VERSION}' sha256='${FORGE_CLIENT_SHA256}'）。
  这说明 ${manager_url} 这台 manager 还不具备 CLI 分发端点（或它前面的某层代理把响应头剥掉了）。
  宁可不装，也不能装一个'以为校验过、其实什么都没校验'的版本。"
  fi
  forge_note "← ${url}  http=${http_code}  版本 ${FORGE_CLIENT_VERSION}  压缩包 sha256 ${FORGE_CLIENT_SHA256}"
  return 0
}

# ── 步骤 3：校验 ─────────────────────────────────────────────────────────
# 比对的是**压缩包本体**的 sha256（manager 记录的也是 .gz 的 hash，见 §五.1 assets 表）。
forge_verify_gz() {
  local file="$1" actual
  actual="$(forge_sha256_file "$file")"
  # 大小写归一：头里给的可能是大写十六进制。
  if [ "$(printf '%s' "$actual" | tr 'A-Z' 'a-z')" != "$(printf '%s' "$FORGE_CLIENT_SHA256" | tr 'A-Z' 'a-z')" ]; then
    forge_die "sha256 不匹配，拒绝安装。
    期望（响应头）：$(printf '%s' "$FORGE_CLIENT_SHA256" | tr 'A-Z' 'a-z')
    实际（本地重算）：${actual}
  这属于'传输被截断/被中间层换包/文件被单独删过'这一类损坏。不要重试碰运气，也不要有
  '先装上再说'的开关：一旦留一个绕过校验的后门，它会在最不该被绕过的那次被用到。"
  fi
  # gzip 完整性也当场判一次。sha 已经能覆盖它，但报错的**可读性**完全不同：损坏的 .gz 如果
  # 留到 gunzip 那一步，报的是 "not in gzip format"，会把人导向"manager 是不是坏了"。
  if ! gzip -t "$file" >/dev/null 2>&1; then
    forge_die "sha256 对得上，但 gzip 完整性检查没过：${file}——包在磁盘/内存之外被改坏了，拒绝继续。"
  fi
  forge_note "✓ sha256 与 gzip 完整性校验通过"
  return 0
}

# ── 步骤 4：跨进程更新锁 ─────────────────────────────────────────────────
# 三个入口（install.sh / install-forge.sh / forge update）可能同时跑（用户开两个终端各装一次
# 是最现实的一种）。拿不到锁**直接报错退出**，不排队、不"再试一次"——静默排队会让人以为卡死，
# 而这里的正确动作是人来决定要不要先结束另一次。
FORGE_LOCK_DIR="$HOME/.local/lib/forge"
FORGE_LOCK_FILE=""

forge_lock_acquire() {
  local stale_pid
  mkdir -p "$FORGE_LOCK_DIR" 2>/dev/null || forge_die "创建 ${FORGE_LOCK_DIR} 失败（权限？磁盘？）"
  FORGE_LOCK_FILE="${FORGE_LOCK_DIR}/.update.lock"
  # `set -o noclobber` + `>` 是**原子**的"不存在才创建"（等价于 O_CREAT|O_EXCL），不依赖 flock
  # 这类在 macOS/BSD 上表现不一致的外部命令。
  if ( set -o noclobber; printf '%s\n' "$$" > "$FORGE_LOCK_FILE" ) 2>/dev/null; then
    return 0
  fi
  stale_pid="$(tr -d ' \t\r\n' < "$FORGE_LOCK_FILE" 2>/dev/null)"
  if [ -n "$stale_pid" ] && ! kill -0 "$stale_pid" 2>/dev/null; then
    forge_die "锁文件残留（${FORGE_LOCK_FILE}，记录的进程 pid=${stale_pid} 已不存在）——上一次有安装被打断，没来得及清理。
  确认那个 pid 确实不在了之后，手工删掉这个文件再重试：
    rm -f '${FORGE_LOCK_FILE}'
  不自动删：'pid 恰好被别的进程复用'这种情况会被自动清理误伤，而误删的代价是两个安装同时改同一批文件。"
  fi
  forge_die "另一次 forge 安装/更新正在进行（pid=${stale_pid:-未知}），本次放弃。等它结束再重试。"
}

forge_lock_release() {
  # 只删自己拿到的那把锁（内容是本次的 $$），避免把别人的锁删掉。
  [ -n "$FORGE_LOCK_FILE" ] || return 0
  if [ "$(tr -d ' \t\r\n' < "$FORGE_LOCK_FILE" 2>/dev/null)" = "$$" ]; then
    rm -f "$FORGE_LOCK_FILE" 2>/dev/null || true
  fi
  return 0
}

# ── 步骤 5：原子落文件与软链 ─────────────────────────────────────────────
# 与 Rust 侧 `crates/forge-client/src/network/transport.rs` 的 stage_via_tmp 同一顺序：
# **先落同目录临时文件、确认好了再 rename**，绝不直接写最终路径，也不 `ln -sfn` 直改软链。
forge_atomic_install_file() {
  local src="$1" dst="$2"
  # src/dst 必须同一文件系统，rename(2) 才原子（跨盘 mv 会退化成 copy+unlink，中途被杀就留半份）。
  # dst 的父目录就是 src 的父目录——调用方负责保证这一点，这里再挡一道。
  if [ "$(dirname "$src")" != "$(dirname "$dst")" ]; then
    forge_die "拒绝非原子替换：${src} 与目标 ${dst} 不在同一目录，rename 会退化成复制。"
  fi
  mv -f "$src" "$dst" || forge_die "原子改名失败：${src} → ${dst}"
  return 0
}

# 原子切换软链：先在**软链所在目录**建一个临时名软链，再用 rename(2) 一次性换掉目标。
# 为什么不用 `ln -sfn`：它是"先 unlink 再 symlink"两步，中间那个窗口里 `~/.local/bin/forge`
# 谁都不指向——此刻正在调用 forge 的进程/脚本会拿到"命令不存在"，而这类失败只在并发时出现，
# 几乎不可能被复现，属于典型"错了但什么都不响"。
# BSD `mv`（macOS 自带）没有 `-T`，这里也不需要：目标是一个**指向文件的**软链，不是目录，
# rename(2) 直接把链接本身换掉，不会"跟进去"。切换完立刻回读校验，判据落在事实而不是"命令
# 返回 0"上。
forge_switch_symlink() {
  local target="$1" link="$2" tmp
  tmp="$(mktemp -u "${link}.XXXXXX")" || forge_die "mktemp 失败（目录不可写？）：${link}"
  ln -s "$target" "$tmp" || { rm -f "$tmp" 2>/dev/null; forge_die "创建临时软链失败：${tmp}"; }
  if ! mv -f "$tmp" "$link" 2>/dev/null; then
    rm -f "$tmp" 2>/dev/null || true
    forge_die "软链切换失败：${link}（保留了旧链接，当前已装的 forge 仍可用）"
  fi
  local got
  got="$(readlink "$link" 2>/dev/null)" || got=''
  if [ "$got" != "$target" ]; then
    forge_die "软链切换后回读不一致：期望 ${target}，实际 ${got:-（空）}——立刻停在这里，不要继续往下走。"
  fi
  return 0
}

# ── 步骤 6：新二进制自检 ─────────────────────────────────────────────────
# 🔴 这一步必须在"停旧 daemon"之前完成：还没确认新的能跑就把旧的停了，是拿一次可用的安装
# 去赌一次不可用的安装。跑不起来 → 临时文件不落地、软链不动、旧 forge 原样可用。
forge_selftest_binary() { # $1=bin $2=期望版本 $3=自检失败时要清掉的目录（**必填**；没有要清的就显式传空串 ""）
  # 🔴 $3 **必填**，不是"可选"：省略它和"确实没有要清的目录"在脚本里长得一模一样，而**省略的
  #    实际后果是 staging 里留下一个跑不起来的二进制**（§㊽ 第 3 档——让"漏传"连表达都表达不出来）。
  #    两个入口（install-forge.sh / web 版 install.sh）都是 `set -euo pipefail`，漏传当场报错。
  local bin="$1" expect="$2" cleanup="$3" out cleanup_msg
  if ! out="$("$bin" --version 2>&1)"; then
    # 🔴 失败 ⇒ 把整只 `staging/<版本>/` 清掉（文档 §2.3.4 ④ 写的就是"删 staging/<version>/，
    #    退出"）。**只在"这个 bin 确实住在那个目录里"时才删**——删目录不可逆，而"参数传错"
    #    与"传对了"在脚本里长得一模一样（§㊺ 那一族）。对不上就宁可留着：留着只是脏，删错是灾难。
    # 🔴 文案必须与**实际发生的事**一致：守卫不放行时不许说"已清掉"（§㉞：说了但说错了，比不说更糟
    #    ——用户会照着"已经清干净了"去判断，而那份坏二进制还在盘上）。
    cleanup_msg='这次没有落下需要清理的文件'
    if [ -n "$cleanup" ]; then
      if [ "${bin#"$cleanup"/}" = "$bin" ]; then
        cleanup_msg="⚠ ${cleanup} **没有被删**（守卫不放行：${bin} 不在这个目录里）——请手工确认后再删"
      elif rm -rf "$cleanup" 2>/dev/null && [ ! -e "$cleanup" ]; then
        cleanup_msg="已清掉这次落下的 ${cleanup}"
      else
        cleanup_msg="⚠ 清 ${cleanup} 未完成——目录还在（里面的内容可能已被删），请手工确认后再删"
      fi
    fi
    forge_die "新二进制自检失败：执行 --version 没成功。
  输出：${out:-（无输出）}
  ${cleanup_msg}；旧版本没有被改动，现在就能正常用。这次下载的内容 sha256
  是对得上的，所以问题在架构/系统不匹配（比如在架构不匹配的机器上装错了包）或二进制本身
  不可执行，不在传输。"
  fi
  # 版本号对不上只是**警告**：--version 打印的是 build.rs 注入的原始值（可能是 `v0.9.6`，也可能
  # 是 `0.1.0-unknown` 这种开发兜底），而响应头里是规范化过的 `0.9.6`，两种写法都算对得上。
  local expect_v
  expect_v="$(forge_strip_version_prefix "$expect")"
  case "$out" in
    *"$expect_v"*|*"v$expect_v"*) : ;;
    *) forge_note "⚠ 自检通过，但 --version 打印的是「${out}」，与响应头版本 ${expect} 字面不符（不影响使用，记录下来供排查）" ;;
  esac
  forge_note "✓ 新二进制可执行：${out}"
  return 0
}

# ── 步骤 7：停旧 daemon，并**等它真的退出** ──────────────────────────────
# 只信 `forge daemon stop` 的 ack 是不够的：daemon 侧是先 `write_all`+`flush` 把响应交出去、
# **之后才**在同一个 task 里发关闭信号，而进程真正退出是另一个 task——"收到 stop 的响应"与
# "进程已退出"之间没有强保证（daemon/server.rs）。真退干净之前换文件，旧 daemon 会继续用旧
# inode 跑（无害但版本仍是旧的）；真退干净之前换软链，用户下一次调 forge 拿到的才肯定是新的。
#
# 判据来源：`forge daemon status` 的输出文本（`● daemon 运行中` / `○ daemon 未运行`）。
# ⚠️ 不能用退出码——`status` 对"在跑"和"没在跑"**都返回 Success**（cli/daemon.rs），
#    拿退出码判会永远得出"已经停了"的结论，是一次完美的假通过。
# ⚠️ 输出文本是与 Rust 侧的字符串约定。所以"两种都没匹配上"一律按**还没停**处理（fail-safe），
#    绝不能按"已停"处理——措辞改了最坏结果是这次更新放弃，不是把一个没退出的 daemon 的文件换掉。
forge_stop_daemon_and_wait() {
  local timeout_s="${1:-30}" waited=0 step=1 running='unknown'
  # 只有在"本机原来就装了 forge"时才需要走这一套（新装机器没有 daemon 可停）。
  if ! forge_have_cmd forge; then
    return 0
  fi
  forge_note "停掉旧 daemon（覆盖二进制后旧 daemon 不会自己换版本，而且它完全不检测版本）..."
  forge daemon stop >/dev/null 2>&1 || true
  while [ "$waited" -lt "$timeout_s" ]; do
    running="$(forge daemon status 2>/dev/null | head -1)"
    case "$running" in
      *'未运行'*) forge_note "✓ 旧 daemon 已退出"; return 0 ;;
      *'运行中'*) : ;;
      *) : ;;  # 拿不到输出（旧版 forge 措辞不同/命令失败）——继续等，最后按超时失败
    esac
    sleep "$step"
    waited=$((waited + step))
  done
  forge_die "等了 ${timeout_s}s，旧 daemon 仍然没能确认退出（最后一次 status 输出：「${running:-（空）}」）。
  本次更新**中止**：没有换文件、没有换软链，当前已装的 forge 保持原样可用。
  请自己确认那个 daemon 进程（必要时手工结束它）之后重试。不给'跳过等待继续替换'的开关：
  那样只是把这次更新变成一次没人知道的半成功。"
}

# ── 步骤 7.5：稳定落点布局用的四个原语（docs/design/37 §2.3）─────────────────
#
# 🔴 **为什么落点要从 `lib/forge/<版本>/forge` 改成 `lib/forge/forge`（稳定真身路径）**
#
# macOS 15+ 的本地网络隐私（LNP）把"这个程序有没有被授权访问本地网络"记在
# **(可执行文件路径, 签名标识)** 上，而**路径指解析后的真身路径，不是软链**。
# 实测依据（2026-09-15，本机 LNP 策略表原文）：`/opt/homebrew/bin/tmux` 是软链，系统记的是
# `Cellar/tmux/3.7b/bin/tmux` 与 `.../3.7c/bin/tmux` 两条**真身**路径——两个版本就是两条记录。
# ⇒ 版本化落点 = **每次升级换一条记录 = 重新弹一次授权框**；而用户点过一次「不允许」的条目
#   在系统设置里点不动（F14）⇒ 升级次数越多，撞进那格的机会越大。
# 完整证据：docs/design/35（F6/F7/F11）与 docs/design/37 §2.3.1。
#
# 布局（§2.3.3）：
#   <root>/forge                    live 真身（稳定；`~/.local/bin/forge` 指向它）
#   <root>/staging/<版本>/forge     新版本先落这里，**自检通过前绝不碰 live**
#   <root>/versions/<归档名>/forge  live 的硬链接（同 inode、零拷贝、可回滚）
#   <root>/<旧版本号>/forge        旧布局遗留：**不删、不再写入**（里面那份可能正被某进程用）

# 两个文件内容是否相同（sha256 相等）。⚠️ 两侧都拿不到 sha 时一律判"不同"——
# `[ "" = "" ]` 会得出"相同"从而**跳过归档**，那是把一次静默的失效伪装成一次成功的优化。
forge_same_file() {
  local a b
  a="$(forge_sha256_file "$1" 2>/dev/null)" || return 1
  b="$(forge_sha256_file "$2" 2>/dev/null)" || return 1
  [ -n "$a" ] && [ "$a" = "$b" ]
}

# ⑥ 把当前 live 归档进 versions/（**硬链接，不复制、不移动**）。
# 顺序上必须在"提交"之前：提交用 rename 覆盖 live，旧 inode 全靠这条硬链接存活，
# 否则回滚就没东西可回。
# ⚠️ 为什么不是 `mv live versions/`：那会让 live 路径在归档与提交之间**空一瞬**，此刻调 forge
#    的进程拿到的是"命令不存在"——与 `forge_switch_symlink` 注释里那类只在并发时出现的静默
#    失败同形。⚠️ 为什么不是 `cp`：多一次 IO，而且拷完不校验就是新的静默失效点。
forge_archive_live_binary() { # $1=live $2=versions 目录；无 live（新装）时静默返回 0
  local live="$1" versions_dir="$2" raw v_old dest
  [ -e "$live" ] || return 0
  raw="$("$live" --version 2>/dev/null | head -1)" || raw=''
  # 版本串 = 最后一字段再去掉前导 v（实测输出 `forge v0.18.1`；开发构建是
  # `forge v0.18.11-78-g082bd440-dirty`，那种串进目录名无害，照收）。
  v_old="$(printf '%s' "$raw" | awk '{print $NF}')"
  v_old="${v_old#v}"
  case "$v_old" in
    ''|*/*|*..*)
      # 取不到，或含路径分隔符/父目录段（不能进目录名）⇒ 退化成内容寻址，另存自报原文。
      local sha12
      sha12="$(forge_sha256_file "$live" 2>/dev/null | cut -c1-12)"
      [ -n "$sha12" ] || forge_die "归档 live 失败：既拿不到 --version，也算不出 sha256（${live}）"
      v_old="sha256-${sha12}"
      ;;
  esac
  dest="$versions_dir/$v_old"
  if [ -e "$dest/forge" ]; then
    # 重装同一版本：内容相同 ⇒ 跳过；不同 ⇒ 追加 sha 前 8 位，**绝不覆盖**已有归档。
    if forge_same_file "$live" "$dest/forge"; then
      forge_note "✓ live 已有同名归档且内容相同，跳过：versions/${v_old}"
      return 0
    fi
    local s8
    s8="$(forge_sha256_file "$live" 2>/dev/null | cut -c1-8)"
    [ -n "$s8" ] || forge_die "归档命名冲突且算不出 sha256，放弃（不覆盖已有归档）"
    dest="${dest}-${s8}"
  fi
  mkdir -p "$dest" || forge_die "建归档目录失败：${dest}"
  ln "$live" "$dest/forge" || forge_die "归档 live 失败（跨文件系统？）：${live} → ${dest}/forge（live 未动）"
  case "$v_old" in sha256-*) printf '%s\n' "$raw" > "$dest/ORIGIN" 2>/dev/null || true ;; esac
  forge_note "✓ 已归档当前 live：versions/${dest##*/}/forge（硬链接，原文件未动）"
  return 0
}

# ⑦ 提交：staging → live。**唯一一次写 live 路径，且是 rename。**
forge_commit_staging_to_live() { # $1=staging $2=live
  local staging="$1" live="$2" root tmp
  root="$(dirname "$live")"
  # ⑦a：先把 staging **硬链接进 live 所在目录**。这一步存在的唯一理由是满足
  # `forge_atomic_install_file` 的同目录 guard（同目录 rename 才原子）。跨文件系统会在
  # 这里直接失败，而此时 **live 还没被动过**。
  # 🔴 不要为了"省一步"去放宽那个 helper 的同目录检查：它挡的是"rename 退化成 copy+unlink"，
  #    中途被杀会留半份。**本设计靠这一步满足它，而不是削弱它。**
  tmp="$(mktemp -u "${root}/forge.XXXXXX")" || forge_die "mktemp 失败（目录不可写？）：${root}"
  ln "$staging" "$tmp" || forge_die "把 staging 硬链接进 live 同目录失败（跨文件系统？）：${staging} → ${tmp}（live 未动）"
  forge_atomic_install_file "$tmp" "$live"
  return 0
}

# ⑧ 软链切换（**幂等**）：已经指向 live 就不动，否则走既有的原子切换。
forge_switch_symlink_if_needed() { # $1=live（目标）$2=link
  local target="$1" link="$2" cur
  cur="$(readlink "$link" 2>/dev/null)" || cur=''
  if [ "$cur" = "$target" ]; then
    forge_note "✓ 软链已指向 live（${link} → ${target}），不动"
    return 0
  fi
  forge_switch_symlink "$target" "$link"
  return 0
}

# ── 步骤 8：安装（下载之后的全部动作）───────────────────────────────────
# 顺序即安全边界（docs/design/37 §2.3.4 的 ②–⑩）：
#   落 staging → chmod/清 quarantine → **自检** → 停 daemon 并等真退出 → 归档 live →
#   提交（硬链接进 live 同目录 + 同目录 rename）→ 切软链 → 回读校验 → 清 staging。
#
# 🔴 **live 在被替换那一刻之前从未被写过**——这是这个顺序的核心不变量，也是它跟初稿
# （"把目标直接改成 live ⇒ 先覆盖正式文件、再自检、再停 daemon"）的唯一区别：那样自检失败时
# "删掉坏文件"删的是**正式文件**，留下一条约会死链。
forge_install_gz_into_prefix() {
  local gz="$1" prefix_dir="$2" version="$3"
  # ⚠️ 逐个 `local` 分开写，**不要**写成 `local root=… live="$root/forge"`：
  #    同一 `local` 语句里所有词在**赋值发生之前**就展开完了（macOS 自带的 bash 3.2 实测），
  #    引用同一句里刚声明的变量会撞上 `set -u` 的 `unbound variable`。原实现把
  #    `final_bin="$dest_dir/forge"` 拆到单独一行，正是同一个原因。
  local root="$prefix_dir/lib/forge"
  local live="$root/forge"
  local link_path="$prefix_dir/bin/forge"
  local staging_dir="$root/staging/$version"
  local staging="$staging_dir/forge"
  local bin_tmp got_v

  mkdir -p "$staging_dir" "$prefix_dir/bin" || forge_die "创建目录失败：${staging_dir} / ${prefix_dir}/bin"

  # ② 解压到 staging。临时文件必须在**目标文件所在目录**里，否则后面的 rename 跨盘、不再原子。
  bin_tmp="$(mktemp "$staging_dir/forge.XXXXXX")" || forge_die "在 ${staging_dir} 里创建临时文件失败"
  if ! gunzip -c "$gz" > "$bin_tmp"; then
    rm -f "$bin_tmp" 2>/dev/null || true
    forge_die "解压失败：${gz}（已清理临时文件，未对现有安装做任何改动）"
  fi
  # 🔴 权限位必须写**绝对模式**，不能写 `chmod +x`：`mktemp` 建出来的文件恒为 **0600**
  #    （与 umask 无关，这是它的定义行为），再 `+x` 只加 x ⇒ **0711**。
  #    2026-09-16 真机实测（docs/design/37 那轮安装）：走完整流程装出来的 live 是
  #    权限位是 711（owner=rwx，group/other 仅有 x），而它替换掉的上一版是 755。711 不影响属主执行，
  #    但 group/other **读不了这个文件**——任何需要读它的旁路（诊断、比对、打包、
  #    另一个用户装的同一份）都会拿到 EACCES，而"读不到"与"文件不存在"在输出上同形。
  #    写死 755 与旧安装形态一致，且不依赖 umask（umask 077 的机器上 `644 + x` 会装出 700）。
  chmod 755 "$bin_tmp" || { rm -f "$bin_tmp" 2>/dev/null; forge_die "chmod 755 失败：$bin_tmp"; }
  # macOS 的 Gatekeeper 会给下载来的可执行文件挂 quarantine 属性，首次执行被拦。失败不致命。
  if [ "$(uname -s)" = 'Darwin' ]; then
    xattr -d com.apple.quarantine "$bin_tmp" 2>/dev/null || true
  fi
  mv -f "$bin_tmp" "$staging" || { rm -f "$bin_tmp" 2>/dev/null; forge_die "落 staging 失败：${bin_tmp} → ${staging}"; }

  # ④ 自检。**必须在停旧 daemon 之前**：还没确认新的能跑就把旧的停了，是拿一次可用的安装
  #    去赌一次不可用的安装。失败 ⇒ **清掉整只 staging/<版本>/**，live / 软链一个字节没动。
  #    🔴 第三个参数不是可省的：自检失败走的是 `forge_die`（exit 1），调用点**看不到返回值**，
  #       所以"清掉"只能由被调方在做完自己的判断之后、退出之前完成。
  forge_selftest_binary "$staging" "$version" "$staging_dir"
  # ⑤ 停旧 daemon，并等它**真的**退出（判据见 forge_stop_daemon_and_wait 的注释）。
  forge_stop_daemon_and_wait 30
  # ⑥ 归档当前 live（若存在）。必须在提交之前——旧 inode 靠它存活。
  forge_archive_live_binary "$live" "$root/versions"
  # ⑦ 提交（硬链接进 live 同目录 → 同目录 rename）
  forge_commit_staging_to_live "$staging" "$live"
  # ⑧ 软链（幂等）
  forge_switch_symlink_if_needed "$live" "$link_path"
  # ⑨ 回读校验：判据落在事实，不落在"命令返回 0"。此时 live 已是新版，只剩软链要对。
  if ! got_v="$("$live" --version 2>&1)"; then
    forge_die "提交后回读失败：${live} --version 没跑起来。
  live 已经是新版，软链也已切换；但这次安装不能算成功——请手工确认 ${live} 可执行。"
  fi
  case "$got_v" in
    *"$(forge_strip_version_prefix "$version")"*) : ;;
    *) forge_note "⚠ 回读到的版本是「${got_v}」，与期望的 ${version} 字面不符（不影响使用，记录下来供排查）" ;;
  esac
  # ⑩ 清 staging（⑦a 之后它只是同一 inode 的另一个名字，删掉不影响 live）
  rm -f "$staging" 2>/dev/null || true
  rmdir "$staging_dir" 2>/dev/null || true
  forge_note "✓ 已安装 forge ${version}：${link_path} → ${live}"
  forge_note "   （live 路径跨版本不变 —— macOS 本地网络授权记录因此可以复用，不会每次升级重弹窗）"
  return 0
}

# ── 步骤 9：写 provenance 文件（供 forge update 读）───────────────────────
# 只写 24 号 §九.1 示例里那两个字段，**不多加任何东西**（不写 version、不写时间戳）：
# Rust 侧一旦按 deny_unknown_fields 解析，多一个字段就是一次静默的解析失败——而"读不到来源
# 文件"和"这个文件是坏的"在用户眼里是同一个现象。要加字段，两边同一次改。
forge_write_install_source() {
  local manager_url="$1" dir="$HOME/.forge" file tmp
  mkdir -p "$dir" 2>/dev/null || { forge_note "⚠ 建不了 ${dir}，跳过写 install-source（forge update 之后需要显式传地址）"; return 0; }
  file="$dir/install-source.toml"
  tmp="$(mktemp "$dir/install-source.toml.XXXXXX")" || { forge_note "⚠ 建不了临时文件，跳过写 ${file}"; return 0; }
  cat > "$tmp" <<EOF
manager_url = "${manager_url}"
channel = "stable"
EOF
  if ! mv -f "$tmp" "$file" 2>/dev/null; then
    rm -f "$tmp" 2>/dev/null || true
    forge_note "⚠ 写 ${file} 失败（forge update 之后需要显式传 manager 地址）"
    return 0
  fi
  # 这个文件里存的是"从哪台 manager 装的"，权限与 ~/.forge 下其它配置一致即可，不额外收紧也不放开。
  chmod 600 "$file" 2>/dev/null || true
  forge_note "✓ 已记录安装来源：${file}（manager_url=${manager_url}，channel=stable）"
  return 0
}

# ── 步骤 10：PATH 提示与收尾文案 ─────────────────────────────────────────
forge_path_hint() {
  local prefix_dir="$1"
  # 只提示，不替用户改 shell 配置——静默改别人的 rc 文件很讨厌，改错了比不改更难查。
  case ":$PATH:" in
    *":$prefix_dir/bin:"*) : ;;
    *)
      forge_note "⚠ ${prefix_dir}/bin 不在当前 PATH 里，装好了也调不到。在 shell 配置里加这一行："
      forge_note '    export PATH="$HOME/.local/bin:$PATH"'
      ;;
  esac
}
