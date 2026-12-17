#!/usr/bin/env bash
# scripts/build-web-install-ps1.sh —— 生成 manager/web/public/install.ps1
#
# 【它存在的唯一理由】与 build-web-install-sh.sh 同一条：安装流程（下载 → 校验 sha256 →
# 解压 → 自检 → 停旧 daemon 并等真退出 → 原子换文件与垫片 → 记录来源 → 改用户级 PATH）
# 必须**只有一份实现**。插件版与 web 版拿到 manager 地址的方式**完全相同**（都要求显式给出、
# 或从当前工程 `.forge/config.toml` 读，**没有任何内嵌默认地址**），所以两者之间不存在"入口
# 逻辑"的差异——唯一的差别是**物理形态**：
#
#   forge-cc-plugin/skills/forge/install-core.ps1    ← 唯一权威的那一份核心（函数库）
#   forge-cc-plugin/skills/forge/install-forge.ps1   ← 入口（插件里运行时 dot-source 上面那份）
#   ────────────────────────────────────────────────
#   manager/web/public/install.ps1                   ← 本脚本拼出来的产物
#
# 【拼接规则只有一条】拿 install-forge.ps1，把它里面那一行
#       . (Join-Path $PSScriptRoot 'install-core.ps1')
# **原地**换成 install-core.ps1 的全部内容。除此之外**一个字节都不动**。
#
# 为什么 web 那份是拼的、不是 source 的：人执行它是先 `Invoke-WebRequest` 下到临时文件再 `&`，
# 脚本身边没有第二个文件可 dot-source；插件目录是整目录分发的，所以那边能 source 兄弟文件。
# ⇒ 两种形态背后是同一个物理文件，构造上不存在"两份逻辑各自演化"的可能。
#
# 🔴 【为什么不能"core 在前、入口在后"】这条是实测出来的，不是风格问题：
#   PowerShell 要求 `param(...)` 是脚本里的**第一个语句**（只有注释与 #Requires 可以在它前面）。
#   用**真实的两个源文件**按两种顺序各拼一份，交给 pwsh 7.3.3 的 `Parser::ParseFile` 解析，
#   读 `errors.Count` 与 `ast.ParamBlock`（2026-09-15 实测）：
#
#     顺序                                              解析错误   ParamBlock
#     ─────────────────────────────────────────────────────────────────────
#     入口在前（= 本脚本的做法）                            0        非 null  ✅
#     core 在前（带上 entry 的 [CmdletBinding()]）           2        null
#     core 在前，且把 [CmdletBinding()] 删掉                 **0**     **null**  🔴
#
#   ⇒ 第三行才是要命的那一行：**语法检查全过**，而 `param` 被当成一个**命令名**，运行时
#     PowerShell 往 stderr 打 `The term 'param' is not recognized as a name of a cmdlet, function,
#     script file, or executable program.`，脚本**照常往下跑**、调用者显式传进来的 `-ManagerUrl`
#     被装进 `$args` 没人看、**退出码 0**，于是地址来源静默退化回"工程配置 / 环境变量"。
#     而"删掉 [CmdletBinding()]（一个下载后直接执行的脚本要它干嘛）"和"换个拼接顺序"**各自都是
#     说得通的动作**（§118：真正咬人的是"另一个同样合理的实现"）——两个都做出来就是第三行。
#   ⇒ 下面 S8 那条检查专门钉这个死角，而且是**纯 shell** 实现：CI 的 node:22 镜像里没有 pwsh，
#     而 `npm run prebuild` 恰恰跑在那里 ⇒ S8 是**唯一一个在 CI 里也成立**的守卫。
#     ⚠️ 别把这句话读成"S9 抓不住"：S9 的三条里，解析错误抓第 2 行、`ParamBlock` 为 null 抓第 3 行
#     ——**它也抓得住**。两者真正的差别只有**可用性**（S9 要 pwsh，CI 里没有）。
#     （这里原来写的是"S9 对第三行是绿的"，是错的，自查时改掉——按本仓库的规矩，
#      一条指向"某个检查覆盖了/没覆盖"的断言，本身就是最容易说错的那类话。）
#     ⚠️ 实测顺序值得留意：把两种顺序都摆出来的人是**先在 M1 mutation 里撞了 S5 的红**才拿到
#     S8 的读数——第①版 M1 只改了拼接、没同步改"重建基准"，于是 S5 先红，把 S8 挡在后面，
#     而"**S8 到底抓不抓得住这个顺序**"这个问题**根本没被问到**（§107：mutation 红了，
#     先看它红在哪一条断言上）。同步改掉基准之后才得到上面那张表。
#
# 🔴 【BOM】两个源文件**都带** UTF-8 BOM。直接拼接会把**后一份的 BOM 留在产物正文中间**
#   （`EF BB BF` 三个字节混进脚本正文）。所以：先各自剥 BOM，拼接后**只在开头补一个**。
#   产物必须有且仅有 1 个 BOM，偏移 0。理由不是洁癖：
#     `install-forge.ps1:1` 的 `#Requires -Version 5.1` 就是设计目标——"零依赖，Windows 自带的
#     东西就能跑"。而 **Windows PowerShell 5.1（`powershell.exe`）读不带 BOM 的 .ps1 时按系统
#     ANSI 代码页解码**（中文 Windows 是 GBK），本文件里的中文注释与 ✓/✕/⚠ 会**全部变成乱码**，
#     **而乱码不报错**；PowerShell 7（`pwsh`）默认按 UTF-8 读，无 BOM 也没事。
#   ⇒ **这个 bug 用本机那些基于 pwsh 的回归测试结构上测不出来**（scripts/test-forge-installer-ps1.sh
#     跑的是 pwsh）。必须真在 `powershell.exe` 上验一次，且这里要做成机械检查。
#
# 产物**不入库**（见 manager/web/.gitignore）：由 `npm run prebuild` / `npm run predev` 生成，
# 所以 `vite build` 与 vite dev 拿到的永远是当前核心的拼接结果。
#
# 探针纪律：每一步都先打印原始事实（输入存在性、字节数、sha256、BOM 计数），再打印结论。
# 只打结论的脚本，会在"输入文件被改名/清空"时照样输出"✓ 已生成"。
#
# 用法：bash scripts/build-web-install-ps1.sh      （无参数；由 npm run prebuild / predev 调用）
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/.." && pwd)"
CORE="$ROOT/forge-cc-plugin/skills/forge/install-core.ps1"
ENTRY="$ROOT/forge-cc-plugin/skills/forge/install-forge.ps1"
OUT="$ROOT/manager/web/public/install.ps1"

