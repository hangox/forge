#!/usr/bin/env bash
# scripts/test-forge-installer.sh —— 真跑一遍两个安装脚本（对着一个假 manager），不是读代码
#
# 【为什么要有这个文件】安装脚本的正确性没法靠"看一眼 + bash -n"确认：它的失败形态全是
# "什么都没发生"或"装了个坏东西但装完了"。尤其是这几条只能真执行才知道：
#   - sha 不匹配时**必须在对现有安装动手之前**停下（先落 tmp、后 rename 的顺序是否真的成立）；
#   - 软链切换之后 readlink 到底指向谁；
#   - install-source.toml 是不是恰好只有那两个字段（Rust 侧 deny_unknown_fields 会因多一个
#     字段而静默解析失败）；
#   - 项目发现的 HOME 边界（`$HOME/.forge/config.toml` 绝不能被当成工程配置）。
#
# 【安全边界，改这个文件前先读】
#   ① 全程用 `HOME=<临时目录>`，绝不碰真实 `~/.local` / `~/.forge`；
#   ② 🔴 PATH 里**不放**任何真实的 forge。安装脚本升级前会执行 `forge daemon stop` —— 如果
#      PATH 能解析到人家的真 forge，这条测试就会去停**真人正在用的 daemon**。需要"已装 forge"
#      这个前提时，用沙箱里造的假 forge 顶替。
#   ③ 假 manager 只监听 127.0.0.1 —— 走的是 install-core.sh 里那条"本机豁免"，
#      不是靠任何绕过开关（政策没有开关：其余明文 http 一律响亮报错，用例 6g 验的就是这条）。
#
# 用法：bash scripts/test-forge-installer.sh
set -uo pipefail

# 🔴 2026-09-16（docs/verification/26 §25）：**本文件的检查一律不用 `printf … | grep -q`。**
#   在 `set -o pipefail` 下那条管道会**假红**：`grep -q` 命中即退出，而 `printf` 对**多行**输出
#   是**分多次 write** ⇒ 匹配点之后那些行吃到 `EPIPE` ⇒ `SIGPIPE(13)` ⇒ pipefail 把 141 算成
#   整条管道失败 ⇒ 分支走到"失败了但原因不对"，而它 `tail` 打出来的**正是正确的原因**
#   （`bad` 的那些文案因此是**误导性诊断**）。
#   🔴 2026-09-17（§30.33 七 的降级）：**本段不给阈值、也不声称"与输出大小无关"**——
#     判据：**消费者早退时，生产者还有没有【未完成的 write】**（§20.5 / §22.1 三条合成）。
#           **大小、字节数都不是判据**（§25.1 的 C 格：同 715 B、同位置、单行 ⇒ 0/3000）。
#     ⚠️ 三组独立读数**互不相同**，且同一台机器上阈值随**生产者形态**在 **24 KB–64 KB** 间变。
#     空闲复现率约 0.4%、机器有背景负载时约 1%（**均为本机读数，不是 CI 上的**）。
#   ⇒ 一律写成 `case "$x" in *'PAT'*) ;; *) false ;; esac`：**无管道 ⇒ 结构上不可能**，
#     且退出码语义与 `grep -q` 逐位相同（0 = 命中 / 1 = 没命中）⇒ 外围的 `if` / `&&` / `||` 不用动。
#   ⚠️ `case` 里的引号串是**字面量**、`grep` 吃的是**正则**：本文件两处例外已就地注明
#     （`:320` 的 `\|` 交替拆成多个模式；`.forge` 里的 `.` 由"任意字符"收紧为字面点，
#      **只会让假绿变真红、不会反过来**）。

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/.." && pwd)"
CORE="$ROOT/forge-cc-plugin/skills/forge/install-core.sh"
PLUGIN_ENTRY="$ROOT/forge-cc-plugin/skills/forge/install-forge.sh"
WEB_INSTALL="$ROOT/manager/web/public/install.sh"

if ! command -v node >/dev/null 2>&1; then
  echo "✕ 需要 node 来起假 manager（本机 PATH 里找不到 node）" >&2
  exit 1
fi

# ── 输入前置断言 + 生成物准备（2026-09-05 reviewer 抓到 CI 首跑就红之后补的）──────────
#
# 🔴 为什么这一段必须在最前面，而不是等用例各自去撞：
#   `manager/web/public/install.sh` 是**生成物且已 gitignore**（manager/web/.gitignore），
#   CI 的干净 checkout 里根本没有这个文件。原先生成器只在用例 8 第一次被调用 ⇒ 用例 1/2/3/5/7
#   全部撞 `bash: .../install.sh: No such file or directory`，而**用例 8 自己是绿的**——
#   它通过的原因正是它把前面那些用例需要的文件生成了出来。一条绿灯替五条红打了掩护。
#   （本地永远复现不了：开发机上那个文件一直存在。这也是这次漏掉的真正原因。）
#
# 输入缺失要**一次响亮说清**，不要让同一个原因炸出五种不同措辞：那会把人导向"去查安装逻辑",
# 而真实原因只是"这个文件不在"。（§㉟ 同族：探针要能区分"没有"和"看不见"。）
missing_inputs=''
for f in "$CORE" "$PLUGIN_ENTRY"; do
  [ -s "$f" ] || missing_inputs="$missing_inputs
    $f"
done
if [ -n "$missing_inputs" ]; then
  echo "✕ 安装脚本 harness 的输入文件缺失，后面的用例全部没有意义，直接退出：" "$missing_inputs" >&2
  echo "  （$CORE 是唯一权威核心、$PLUGIN_ENTRY 是 skill 入口；两者都在仓库里，缺失说明 checkout 不完整）" >&2
  exit 1
fi

# 生成物：先造出来再跑用例。CI 与本地走同一条路径，不给"本机恰好有残留文件"这种假绿留空间。
GEN="$ROOT/scripts/build-web-install-sh.sh"
if [ ! -s "$GEN" ]; then
  echo "✕ 生成器不存在或为空：$GEN" >&2
  exit 1
fi
if ! gen_out="$(bash "$GEN" 2>&1)"; then
  echo "✕ 生成 install.sh 失败，先修生成器（下面是它的完整输出）：" >&2
  printf '%s\n' "$gen_out" | sed 's/^/    /' >&2
  exit 1
fi
if [ ! -s "$WEB_INSTALL" ]; then
  echo "✕ 生成器报告成功，但产物仍然不存在/为空：$WEB_INSTALL" >&2
  echo "  ⇒ 这是生成器的假成功，别往下跑用例。它的输出：" >&2
  printf '%s\n' "$gen_out" | sed 's/^/    /' >&2
  exit 1
fi
printf '%s\n' "输入就绪（原始事实）：core=$(wc -c < "$CORE" | tr -d ' ')B  plugin_entry=$(wc -c < "$PLUGIN_ENTRY" | tr -d ' ')B  web_install=$(wc -c < "$WEB_INSTALL" | tr -d ' ')B（已生成）"

WORK="$(mktemp -d)"
FAILS=0
PASSES=0
SKIPS=0

say()  { printf '%s\n' "$*"; }
pass() { PASSES=$((PASSES + 1)); printf '  ✓ %s\n' "$*"; }
bad()  { FAILS=$((FAILS + 1)); printf '  ✕ %s\n' "$*"; }
# 跳过的用例要**单独计数并进汇总行**：CI 的 evidence 契约只读「通过 N 项」（且 minTotal: 1），
# 不锚定条数 ⇒ 少了 N 条不会让任何东西变红。至少要让它在这行里留下痕迹（docs/design/37 §5.4）。
skip() { # $1=原因 $2=跳过了几条断言（默认 1）
  SKIPS=$((SKIPS + ${2:-1}))
  printf '  ⊘ %s（跳过 %s 条断言）\n' "$1" "${2:-1}"
}

