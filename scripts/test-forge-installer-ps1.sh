#!/usr/bin/env bash
# scripts/test-forge-installer-ps1.sh —— 用 pwsh 真跑一遍 **PowerShell 安装器**（对着一个假 manager）
#
# 【为什么要有这个文件】`forge-cc-plugin/skills/forge/install-forge.ps1` 的正确性没法靠
# 读代码确认：它的失败形态和 install-core.sh 那一侧一样，全是"什么都没发生"或"装了个坏东西
# 但装完了"。尤其是这几条只能真执行才知道（前三条与 `scripts/test-forge-installer.sh` 的
# 用例 2/3/5 一一对应，是**同一个契约在两个平台上的同名断言**）：
#   - sha256 不匹配时**必须在对现有安装动手之前**停下（"先落 tmp、后改名"这条顺序真的成立吗）；
#   - 换完指针之后回读出来的**确实**是新版本号（而不是 Move-Item 返回了成功）；
#   - 升级之后**旧版本目录还在**（回滚能力的前提）；
#   - 损坏（截断）的 .gz 会被当场拒绝——而且这条**不能只靠解压器报错**，见用例 5 的反证。
#
# ── 安全边界（改这个文件之前先读）─────────────────────────────────────────────
#   ① 全程用沙箱 `HOME` / `LOCALAPPDATA` / `USERPROFILE` / `TMPDIR`，绝不碰真实
#      `%LOCALAPPDATA%\Programs\forge` 或 `~/.forge`；
#   ② 假 manager 只监听 127.0.0.1 —— 走的是 install-core.sh 里那条"本机豁免"，不是靠任何
#      绕过开关（政策没有开关：其余明文 http 一律响亮报错，用例 7 验的就是这条）；
#   ③ **不读也不写真实的用户 PATH**：安装器那一步在非 Windows 上会显式跳过并说明原因
#      （用例 1 断言它确实说了，而不是静默跳过）。
#
# ── 本机（macOS）能验什么、不能验什么（诚实边界，docs/design/34 §5.1/§5.2）────────
# ✅ 本机真跑：下载 → 校验 → 布局 → 指针切换 → 失败不动旧版本 → 平台/地址政策分支。
# ⚠️ 本机**分区跳过**（每一处都会在输出里打印"本机跳过（原因）"，绝不静默）：
#    - 写用户级 PATH（那是 Windows 注册表里的用户环境块）；
#    - 停旧 daemon（那一步要执行 `bin\forge.cmd`，本机没有 cmd.exe）；
#    - `forge.cmd` 垫片的**执行**语义（参数与退出码转发）——本机只能断言它的**文本**；
#    - exe 被"正在运行"锁住时的行为（本机跑的是 shell 脚本，不是 PE）。
#    ⇒ 这几项**只有真 Windows 能验**，见 §5.2 第 9-12 项。不要把这轮绿读成"Windows 已支持"。
#
# 🔴 **还有一条比上面几项更难发现的边界（2026-09-15 补）：本套件跑在 `pwsh` 上，
#    而设计目标是 `powershell.exe`（Windows PowerShell 5.1）——两个引擎。**
#    这一点不像"分区跳过"那样会打印出来：**在每一行输出上都看不出来**，而差异是真的。
#    当天在真 Windows（5.1.26100.9168）上实测到的两条，本套件**结构上一条都测不到**：
#      ① `System.Net.Http` 程序集 5.1 默认**不加载**：
#           5.1 上 `[System.Net.Http.HttpClientHandler]` ⇒ 找不到类型（`New-Object` 当场炸）；
#           `Add-Type -AssemblyName System.Net.Http` 之后 ⇒ 解析得到；而 **pwsh 7 直接就有**。
#           ⇒ 安装器在真 Windows 上走不到「下载」这一步，而本套件全绿。
#      ② `.ps1` 不带 UTF-8 BOM 时 5.1 按系统 ANSI 代码页解码（中文 Windows = GBK）：
#           同一份产物剥掉开头 3 个 BOM 字节后，5.1 报 **22 个解析错误**、中文字面量消失；
#           而 pwsh 7 默认按 UTF-8 读，无 BOM 也照常。
#    ⇒ 判据：**"本机全绿"只覆盖 pwsh 那一侧。** 真正的 5.1 验收必须在真 Windows 上跑
#      （`powershell.exe`，不是 `pwsh.exe`）。下面那条解析通过的消息里现在写着实际引擎版本，
#      就是为了不让"绿"被读成"5.1 也验过了"。
#    ⚠️ 两条都不是靠读代码发现的，是**把产物拿到真机上跑**才现形的；而且两条的失败在真机上都
#      **很响**（TypeNotFound / 22 个解析错误），说明它们在真机上并不隐蔽——隐蔽的是"本机全绿"。
#
# 用法：bash scripts/test-forge-installer-ps1.sh
#
# 🔴 **`FORGE_INSTALLER_PS1` 可以换掉被测脚本**（2026-09-15 加，team-lead/qa 提的等价性判据）：
#   插件版（`forge-cc-plugin/skills/forge/install-forge.ps1`，运行时 dot-source core）与
#   拍平版（`manager/web/public/install.ps1`，构建期把 core 拼进来）**是同一份实现的两个物理形态**，
#   所以"两者行为逐字一致"这条判据不需要人去 diff 源码——**把同一套用例分别打在两个文件上，
#   比对两次输出（归一化掉端口 / 临时目录之后）**即可：
#     bash scripts/test-forge-installer-ps1.sh                          # 插件版
#     FORGE_INSTALLER_PS1=manager/web/public/install.ps1 \
#       bash scripts/test-forge-installer-ps1.sh                        # 拍平版
#   ⚠️ 跑之前先 `bash scripts/build-web-install-ps1.sh` 生成拍平版（产物不入库）。
#   ⚠️ 这只是**行为**等价；"构建期替换没有改坏任何字节"靠构建脚本里的**往返不变量**兜
#     （见 build-web-install-ps1.sh 的 S5b）——两者互补，缺一个都留盲区：
#     · 只跑两遍 harness：产物里中文注释被重新编码、行尾被改成 CRLF 这类**行为上看不出来**的改动漏掉；
#     · 只做往返：不知道拍平之后调用序列还能不能真的装成功。
set -uo pipefail