# dot-source 那一行的字面内容。**用 grep -F 做字面匹配**，不写正则——那一行里有 `.` `(` `$`，
# 当正则写会有歧义（`$PSScriptRoot` 里的 `$` 会被当锚点）。
DS_LINE=". (Join-Path \$PSScriptRoot 'install-core.ps1')"

# web 专属：默认 manager 地址的占位符（S5c 把它填进产物的参数默认值里）。
# ⚠️ 它**不是**合法 URL：服务端忘了替换时，客户端侧的地址校验会拿它报错（见 install-core.ps1
#    的 Resolve-ForgeManagerUrl），不会静默装到别的机器上。这是设计上"错了会响"的落点。
PH='__FORGE_MANAGER_URL_DEFAULT__'

sha_of() { # 只在本地算，用于打事实；跨平台（mac 用 shasum）
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}
bytes_of() { wc -c < "$1" | tr -d ' '; }
bom_head() { head -c 3 "$1" | od -An -tx1 | tr -d ' \n'; }  # 'efbbbf' 或别的
# 全文件扫 `EF BB BF` 的**出现次数**（不是"有几行含它"）。od 把字节流摊成 hex，再把所有空白
# 折成单个空格，于是这个序列跨 od 的行边界也能被匹配到——它扫的是连续的字节流，不是行。
bom_count() { od -An -tx1 -v "$1" | tr -s ' \n' ' ' | grep -o 'ef bb bf' | wc -l | tr -d ' '; }

say() { echo "$@"; }
die() { echo "✕ $*" >&2; exit 1; }

# ── S1 输入存在且非空 ─────────────────────────────────────────────────────────────
fail=0
for f in "$CORE" "$ENTRY"; do
  if [ ! -s "$f" ]; then
    echo "✕ 输入缺失或为空：$f" >&2
    fail=1
  fi
done
[ "$fail" -eq 0 ] || die "生成中止——install.ps1 依赖上面这些源文件，缺一个都不该产出。"

say "输入（原始事实）："
for f in "$CORE" "$ENTRY"; do
  say "  $f  $(bytes_of "$f") B  sha256=$(sha_of "$f")  BOM=$(bom_head "$f")"
done

# ── S2 把两个源各自剥掉 BOM，落到工作副本 ──────────────────────────────────────────
WORK="$(mktemp -d)" || die "创建临时工作目录失败"
trap 'rm -rf "$WORK"' EXIT int term