# ── 断言助手（**必须在全部用例之前**，2026-09-17 reviewer 实测的坑）──────────────────
# ⚠️ 它原先放在 6h 前面才定义，而 **6a–6g 全在它之前** ⇒ 那几格里写 `has …` 会得到
#    `has: command not found`。要命的是：**那是一条恒红的断言**——变异跑里它也红，于是
#    "坏守卫"与"真的拦住了"在这一读上完全同形（§㊺）。⇒ 定义上移到这里，结构上不可能再犯；
#    靠"记得别在 6a 用它"过不了 §㊽ 那条判据（下一个人想统一风格时，想要的正是 has()）。
#
# ⚠️ **极性陷阱**：本文件既有的内联写法 `if case "$x" in *PAT*) ;; *) false ;; esac; then bad "…"`
#    表达的是"**含** PAT ⇒ 失败"，它只配**否定式**断言（"不许出现 X"）。写**肯定式**断言
#    （"必须出现 Y"）时极性正好相反，照抄那个形状会得到"命中就报错、缺席就通过"——而它打出的
#    文案会指着一条**确实存在**的证据说"没看到"。**可复现**：把 6a 那条 `has … || bad …` 换回内联
#    形态再跑 ⇒ 通过 52 / 失败 1，且那行证据就印在失败文案下一行（这里原先写的是"实测：三处肯定式
#    齐红"——那三次没留原始输出，换成这条你能自己跑的；机制与那三次完全相同）。
#    ⇒ 肯定式一律用 has()（或 `has … || bad …`）；否定式仍可沿用内联 case。
has() { case "$1" in *"$2"*) return 0 ;; *) return 1 ;; esac; }
# ── 断言助手自测（**诊断用，不是覆盖**）────────────────────────────────────────
# 助手本身坏掉时，下面每一条失败信息都会**指着实现说事**，而真实原因是它没在工作：
# reviewer 实测把 has() 改成恒真（`has() { return 0; }`）⇒ ✓46 ✕6，而那 6 条全部把原因
# 说成了"实现把来源说错了"。⇒ 让它自己先响一声，把"助手坏了"从"实现坏了"里分出来。
# 两态都打印（成败各一行、值不同）——只在这条坏掉时打印的话，"助手没跑"和"助手正常"
# 在输出上同形（§108）。
if has "abc" "b" && ! has "abc" "z"; then
  printf '  · 断言助手自测：has() 肯定/否定两态都正常\n'
else
  bad "断言助手 has() 坏了（肯定/否定两态没能同时成立）⇒ 下面所有失败信息都可能指向错误的原因"
fi

# 每条用例一个独立沙箱 HOME + 干净 PATH
mk_home() {
  local h="$WORK/home-$1"
  mkdir -p "$h/.local/bin" "$h/sandbox-bin"
  printf '%s' "$h"
}
run_in_home() { # $1=home 之后是命令
  # FORGE_MANAGER_URL 指到假 manager：不指的话 install.sh 会照设计去打默认生产域名，
  # 而这个仓库的生产 manager 此刻还没有该端点（用例 1 第一次跑就是这样失败的）。
  local h="$1"; shift
  HOME="$h" PATH="$h/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL="http://127.0.0.1:$MPORT" bash "$@"
}

# ── 假 manager：对 /v1/client/download/<platform> 返回一个 gzip 的"假 forge 二进制" ──
# 行为开关全走环境变量（不靠重启）：坏 sha / 缺响应头 / 404 三个注入点。
start_manager() { # $1=X-Forge-Client-Version（默认 9.9.9）；打印 "port dir pid"
  local dir="$WORK/manager" want_version="${1:-9.9.9}" payload_kind="${2:-good}"
  mkdir -p "$dir"
  # 🔴 2026-09-16 修夹具：假二进制的版本取自 `$want_version`，**不再写死 9.9.9**。
  # 原来的 heredoc 写死 9.9.9，于是第二次 `start_manager 9.9.10` 会把调用方刚改好的 payload
  # **覆盖回旧内容**，而响应头仍是 9.9.10 ⇒ 那个"升级"用例其实每次都装同一份二进制。
  # 它一直没被发现，是因为旧断言只看**软链目标**（由响应头推出）；2026-09-16 加了一条
  # 「live 上跑的必须是新版本」的断言之后，它当场露馅（docs/design/37 的 D4 验收顺带修的）。
  if [ "$payload_kind" = broken ]; then
    # 自检必须失败的载荷：`--version` 非零退出（模拟"下载到的东西根本跑不起来"）。
    printf '#!/usr/bin/env bash\necho "boom" >&2\nexit 3\n' > "$dir/fake-forge"
  else
  printf '#!/usr/bin/env bash\ncase "$1" in\n  --version) echo "forge %s" ;;\n  *) exit 0 ;;\nesac\n' "$want_version" > "$dir/fake-forge"
  fi
  chmod +x "$dir/fake-forge"
  gzip -9 -n -c "$dir/fake-forge" > "$dir/payload.gz"
  cat > "$dir/server.mjs" <<'SRV'
import http from 'node:http';
import fs from 'node:fs';
import crypto from 'node:crypto';
const dir = process.env.FAKE_MANAGER_DIR;
const gz = fs.readFileSync(dir + '/payload.gz');
const real = crypto.createHash('sha256').update(gz).digest('hex');
const server = http.createServer((req, res) => {
  const mode = fs.readFileSync(dir + '/mode', 'utf8').trim(); // ok | badsha | noheaders | notfound
  if (mode === 'notfound' || !req.url.startsWith('/v1/client/download/')) {
    res.writeHead(404, { 'content-type': 'text/html' });
    return res.end('<html>forge manager index</html>'); // 故意像 SPA 回落的产物
  }
  const headers = { 'content-type': 'application/octet-stream' };
  if (mode !== 'noheaders') {
    headers['X-Forge-Client-Version'] = process.env.FAKE_VERSION || '9.9.9';
    headers['X-Forge-Client-Sha256'] = mode === 'badsha' ? real.replace(/^./, real[0] === 'a' ? 'b' : 'a') : real;
  }
  res.writeHead(200, headers);
  res.end(gz);
});
server.listen(0, '127.0.0.1', () => console.log(String(server.address().port)));
SRV
  printf 'ok' > "$dir/mode"
  FAKE_MANAGER_DIR="$dir" FAKE_VERSION="$want_version" nohup node "$dir/server.mjs" > "$WORK/manager.out" 2>&1 &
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

set_mode() { printf '%s' "$2" > "$1/mode"; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}

cleanup() {
  [ -n "${MANAGER_PID:-}" ] && kill "$MANAGER_PID" 2>/dev/null
  rm -rf "$WORK" 2>/dev/null || true
}
trap cleanup EXIT

# 起假 manager（pid 由 start_manager 一并报出来，不靠 pgrep——CI 的 slim 镜像未必有 procps）
read -r MPORT MDIR MANAGER_PID <<<"$(start_manager)"
[ -n "$MPORT" ] || { echo "✕ 拿不到假 manager 端口" >&2; exit 1; }
say "假 manager: http://127.0.0.1:$MPORT  (目录 $MDIR, 真 payload sha256=$(sha256_of "$MDIR/payload.gz"))"


say ""
say "═══ 用例 1：web 入口 install.sh 全新安装（干净 HOME、PATH 里没有 forge）═══"
H1="$(mk_home 1)"
[ ! -e "$H1/.local/bin/forge" ] && say "  （前置事实：沙箱里原本没有 forge）"
if out="$(run_in_home "$H1" "$WEB_INSTALL" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  # 🔴 2026-09-16 改布局（docs/design/37 §2.3）：落点从 `lib/forge/<版本>/forge` 改成
  #    `lib/forge/forge`（稳定真身路径）。下面这几条断言因此是【按新设计重写的】，不是
  #    "改到能过"——旧断言写死了版本目录，而版本目录正是这次要消灭的东西。
  LIVE1="$H1/.local/lib/forge/forge"
  LINK="$H1/.local/bin/forge"
  [ -x "$LIVE1" ] && pass "live 真身已落地且可执行（lib/forge/forge，路径不带版本号）" || bad "缺 $LIVE1"
  [ -L "$LINK" ] && [ "$(readlink "$LINK")" = "$LIVE1" ] && pass "软链指向 live（原子切换后回读一致）" || bad "软链不对：$(readlink "$LINK" 2>/dev/null || echo 非软链)"
  if [ "$("$LIVE1" --version 2>&1)" = "forge 9.9.9" ]; then pass "装好的二进制能跑 --version"; else bad "跑不起来"; fi
  # 反面：旧布局那个版本目录**不该**被建出来。留着它不会报错，只会让"This 是旧布局"和
  # "这是新布局"看起来一样——所以这里必须显式断言它不存在。
  [ ! -e "$H1/.local/lib/forge/9.9.9" ] && pass "没有建版本目录（新布局：版本号不进 live 路径）" || bad "仍然建了 9.9.9/ 版本目录"
  SRC="$H1/.forge/install-source.toml"
  if [ -f "$SRC" ]; then
    content="$(cat "$SRC")"
    say "    install-source.toml 原文：$(printf '%s' "$content" | tr '\n' '|')"
    if [ "$content" = "manager_url = \"http://127.0.0.1:$MPORT\"
channel = \"stable\"" ]; then
      pass "install-source.toml 恰好只有 §九.1 的两个字段（不多一个，Rust 侧 deny_unknown_fields 才不会静默失败）"
    else
      bad "install-source.toml 内容与 §九.1 示例不一致（多出/缺少字段）"
    fi
  else
    bad "没写 install-source.toml —— forge update 之后会读不到来源"
  fi
  leftovers="$(find "$H1/.local/lib/forge" -name 'forge.*' ! -name forge 2>/dev/null | wc -l | tr -d ' ')"
  [ "$leftovers" = "0" ] && pass "没有残留的临时文件（forge.XXXXXX）" || bad "残留 $leftovers 个临时文件"
else
  say "$out" | sed 's/^/    /'
  bad "全新安装居然失败了"
fi

say ""
say "═══ 用例 2：sha256 不匹配 → 必须失败，且**完全不动**已装好的那份 ═══"
# 这是"先落 tmp、确认好了再 rename"这条顺序唯一能被证伪的地方：一个先覆盖再校验的实现
# 在这里会留下一个坏的二进制，而它的退出码同样是失败、输出同样刺眼。
BEFORE_LINK="$(readlink "$H1/.local/bin/forge")"
BEFORE_SHA="$(sha256_of "$LIVE1")"
set_mode "$MDIR" badsha
if out="$(run_in_home "$H1" "$WEB_INSTALL" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "sha 不匹配却仍然安装成功 —— 校验形同虚设"
else
  case "$out" in *'sha256 不匹配'*) ;; *) false ;; esac && pass "拒绝了：报的是 sha256 不匹配（不是模糊的'安装失败'）" || bad "失败了但原因不对：$(printf '%s' "$out" | tail -3)"