# 🔴 2026-09-16（docs/verification/26 §25）：**本文件的检查一律不用 `printf … | grep -q`。**
#   在 `set -o pipefail` 下那条管道会**假红**：`grep -q` 命中即退出，而 `printf` 对**多行**输出
#   是**分多次 write** ⇒ 匹配点之后那些行吃到 `EPIPE` ⇒ `SIGPIPE(13)` ⇒ pipefail 把 141 算成
#   整条管道失败 ⇒ 分支走到"原因不对"，而它 `tail` 打出来的**正是正确的原因**（误导性诊断）。
#   🔴 2026-09-17（§30.33 七 的降级）：**本段不给阈值、也不声称"与输出大小无关"**——
#     判据：**消费者早退时，生产者还有没有【未完成的 write】**（§20.5 / §22.1 三条合成）。
#           **大小、字节数都不是判据**（§25.1 的 C 格：同 715 B、同位置、单行 ⇒ 0/3000）。
#     ⚠️ 三组独立读数**互不相同**，且同一台机器上阈值随**生产者形态**在 **24 KB–64 KB** 间变。
#     空闲约 0.4%、有背景负载时约 1%（**均为本机读数，不是 CI 上的**）。
#   ⇒ 一律 `case "$x" in *'PAT'*) ;; *) false ;; esac`：**无管道 ⇒ 结构上不可能**，
#     退出码语义与 `grep -q` 逐位相同 ⇒ 外围的 `if` / `&&` / `||` 不用动。
#   ⚠️ `case` 里引号串是**字面量**、`grep` 吃的是**正则**：本文件一处例外已就地注明
#     （`:342` 的 `%\*` 去转义成字面 `%*`；其余含 `.` 的模式由"任意字符"收紧为字面点，
#      **只会让假绿变真红、不会反过来**）。

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/.." && pwd)"
# 默认测插件版；`FORGE_INSTALLER_PS1` 给的路径**相对仓库根**解释（这样上面两条命令都好敲）。
PS1="${FORGE_INSTALLER_PS1:-$ROOT/forge-cc-plugin/skills/forge/install-forge.ps1}"
case "$PS1" in
  /*) : ;;                                  # 绝对路径，原样
  *)  PS1="$ROOT/$PS1" ;;                   # 相对仓库根
esac
PLATFORM_UNDER_TEST='windows-x86_64'
# 指针文件里版本号的字面本（用来断言"不带尾部换行/BOM"，见用例 1）。5 个字符。
V1='9.9.9'
V2='9.9.10'

# ── 前提：pwsh 必须存在 ────────────────────────────────────────────────────────
# 缺它就**不能**静默跳过：这个文件存在的唯一目的就是真跑一遍那个 ps1，跳过了它，
# 整份报告就只剩一句"通过"，而那句"通过"什么都没测过。
PWSH="$(command -v pwsh 2>/dev/null || true)"
if [ -z "$PWSH" ]; then
  echo "✕ 找不到 pwsh —— install-forge.ps1 的测试必须真的执行 PowerShell，不能降级成读代码。" >&2
  echo "  macOS 上装一次：brew install powershell" >&2
  exit 1
fi
if ! command -v node >/dev/null 2>&1; then
  echo "✕ 需要 node 来起假 manager（本机 PATH 里找不到 node）" >&2
  exit 1
fi
if [ ! -s "$PS1" ]; then
  echo "✕ 被测文件不存在或为空：$PS1" >&2
  echo "  （它是这份测试的唯一被测对象，缺失时后面的用例全部没有意义）" >&2
  exit 1
fi

WORK="$(mktemp -d)"
FAILS=0
PASSES=0

say()  { printf '%s\n' "$*"; }
pass() { PASSES=$((PASSES + 1)); printf '  ✓ %s\n' "$*"; }
bad()  { FAILS=$((FAILS + 1)); printf '  ✕ %s\n' "$*"; }

sha256_of() {
  # 文件不存在时**不要**把 sha256sum 的报错漏到 stdout/stderr 上：那会让"文件不见了"
  # 和"哈希算出来是空的"长得一样（下面的断言全靠这个值是不是变了来判断有没有被动过）。
  [ -f "$1" ] || { printf '(文件不存在)'; return; }
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}

# mtime（BSD 与 GNU 两种 stat 的写法都要，且都不往 stderr 吐噪音）。
mtime_of() {
  [ -e "$1" ] || { printf '(不存在)'; return; }
  stat -f '%m' "$1" 2>/dev/null || stat -c '%Y' "$1" 2>/dev/null || printf '(取不到)'
}

# ── 沙箱 ──────────────────────────────────────────────────────────────────────
# 一个用例一个 HOME；`LOCALAPPDATA` 指向沙箱里的 AppData/Local ⇒ 安装根目录落在
# `<sandbox>/AppData/Local/Programs/forge`，跟真实用户目录毫无关系。
mk_home() {
  local h="$WORK/home-$1"
  mkdir -p "$h/AppData/Local" "$h/tmp" "$h/sandbox-bin"
  printf '%s' "$h"
}
root_of() { printf '%s/AppData/Local/Programs/forge' "$1"; }

# 调用被测安装器。
# 🔴 `-Platform windows-x86_64` 是这个测试**唯一**的生产外开口（ps1 里写明了它存在的理由：
#    docs/design/34 §5.1 说 Mac 不能替代 Windows，但"下载→校验→落盘→换指针"这一串纯逻辑
#    如果在非 Windows 上跑不了，就等于一条都没被跑过）。用例 6 专门验**不传它**时本机会拒绝。
# 🔴 `-ManagerUrl` 指到假 manager：不指的话 ps1 会去找工程配置（按设计，找不到就报错并要求
#    显式给地址）——那是用例 8 验的东西，其它用例都该走显式地址这条最短路径。
run_installer() { # $1=sandbox home  $2..=附加参数
  local h="$1"; shift
  HOME="$h" LOCALAPPDATA="$h/AppData/Local" USERPROFILE="$h" TMPDIR="$h/tmp" \
    "$PWSH" -NoProfile -NonInteractive -File "$PS1" \
    -ManagerUrl "http://127.0.0.1:$MPORT" -Platform "$PLATFORM_UNDER_TEST" "$@"
}

# **两个参数都不传**的裸调用（用例 6：本机误跑这个 Windows 安装器时会发生什么）。
run_installer_bare() { # $1=sandbox home，cwd=$2
  local h="$1" cwd="$2"
  (cd "$cwd" && HOME="$h" LOCALAPPDATA="$h/AppData/Local" USERPROFILE="$h" TMPDIR="$h/tmp" \
    "$PWSH" -NoProfile -NonInteractive -File "$PS1")
}

# 传 -Platform、**不传** -ManagerUrl（用例 8：单独验 manager 地址的发现与工程边界）。
# ⚠️ 必须把平台闸门先满足掉：ps1 里那一步排在地址发现**之前**（理由写在 Invoke-ForgeInstall
#    的 ① 那一段注释里），不传 -Platform 的话所有 8x 用例看到的都会是"这是 Windows 专用安装器"，
#    于是它们**一条都测不到**地址发现——而现象是"用例红了"，看起来像地址发现坏了。
run_no_manager_url() { # $1=sandbox home，cwd=$2
  local h="$1" cwd="$2"
  (cd "$cwd" && HOME="$h" LOCALAPPDATA="$h/AppData/Local" USERPROFILE="$h" TMPDIR="$h/tmp" \
    "$PWSH" -NoProfile -NonInteractive -File "$PS1" -Platform "$PLATFORM_UNDER_TEST")
}

# 设了 FORGE_MANAGER_URL 的调用（用例 8e：验**环境变量必须能覆盖产物内置的默认值**）。
# 🔴 这是 2026-09-17 reviewer 抓到的缺陷的回归哨兵：web 拍平产物的 param 带默认值 ⇒ 参数恒非空
#    ⇒ "环境变量"那一支**结构上走不到**（它被静默忽略），而帮助文本、docs/design/24 §7.1
#    与 sh 孪生侧（`${FORGE_MANAGER_URL:-默认}`）都承诺它能覆盖。
#    修法见 install-core.ps1 的 `$ManagerUrlWasGiven` + `-Fallback`（默认值降级成最后的兜底）。
run_env_url() { # $1=sandbox home，cwd=$2，$3=要设的 FORGE_MANAGER_URL
  local h="$1" cwd="$2" u="$3"
  (cd "$cwd" && HOME="$h" LOCALAPPDATA="$h/AppData/Local" USERPROFILE="$h" TMPDIR="$h/tmp" \
  FORGE_MANAGER_URL="$u" "$PWSH" -NoProfile -NonInteractive -File "$PS1" -Platform "$PLATFORM_UNDER_TEST")
}

# 在独立 pwsh 进程里 dot-source ps1 并执行一段代码（用于验**纯分支**：平台判定、地址政策）。
# 每条分支都会 exit，所以只能一个进程一条，不能串在一个进程里跑。
run_branch() { # $1=片段文件
  "$PWSH" -NoProfile -NonInteractive -File "$1"
}

# ── 假 manager ────────────────────────────────────────────────────────────────
# 对 /v1/client/download/<platform> 回一个 gzip 过的"假 forge"。
# 行为开关全走磁盘上的文件（mode / version），**每次请求现读** ⇒ 换版本、换模式都不用重启
# 服务（install-core.sh 那份测试靠重启，重启本身的失败会伪装成"用例失败"，少一层是一层）。
#
# 模式（mode 文件内容）：
#   ok       正常：真 sha + 两个响应头
#   badsha   sha 头改成假的（内容与头对不上）
#   noheaders 两个响应头都不发
#   notfound 404 + 一段像 SPA 回落的 HTML（验它不会被当二进制往下解）
#   badgz    发一个**截断**的 .gz，而 sha 头报的是这个截断文件的**真实** sha
#            ⇒ sha 校验会通过，必须由 gzip 完整性检查把它拦下（用例 5 的核心）
#   badbin   发一个**合法 gzip、但装上去跑不起来**的包（shebang 指向不存在的解释器）
#            ⇒ 校验全过，必须由"新二进制自检"这一步拦下（用例 5b，docs §5.2 第 11 项）
start_manager() {
  local dir="$WORK/manager"
  mkdir -p "$dir"
  printf '%s' 'ok' > "$dir/mode"
  printf '%s' "$V1" > "$dir/version"
  cat > "$dir/server.mjs" <<'SRV'
import http from 'node:http';
import fs from 'node:fs';
import crypto from 'node:crypto';
const dir = process.env.FAKE_MANAGER_DIR;
const sha = (b) => crypto.createHash('sha256').update(b).digest('hex');
const server = http.createServer((req, res) => {
  // 每次请求现读，测试可以随时改这两个文件（不需要重启服务）。
  const mode = fs.readFileSync(dir + '/mode', 'utf8').trim();
  const version = fs.readFileSync(dir + '/version', 'utf8').trim();
  const pathOnly = req.url.split('?')[0];
  if (mode === 'notfound' || !pathOnly.startsWith('/v1/client/download/')) {
    res.writeHead(404, { 'content-type': 'text/html' });
    return res.end('<html>forge manager index</html>');
  }
  // 平台串原样回显在头里，好让测试能看出它请求的是哪个平台（原始事实，不是结论）。
  const platform = pathOnly.slice('/v1/client/download/'.length);
  const payloadPath = mode === 'badgz' ? dir + '/payload-truncated.gz'
                    : mode === 'badbin' ? dir + '/payload-badbin.gz'
                    : dir + '/payload.gz';
  const gz = fs.readFileSync(payloadPath);
  const real = sha(gz);
  const headers = { 'content-type': 'application/octet-stream', 'X-Fake-Platform': platform };
  if (mode !== 'noheaders') {
    headers['X-Forge-Client-Version'] = version;
    headers['X-Forge-Client-Sha256'] = mode === 'badsha' ? real.replace(/^./, real[0] === 'a' ? 'b' : 'a') : real;
  }
  res.writeHead(200, headers);
  res.end(gz);
});
server.listen(0, '127.0.0.1', () => console.log(String(server.address().port)));
SRV
  FAKE_MANAGER_DIR="$dir" nohup node "$dir/server.mjs" > "$WORK/manager.out" 2>&1 &
  local pid=$!
  local i port
  for i in 1 2 3 4 5 6 7 8 9 10 20 30 40 50 60; do
    port="$(tr -dc '0-9' < "$WORK/manager.out" 2>/dev/null | head -c 8)"
    [ -n "$port" ] && break
    sleep 0.2
  done
  if [ -z "$port" ]; then
    echo "假 manager 起不来：$(cat "$WORK/manager.out" 2>/dev/null)" >&2
    exit 1
  fi
  printf '%s %s %s' "$port" "$dir" "$pid"
}

# 造一个"假 forge 可执行文件"（内容 = 会打印版本号的 shell 脚本）。
# 这与 install-core.sh 那份测试同一形态：被测的是安装器，不是真二进制。
# ⚠️ 名字要叫 forge.exe：**版本目录里的文件名是布局契约的一部分**（用例 1 断言它），
#    而 macOS 的 pwsh 能直接执行一个带 shebang 的 `forge.exe`（实测），所以本机跑得通。
make_payload() { # $1=dir $2=版本号
  local dir="$1" v="$2"
  cat > "$dir/fake-forge" <<BIN
#!/usr/bin/env bash
case "\$1" in
  --version) echo "forge $v" ;;
  *) exit 0 ;;
esac
BIN
  chmod +x "$dir/fake-forge"
  gzip -9 -n -c "$dir/fake-forge" > "$dir/payload.gz"
  # 截断版：砍掉后 40%。用于 badgz 模式（sha 头报它的真值 ⇒ 校验必须由 gzip 那条拦住）。
  local size; size="$(wc -c < "$dir/payload.gz" | tr -d ' ')"
  head -c "$((size * 6 / 10))" "$dir/payload.gz" > "$dir/payload-truncated.gz"
  # 合法 gzip、但**执行不起来**的包：shebang 指向一个不存在的解释器。
  # 用这个而不是"随便一个文本文件"，是因为 execve 对没有 shebang 的文件有实现相关的兜底
  # （有的内核会拿 /bin/sh 再试一次），而"解释器不存在"两边的行为是确定的：启动直接失败。
  # ⚠️ 它模拟的是 Windows 上"%1 is not a valid Win32 application"那一类（架构不匹配 /
  #    文件根本不是 PE），也就是安装器自检那一步真正要拦的东西。
  printf '#!/nonexistent/forge-test-interpreter\necho nope\n' > "$dir/bad-forge"
  chmod +x "$dir/bad-forge"
  gzip -9 -n -c "$dir/bad-forge" > "$dir/payload-badbin.gz"
  printf '%s' "$v" > "$dir/version"
}

set_mode()    { printf '%s' "$2" > "$1/mode"; }
set_version() { printf '%s' "$2" > "$1/version"; }

# ── 安装树的"新旧 diff" ───────────────────────────────────────────────────────
# §㊷ 的固定动作：重建既有的东西时**不要用清单核对，让机器 diff 新旧两份**。这里两份都
# 由同一个函数生成，判据是"除了我有意改的，还有别的不一样吗"。
# 内容 sha + mtime 两个维度都要：内容没变但 mtime 变了 ⇒ 有人重写过它（哪怕字节相同），
# 而"我把那个文件换了一遍"和"我没碰它"是两件事。
tree_manifest() { # $1=安装根目录
  local root="$1"
  [ -d "$root" ] || { printf '(目录不存在)\n'; return; }
  find "$root" -type f 2>/dev/null | LC_ALL=C sort | while IFS= read -r f; do
    printf '%s  sha=%s  mtime=%s\n' "${f#"$root"/}" "$(sha256_of "$f")" "$(mtime_of "$f")"
  done
}

cleanup() {
  [ -n "${MANAGER_PID:-}" ] && kill "$MANAGER_PID" 2>/dev/null
  rm -rf "$WORK" 2>/dev/null || true
}
trap cleanup EXIT

read -r MPORT MDIR MANAGER_PID <<<"$(start_manager)"
[ -n "$MPORT" ] || { echo "✕ 拿不到假 manager 端口" >&2; exit 1; }

say "被测文件：$PS1 （$(wc -c < "$PS1" | tr -d ' ')B）"
say "pwsh：$("$PWSH" -NoProfile -Command '$PSVersionTable.PSVersion.ToString()' 2>/dev/null)"
say "假 manager：http://127.0.0.1:$MPORT  （目录 ${MDIR}）"
say "被测平台串（-Platform 显式指定，见文件头）：$PLATFORM_UNDER_TEST"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 1：全新安装（沙箱 HOME，干净 LOCALAPPDATA）═══════════════════════════"
H1="$(mk_home 1)"
R1="$(root_of "$H1")"
make_payload "$MDIR" "$V1"
say "  前置事实：沙箱里原本没有安装根目录 $R1 → $([ -e "$R1" ] && echo 存在 || echo 不存在)"
say "  payload sha256 = $(sha256_of "$MDIR/payload.gz")"
# stdout 与 stderr 分开收：安装器的**全部**人面向提示都必须走 stderr（stdout 留给管道），
# 这与 install-core.sh 的 forge_note/die 同一条约定。混在一起收的话，"stdout 上多打了一个
# 孤零零的 0"这种问题永远不会被发现（它就是被这一条抓出来的）。
if so="$(run_installer "$H1" 2>"$WORK/case1.stderr")"; then
  out="$(cat "$WORK/case1.stderr")"
  say "$out" | sed 's/^/    /'
  if [ -z "$so" ]; then
    pass "安装器没有往 stdout 写任何东西（原始事实：stdout=$(printf '%s' "$so" | wc -c | tr -d ' ') 字节）"
  else
    bad "stdout 上有输出（$(printf '%s' "$so" | wc -c | tr -d ' ') 字节）：$(printf '%s' "$so" | head -3 | tr '\n' '|')"
  fi
  EXE1="$R1/versions/$V1/forge.exe"
  CUR1="$R1/current"
  SHIM1="$R1/bin/forge.cmd"
  [ -f "$EXE1" ] && pass "落盘布局正确：versions\\$V1\\forge.exe 存在" || bad "缺 $EXE1"
  # 版本目录里的文件必须在位且**可执行**（本机是 shell 脚本，所以 --version 跑得起来）。
  if [ -x "$EXE1" ]; then pass "装好的 exe 可执行（自检那一步真的跑过它）"; else bad "$EXE1 没有可执行位"; fi
  if [ "$("$EXE1" --version 2>&1)" = "forge $V1" ]; then pass "装好的 exe 能跑 --version"; else bad "装好的 exe 跑不起来：$("$EXE1" --version 2>&1)"; fi
  # 指针文件的**字节**（不是 $(cat)）：既要不带 BOM，也不能带尾部 CR/LF——
  # cmd 的 `set /p VAR=<current` 会把行尾一起读进去，版本号后面多一个不可见字符时，
  # 现象是"current 看着是对的，但 forge 调不到"。
  curbytes="$(wc -c < "$CUR1" | tr -d ' ')"
  say "    原始事实：current 内容=[$(cat "$CUR1")] 字节数=$curbytes  十六进制=$(xxd -p "$CUR1" | tr -d '\n')"
  if [ "$(cat "$CUR1")" = "$V1" ] && [ "$curbytes" = "${#V1}" ]; then
    pass "current 指针内容 = ${V1}，且恰好 ${#V1} 字节（无 BOM、无尾部换行）"
  else
    bad "current 内容/长度不对（期望 ${#V1} 字节的 ${V1}）"
  fi
  [ -f "$SHIM1" ] && pass "垫片 bin\\forge.cmd 已生成" || bad "缺 $SHIM1"
  SRC="$H1/.forge/install-source.toml"
  if [ -f "$SRC" ]; then
    content="$(cat "$SRC")"
    say "    install-source.toml 原文：$(printf '%s' "$content" | tr '\n' '|')"
    if [ "$content" = "manager_url = \"http://127.0.0.1:$MPORT\"
channel = \"stable\"" ]; then
      pass "install-source.toml 恰好只有设计 24 §九.1 的两个字段（多一个字段就会让 Rust 侧静默解析失败）"
    else
      bad "install-source.toml 内容与 §九.1 示例不一致"
    fi
  else
    bad "没写 install-source.toml —— forge update 之后会读不到来源"
  fi
  leftovers="$(find "$R1/versions" -name 'forge.tmp-*' 2>/dev/null | wc -l | tr -d ' ')"
  [ "$leftovers" = "0" ] && pass "版本目录里没有残留的临时 exe（forge.tmp-*）" || bad "残留 $leftovers 个临时文件"
  say "  ── 垫片文本的静态断言（本机没有 cmd.exe，**执行**语义验不了，只能验文本）"
  shim_text="$(cat "$SHIM1")"
  # ⚠️ 两处就地说明（文件头那段 + 26 号 §26.6）：
  #   ① 原来写的是 `grep -q '%\*'` —— BRE 的 `\*` 是**转义后的字面星号**，匹配 `%*`。
  #      `case` 的引号串本来就是字面量，所以去转义。🔴 **不要写成 `'%\*'`**：那会去找三个字符
  #      `%\*`，断言恒为假，而"恒假"在红绿上和"真的没有"同形。
  #   ② 🔴 **既有弱点（复核者捞出来的，不是本次引入）**：目标只写 `%*` 太宽 ——
  #      `install-core.ps1:822` 的**注释行** `rem %* forwards the argument text verbatim; …` 也含它
  #      ⇒ 把代码行 `'"%FORGE_EXE%" %*'` 的 `%*` 删掉（Windows 上就真的不转参数了），
  #      **82 项仍然全绿**（复核者的实测 MUT-C1）：**断言被它自己那条 `rem` 注释满足了。**
  #      ⇒ 瞄准**代码行**：下面这一串只在代码行出现，注释行没有。
  case "$shim_text" in *'"%FORGE_EXE%" %*'*) ;; *) false ;; esac && pass "垫片用 %* 原样转发参数文本" || bad "垫片没有转发参数（%*）"
  case "$shim_text" in *'exit /b %ERRORLEVEL%'*) ;; *) false ;; esac && pass "垫片用 exit /b %ERRORLEVEL% 转发退出码" || bad "垫片没有转发退出码"
  case "$shim_text" in *'%~dp0'*) ;; *) false ;; esac && pass "垫片按自身位置（%~dp0）定位安装根，不依赖 cwd 或硬编码路径" || bad "垫片没有用 %~dp0 定位自身"
  if case "$shim_text" in *"$V1"*) ;; *) false ;; esac; then
    bad "垫片里出现了版本号 $V1 —— 它必须在升级时不变化（否则升级就要重写它，而它可能正被读）"
  else
    pass "垫片里没有任何版本号（内容与版本无关 ⇒ 升级永远不必重写它）"
  fi
  # CRLF：cmd.exe 对 LF-only 的 .cmd 有已知的解析问题（跳行）。
  crlf="$(grep -c $'\r' "$SHIM1" || true)"
  total="$(wc -l < "$SHIM1" | tr -d ' ')"
  [ "$crlf" = "$total" ] && pass "垫片每行都是 CRLF（$crlf/${total}）" || bad "垫片行尾不是全 CRLF（$crlf/${total}）"
  nonascii="$(LC_ALL=C tr -d '\000-\177' < "$SHIM1" | wc -c | tr -d ' ')"
  [ "$nonascii" = "0" ] && pass "垫片是纯 ASCII（cmd.exe 按 OEM 代码页读 .cmd，UTF-8 中文会变乱码）" || bad "垫片里有 $nonascii 个非 ASCII 字节"
  say "  ── Windows-only 步骤的分区声明（本机必须**说出来**，不许静默跳过）"
  if case "$out" in *'本机跳过'*) ;; *) false ;; esac; then
    printf '%s' "$out" | grep '本机跳过' | sed 's/^/      /'
    pass "本机跳过的步骤都打印了「本机跳过（原因：…）」"
  else
    bad "有 Windows-only 步骤被静默跳过了（输出里没有「本机跳过」）"
  fi
  case "$out" in *'本机跳过：把 bin 加进用户 PATH'*) ;; *) false ;; esac && pass "PATH 那一步显式跳过（没有去调一个在本机静默无操作的 .NET API）" || bad "PATH 那一步没有显式跳过声明"
  case "$out" in *'本机跳过：停旧 daemon'*) ;; *) false ;; esac && pass "停 daemon 那一步显式跳过" || bad "停 daemon 那一步没有显式跳过声明"
  case "$out" in *'✓ 新二进制可执行'*) ;; *) false ;; esac && pass "自检那一步真的执行了（不是只打印了个成功）" || bad "输出里没有自检成功的原始事实"
  case "$out" in *'http=200'*) ;; *) false ;; esac && pass "下载打印了 http 状态码这条原始事实" || bad "下载那一步没有打印 http 状态码"
else
  say "$out" | sed 's/^/    /'
  bad "全新安装居然失败了"
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 2：sha256 不匹配 → 必须失败，且**已装好的一个字节都没动** ═══════════════"
# 这是"先落 tmp、确认好了再改名"这条顺序唯一能被证伪的地方：一个先覆盖再校验的实现
# 在这里会留下一个坏的 exe，而它的退出码同样是失败、输出同样刺眼。
BEFORE_MANIFEST="$(tree_manifest "$R1")"
set_mode "$MDIR" badsha
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "sha 不匹配却仍然安装成功 —— 校验形同虚设"
else
  if case "$out" in *'sha256 不匹配'*) ;; *) false ;; esac; then
    pass "拒绝了：报的是「sha256 不匹配」（不是一句模糊的『安装失败』）"
  else
    bad "失败了但原因不对，输出尾部：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
fi
set_mode "$MDIR" ok
AFTER_MANIFEST="$(tree_manifest "$R1")"
if [ "$BEFORE_MANIFEST" = "$AFTER_MANIFEST" ]; then
  pass "安装树逐字节未变（每个文件的 sha256 与 mtime 都相同 —— 连一次重写都没发生）"
else
  bad "安装树被改动了，diff（< 失败前，> 失败后）："
  diff <(printf '%s\n' "$BEFORE_MANIFEST") <(printf '%s\n' "$AFTER_MANIFEST") | sed 's/^/      /'
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 3：manager 不回校验头 → 宁可不装，也不能退化成跳过校验 ═══════════════════"
BEFORE_MANIFEST="$(tree_manifest "$R1")"
set_mode "$MDIR" noheaders
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "缺响应头居然还装成功了"
else
  if case "$out" in *'X-Forge-Client'*) ;; *) false ;; esac; then
    pass "明确报出缺哪个头（而不是静默放行）"
  else
    bad "失败但没有说明原因：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
fi
set_mode "$MDIR" ok
AFTER_MANIFEST="$(tree_manifest "$R1")"
[ "$BEFORE_MANIFEST" = "$AFTER_MANIFEST" ] && pass "安装树未被动过" || bad "安装树被改动了"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 3b：端点 404（manager 还没有这个功能）→ 响亮失败，且不被 HTML 骗过 ═══════"
set_mode "$MDIR" notfound
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "404 居然装成功了"
else
  if case "$out" in *'http=404'*) ;; *) false ;; esac; then
    pass "404 被当场判失败（没把一份 HTML 当二进制往下解），且报出了状态码"
  else
    bad "失败但没说清是 404：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
fi
set_mode "$MDIR" ok

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 4：升级路径 —— 保留旧版本目录、指针指向新的（回滚能力的前提）═══════════"
EXE1_SHA_BEFORE="$(sha256_of "$R1/versions/$V1/forge.exe")"
EXE1_MTIME_BEFORE="$(mtime_of "$R1/versions/$V1/forge.exe")"
make_payload "$MDIR" "$V2"
say "  （假 manager 的 payload 换成 ${V2}，同一个进程直接生效——它在每次请求时现读磁盘）"
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  pass "升级到 $V2 成功"
  if [ "$(cat "$R1/current")" = "$V2" ]; then pass "current 指针已指向 $V2"; else bad "current 还是 $(cat "$R1/current")"; fi
  [ -f "$R1/versions/$V2/forge.exe" ] && pass "新版本目录 $V2 已落地" || bad "缺 versions/$V2/forge.exe"
  if [ -f "$R1/versions/$V1/forge.exe" ]; then
    pass "旧版本目录 $V1 **还在**（回滚 = 改一次 current，不需要重新下载）"
  else
    bad "旧版本被删了 —— 回滚能力没了"
  fi
  if [ "$(sha256_of "$R1/versions/$V1/forge.exe")" = "$EXE1_SHA_BEFORE" ]; then
    pass "旧版本的 exe 逐字节未变（升级只动 current 这个小元数据文件，不碰任何 exe）"
  else
    bad "旧版本的 exe 被改写了 —— 那正是「正在运行的那个文件被锁」的成因"
  fi
  now="$(mtime_of "$R1/versions/$V1/forge.exe")"
  [ "$now" = "$EXE1_MTIME_BEFORE" ] && pass "旧版本 exe 的 mtime 也没变（连复制都没发生）" || bad "旧版本 exe 被重写过（mtime 变了，即使字节相同）"
  vers="$(ls "$R1/versions" | tr '\n' ' ')"
  say "  原始事实：versions/ 下有 → $vers"
  if [ "$("$R1/versions/$V2/forge.exe" --version 2>&1)" = "forge $V2" ]; then pass "新版本的 exe 确实能跑，且报的是 $V2"; else bad "新版本 exe 跑不起来/版本不对"; fi
  leftovers="$(find "$R1/versions" -name 'forge.tmp-*' 2>/dev/null | wc -l | tr -d ' ')"
  [ "$leftovers" = "0" ] && pass "升级后没有残留临时文件" || bad "残留 $leftovers 个临时文件"
else
  say "$out" | sed 's/^/    /'
  bad "升级失败"
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 5：损坏的 .gz（截断）→ 失败，且不动已有安装 ════════════════════════════"
# 关键设计：这个模式下 sha 头报的是**截断文件自己的真值** ⇒ sha256 校验会通过，
# 于是唯一能拦住它的就是 gzip 完整性检查。这样才是在测那道防线本身，
# 而不是让 sha 那一步替它把用例"通过"掉。
BEFORE_MANIFEST="$(tree_manifest "$R1")"
set_mode "$MDIR" badgz
say "  前置事实：截断包 $(wc -c < "$MDIR/payload-truncated.gz" | tr -d ' ')B / 完整包 $(wc -c < "$MDIR/payload.gz" | tr -d ' ')B，截断包 sha256=$(sha256_of "$MDIR/payload-truncated.gz")"
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "损坏的 gz 居然装成功了"
else
  if case "$out" in *'sha256 不匹配'*) ;; *) false ;; esac; then
    bad "是 sha 那一步拦下的，不是 gzip 完整性检查 —— 这道防线没有被测到"
  elif case "$out" in *'gzip 完整性检查没过'*) ;; *) false ;; esac; then
    pass "gzip 完整性检查拦下了它，且报出了可读的原因"
    printf '%s' "$out" | grep -E 'ISIZE|截断|长度' | head -3 | sed 's/^/      /'
  else
    bad "失败了但原因不对：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
fi
set_mode "$MDIR" ok
AFTER_MANIFEST="$(tree_manifest "$R1")"
[ "$BEFORE_MANIFEST" = "$AFTER_MANIFEST" ] && pass "安装树逐字节未变" || bad "安装树被改动了"

say "  ── 反证：这道 gzip 检查是**承重**的吗？（如果 .NET 的解压器自己就会报错，它就是装饰）"
cat > "$WORK/proof.ps1" <<'PROOF'
$d = $env:PROOF_DIR
try {
  $in = [System.IO.File]::OpenRead("$d/payload-truncated.gz")
  $gz = New-Object System.IO.Compression.GzipStream($in, [System.IO.Compression.CompressionMode]::Decompress)
  $ms = New-Object System.IO.MemoryStream
  $buf = New-Object byte[] 65536
  while (($n = $gz.Read($buf, 0, $buf.Length)) -gt 0) { $ms.Write($buf, 0, $n) }
  $gz.Dispose(); $in.Dispose()
  Write-Host ("  .NET GzipStream 对同一个截断包：不报错，解出了 " + $ms.Length + " 字节（完整包应为 " + (Get-Item "$d/fake-forge").Length + " 字节）")
} catch {
  Write-Host ("  .NET GzipStream 对同一个截断包：抛了异常 " + $_.Exception.InnerException.GetType().Name)
}
PROOF
PROOF_DIR="$MDIR" "$PWSH" -NoProfile -NonInteractive -File "$WORK/proof.ps1" 2>&1 | sed 's/^/  /'
proof_out="$(PROOF_DIR="$MDIR" "$PWSH" -NoProfile -NonInteractive -File "$WORK/proof.ps1" 2>&1)"
if case "$proof_out" in *'不报错'*) ;; *) false ;; esac; then
  pass "反证成立：解压器对截断包**不报错**，所以安装器里那次显式的长度对比是承重的（不是装饰）"
else
  bad "解压器自己就会报错 —— 那安装器里那段长度对比需要重新评估是否还有存在理由"
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 5b：新 exe 自检失败 → 不切换、不留残留（docs §5.2 第 11 项）════════════"
# `install-core.sh` 的 `forge_selftest_binary` 那一段的判据（**按名字定位、不写行号**，§111）：
# 自检必须在"停旧 daemon / 改任何东西"之前。这条用例除了验"不切换"，还顺手验了失败路径的**清理**
# ——那个临时 exe 落在版本目录里，自检失败时 `Fail-Forge` 是直接 exit，只有 finally 会执行。
# ⚠️ 原括号里写「（install-core.sh 那侧其实会留下它）」——**该描述已过期**：unix 侧现在先把新
#    二进制落 `staging/<版本>/`，自检失败时由 `forge_selftest_binary` 清掉整只 staging 目录，
#    不在版本目录里留半截 exe。
BEFORE_MANIFEST="$(tree_manifest "$R1")"
set_mode "$MDIR" badbin
if out="$(run_installer "$H1" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "跑都跑不起来的包居然装上去了"
else
  if case "$out" in *'自检失败'*) ;; *) false ;; esac; then
    pass "自检那一步拦下了它（报的是「自检失败」，不是笼统的安装失败）"
  else
    bad "失败了但原因不对：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
  case "$out" in *'旧版本没有被改动'*) ;; *) false ;; esac && pass "报错里明确说了旧版本原样可用（用户下一步不用慌）" || bad "没有说明现有安装的状态"
fi
set_mode "$MDIR" ok
AFTER_MANIFEST="$(tree_manifest "$R1")"
[ "$BEFORE_MANIFEST" = "$AFTER_MANIFEST" ] && pass "安装树逐字节未变（没有多出那个半截的临时 exe）" || bad "安装树被改动了：$(diff <(printf '%s\n' "$BEFORE_MANIFEST") <(printf '%s\n' "$AFTER_MANIFEST") | tr '\n' '|')"
leftovers="$(find "$R1/versions" -name 'forge.tmp-*' 2>/dev/null | wc -l | tr -d ' ')"
[ "$leftovers" = "0" ] && pass "自检失败后没有残留临时 exe（失败路径的清理真的执行了）" || bad "失败路径残留 $leftovers 个临时文件"
[ "$(cat "$R1/current")" = "$V2" ] && pass "current 指针没有被改动（仍然指向 ${V2}）" || bad "指针被动了：$(cat "$R1/current")"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 6：平台闸门 —— **不传 -Platform** 时，本机（非 Windows）必须被拒绝 ═════════"
# 这条验的是"默认路径"：真实用户在 macOS/Linux 上误跑这个 .ps1 时会发生什么。
# 它必须响亮拒绝并指出正解，而不是往一个没人会读的布局里装一份东西。
H6="$(mk_home 6)"
if out="$(run_installer_bare "$H6" "$H6" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "非 Windows 宿主上居然装成功了"
else
  say "$out" | sed 's/^/    /'
  case "$out" in *'Windows 专用'*) ;; *) false ;; esac && pass "拒绝了，并说清这是 Windows 专用的安装器" || bad "拒绝了但没说清原因"
  case "$out" in *'install-forge.sh'*) ;; *) false ;; esac && pass "给出了正解（同一插件目录下的 sh 安装器）" || bad "没有给出下一步该用什么"
fi
[ ! -e "$(root_of "$H6")" ] && pass "拒绝时没有创建任何安装目录（拒绝发生在动手之前）" || bad "拒绝了却建了安装目录"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 7：纯分支（本机可验，不用真 Windows）—— 平台判定与地址政策 ═══════════════"
# 这两组分支在 macOS 上一支都跑不到（本机既不是 Windows、本机地址还恰好是豁免的那类），
# 而它们恰恰是"文案说错方向会把求助的人指去干一件解决不了他问题的事"的高发区。
# 夹具把宿主事实**当参数注入**（与 Rust 侧 release_platform_for(os, arch) 拆成纯函数同一条理由：
# 用编译期常量测不到另外几个分支）。
branch_case() { # $1=标签 $2=期望退出码 $3=必须出现的措辞 $4=绝不能出现的措辞 $5=代码
  local label="$1" want_rc="$2" must="$3" never="$4" code="$5"
  local f="$WORK/branch-$(printf '%s' "$label" | tr -dc 'a-zA-Z0-9').ps1"
  {
    printf '. "%s"\n' "$PS1"
    printf '%s\n' "$code"
  } > "$f"
  local out rc
  out="$(run_branch "$f" 2>&1)"; rc=$?
  say "  ── ${label} → rc=${rc}"
  printf '%s\n' "$out" | sed 's/^/      /'
  [ "$rc" = "$want_rc" ] && pass "${label} 判成 rc=${rc}" || bad "${label} 应为 rc=${want_rc}，实际 ${rc}"
  if [ -n "$must" ]; then
    case "$out" in *"$must"*) ;; *) false ;; esac && pass "${label} 提示里说清了「${must}」" || bad "${label} 提示里缺「${must}」"
  fi
  if [ -n "$never" ]; then
    case "$out" in *"$never"*) ;; *) false ;; esac && bad "${label} 出现了不该有的措辞「${never}」" || pass "${label} 没有混淆成「${never}」"
  fi
}

branch_case 'win/x86_64'      0 'windows-x86_64'  '' \
  'Write-Host ("platform=" + (Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86_64";OsName="Windows";RawArch="AMD64"}))'
branch_case 'win/arm64'       1 '缺一个构建目标' '代码没移植' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="arm64";OsName="Windows";RawArch="ARM64"}'
branch_case 'win/x86'         1 '32 位'          '代码没移植' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86";OsName="Windows";RawArch="x86"}'
branch_case 'win/unknown-arch' 1 '从未在 CI 里构建过' '' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="mips";OsName="Windows";RawArch="MIPS"}'
branch_case '非 Windows 宿主'  1 'Windows 专用'    '' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$false;Arch="arm64";OsName="Unix";RawArch="Arm64"}'
branch_case '平台串带路径'     1 '不接受任何路径字符' '' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86_64"} -PlatformOverride "../../etc/passwd"'
# 🔴 2026-09-14 定案：`-Platform` 是**测试注入口**，只接受发布平台白名单里的值。
# 这条用例的关键是**形状合法但不在白名单里**（`freebsd-x86_64` 完全符合字面量形状）：
# 只卡形状的实现在这里会放行，而"随便换个平台串再看看"试出来的东西与真装无关。
branch_case '平台串不在白名单' 1 '不在发布平台白名单' '' \
  'Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86_64"} -PlatformOverride "freebsd-x86_64"'
branch_case '平台串在白名单里' 0 '' '不在发布平台白名单' \
  'Write-Host ("platform=" + (Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86_64"} -PlatformOverride "windows-x86_64"))'
branch_case '平台串在白名单里(macos-x86_64)' 0 '' '不在发布平台白名单' \
  'Write-Host ("platform=" + (Resolve-ForgeReleasePlatform -HostFacts @{IsWindows=$true;Arch="x86_64"} -PlatformOverride "macos-x86_64"))'

branch_case 'https 地址'       0 '' '' \
  'Assert-ForgeManagerUrl -Url "https://forge.example.com" -Where "测试"'
branch_case 'http 本机豁免'    0 '豁免' '' \
  'Assert-ForgeManagerUrl -Url "http://127.0.0.1:8080" -Where "测试"'
branch_case 'http 内网明文'    1 '明文 http 且不是本机' '' \
  'Assert-ForgeManagerUrl -Url "http://10.0.7.238:8081" -Where "测试"'
branch_case '不是 URL'         1 '不是一个 http(s) URL' '' \
  'Assert-ForgeManagerUrl -Url "forge.example.com" -Where "测试"'

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 8：manager 地址的发现顺序与工程边界（不给 -ManagerUrl 时）════════════"
H8="$(mk_home 8)"
mkdir -p "$H8/proj/.forge" "$H8/proj/app/src" "$H8/plain" "$H8/.forge"
printf 'name = "x"\nmanager_url = "http://127.0.0.1:%s"\ntoken = "tok_x"\n' "$MPORT" > "$H8/proj/.forge/config.toml"
printf 'name = "global-config"\n' > "$H8/.forge/config.toml"
make_payload "$MDIR" "$V1"

# 【形态区分】web 拍平产物的 param 带默认值（由部署配置填的占位符）。它**只是兜底**，必须排在
# 环境变量 → 工程配置 **之后**（2026-09-17 修正：此前它占着参数位，把后面两支全遮掉了）。
# ⇒ 8a/8c/8d 在两个形态下结果相同（工程配置那条链照常生效）；只有 8b 的**报错文本**不同：
#    三支全落空时 web 形态退到内置默认值、报"地址不是 http(s) URL"，插件形态报"都没找到
#    .forge/config.toml"。两条都是**失败**，而这条用例要守的边界（HOME 下的全局配置不算
#    工程配置）在两种形态下都成立。
# 🔴 **`WEB_FORM_WITH_DEFAULT` 这个变量不是"分流"的残留物，别当漏撤删掉**：它现在只用来选
#    8b 的期望串——8a/8c/8d 在**两个形态下都跑**（2026-09-17 修好地址链之后，工程配置那条
#    路径在两个形态里都生效）。曾经有一版用它整段跳过 8a-8d，那一版的前提是错的（见
#    build-web-install-ps1.sh 的 S5c 注释），已撤回；撤回的是"整段跳过"，不是这个变量本身。
WEB_FORM_WITH_DEFAULT=0
if grep -qE '^[[:space:]]*\[string\][[:space:]]*\$ManagerUrl[[:space:]]*=' "$PS1" 2>/dev/null; then
  WEB_FORM_WITH_DEFAULT=1
fi

# 8e 🔴 环境变量必须能覆盖内置默认值（上面那个缺陷的回归哨兵；两个形态都该过）
if out="$(run_env_url "$H8" "$H8/plain" "http://127.0.0.1:$MPORT" 2>&1)"; then
  case "$out" in *'http=200'*) pass "8e FORGE_MANAGER_URL 被采纳并走完下载（http=200）——没有被产物里的内置默认值遮掉 ✅" ;;
                 *) bad "8e 环境变量被采纳了但没走完下载：$(printf '%s' "$out" | tail -3 | tr '\n' '|')" ;;
  esac
else
  say "$out" | sed 's/^/    /'
  bad "8e FORGE_MANAGER_URL 被静默忽略——它必须覆盖产物里的内置默认值（帮助文本与 sh 孪生侧都这么承诺）"
fi

# 8a 子目录 → 向上找到工程根，地址也就找到了（会真的去装）
if out="$(run_no_manager_url "$H8" "$H8/proj/app/src" 2>&1)"; then
  case "$out" in *'http=200'*) ;; *) false ;; esac && pass "8a 从工程子目录向上找到了 .forge/config.toml，并走完了下载（http=200）" || bad "8a 走完了但没看到下载：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
else
  say "$out" | sed 's/^/    /'
  bad "8a 子目录里没找到工程配置"
fi

# 8b 🔴 核心边界：HOME 下有全局配置，cwd 是 HOME 里一个非工程目录 → 绝不能把全局配置当工程配置
if out="$(run_no_manager_url "$H8" "$H8/plain" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "8b 把 HOME 下的全局配置当成了工程配置"
else
  # 期望的报错文本按形态取（理由见上面那段「形态区分」）：两种都证明"全局配置没被当成工程配置"。
  if [ "$WEB_FORM_WITH_DEFAULT" = 1 ]; then b8pat='*不是一个 http(s) URL*'; else b8pat='*都没找到 .forge/config.toml*'; fi
  if case "$out" in $b8pat) ;; *) false ;; esac; then
    pass "8b HOME/.forge/config.toml 没有被当成工程配置（边界仍生效）"
  else
    bad "8b 失败了但不是边界原因：$(printf '%s' "$out" | tail -3 | tr '\n' '|')"
  fi
  if [ "$WEB_FORM_WITH_DEFAULT" = 1 ]; then
    # 🔴 这条同时是 reviewer 那条 D 的**回归哨兵**（同一根因的第二个后果）：
    #    用户**什么都没传**，报错却写着"参数 -ManagerUrl 里的 manager 地址…" ⇒ 他会去改一个
    #    自己没设过的参数（§㉞：不是什么都不说，而是**说了但说错了**）。
    #    修法是让来源标签跟着"值到底从哪来"走（`$ManagerUrlWasGiven`），所以这里两边都断。
    case "$out" in
      *'参数 -ManagerUrl'*) bad "8b web 形态：报错把内置默认值归因成了「参数 -ManagerUrl」——用户根本没传它（说了但说错了）" ;;
      *'脚本内置的默认地址'*) pass "8b web 形态：退到内置默认值、响亮失败，且**来源标签指向内置默认值**（没有归错因）✅" ;;
      *) bad "8b web 形态：失败原因/来源标签都不是预期的那个：$(printf '%s' "$out" | tail -2 | tr '\n' '|')" ;;
    esac
  else
    case "$out" in *'-ManagerUrl'*) ;; *) false ;; esac && pass "8b 报错里给出了显式传地址这条出路" || bad "8b 没给出下一步"
  fi
fi

# 8c 表内的同名键不算顶层（宽松的全文匹配一定会误抓它）
mkdir -p "$H8/tbl/.forge"
printf '[run]\nmanager_url = "http://127.0.0.1:1"\n' > "$H8/tbl/.forge/config.toml"
if out="$(run_no_manager_url "$H8" "$H8/tbl" 2>&1)"; then
  bad "8c 表里的 manager_url 被误当成顶层键了"
else
  case "$out" in *'没有顶层的 manager_url'*) ;; *) false ;; esac && pass "8c [run] 表里的同名键没有被误抓为顶层键" || bad "8c 报错原因不对：$(printf '%s' "$out" | tail -2 | tr '\n' '|')"
fi

# 8d 顶层出现多个 → 报错且不挑选
mkdir -p "$H8/multi/.forge"
printf 'manager_url = "https://a.example"\nmanager_url = "https://b.example"\n' > "$H8/multi/.forge/config.toml"
if out="$(run_no_manager_url "$H8" "$H8/multi" 2>&1)"; then
  bad "8d 顶层多个 manager_url 时居然挑了一个"
else
  case "$out" in *'无法判断该用哪个'*) ;; *) false ;; esac && pass "8d 顶层多个 manager_url → 拒绝二选一" || bad "8d 报错原因不对：$(printf '%s' "$out" | tail -2 | tr '\n' '|')"
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 9：更新锁 —— 别的进程持有时直接放弃，不排队、不静默等 ════════════════"
H9="$(mk_home 9)"
R9="$(root_of "$H9")"
mkdir -p "$R9"
sleep 30 & SLEEP_PID=$!
printf '%s' "$SLEEP_PID" > "$R9/.update.lock"
if out="$(run_installer "$H9" 2>&1)"; then
  bad "锁被活进程占着却装成功了"
else
  case "$out" in *'另一次 forge 安装/更新正在进行'*) ;; *) false ;; esac && pass "锁被活进程占着 → 拒绝安装（并报出了 pid）" || bad "拒绝了但原因不对：$(printf '%s' "$out" | tail -2 | tr '\n' '|')"
fi
kill "$SLEEP_PID" 2>/dev/null; wait "$SLEEP_PID" 2>/dev/null
# 残留锁（pid 已不存在）要**明确报出来并给出手工删除的命令**，而不是自动删
printf '%s' '999999' > "$R9/.update.lock"
if out="$(run_installer "$H9" 2>&1)"; then
  bad "残留锁却装成功了"
else
  case "$out" in *'锁文件残留'*) ;; *) false ;; esac && pass "残留锁被识别为『残留』而不是『正在运行』（这两种情况的下一步完全相反）" || bad "残留锁的原因没报对：$(printf '%s' "$out" | tail -2 | tr '\n' '|')"
  case "$out" in *'Remove-Item'*) ;; *) false ;; esac && pass "残留锁给出了可照做的删除命令" || bad "残留锁没给出下一步命令"
fi
[ -f "$R9/.update.lock" ] && pass "没有自动删掉锁文件（pid 复用会误伤，代价由人判断）" || bad "锁文件被自动删掉了"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 10：锁的清理（成功路径结束后不留锁）════════════════════════════════"
[ ! -e "$R1/.update.lock" ] && pass "用例 1 成功安装后没有留下锁文件" || bad "成功路径留下了锁文件"
tmp_left="$(find "$H1/tmp" -maxdepth 1 -name 'forge-install-*' 2>/dev/null | wc -l | tr -d ' ')"
[ "$tmp_left" = "0" ] && pass "成功路径的临时下载目录已清理" || bad "临时下载目录残留 $tmp_left 个"

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "═══ 用例 11：ps1 源码自身的两条前提（它们坏了会让上面全部结论失效）══════════════"
#  ① UTF-8 BOM：Windows PowerShell 5.1 读**不带 BOM** 的 .ps1 会按本地 ANSI 代码页解，
#     中文注释变成乱码——而乱码不报错，只是把说明变成了没人看得懂的字节。
#  ② 无 Windows 换行/无 CRLF 混入不影响运行，所以不查；查的是"文件能被 pwsh 解析"。
# 🔴 变量名后面**直接跟一个非 ASCII 字符**时，bash 会把它当成同一个名字的一部分
#    （`$MDIR）` 被解析成变量 `MDIR）`），在 `set -u` 下当场 "unbound variable"。
#    今天在这份脚本里踩了三次，每次的现象都只是"某一行莫名报未定义变量"。判据是机械的，
#    所以做成检查而不是纪律：凡 `$name` 后面紧跟非 ASCII 字符，一律要写成 `${name}`。
#    （`${name}` / `$(...)` 不匹配这个模式，所以不会误报。）
badvar="$(grep -nE '[$][A-Za-z_][A-Za-z0-9_]*[^ -~]' "${BASH_SOURCE[0]}" | grep -vE '^[0-9]+:[[:space:]]*#' || true)"
if [ -z "$badvar" ]; then
  pass "没有"变量名紧跟非 ASCII 字符"的写法（这种写法在 set -u 下会报 unbound variable）"
else
  bad "有变量名紧跟非 ASCII 字符（要写成 花括号 形式）：$(printf '%s' "$badvar" | head -3 | tr '\n' '|')"
fi
bom="$(head -c 3 "$PS1" | xxd -p)"
[ "$bom" = "efbbbf" ] && pass "带 UTF-8 BOM（PS 5.1 才不会把中文按 ANSI 读成乱码）" || bad "缺 UTF-8 BOM（head -c 3 = ${bom}）"
cat > "$WORK/parse.ps1" <<'PARSE'
$errs = $null
$null = [System.Management.Automation.Language.Parser]::ParseFile($env:PARSE_TARGET, [ref]$null, [ref]$errs)
if ($errs -and $errs.Count -gt 0) {
  $errs | ForEach-Object { Write-Host ("PARSE ERROR: " + $_.Message + " @ line " + $_.Extent.StartLineNumber) }
  exit 1
}
Write-Host "parse ok"
PARSE
if parse_out="$(PARSE_TARGET="$PS1" "$PWSH" -NoProfile -NonInteractive -File "$WORK/parse.ps1" 2>&1)"; then
  say "  $parse_out"
  # 🔴 **这句原来写的是「含 PS 5.1 的解析器」——那是假的，2026-09-15 改掉。**
  # `$PWSH` 是 pwsh（PowerShell 7），而 `[Parser]::ParseFile` 用的就是**它自己那个引擎的解析器**，
  # 没有任何"按 5.1 语义解析"的开关。声明成 5.1 的后果不是一句措辞：
  # **它让人以为这个引擎上的绿色覆盖了 5.1**，而 5.1 上真实存在的差异它一条都测不到。
  # 2026-09-15 在真 Windows（5.1.26100.9168）上实测到的两条，本套件**结构上都看不见**：
  #   ① `System.Net.Http` 程序集 5.1 默认**不加载**（`New-Object System.Net.Http.HttpClient*`
  #      报 TypeNotFound），而 pwsh 7 直接就有 ⇒ 安装器在真 Windows 上走不到下载，这里全绿；
  #   ② `.ps1` 不带 BOM 时 5.1 按系统 ANSI（中文 Windows = GBK）解码 ⇒ 产出 22 个解析错误，
  #      而 pwsh 7 默认按 UTF-8 读 ⇒ 这里同样全绿。
  # ⇒ 本行只声明它真正证明了的那件事；引擎差异见文件头「诚实边界」新增的那一条。
  pass "ps1 语法解析通过（解析器 = $("$PWSH" -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()')；**这不是 PS 5.1**，引擎差异见文件头）"
else
  say "$parse_out" | sed 's/^/    /'
  bad "ps1 解析失败"
fi

# ═════════════════════════════════════════════════════════════════════════════
say ""
say "══════════════════════════════════════════"
say "通过 $PASSES 项，失败 $FAILS 项"
say ""
say "⚠ 本机（$(uname -s)/$(uname -m)）能验的到此为止。**没有验过**的（只有真 Windows 能验，"
say "  docs/design/34 §5.2 第 9-12 项）：exe 被『正在运行』锁住时的改名行为、写用户级 PATH、"
say "  bin\\forge.cmd 的参数与退出码转发、停旧 daemon。这轮绿**不等于** Windows 已支持。"
say "🔴 再加一层边界：**本套件跑的是 pwsh（PowerShell 7），不是目标解释器 powershell.exe（5.1）**"
say "  ——引擎差异在每一行输出上都看不出来。2026-09-15 真机实测到两条本套件结构上测不到的："
say "    · System.Net.Http 程序集 5.1 默认不加载（安装器走不到下载）；"
say "    · 产物不带 BOM 时 5.1 按 GBK 解码（22 个解析错误）。"
say "  详见本文件头「诚实边界」那一节。"
if [ "$FAILS" -ne 0 ]; then
  say "✕ PowerShell 安装器验证未通过"
  exit 1
fi
say "✓ PowerShell 安装器验证通过（本机范围）"
exit 0