strip_bom() { # $1 源 → $2 目标（无 BOM）；打印它做了什么
  if [ "$(bom_head "$1")" = "efbbbf" ]; then
    tail -c +4 "$1" > "$2" || die "剥离 BOM 失败：$1"
    say "  $(basename "$1")：剥掉 3 字节 BOM → $(basename "$2")"
  else
    cp "$1" "$2" || die "复制失败：$1"
    say "  $(basename "$1")：无 BOM，原样"
  fi
}
say "剥 BOM（原始事实）："
strip_bom "$CORE" "$WORK/core.body"
strip_bom "$ENTRY" "$WORK/entry.body"

# ── S3 定位 dot-source 行，且必须**恰好一处** ─────────────────────────────────────
# 不止一处 ⇒ "原地替换"这句话就没有唯一含义了（该换哪一处？），这是拼接规则本身的前提，
# 所以在这里当场判死，而不是挑一个继续往下走。
ds_hits="$(grep -nF "$DS_LINE" "$WORK/entry.body" | cut -d: -f1 || true)"
ds_n="$(printf '%s\n' "$ds_hits" | grep -c . || true)"
[ "$ds_n" = "1" ] || die "入口里那一行 dot-source 出现了 ${ds_n} 处（要求恰好 1 处）：$(printf '%s' "$ds_hits" | tr '\n' ' ')"
say "拼接位置（原始事实）：$ENTRY 的第 ${ds_hits} 行 = '${DS_LINE}'（命中 1 处）"

# ── S4 拼接：前缀 + 横幅 + core 全部内容 + 后缀 ────────────────────────────────────
# 横幅里带**来源 sha256**：这样"线上这份 install.ps1 是用哪一份 core 拼出来的"可以直接从产物
# 里读出来，而不必去推断（本仓库的判据：验"我的改动落地了没"，唯一有判别力的探针是在产物里
# 找那段内容本身——`git diff`/`stat`/"我改过了"都只能证明"我看的是同一份东西"）。
# 注意 `CORE_SHA` 必须在写横幅**之前**取好，且横幅只生成这一次（下面 S5 的重建也用这同一个文件，
# 两次不一致会让结构自证假红）。
CORE_SHA="$(sha_of "$CORE")"
cat > "$WORK/banner" <<BANNER
# ⚠️ **生成物，不要手工编辑**——下面这一大段是 \`forge-cc-plugin/skills/forge/install-core.ps1\`
#    的全部内容，由 \`scripts/build-web-install-ps1.sh\` 在构建期拼进来（**原件里这里是 dot-source
#    那一行**，web 场景下改成拼是因为用户是把脚本下到临时文件再执行的，脚本身边没有第二个文件）。
#    改核心请改 \`install-core.ps1\`（入口部分改 \`forge-cc-plugin/skills/forge/install-forge.ps1\`），
#    再重新生成；直接改本文件会在下一次构建时**无声丢失**。
#    拼接自（构建期事实）：install-core.ps1 sha256=${CORE_SHA}
#                          install-forge.ps1 sha256=$(sha_of "$ENTRY")
#    （构建期由 \`npm run prebuild\` / \`npm run predev\` 自动执行，产物不入库。）
BANNER

head -n "$((ds_hits - 1))" "$WORK/entry.body" > "$WORK/built"
cat "$WORK/banner" >> "$WORK/built"
cat "$WORK/core.body" >> "$WORK/built"
tail -n "+$((ds_hits + 1))" "$WORK/entry.body" >> "$WORK/built"
say "拼接完成：前缀 $((ds_hits - 1)) 行 + 横幅 $(wc -l < "$WORK/banner" | tr -d ' ') 行 + core $(wc -l < "$WORK/core.body" | tr -d ' ') 行 + 后缀 $(( $(wc -l < "$WORK/entry.body" | tr -d ' ') - ds_hits )) 行"

# ── S5 结构自证：逐字节重建一遍，必须完全相同 ──────────────────────────────────────
# 这条是"拼接规则真的被这条脚本执行了"的唯一直接证据。上面那些 marker grep 只能证明"某些
# 片段在"，证明不了"**除了这些片段之外没有别的**"——而"复制了内容而不是拼了内容"这类错误
# 恰好就表现为"该在的都在，只是还多/少了一点"。
{ head -n "$((ds_hits - 1))" "$WORK/entry.body"; cat "$WORK/banner"; cat "$WORK/core.body"; tail -n "+$((ds_hits + 1))" "$WORK/entry.body"; } > "$WORK/expected"
if ! cmp -s "$WORK/expected" "$WORK/built"; then
  cmp "$WORK/expected" "$WORK/built" | head -3 >&2
  die "结构自证失败：按规则重建出来的内容与拼出来的不一致（第一个差异见上）"