fi
AFTER_LINK="$(readlink "$H1/.local/bin/forge")"
AFTER_SHA="$(sha256_of "$LIVE1")"
[ "$BEFORE_LINK" = "$AFTER_LINK" ] && [ "$BEFORE_SHA" = "$AFTER_SHA" ] && pass "现有安装的软链与文件逐字节未变（失败发生在动手之前）" || bad "被改动了：link $BEFORE_LINK → $AFTER_LINK"
leftovers="$(find "$H1/.local/lib/forge" -name 'forge.*' ! -name forge 2>/dev/null | wc -l | tr -d ' ')"
[ "$leftovers" = "0" ] && pass "失败路径也没留临时文件" || bad "失败后残留 $leftovers 个临时文件"
set_mode "$MDIR" ok

say ""
say "═══ 用例 3：manager 不回响应头 → 宁可不装，也不能退化成跳过校验 ═══"
set_mode "$MDIR" noheaders
BEFORE_SHA="$(sha256_of "$LIVE1")"
if out="$(run_in_home "$H1" "$WEB_INSTALL" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "缺响应头居然还装成功了"
else
  case "$out" in *'X-Forge-Client'*) ;; *) false ;; esac && pass "明确报出缺哪个头（而不是静默放行）" || bad "失败但没有说明原因：$(printf '%s' "$out" | tail -3)"
fi
[ "$BEFORE_SHA" = "$(sha256_of "$LIVE1")" ] && pass "现有安装未被动过" || bad "现有安装被改了"
set_mode "$MDIR" ok

say ""
say "═══ 用例 4：端点 404（manager 还没有这个功能）→ 响亮失败，且不被 HTML 骗过 ═══"
set_mode "$MDIR" notfound
if out="$(run_in_home "$H1" "$WEB_INSTALL" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "404 居然装成功了"
else
  pass "404 被 curl -f 当场判失败（没把一份 HTML 当二进制往下解）"
fi
set_mode "$MDIR" ok

say ""
say "═══ 用例 5：升级路径——**live 路径跨版本不变**、旧版进 versions/ 归档（回滚能力的前提）═══"
# 换代版本再装一次。`start_manager <版本>` 会把假二进制**重新生成**成那个版本
# （见它上面的注释：这一步原先写死 9.9.9，会让这个用例名不副实），
# 而假 manager 启动时把 gz 读进了内存 ⇒ 必须重启它才会重读 payload。
kill "$MANAGER_PID" 2>/dev/null; sleep 0.3
read -r MPORT MDIR MANAGER_PID <<<"$(start_manager 9.9.10)"
say "  （重启假 manager 到新 payload，端口 ${MPORT}）"
# 🔴 这一组是本次改动（docs/design/37 §2.3）**唯一真正要证明的东西**：
#    升级前后 live 路径必须**逐字相同**——macOS 的本地网络授权记录锚在
#    (可执行文件路径, 签名标识) 上，路径一变记录就作废、用户要重新点一次弹窗。
LINK_BEFORE="$(readlink "$H1/.local/bin/forge")"
if out="$(HOME="$H1" PATH="$H1/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL="http://127.0.0.1:$MPORT" bash "$WEB_INSTALL" 2>&1)"; then
  pass "升级到 9.9.10 成功"
  [ "$("$LIVE1" --version 2>&1)" = "forge 9.9.10" ] && pass "live 上是新版本（9.9.10）" || bad "live 版本不对：$("$LIVE1" --version 2>&1)"
  [ "$(readlink "$H1/.local/bin/forge")" = "$LIVE1" ] && pass "软链仍指向**同一条** live 路径（升级没有换路径）" || bad "软链变了：$(readlink "$H1/.local/bin/forge")"
  [ "$LINK_BEFORE" = "$(readlink "$H1/.local/bin/forge")" ] && pass "★ live 路径升级前后逐字相同（这正是 LNP 授权能被复用的前提）" || bad "★ live 路径变了：$LINK_BEFORE → $(readlink "$H1/.local/bin/forge")"
  ARC="$H1/.local/lib/forge/versions/9.9.9/forge"
  [ -x "$ARC" ] && pass "旧版本进了 versions/9.9.9/ 归档" || bad "没有归档：缺 $ARC"
  [ "$("$ARC" --version 2>&1)" = "forge 9.9.9" ] && pass "归档里是【旧】版本（9.9.9）——归档名取的是 live 自报版本，不是新版本号" || bad "归档内容不对：$("$ARC" --version 2>&1)"
  # 回滚：把归档硬链接回 live 的同目录再原子改名。判据落在"回滚后能跑出旧版本"。
  RTMP="$H1/.local/lib/forge/forge.rollback.$$"
  if ln "$ARC" "$RTMP" 2>/dev/null && mv -f "$RTMP" "$LIVE1" 2>/dev/null; then
    [ "$("$LIVE1" --version 2>&1)" = "forge 9.9.9" ] && pass "回滚演练：活链回 versions/9.9.9 后 live 报 9.9.9" || bad "回滚后版本不对：$("$LIVE1" --version 2>&1)"
  else
    rm -f "$RTMP" 2>/dev/null
    bad "回滚演练失败：无法把归档硬链接回 live 同目录"
  fi
  [ ! -e "$H1/.local/lib/forge/9.9.10" ] && [ ! -e "$H1/.local/lib/forge/9.9.9" ] && pass "仍未建任何版本目录（live 路径保持不带版本号）" || bad "出现了版本目录"
  vers="$(ls "$H1/.local/lib/forge" | tr '\n' ' ')"
  say "  原始事实：lib/forge 下有 → $vers"
else
  say "$out" | sed 's/^/    /'
  bad "升级失败"
fi