fi
say "结构自证：按规则逐字节重建 == 实际拼接结果 ✅（$(bytes_of "$WORK/built") B）"

# ── S5.5 补 BOM：从这里往后，`$WORK/built` 就是**将要发布的那份字节** ──────────────
# 顺序上刻意放在这里（而不是写在最后的临时文件那一步）：下面 S6/S7/S8/S9 每一条都是在回答
# "**要发出去的那份东西**合不合格"，那么它们就必须跑在最终字节上。先检查再补 BOM，检查的
# 是一份不会发布的近似物——今天第一次跑就撞上了：S6 在没补 BOM 的中间产物上判"全文件 0 处
# BOM"，红得很对，但红的是一个根本不会发出去的中间态。
# `printf '\357\273\277'` 是 UTF-8 BOM 的八进制转义，不依赖 shell 的 `$'..'`。
{ printf '\357\273\277'; cat "$WORK/built"; } > "$WORK/withbom" || die "补 BOM 失败"
mv -f "$WORK/withbom" "$WORK/built" || die "补 BOM 后替换工作副本失败"

# ── S5b 往返不变量：把产物**反推**回入口，必须与原入口逐字节相同 ──────────────────────
# 这条是 team-lead/qa 提的、比"跑两遍 harness"更强的那一类断言（2026-09-15 采纳）。
# 它抓的是 S5 与"行为测试"都看不见的一整类改动：**替换到了错位置 / 行尾被改 / 编码被重写 /
# 顺手动了别处 / 多出或少掉一个 BOM**——这些情况下脚本"跑起来行为可能完全正确"
# （比如中文注释被重新编码，函数照样跑），只有逐字节往返才看得出。
#
# 🔴 **关键在于它从【产物】出发**，不是拿同一批输入重算一遍：`back` 是从 `$WORK/built.nobom`
#    里**切掉中段、把那一行放回去**得到的。从输入重算的版本是恒真的（§107 那种"没有判别力
#    的断言"），必须避开。
#   ⚠️ 但"切掉中段"本身对中段内容不敏感（同样行数的别的内容也能过），所以中段要单独 `cmp`
#      一次——两句合起来才是完整的往返。
#   ⚠️ 往返比对必须在**剥掉 BOM 的视图**上做：产物在 S5.5 补过 BOM，而那 3 个字节是"产物相对
#      入口多出来的东西"，不该参与往返。那个差值下面单独算出来并核成 3。
tail -c +4 "$WORK/built" > "$WORK/built.nobom"
d=$(( $(bytes_of "$WORK/built") - $(bytes_of "$WORK/built.nobom") ))
[ "$d" = "3" ] || die "剥 BOM 视图与产物相差 ${d} 字节（要求恰好 3）"
entry_total="$(wc -l < "$WORK/entry.body" | tr -d ' ')"
banner_lines="$(wc -l < "$WORK/banner" | tr -d ' ')"
core_lines="$(wc -l < "$WORK/core.body" | tr -d ' ')"
prefix_lines=$((ds_hits - 1))
suffix_lines=$((entry_total - ds_hits))
product_lines="$(wc -l < "$WORK/built.nobom" | tr -d ' ')"
[ "$product_lines" = "$((prefix_lines + banner_lines + core_lines + suffix_lines))" ] \
  || die "行数对不上：产物 ${product_lines} 行，按构造应当是 $((prefix_lines + banner_lines + core_lines + suffix_lines)) 行"

# ① 中段必须**逐字节**等于 横幅+core
{ cat "$WORK/banner"; cat "$WORK/core.body"; } > "$WORK/middle.expected"
tail -n "+$((prefix_lines + 1))" "$WORK/built.nobom" | head -n "$((banner_lines + core_lines))" > "$WORK/middle.actual"
cmp -s "$WORK/middle.expected" "$WORK/middle.actual" \
  || die "往返不变量失败（中段）：产物中段与『横幅+core』不是逐字节相同"

# ② 把中段换回那一整行 ⇒ 必须与原 entry 逐字节相同
{
  head -n "$prefix_lines" "$WORK/built.nobom"
  printf '%s\n' "$DS_LINE"
  tail -n "+$((prefix_lines + banner_lines + core_lines + 1))" "$WORK/built.nobom"
} > "$WORK/roundtrip"
cmp -s "$WORK/roundtrip" "$WORK/entry.body" \
  || die "往返不变量失败：把产物里的 core 段换回那一行之后，与原入口不是逐字节相同"