say ""
say "═══ 用例 6：项目发现边界（插件入口），逐条对照 Rust discover_with_home ═══"
H6="$(mk_home 6)"
# 造一个真工程目录 + 一个 gradle-only 目录；同时**故意**在 HOME 放一份全局配置，
# 它是这条边界存在的唯一理由：没有边界时，HOME 之下的普通目录会把全局配置当工程配置读。
mkdir -p "$H6/proj/.forge" "$H6/proj/app/src" "$H6/plain" "$H6/nohttps/.forge" "$H6/multi/.forge" "$H6/tbl/.forge"
printf 'name = "acme_x"\nmanager_url = "https://forge.example.com"\ntoken = "tok_x"\n' > "$H6/proj/.forge/config.toml"
# HOME 下的全局配置要**先建目录再重定向**：重定向失败的报错是 shell 打的，`2>/dev/null` 挡不住，
# 上一版把 mkdir 写在 `||` 后面就出现了"文件其实建成功了、stderr 却先吐一行错误"的脏输出。
mkdir -p "$H6/.forge"
printf 'name = "global-config"\n' > "$H6/.forge/config.toml"
printf 'manager_url = "http://10.0.7.238:8081"\n' > "$H6/nohttps/.forge/config.toml"
printf 'manager_url = "https://a.example"\nmanager_url = "https://b.example"\n' > "$H6/multi/.forge/config.toml"
printf '[images]\nfoo = "x"\n[run]\nmanager_url = "https://in-a-table.example"\n' > "$H6/tbl/.forge/config.toml"

expect_fails_with() { # $1=标签 $2=期望串 $3=home $4=cwd 之后: 脚本
  # ⚠️ 可选：调用方设 EFW_ENV 时把它作为**环境变量赋值前缀**注入（如 `EFW_ENV="VAR=值"`），
  #    按空格拆成若干个 `NAME=value` 传给被测脚本。
  #    🔴 2026-09-17 加：web 产物的默认 manager 地址已从"写死的生产域名"改成**产物里的占位符，由 manager-web 按部署配置的
  #    FORGE_PUBLIC_URL 替换（**不来自请求**）** ⇒ 直接 `bash 产物`（不经过 manager-web）时它**没有可用
  #    默认值**，会先死在地址校验那一步。所以凡是要"跑到后面某一步"的用例都必须显式给地址，
  #    否则测到的是地址校验、不是它真正要测的东西。
  #    ⚠️ 用 `env` 而不是把它当赋值前缀：**POSIX 规定赋值词必须字面出现、不能是展开的产物**
  #    ⇒ 写成 `... ${EFW_ENV:-} bash …` 时 bash 会把展开出来的 `VAR=value` 当成**命令名**
  #    （实测报 `FORGE_MANAGER_URL=http://…: No such file or directory`）。
  #    `env` 接受 `NAME=value` 作为它的操作数，所以走它。
  #    （`${EFW_ENV:-}` 故意不加引号：这里要的就是按空格拆开。）
  local label="$1" want="$2" h="$3" cwd="$4"; shift 4
  local out
  if out="$(cd "$cwd" && HOME="$h" PATH="$h/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" env ${EFW_ENV:-} bash "$@" 2>&1)"; then
    bad "$label —— 本该失败却成功了"
    printf '%s\n' "$out" | tail -4 | sed 's/^/      /'
  else
    if case "$out" in *"$want"*) ;; *) false ;; esac; then
      pass "${label}（报的是「${want}」，不是笼统失败）"
    else
      bad "$label —— 失败了但原因不对，实际输出尾部："
      printf '%s\n' "$out" | tail -5 | sed 's/^/      /'
    fi
  fi
  return 0
}

# 6a 当前目录就是工程根 → 能发现 manager_url（会真的去连那个 https 地址，所以只看它有没有
#     走到"开始下载"那一步；用假 manager 的 127.0.0.1 才能跑完，故这一条单独配一个 https 豁免
#     不出的场景：只断言它不再报"没找到配置"）
out="$(cd "$H6/proj" && HOME="$H6" PATH="$H6/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
if case "$out" in *'没找到 .forge/config.toml'*) ;; *) false ;; esac; then
  bad "6a 工程根本身被发现成'不是 forge 工程'"
elif case "$out" in *'从 https://forge.example.com 安装'*) ;; *) false ;; esac; then
  pass "6a cwd=工程根 → 发现到 manager_url 并进入下载阶段（真联网可能失败，这里只判它走对了路）"
  # 6a 走不到"装成功"（它打的是真实生产域名），但这行 note 在下载【之前】就打了 ⇒ 可以顺带钉住
  # 「工程配置那一支的来源标签」。与 6l 一起：同一根轴两点齐红（reviewer 的 MUT-4 实测）。
  has "$out" '地址来源：工程配置' || bad "6a 成功后 note 没把地址来源说成工程配置（实打的是：$(printf '%s' "$out" | LC_ALL=C /usr/bin/grep -a -m1 '地址来源')）"
else
  bad "6a 走到了预期外的阶段：$(printf '%s' "$out" | tail -4 | tr '\n' '|')"
fi
[ -n "$out" ] && :

# 6b 工程子目录 → 同样发现到根
out="$(cd "$H6/proj/app/src" && HOME="$H6" PATH="$H6/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" bash "$PLUGIN_ENTRY" 2>&1)"
case "$out" in *"$H6/proj"*) ;; *) false ;; esac && pass "6b 子目录 → 向上找到工程根 $H6/proj" || bad "6b 子目录没找到工程根：$(printf '%s' "$out" | tail -3)"

# 6c 🔴 核心边界：HOME 下有全局配置，cwd 是 HOME 里一个非工程目录 → 绝不能把全局配置当工程配置
expect_fails_with "6c HOME/.forge/config.toml 不被当成工程配置" '没找到 .forge/config.toml' "$H6" "$H6/plain" "$PLUGIN_ENTRY"

# 6d HOME 本身是符号链接 → 边界仍然生效（Rust 侧对 home 做 canonicalize 的那个坑）
mkdir -p "$WORK/real-home-for-6d/.forge"
printf 'name = "global"\n' > "$WORK/real-home-for-6d/.forge/config.toml"
mkdir -p "$WORK/real-home-for-6d/plain"
ln -s "$WORK/real-home-for-6d" "$WORK/link-home"
out="$(cd "$WORK/link-home/plain" && HOME="$WORK/link-home" PATH="/bin:/usr/bin:/usr/sbin:/sbin" bash "$PLUGIN_ENTRY" 2>&1)"
# ⚠️ 就地说明（见文件头那段）：这里原本是 `grep -q 'A\|B'`（BRE 交替）。`case` 没有交替，
#    所以拆成两个模式 —— 本文件唯一一处"正则 → 多模式"的转换，其余都是字面量直搬。
if case "$out" in *'HOME 指向的目录不存在'*|*'没找到 .forge/config.toml'*) ;; *) false ;; esac; then
  pass "6d HOME 是 symlink 时边界仍生效（没有把 ~/.forge/config.toml 当工程配置）"
else
  bad "6d symlink HOME 下行为不对：$(printf '%s' "$out" | tail -4 | tr '\n' '|')"
fi

# 6e 表内的同名键不算顶层（宽松 grep 会误抓它）
expect_fails_with "6e [run] 表里的 manager_url 不被误抓为顶层键" '没有顶层的 manager_url' "$H6" "$H6/tbl" "$PLUGIN_ENTRY"
# 6f 顶层出现多个 → 报错且不挑选
expect_fails_with "6f 顶层多个 manager_url → 拒绝二选一" '无法判断该用哪个' "$H6" "$H6/multi" "$PLUGIN_ENTRY"
# 6g 非本机明文 http → 响亮拒绝，并给出 https / 本机 / 显式豁免三条出路
expect_fails_with "6g 内网明文 http → 拒绝" '明文 http 且不是本机' "$H6" "$H6/nohttps" "$PLUGIN_ENTRY"

say ""
say "═══ 用例 6h～6j：插件入口的地址链补上『环境变量』那一环（2026-09-17，与 ps1 侧对齐）═══"
# 【为什么这三条必须有】改之前 sh 侧只认工程配置（ps1 侧一直就有 `$env:FORGE_MANAGER_URL`，见 8e）
# ⇒ 同一件事在 Windows 上做得到、在 mac/Linux 上做不到（docs/design/26 准则 4）。
# ⚠️ 三条各自钉的**不是同一件事**，缺哪条都有一种错误实现能全套通过：
#   6h 环境变量给了地址 ⇒ **不要求站在工程里**。改之前这一支会死在"没找到 .forge/config.toml"，
#      所以这条同时是"环境变量真的被读了"的哨兵（不看提示文案，只看它有没有走完整个安装）。
#   6i 环境变量与工程配置**同时存在** ⇒ 环境变量赢。判据是"请求打到了哪台 manager"，
#      不是"提示里写了什么"——一个读了环境变量、提示也照实写、却仍拿工程配置去下载的实现，
#      只有这条抓得住。
#   6j 来源标签跟着**实际**来源走，两个方向都断（ps1 侧 8b 是同一个形状：那边的默认值被
#      归因成"用户传的 -ManagerUrl"，把人指去查一个他根本没传的参数）。
#      ⚠️ 为什么必须两个方向：只断一向的话，"标签写死成环境变量"这个反向错误没有任何哨兵
#      ——而 6g 那条**两个方向都能过**（它只断言"明文 http 且不是本机"这句，不看前缀）。