say "往返不变量：产物中段 == 横幅+core（逐字节），且换回那一行后 == 原入口（逐字节）✅"

# ── S5c **仅 web**：给默认 manager 地址填一个可替换的占位符 ────────────────────────
# 🔴 **插件那份 `install-forge.ps1` 一个字节都不动**：`[string]$ManagerUrl,` 不带默认值是
#    2026-09-14 针对插件场景定下的（地址要么人显式给、要么从工程配置读），不能因为 web
#    场景的需求反过来改插件行为。**这里只改产物的字节。**
#    （因此文件头那句"除此之外一个字节都不动"描述的是**拼接规则**；S5c 是拼接之后的第二步，
#      它改的是入口段里的一行，写在这里是为了不让那句规则看起来被自己违反。）
#
# 【为什么在 S5b 之后】S5b 的往返不变量断言"把产物中段换回 dot-source 那一行之后 == 原入口
#   逐字节相同"——它描述的是**拼接规则**。S5c 改的是入口段里的一行，插在 S5b 之后两者不冲突；
#   插在之前则会把它判红（而那次红是"口径比事实更严"，不是真缺陷）。
# 【为什么在 S6/S7/S8/S9 之前】那四条都在回答"**要发出去的那份字节**合不合格"，必须跑在最终
#   字节上——理由同 S5.5 那段（先检查再补 BOM = 检查一份不会发布的近似物，第一天就撞上过）。
#
# 🔴 **2026-09-17：这个默认值一度把整条地址链遮掉，现已修好——留在这里免得再犯。**
#   默认值写在 `param` 上，而 `Resolve-ForgeManagerUrl` 看到 `$Explicit` 恒非空就立刻 return
#   ⇒ **环境变量与工程配置两支都走不到**。但帮助文本、docs/design/24 §7.1 与 sh 孪生侧
#   （`${FORGE_MANAGER_URL:-默认}`）**都承诺环境变量能覆盖** ⇒ Windows 上那扇逃生门**静默失效**
#   （CI / 离线自测想指向测试 manager，实际会去打配置里的公网域名）。**是 reviewer 抓到的。**
#   修法：默认值降级成**最后的兜底**（`Resolve-ForgeManagerUrl -Fallback`），并用
#   `$PSBoundParameters.ContainsKey('ManagerUrl')` 区分"用户给的"与"param 默认值"——默认值
#   **不进**那个字典（pwsh 7.3.3 实测），所以 `param` 上的默认值现在只表示"值长这样"，
#   不再等于"用户给了地址"。
#   ⇒ 链回到：**用户给的参数 → 环境变量 → 工程 `.forge/config.toml` → 内置默认值（兜底）**。
#   ⚠️ **别再把它挪回"参数优先"的位置**：`scripts/test-forge-installer-ps1.sh` 的 **8e**
#      就是为这条缺陷立的回归哨兵（实测：把修复退回去 ⇒ web 形态 8e 红、插件形态 0 红）。
#
# ⚠️ **定位方式**：先在**入口源**里按"整行 trim 后相等"定位（要求恰好 1 处，同 S3 的模式），
#    拿到那一行的**完整原文（含缩进）**；再到**产物**里按**整行精确**匹配同一串。
#    不能拿 trim 后的形态去产物里找——`install-core.ps1` 里也有 `[string]$ManagerUrl,`
#    （函数参数，缩进不同），trim 之后与入口那行**完全同形** ⇒ 那样会数出 2 处。
PARAM_TRIMMED='[string]$ManagerUrl,'
e_hits="$(awk -v t="$PARAM_TRIMMED" '{ l=$0; sub(/^[[:space:]]+/,"",l); if (l==t) print NR }' "$WORK/entry.body")"
e_n="$(printf '%s\n' "$e_hits" | grep -c . || true)"
[ "$e_n" = "1" ] || die "入口里『${PARAM_TRIMMED}』这一形态出现 ${e_n} 处（要求恰好 1 处）：$(printf '%s' "$e_hits" | tr '\n' ' ')"
PARAM_OLD_LINE="$(sed -n "${e_hits}p" "$WORK/entry.body")"
# 去掉行尾那个逗号，改成"带默认值"的形态；缩进沿用原文。
PARAM_NEW_LINE="${PARAM_OLD_LINE%,} = '${PH}',"
p_hits="$(grep -nxF "$PARAM_OLD_LINE" "$WORK/built.nobom" | cut -d: -f1 || true)"
p_n="$(printf '%s\n' "$p_hits" | grep -c . || true)"
[ "$p_n" = "1" ] || die "产物里按整行精确匹配『${PARAM_OLD_LINE}』得到 ${p_n} 处（要求恰好 1 处）——不能确定该替换哪一行"
p_line="$p_hits"
say "S5c 替换位置（原始事实）：入口第 ${e_hits} 行 ⇒ 产物第 ${p_line} 行 = '${PARAM_OLD_LINE}'"

cp "$WORK/built" "$WORK/built.presub" || die "保存替换前副本失败"
tail -c +4 "$WORK/built.presub" > "$WORK/built.presub.nobom"

{
  head -n "$((p_line - 1))" "$WORK/built"
  printf '%s\n' "$PARAM_NEW_LINE"
  tail -n "+$((p_line + 1))" "$WORK/built"
} > "$WORK/built.sub" || die "替换写入失败"
mv -f "$WORK/built.sub" "$WORK/built" || die "替换后替换工作副本失败"

# 重建剥 BOM 视图（S7/S8 读它），并把"产物 - 剥BOM视图 = 3"这条差值重新核一遍
tail -c +4 "$WORK/built" > "$WORK/built.nobom"
d2=$(( $(bytes_of "$WORK/built") - $(bytes_of "$WORK/built.nobom") ))
[ "$d2" = "3" ] || die "S5c 之后，剥 BOM 视图与产物相差 ${d2} 字节（要求恰好 3）"

# 往返不变量（web 占位符版）：把带默认值的那一行**换回原行**，必须与替换前逐字节相同。
# 这条抓的是"替换改到了别处 / 多改少改了一个字符 / 顺手动了别的行"——那些情况下产物
# 跑起来行为可能完全正确，只有逐字节往返才看得见（同 S5b 的判据）。
{
  head -n "$((p_line - 1))" "$WORK/built.nobom"
  printf '%s\n' "$PARAM_OLD_LINE"
  tail -n "+$((p_line + 1))" "$WORK/built.nobom"
} > "$WORK/built.reverse" || die "逆替换写入失败"
cmp -s "$WORK/built.reverse" "$WORK/built.presub.nobom" \
  || die "往返不变量失败（S5c 占位符）：把带默认值的那一行换回原行之后，与替换前不是逐字节相同"
say "S5c 完成：参数默认值 = '${PARAM_NEW_LINE}'（逆替换往返 == 替换前，逐字节 ✅）"

# ── S6 BOM 机械检查：全文件恰好 1 处、且在偏移 0 ───────────────────────────────────
n_bom="$(bom_count "$WORK/built")"
head3="$(bom_head "$WORK/built")"
if [ "$n_bom" != "1" ] || [ "$head3" != "efbbbf" ]; then
  die "BOM 不合格：全文件出现 ${n_bom} 处（要求恰好 1 处）、文件头 3 字节 = ${head3}（要求 efbbbf）。中间那几处通常是'后一个源文件自带的 BOM 被原样拼进了正文'。"
fi
say "BOM 检查：全文件 EF BB BF 恰好 1 处，且位于偏移 0 ✅"

# ── S7 结构标记：几段必须都在 ─────────────────────────────────────────────────────
# 锚定匹配跑在"剥掉开头那 3 个 BOM 字节"的视图（`built.nobom`，S5b 已经建好并核过差值）上，
# **不是**为了绕开什么：`^#Requires …$` 这类行首锚点是这个检查的价值所在（去掉 `^` 就退化成
# "文件里某处出现过这几个字"），而第一行以 `EF BB BF` 开头时行首锚点必然匹配不上。
# ⇒ 换视图。于是"ships 的字节 = 这个视图 + 偏移 0 处的 3 个 BOM 字节"是**算出来的**，
#   不是默认的；再加上 S6 已独立证明"全文件恰好 1 处 BOM、且位于偏移 0"，两条合起来覆盖的
#   就是发布的那份。差值 `$d` 在 S5b 里已经核成 3。
missing=''
add_missing() { grep -q "$1" "$WORK/built.nobom" || missing="$missing $2"; }
add_missing '^#Requires -Version 5.1$' '目标解释器声明(#Requires -Version 5.1)'
add_missing '^function Invoke-ForgeInstall' 'core：Invoke-ForgeInstall'
add_missing '^function Assert-ForgeGzSha256' 'core：Assert-ForgeGzSha256'
add_missing '^function Resolve-ForgeManagerUrl' 'core：Resolve-ForgeManagerUrl'
add_missing 'Invoke-ForgeInstall -ManagerUrl' '入口：对 Invoke-ForgeInstall 的调用'
add_missing '^\$forgeDotSourced' '入口：dot-source 检测'
# ⚠️ 下面这条必须用**字面**匹配（`grep -F`），不能塞进 add_missing：它的模式里带 `[string]`，
#    按正则（BRE）解释那是一个**字符类**（匹配 s/t/r/i/n/g 里任意一个字符），
#    于是几乎任何文件都能"通过"这道检查——而它恰好是本次最该拦住的那个退化。
if ! grep -qF "$PARAM_NEW_LINE" "$WORK/built.nobom"; then
  missing="$missing web专属：ManagerUrl 默认值行(${PARAM_NEW_LINE})"