# 6h 只给环境变量、**站在一个非工程目录里**（不给的话这里必报"没找到配置"）
H6H="$(mk_home 6h)"
mkdir -p "$H6H/plain"
out="$(cd "$H6H/plain" && HOME="$H6H" PATH="$H6H/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL="http://127.0.0.1:$MPORT" bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
if [ "$rc" -ne 0 ]; then
  bad "6h 环境变量给了地址却没能装完（rc=${rc}）。完整输出："
  printf '%s\n' "$out" | sed 's/^/      /'
elif has "$out" '没找到 .forge/config.toml'; then
  bad "6h 明明给了 FORGE_MANAGER_URL，却仍然要求站在 forge 工程里"
elif ! has "$out" "http://127.0.0.1:$MPORT/v1/client/download/"; then
  bad "6h 装是装完了，但请求没有打到环境变量给的那台 manager。完整输出："
  printf '%s\n' "$out" | sed 's/^/      /'
elif ! has "$out" '地址来源：环境变量 FORGE_MANAGER_URL'; then
  bad "6h 提示里没有把地址来源说成环境变量：$(printf '%s' "$out" | tail -4 | tr '\n' '|')"
elif [ ! -x "$H6H/.local/bin/forge" ]; then
  bad "6h 报告成功，但沙箱里没有可执行的 forge 软链"
else
  pass "6h 只给环境变量、站在非工程目录里也能装完，且请求真打到它（软链 → $(readlink "$H6H/.local/bin/forge")）"
fi

# 6i 环境变量与（合法的 https）工程配置同时存在 → 环境变量赢；那个域名一个字都不许出现
H6I="$(mk_home 6i)"
out="$(cd "$H6/proj" && HOME="$H6I" PATH="$H6I/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL="http://127.0.0.1:$MPORT" bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
if [ "$rc" -ne 0 ]; then
  bad "6i 环境变量与工程配置同时在场时没能装完（rc=${rc}）。完整输出："
  printf '%s\n' "$out" | sed 's/^/      /'
elif has "$out" 'forge.example.com'; then
  bad "6i 工程配置里那个域名出现在了输出里 ⇒ 环境变量没有盖住工程配置"
elif ! has "$out" "http://127.0.0.1:$MPORT/v1/client/download/"; then
  bad "6i 没看到请求打到环境变量给的那台 manager。完整输出："
  printf '%s\n' "$out" | sed 's/^/      /'
elif ! has "$out" '地址来源：环境变量 FORGE_MANAGER_URL'; then
  bad "6i 成功路径的提示没说来源是环境变量（MUT-4 反证：把 note 里那个标签写死成别的值 ⇒ 本条应当红）"
else
  pass "6i 环境变量赢过工程配置（下载打的是 127.0.0.1:${MPORT}，工程配置里的域名一次都没被用）"
  say "    ⚠️ 改本条或 6l 之前先读这句：**来源标签这条轴上，MUT-2（validate 的 where）由 6j② 承重、"
  say "       MUT-4（forge_note 的标签）由 6a 与 6l 承重**；加这几条之前，后者【一条断言都没有】——"
  say "       放宽/删掉它们等于静默拆掉整条防线（note 是每次成功安装都会打的那行，出现频率最高）。"
fi

# 6j① 环境变量里的地址非法（cwd 是一个**有合法工程配置**的工程）⇒ 归因必须是环境变量
#     ⚠️ 断言落在**报错的第一行**（forge_die 打的那行 `✕ <来源> 里的……`）——首行就是标签本身，
#     拿它判"归因对不对"不受后续说明文案增删的影响。
out="$(cd "$H6/proj" && HOME="$H6" PATH="$H6/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL='not-a-url' bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
j1_first="$(printf '%s\n' "$out" | head -1)"
if [ "$rc" -eq 0 ]; then
  bad "6j① 非法的环境变量地址居然装成功了"
elif has "$j1_first" '工程配置'; then
  bad "6j① 错因被归到了『工程配置』上——用户根本没走那一环（说了但说错了）：${j1_first}"
elif ! has "$j1_first" '环境变量 FORGE_MANAGER_URL'; then
  bad "6j① 失败了但报错首行没说清是哪个来源：${j1_first}"
else
  pass "6j① 非法的环境变量地址被拒，且报错首行指名『环境变量 FORGE_MANAGER_URL』"
fi
# 6j② 反向：不给环境变量、工程配置里的地址非法 ⇒ 归因必须是工程配置，不许提环境变量
out="$(cd "$H6/nohttps" && HOME="$H6" PATH="$H6/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
j2_first="$(printf '%s\n' "$out" | head -1)"
if [ "$rc" -eq 0 ]; then
  bad "6j② 非法的工程配置地址居然装成功了"
elif has "$j2_first" '环境变量'; then
  bad "6j② 错因被归到了『环境变量』上——用户一个字都没设过（说了但说错了）：${j2_first}"
elif ! has "$j2_first" '工程配置'; then
  bad "6j② 失败了但报错首行没说清是哪个来源：${j2_first}"
elif ! has "$j2_first" "$H6/nohttps/.forge/config.toml"; then
  bad "6j② 首行说了『工程配置』但没指出是哪个文件（人无从下手）：${j2_first}"
else
  pass "6j② 非法地址的归因指向『工程配置 <文件>』（没有把锅甩给一个没设过的环境变量）"
fi

# 6l 🔴 工程配置那一支的【成功路径】——MUT-4 的第二点。
#    【为什么要新造一格】6a 的 cwd 在工程根、但配置指向真实生产域名 ⇒ 只能验到"进入下载阶段"，
#    走不到成功；note 那行"地址来源：工程配置 <文件>"因此【没有任何断言】（reviewer 的 MUT-4：把
#    note 的标签写死成"环境变量 FORGE_MANAGER_URL" ⇒ 全套 50/50 全绿）。这里把配置指向假 manager
#    （本机明文豁免），让它真的装完，那一行才验得到。
H6L="$(mk_home 6l)"
mkdir -p "$H6L/proj/.forge"
printf 'manager_url = "http://127.0.0.1:%s"\n' "$MPORT" > "$H6L/proj/.forge/config.toml"
out="$(cd "$H6L/proj" && HOME="$H6L" PATH="$H6L/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
if [ "$rc" -ne 0 ]; then
  bad "6l 工程配置指向假 manager 时没能装完（rc=${rc}）。完整输出："
  printf '%s\n' "$out" | sed 's/^/      /'
elif has "$out" '地址来源：环境变量'; then
  bad "6l 成功路径把来源说成了『环境变量』——用户一个字都没设过（说了但说错了），而这行是每次成功安装都会打的"
elif ! has "$out" '地址来源：工程配置'; then
  bad "6l 成功路径没有说清来源是工程配置：$(printf '%s' "$out" | LC_ALL=C /usr/bin/grep -a -m1 '地址来源')"
# ⚠️ 判据拆开写，不把"标签 + 变量路径"拼成一条模式：cwd 经 pwd -P 出来是 **canonical 路径**
#    （macOS `/var/…` → `/private/var/…`）⇒ 路径本身是子串，但"『地址来源：工程配置 』+ 逻辑路径"
#    不是子串（标签后面紧跟 /private/…）⇒ 拼起来必然假红（实测撞过）。
elif ! has "$out" "$H6L/proj/.forge/config.toml"; then
  bad "6l 说了『工程配置』但没指出是哪个文件（人无从下手）：$(printf '%s' "$out" | LC_ALL=C /usr/bin/grep -a -m1 '地址来源')"
elif ! has "$out" '当前工程'; then
  bad "6l 成功路径没带『当前工程 <root>』（工程配置那一支才有这个前提）：$(printf '%s' "$out" | LC_ALL=C /usr/bin/grep -a -m1 '地址来源')"
else
  pass "6l 工程配置那一支的成功路径如实报来源（『工程配置 <文件>』+『当前工程 <root>』），且没有提环境变量"
fi