fi
if [ -n "$missing" ]; then
  die "产物缺少必要的段：${missing# }（${OUT} 保持原样未动，坏内容没有被发布出去）"
fi
# 占位符口径（与 build-web-install-sh.sh 那条对齐，**2026-09-17 收紧**）：承重行恰好 1 处
# （上面已断言它「在」，这里断言它**不多**）+ **全文（含注释）恰好 1 处**。
# 早先允许注释里出现占位符，后果是服务端的全局替换会把那份注释也换成真实地址，
# 于是那段注释开始描述一个不再存在的形态（reviewer 复核时指出）⇒ 注释里不许写它。
ph_n_code="$(grep -F "$PH" "$WORK/built.nobom" | grep -vc '^[[:space:]]*#' || true)"
ph_n_all="$(grep -cF "$PH" "$WORK/built" || true)"
[ "$ph_n_code" = "1" ] || die "产物【非注释行】里的占位符 ${PH} 有 ${ph_n_code} 处（要求 1）：多于 1 处说明它被塞进了别的代码位置，服务端会把那处也一起替换掉"
[ "$ph_n_all" = "1" ] || die "产物【全文含注释】里的字面占位符 ${PH} 有 ${ph_n_all} 处（要求 1）：服务端的替换是全局 split/join，注释里写一份会被一起换成真实地址，那段注释随即在描述一个不再存在的形态"
say "结构标记：以上 7 段都在 ✅（视图 = 产物剥掉开头 3 字节 BOM，差值已核为 ${d}）；占位符：非注释行 ${ph_n_code} 处 / 全文 ${ph_n_all} 处（注释里的计入全文、不计入前者）"

# ── S8 param 位置检查（纯 shell，不依赖本机有没有 pwsh）────────────────────────────
# 见文件头那段实测：`param` 落在任何函数定义之后时，**解析器可能不报错**，而 ParamBlock 为
# $null、`-ManagerUrl` 被静默丢掉、退出码还是 0。所以这条不能用"语法检查通过"代替。
# 同样跑在 S7 那个剥 BOM 视图上（理由同上：第 1 行以 BOM 开头会让"跳过注释行"的判定失效）。
first_stmt_line="$(awk 'NF && $0 !~ /^[[:space:]]*#/ { print NR; exit }' "$WORK/built.nobom")"
first_stmt="$(awk 'NF && $0 !~ /^[[:space:]]*#/ { print; exit }' "$WORK/built.nobom")"
first_fn_line="$(awk '/^[[:space:]]*(function|filter)[[:space:]]/ { print NR; exit }' "$WORK/built.nobom")"
param_line="$(awk '/^[[:space:]]*param[[:space:]]*\(/ { print NR; exit }' "$WORK/built.nobom")"
[ "$first_stmt" = '[CmdletBinding()]' ] || die "产物第一个语句是 '${first_stmt}'（第 ${first_stmt_line} 行），要求是 [CmdletBinding()]"
[ -n "$param_line" ] || die "产物里找不到 param( 块"
[ -n "$first_fn_line" ] || die "产物里找不到任何函数定义（core 没拼进来？）"
[ "$param_line" -lt "$first_fn_line" ] || die "param( 在第 ${param_line} 行，第一个函数定义在第 ${first_fn_line} 行——param 在函数之后 ⇒ ParamBlock 会是 \$null、-ManagerUrl 会被静默丢掉（见文件头实测）"
say "param 位置：第 ${first_stmt_line} 行 [CmdletBinding()] → 第 ${param_line} 行 param( → 第 ${first_fn_line} 行首个函数 ✅"

# ── S9 AST 语法检查 + ParamBlock（有 pwsh 才做；没有就大声说跳过）──────────────────
# ⚠️ 这一条**在 CI 里会跳过**：`npm run prebuild` 跑在 node:22 镜像里，那里没有 pwsh。
#    所以 S8 才是那条"必须在 CI 里也成立"的守卫；这一条是本机（开发机）上的加码。
# ⚠️ 也**不能**拿它当"PS 5.1 验过了"：pwsh 7 与 Windows PowerShell 5.1 是两个引擎，
#    对同一段源码的解析结果不一定相同（见文件头 BOM 那一节）。它只覆盖 pwsh 这一侧。
PWSH="$(command -v pwsh 2>/dev/null || true)"
if [ -n "$PWSH" ]; then
  cat > "$WORK/check.ps1" <<'CHECK'
$errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:FORGE_PS1_TARGET, [ref]$null, [ref]$errs)
if ($errs -and $errs.Count -gt 0) {
  $errs | ForEach-Object { Write-Host ("PARSE ERROR: " + $_.Message + " @ line " + $_.Extent.StartLineNumber) }
  exit 1
}
if ($null -eq $ast.ParamBlock) {
  Write-Host "PARAMBLOCK NULL：param 被当成了命令名，-ManagerUrl 会被静默丢掉"
  exit 2
}
$names = @($ast.ParamBlock.Parameters | ForEach-Object { $_.Name.VariablePath.UserPath })
if ($names -notcontains 'ManagerUrl') {
  Write-Host ("PARAMBLOCK 里没有 ManagerUrl，实际 = [" + ($names -join ',') + "]")
  exit 3
}
Write-Host ("parse ok · ParamBlock = [" + ($names -join ',') + "]")
CHECK
  if ast_out="$(FORGE_PS1_TARGET="$WORK/built" "$PWSH" -NoProfile -NonInteractive -File "$WORK/check.ps1" 2>&1)"; then
    say "AST 检查（$("$PWSH" -NoProfile -Command '$PSVersionTable.PSVersion.ToString()')）：$ast_out ✅"
  else
    echo "$ast_out" | sed 's/^/    /' >&2
    die "AST 检查失败（${PWSH}）"
  fi
else
  say "AST 检查：⚠️ 本机没有 pwsh，**跳过**（CI 的 node:22 镜像里同样没有，这一条在 CI 里恒为跳过）。"
  say "           ⇒ 语法/ParamBlock 的正确性目前只由 S8（纯 shell 的 param 位置检查）+ 开发机上的手动跑覆盖。"
fi

# ── S10 chmod + mv（**在 mv 之前查临时文件**，不是查 $OUT）────────────────────────
# 为什么必须在 mv 之前查：写在之后的话，检查失败时磁盘上留下的正是那份**内容不完整的产物**
# ——脚本 exit 1 很响，但下一个读 ${OUT} 的流程（vite build 把它拷进 dist/、或有人直接
# `Invoke-WebRequest` 生产上的它）拿到的是坏文件，而它的 sha 与语法都是"正常"的，只有段是缺的。
# 查临时文件 = 不合格的东西从来没有被发布过，失败时的 ${OUT} 自动就是上一份好产物（或者还没有）。
mkdir -p "$(dirname "$OUT")"
TMP="$(mktemp "${OUT}.XXXXXX")" || die "在 $(dirname "$OUT") 里创建临时文件失败"
# 从 S5.5 起 `$WORK/built` 已经是**最终字节**（含那唯一一个 BOM），这里只是把它搬到发布位置
# ——所以这里**不再补 BOM**（补了就会是第二个，S6 那条检查会当场判死，这是有意的双保险）。
cat "$WORK/built" > "$TMP" || die "写临时文件失败"
n_bom_tmp="$(bom_count "$TMP")"
[ "$n_bom_tmp" = "1" ] || { rm -f "$TMP"; die "临时文件的 BOM 计数 = ${n_bom_tmp}（要求 1），没有 mv"; }
chmod 755 "$TMP"
mv -f "$TMP" "$OUT" || die "原子替换产物失败：$OUT"

say "产物（原始事实）："
say "  $OUT  $(bytes_of "$OUT") B  sha256=$(sha_of "$OUT")  BOM 计数=$(bom_count "$OUT")  首 3 字节=$(bom_head "$OUT")"
say "✓ 已生成：${OUT}（core 那段拼在入口的 dot-source 位置；结构自证 / 往返不变量 / BOM / param 位置 / 结构标记五项都在 mv 之前通过）"