# 6m 🔴 反向哨兵：**纯空白**的环境变量不是"没给"。
#    【为什么要钉它】ps1 侧用 IsNullOrWhiteSpace ⇒ 纯空白算没给、继续往下走；sh 侧刻意不同：
#    纯空白会走到 scheme 校验并响亮报错。这是**有意留的一格差异**（方向是"更响"不是"更静"），
#    而"一个『有意为之』没有任何东西钉它就是注释而不是决定"（reviewer）。
#    【两种实现输出不同形】当"给了" ⇒ 报「环境变量 FORGE_MANAGER_URL 里的 manager 地址不是一个 http(s) URL」；
#                            当"没给" ⇒ 报「…都没找到 .forge/config.toml」（cwd 故意选在非工程目录）。
out="$(cd "$H6/plain" && HOME="$H6" PATH="$H6/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL='   ' bash "$PLUGIN_ENTRY" 2>&1)"; rc=$?
if [ "$rc" -eq 0 ]; then
  bad "6m 纯空白的 manager 地址居然装成功了"
elif has "$out" '没找到 .forge/config.toml'; then
  bad "6m 纯空白的 env 被当成了『没给』（于是失败信息指向工程配置，把人指去查配置）——本脚本的约定是响亮报错"
elif ! has "$out" '环境变量 FORGE_MANAGER_URL'; then
  bad "6m 报错没有指名来源是环境变量：$(printf '%s' "$out" | head -1)"
else
  pass "6m 纯空白 env ⇒ 响亮报错并指名『环境变量 FORGE_MANAGER_URL』（没退化成『没找到工程配置』）"
fi

say ""
say "═══ 用例 7：更新锁——别的进程持有时直接放弃，不排队、不静默等 ═══"
H7="$(mk_home 7)"
mkdir -p "$H7/.local/lib/forge"
sleep 30 & SLEEP_PID=$!
printf '%s' "$SLEEP_PID" > "$H7/.local/lib/forge/.update.lock"
# 7a 🔴 直接 `bash 产物`（不经过 manager-web）时**没有可用默认地址**：默认值是构建期留下的
#     占位符，而占位符不是合法 URL ⇒ 必须在地址校验那一步**响亮失败**，不能静默装到别处。
#     ⚠️ 这条断言是 2026-09-17 改"单行安装 + 服务端填默认地址"时**把原来的写法转过来的**：
#      这一项原先靠产物里写死的生产域名通过；改成占位符之后那个前提没了，
#      于是同一份产物在"不给地址"下的正确行为，本身就成了一条要钉住的性质。
expect_fails_with "7a 不给地址 ⇒ 在地址校验处响亮失败（占位符未被替换）" '不是一个 http(s) URL' "$H7" "$H7" "$WEB_INSTALL"
# 7b 锁被活进程占着 → 拒绝安装（显式给地址，让用例真正走到锁那一步；断言与改动前一字不差）
EFW_ENV="FORGE_MANAGER_URL=http://127.0.0.1:$MPORT" \
  expect_fails_with "7b 锁被活进程占着 → 拒绝安装" '另一次 forge 安装/更新正在进行' "$H7" "$H7" "$WEB_INSTALL"
kill "$SLEEP_PID" 2>/dev/null; wait "$SLEEP_PID" 2>/dev/null

say ""
say "═══ 用例 8：生成物与源码同步（防「改了核心忘了重新生成」；生成已在脚本开头做过，这里验的是重跑逐字节一致）═══"
FRESH="$WORK/fresh-install.sh"
bash "$ROOT/scripts/build-web-install-sh.sh" > "$WORK/gen.log" 2>&1
if [ -s "$WORK/gen.log" ] && grep -q '^✓ 已生成' "$WORK/gen.log"; then
  if grep -q 'forge_install_gz_into_prefix' "$FRESH" 2>/dev/null || grep -q 'forge_install_gz_into_prefix' "$WEB_INSTALL"; then
    # 重新生成到临时副本再比：直接比 sha 会被"产物里含自身路径"这种无关差异干扰吗？不会——
    # 生成过程不含时间戳，同输入必同产物。
    cp "$WEB_INSTALL" "$WORK/before.sh"
    bash "$ROOT/scripts/build-web-install-sh.sh" >/dev/null 2>&1
    if cmp -s "$WORK/before.sh" "$WEB_INSTALL"; then
      pass "重新生成逐字节相同（生成过程确定，产物不入库也不会漂）"
    else
      bad "重新生成结果与磁盘上的产物不同 —— 说明产物没跟着核心改动更新"
    fi
  else
    bad "产物里没有核心函数"
  fi
else
  say "  生成器输出：$(tail -5 "$WORK/gen.log")"
  bad "生成器没跑成"
fi
# 权威核心与插件入口都在插件目录里，且插件那份确实 source 了它
grep -q 'install-core.sh' "$PLUGIN_ENTRY" && pass "插件入口 source 同一份核心（没有第二份实现）" || bad "插件入口没 source 核心"

say ""
say "═══ 用例 9：平台识别——aarch64 沙盒放行，不支持的按两类拒绝且两类的文案分得开 ═══"
# 【为什么这条必须有】前面八条夹具验的全是"下载→校验→替换"这条链，而平台闸门在**它们之前**，
# 且它的判据本身就是**文案**（"缺构建目标" vs "从未构建过"指向完全不同的下一步动作）。
# 只跑一遍本机（Darwin/arm64）只覆盖得到一条分支——"在我的机器上通过"对另外几条没有任何
# 证明力（§㊿）；而漏改文案这一类**不报错、格式也对**，只能靠把措辞**断言下来**才抓得到。
# 夹具把 `uname` 换成沙箱里的假实现，让被测分支与本机架构解耦（同 update.rs 注入 platform 串）。
detect_platform_case() { # $1=假 uname -s  $2=假 uname -m；stdout = 原始事实（rc / platform / 全部提示）
  local os="$1" arch="$2" h="$WORK/uname-$1-$2"
  mkdir -p "$h/bin"
  printf '%s' "$os"   > "$h/os"
  printf '%s' "$arch" > "$h/arch"
  cat > "$h/bin/uname" <<SH
#!/usr/bin/env bash
case "\$1" in
  -s) cat "$h/os" ;;
  -m) cat "$h/arch" ;;
  *)  cat "$h/os" ;;
esac
SH
  chmod +x "$h/bin/uname"
  # source 核心（本文件头部第 1 条硬约束：被 source 时零副作用），直接调那个函数
  HOME="$h" PATH="$h/bin:/bin:/usr/bin:/usr/sbin:/sbin" bash -c '
    . "$1" || exit 9
    FORGE_PLATFORM=""
    forge_detect_platform 2>&1
    printf "rc=%s\nplatform=%s\n" "$?" "${FORGE_PLATFORM:-<未置>}"
  ' _ "$CORE"
}

check_platform() { # $1=os $2=arch $3=期望rc $4=期望platform串 $5=必须出现的措辞 $6=绝不能出现的措辞
  local os="$1" arch="$2" want_rc="$3" want_pf="$4" must="$5" never="$6"
  local raw rc pf
  raw="$(detect_platform_case "$os" "$arch")"
  rc="$(printf '%s\n' "$raw" | sed -n 's/^rc=//p')"
  pf="$(printf '%s\n' "$raw" | sed -n 's/^platform=//p')"
  say "  ── ${os}/${arch} → rc=${rc} platform=${pf}"
  printf '%s\n' "$raw" | sed 's/^/      /'
  { [ "$rc" = "$want_rc" ] && [ "$pf" = "$want_pf" ]; } \
    && pass "${os}/${arch} 判成 rc=${rc} / ${pf}" \
    || bad "${os}/${arch} 应为 rc=${want_rc} / ${want_pf}，实际 rc=${rc} / ${pf}"
  if [ -n "$must" ]; then
    case "$raw" in *"$must"*) ;; *) false ;; esac && pass "${os}/${arch} 提示里说清了「${must}」" || bad "${os}/${arch} 提示里缺「${must}」"
  fi
  if [ -n "$never" ]; then
    case "$raw" in *"$never"*) ;; *) false ;; esac && bad "${os}/${arch} 出现了不该有的措辞「${never}」——两类被混成了一句" || pass "${os}/${arch} 没有混淆成「${never}」"
  fi
}

# 四个真平台：必须是【放行】的（回归保证：加新平台不许把已有的三条搞坏）
check_platform Linux  aarch64 0 linux-aarch64 '' ''
check_platform Darwin arm64   0 macos-arm64   '' ''
check_platform Darwin x86_64  0 macos-x86_64  '' ''
check_platform Linux  x86_64  0 linux-x86_64  '' ''
# 🔴 这一条是本用例的核心：Linux/riscv64 走的是**兜底分支**，而旧文案在这里会打印
# "Linux 非 x86_64：CI 只出 x86_64 产物"——加了 aarch64 之后这句话就是错的。
check_platform Linux riscv64 1 '<未置>' '缺的是构建目标' '从未构建过'
# 不支持的②：这个平台从未构建过（跟上面不是同一件事，措辞也不能是同一句）
check_platform FreeBSD amd64 1 '<未置>' '从未构建过' '缺的是构建目标'
# 🔴 防回归（2026-09-12 复核裁决）：`Darwin/<其它架构>` 曾短暂有过一个**照抄 Linux 措辞**的内层
# 分支，打印"缺的是构建目标（补一个就能解决）"。那句在 Darwin 上是个**没把握的承诺**——i386/ppc
# 是苹果自己已放弃的架构，Rust 大概率不提供 `i686-apple-darwin` / `powerpc-apple-darwin`，
# 而这句话会写进给求助者看的提示里、替一个做不到的动作背书。已删掉，让它落回通用分支（通用
# 分支只说"从未构建过 ⇒ 先定要不要支持"，什么都不承诺）。
# 这条用例的价值不是"测一个死架构"，而是**锁住这次删除**：谁把那两行加回来，这里当场红
# （否则这个判断只存在于当时的消息里，下一个人会照加一遍）。
check_platform Darwin ppc 1 '<未置>' '从未构建过' '缺的是构建目标'
# 不支持的③：**入口形态不对**（2026-09-14 改；原来这里钉的是"代码还没移植"）
# 旧结论（"daemon 还用 Unix 域套接字、未做具名管道"）**已经过期**——管道传输在 docs/design/34
# 批次 1/2 已经落地。Windows 上真正的问题是这个入口是一段 sh 脚本，而交付形态应该是原生
# PowerShell 安装器。⇒ 两个"不许出现"的断言是这条用例的重点：
#   ① 不许再说"代码还没移植"（那是把人指去做一次不需要做的移植）；
#   ② 不许说成"缺构建目标"（那是另一类问题，加构建机解决不了入口形态）。
check_platform MINGW64_NT-10.0 x86_64 1 '<未置>' 'PowerShell 安装器' '代码还没移植'
check_platform MINGW64_NT-10.0 x86_64 1 '<未置>' 'PowerShell 安装器' '缺的是构建目标'

say "═══ 用例 10：自检失败 → 失败、**清掉 staging**、live 与软链一个字节不动 ═══"
# 补的是 reviewer-lnp 的 m2：注释一直承诺"失败 ⇒ 只清 staging"，而 forge_selftest_binary 走的
# 是 forge_die(exit)，调用点看不到返回值 ⇒ 以前**从没清过**，留下一个跑不起来的坏二进制在
# staging/<版本>/forge。Rust 侧本来就清，这里是 shell 侧补齐。
BEFORE_LIVE_SHA="$(sha256_of "$LIVE1")"
BEFORE_LINK="$(readlink "$H1/.local/bin/forge")"
kill "$MANAGER_PID" 2>/dev/null; sleep 0.3
read -r MPORT MDIR MANAGER_PID <<<"$(start_manager 9.9.11 broken)"
say "  （重启假 manager 到【跑不起来的】payload，端口 ${MPORT}）"
if out="$(HOME="$H1" PATH="$H1/sandbox-bin:/bin:/usr/bin:/usr/sbin:/sbin" FORGE_MANAGER_URL="http://127.0.0.1:$MPORT" bash "$WEB_INSTALL" 2>&1)"; then
  say "$out" | sed 's/^/    /'
  bad "自检失败的载荷居然装成功了"
else
  say "$out" | sed 's/^/    /'
  pass "自检失败 ⇒ 安装失败（非零退出）"
  case "$out" in *'自检失败'*) pass "失败原因说的是自检（不是模糊的安装失败）" ;; *) bad "原因不对" ;; esac
  [ ! -e "$H1/.local/lib/forge/staging/9.9.11" ] && pass "staging/9.9.11 已清掉（不是留一个跑不起来的二进制）" || bad "staging 残留：$(ls -A "$H1/.local/lib/forge/staging/9.9.11" 2>/dev/null | head -3)"
  # 只验"路径没了"还不够：**删成功那支的文案**同样必须说的是「已清掉」。少了这一条，它会静默地说错话
  # ——reviewer 的 MUT-D 实测：把删成功那支的文案换掉，两个环境**全绿**，没有任何东西守着它（§㉞）。
  case "$out" in
    *已清掉*)  pass "删成功时文案说的是「已清掉」（这一支不再只有路径断言守着）" ;;
    *)         bad "🔴 staging 确实被删了，文案却没提「已清掉」——实际那条是：$(printf '%s' "$out" | grep -m1 '旧版本没有被改动' | tail -c 160)" ;;
  esac
  [ "$(sha256_of "$LIVE1")" = "$BEFORE_LIVE_SHA" ] && pass "live 逐字节未动" || bad "live 被改了"
  [ "$(readlink "$H1/.local/bin/forge")" = "$BEFORE_LINK" ] && pass "软链未动" || bad "软链被改了"
  [ ! -e "$H1/.local/lib/forge/versions/9.9.11" ] && pass "没有产生 9.9.11 的归档（归档必须排在自检之后）" || bad "产生了不该有的归档"
fi
# 守卫的反证：cleanup 目录与 bin 对不上时**一个字节都不许删**（删目录不可逆；§㊽ 实践补充：
# 新加的防线要把它弄坏一次，证明它真的会响）。
GUARD="$WORK/guard-probe"; mkdir -p "$GUARD"; printf 'keepme' > "$GUARD/keepme"
# ⚠️ 注意 `"$( ( … ) )"` 里的空格不是笔误：写成 `"$(( …` 会被当成算术展开。
guard_out="$( ( . "$CORE"; forge_selftest_binary "$WORK/nowhere/forge" "9.9.9" "$GUARD" ) 2>&1 )"
[ -e "$GUARD/keepme" ] && pass "守卫反证：bin 不在 cleanup 目录里时，那个目录没被删" || bad "🔴 守卫没起作用：不相干的目录被删了"
# r2-2(a) 的反证：文案必须与**实际发生的事**一致——守卫没删，就不许说「已清掉」（§㉞：说了但说错了）。
case "$guard_out" in
  *已清掉*)
    bad "🔴 守卫没删，文案却说「已清掉」——这正是「说了但没做」那一类，用户会照着它判断" ;;
  *没有被删*)
    pass "文案与实际一致：守卫不放行 ⇒ 说「没有被删」，不说「已清掉」" ;;
  *)
    bad "🔴 守卫拒绝时文案既没说「没有被删」也没说「已清掉」：$(printf '%s' "$guard_out" | tail -n 2 | tr '\n' ' ')" ;;
esac

# r2-2(b) 的反证：$3 是**必填**的——`set -u` 下漏传 ⇒ 当场报错，而不是静默地不清理。
# （两个入口 install-forge.sh / web 版 install.sh 都是 `set -euo pipefail`，所以这条在真实路径上成立。）
# ⚠️ 这里必须喂一个**跑得起来**的 bin（`/bin/echo --version` 退出 0）：第一版用的是
#    `$WORK/nowhere/forge`，那种写法**两种原因都返回非 0**——"漏传参数"和"二进制跑不起来"
#    在退出码上同形 ⇒ 把 $3 退回 `${3:-}` 之后这条断言照样"通过"（实测 mutation 变绿，§107）。
#    换成能跑起来的 bin 之后，这次调用**唯一可能失败的原因**就只剩漏传参数。
if missing3_out="$( ( set -u; . "$CORE"; forge_selftest_binary /bin/echo "9.9.9" ) 2>&1 )"; then
  bad "🔴 set -u 下漏传第 3 个参数居然没失败——那它其实仍是可省的，函数头写的「必填」是假的"
else
  case "$missing3_out" in
    # ⚠️ 两个坑，都踩过：
    #   ① `*parameter not set*` 里的空格**未加引号**会被 case 当成两个模式（bash 报
    #      `syntax error near unexpected token 'not'`）；
    #   ② 但如果把**整段**加引号写成 `'*parameter not set*'`，连两边的 `*` 也一起变成字面量
    #      ⇒ 那一支永远匹配不上（死代码）。正确写法是**只把含空格的部分引起来**：`*"…"*`。
    *unbound*|*unset*|*"parameter not set"*)
      pass "反证：set -u 下漏传第 3 个参数 ⇒ 当场失败（§㊽：这条防线真的会响）" ;;
    *)
      bad "🔴 漏传第 3 个参数确实失败了，但**不是**因为参数缺失：$(printf '%s' "$missing3_out" | tail -n 2 | tr '\n' ' ')" ;;
  esac
fi

# r3-2：`cleanup_msg` 的**第三支**（`rm` 没删干净 / 路径还在）——同一条判据"文案必须与实际一致"，
# 只是这次的"实际"是**没删掉**。用"目录不可写"让它确定性地失败：`sub` 是 RO 的子目录、
# 而 RO 是 500，谁都没法 rmdir 掉 `sub` ⇒ RO 也不可能被删空 ⇒ 第三支必然命中。
# ⚠️ 这条断言**只证明"路径还在"**（`sub` 是个目录，rm 删不掉它），**不代表"内容也没动"**——
#    实际上 `sub` 里那个文件很可能已经被删掉了（子目录自身可写，rm 会先进去清空再 rmdir）。
#    所以文案只说"目录还在（里面的内容可能已被删）"，不写"什么都没删"。
# ⚠️ 以 root 跑时 `rm -rf` 会成功、这一支结构上到不了 ⇒ **跳过，不制造假红**。
if [ "$(id -u)" -ne 0 ]; then
  RO="$WORK/ro-probe"; mkdir -p "$RO/sub"; printf 'keepme' > "$RO/sub/keepme"; chmod 500 "$RO"
  ro_out="$( ( . "$CORE"; forge_selftest_binary "$RO/forge" "9.9.9" "$RO" ) 2>&1 )"
  chmod 700 "$RO"
  case "$ro_out" in
    *已清掉*) bad "🔴 目录没删掉，文案却说「已清掉」——同样是「说了但没做」" ;;
    *未完成*) pass "文案与实际一致：rm 没删干净 ⇒ 说「清 … 未完成」，不说「已清掉」" ;;
    *) bad "🔴 第三支文案没出现：$(printf '%s' "$ro_out" | tail -n 2 | tr '\n' ' ')" ;;
  esac
  [ -d "$RO/sub" ] && pass "第三支反证：rm 没删干净时，那条路径确实还在" || bad "🔴 路径被删掉了，与文案不符"
else
  # ⚠️ 这条跳过**必须进汇总行的计数**（不是打一行字就完）——CI 上大概率走的正是这一支，
  #    而 evidence 契约 minTotal: 1 看不出少了几条（docs/design/37 §5.4）。
  # ⚠️ 下面这个数是**硬编码的**，必须与 chmod-500 那条用例里的断言条数同步（现在是 2：
  #    文案一条 + `[ -d "$RO/sub" ]` 一条）。改那条用例时忘了改这里 ⇒ "跳过几条"被记错，
  #    而那正是它要防的那类静默（reviewer 的 nit：至少让它显式、有名字）。
  CHMOD_BLOCK_ASSERTS=2
  skip "以 root 运行 ⇒ 跳过 chmod-500 那条（root 下 rm -rf 会成功，这一支到不了）" "$CHMOD_BLOCK_ASSERTS"
fi

# r3-2b：同一条判据的**与 uid 无关**版本——**用函数遮蔽 `rm`** 让它确定性地失败。
# 它存在的唯一理由是：上面那条 `chmod 500` 在 root 下结构上到不了（**CI 很可能就是 root**），
# 而这一条在**任何身份下都跑** ⇒ 保证这条分支在 CI 上也被真的检验，不是"少跑两条但没人知道"。
# ⚠️ 与真实实现的差异**只允许出现在"rm 的成败"这一个量上**（§139）：同一个函数、同一条路径判断、
#    同一句文案，唯一被换掉的正是被测那一支的入口条件。它验的是**文案分支的接线**，
#    不声称"真实 EACCES 下 rm 的行为"——那个由上面 chmod-500 那条负责。
STUB="$WORK/stub-probe"; mkdir -p "$STUB"
stub_out="$( ( . "$CORE"; rm() { return 1; }; forge_selftest_binary "$STUB/forge" "9.9.9" "$STUB" ) 2>&1 )"
case "$stub_out" in
  *已清掉*) bad "🔴 rm 没成功，文案却说「已清掉」（遮蔽法复现）——同样是「说了但没做」" ;;
  *未完成*) pass "文案与实际一致（与 uid 无关的版本）：rm 没成功 ⇒ 说「清 … 未完成」" ;;
  *) bad "🔴 遮蔽 rm 之后第三支文案仍没出现：$(printf '%s' "$stub_out" | tail -n 2 | tr '\n' ' ')" ;;
esac
[ -d "$STUB" ] && pass "遮蔽法反证：rm 没成功时，那条路径确实还在（任何身份下都跑）" || bad "🔴 路径被删掉了，与文案不符"

# r3-3（2026-09-16 真机实测发现，mechanism 已单独验过）：装出来的产物权限位必须是 755。
# 【为什么这条必须真跑一遍安装函数，而不是断言源码里有 "755"】
#   这条的失效形态正是"源码看起来改过了、装出来还是 711"——因为真正的成因不在那一行 chmod 上，
#   而在**它的输入**：`mktemp` 建出来恒为 0600（与 umask 无关），`chmod +x` 只加 x ⇒ 0711。
#   所以判据只能落在**最终 live 路径上的真实 mode**，不能落在"命令有没有写对"（§79 那一族：
#   被测动作没执行 vs 执行了，退出码同形）。
# ⚠️ 与真实实现的差异**只允许出现在两处**，且都与被测属性无关（§139）：
#   ① 二进制是 4 行的 shell 脚本而不是真 forge —— 权限位由 chmod 决定，与内容无关；
#   ② 遮蔽 `forge_stop_daemon_and_wait` —— 它内部会执行 `forge daemon stop`，跑真的就去停
#      **真人正在用的 daemon** 了（本文件头部安全边界 ② 说的就是这个）；被测的那一步（解压→
#      chmod→落 staging→提交）一次都没被跳过，遮蔽点在下游。
MODE_PREFIX="$WORK/mode-prefix"
printf '#!/bin/sh\necho "forge v9.9.9"\n' > "$WORK/mode-fake-src"
gzip -n -c "$WORK/mode-fake-src" > "$WORK/mode-fake.gz"
mode_out="$( ( . "$CORE"
  forge_stop_daemon_and_wait() { return 0; }
  forge_install_gz_into_prefix "$WORK/mode-fake.gz" "$MODE_PREFIX" "v9.9.9" ) 2>&1 )"
# 🔴 顺序不能反：GNU `stat -f` 不是"格式化字符串"的意思（是"显示文件系统状态"），
# 在 Linux 上会把 `%Lp` 当成另一个待 stat 的路径、打出一坨文件系统信息而不报错，
# 导致 `||` 永远不会 fallback 到下面这条真正的 GNU 语法。GNU 的 `-c` 在 BSD/macOS 上
# 是未知选项、会干净地非零退出，所以顺序反过来（先 GNU 后 BSD）两边都对。
LIVE_MODE="$(stat -c '%a' "$MODE_PREFIX/lib/forge/forge" 2>/dev/null || stat -f '%Lp' "$MODE_PREFIX/lib/forge/forge" 2>/dev/null)"
case "$LIVE_MODE" in
  755) pass "安装产物权限位 = 755（真跑一遍安装函数，读的是 live 的真实 mode）" ;;
  *)   bad "🔴 安装产物权限位 = ${LIVE_MODE:-（读不到）}，期望 755（若是 711，就是 mktemp 0600 + chmod +x 那个成因又回来了）：$(printf '%s' "$mode_out" | tail -n 3 | tr '\n' ' ')" ;;
esac

say ""
say "══════════════════════════════════════════"
say "通过 $PASSES 项，失败 $FAILS 项，跳过 $SKIPS 项"
if [ "$FAILS" -ne 0 ]; then
  say "✕ 安装脚本验证未通过"
  exit 1
fi
say "✓ 安装脚本验证通过"
exit 0
