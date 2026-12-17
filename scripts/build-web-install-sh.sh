#!/usr/bin/env bash
# scripts/build-web-install-sh.sh —— 生成 manager/web/public/install.sh
#
# 【它存在的唯一理由】安装流程（下载 → 校验 sha256 → 解压 → 自检 → 停 daemon 并等真退出 →
# 原子换文件与软链 → 记录来源）必须**只有一份实现**。两个入口拿到 manager 地址的方式完全不
# 同，所以拆成"共享核心 + 各自的入口段"：
#
#   forge-cc-plugin/skills/forge/install-core.sh      ← 唯一权威的那一份核心（函数库）
#   manager/web/installer/install-sh.entry.sh        ← web 入口段（默认地址 + env 覆盖）
#   ─────────────────────────────────────────────
#   manager/web/public/install.sh                    ← 本脚本拼出来的产物
#
# 为什么 web 那份是拼的、不是 source 的：人执行它是 `curl` 到 mktemp 再 `bash`，脚本身边没有
# 第二个文件可 source。插件那份则能 source 同目录的核心（插件目录是整目录 rsync 分发的）。
# ⇒ 两种形态背后是同一个物理文件，构造上不存在"两份逻辑各自演化"的可能——那才是这次要防的
#   真实风险：一侧把原子改名退化成 ln 直改软链，平时两侧都"装得好好的"，只在并发更新的极短
#   窗口里发作。
#
# 产物**不入库**（见 manager/web/.gitignore）：由 `npm run prebuild` / `npm run predev` 生成，
# 所以 `vite build` 与 vite dev 拿到的永远是当前核心的拼接结果，不可能残留旧版。
#
# 探针纪律：每一步都先打印原始事实（输入存在性、字节数、sha256），再打印结论。
# 只打结论的脚本，会在"输入文件被改名/清空"时照样输出"✓ 已生成"。
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/.." && pwd)"
CORE="$ROOT/forge-cc-plugin/skills/forge/install-core.sh"
ENTRY="$ROOT/manager/web/installer/install-sh.entry.sh"
OUT="$ROOT/manager/web/public/install.sh"

sha_of() { # 只在本地算，用于打事实；跨平台（mac 用 shasum）
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}
bytes_of() { wc -c < "$1" | tr -d ' '; }

fail=0
for f in "$CORE" "$ENTRY"; do
  if [ ! -s "$f" ]; then
    echo "✕ 输入缺失或为空：$f" >&2
    fail=1
  fi
done
if [ "$fail" -ne 0 ]; then
  echo "✕ 生成中止——install.sh 依赖上面这些源文件，缺一个都不该产出。" >&2
  exit 1
fi

echo "输入（原始事实）："
echo "  core  ${CORE}  $(bytes_of "$CORE") B  sha256=$(sha_of "$CORE")"
echo "  entry ${ENTRY}  $(bytes_of "$ENTRY") B  sha256=$(sha_of "$ENTRY")"

mkdir -p "$(dirname "$OUT")"
TMP="$(mktemp "${OUT}.XXXXXX")" || { echo "✕ 在 $(dirname "$OUT") 里创建临时文件失败" >&2; exit 1; }
{
  echo '#!/usr/bin/env bash'
  echo '# ⚠️ 生成物，不要手工编辑——改 forge-cc-plugin/skills/forge/install-core.sh'
  echo '#    或 manager/web/installer/install-sh.entry.sh，再由 scripts/build-web-install-sh.sh 生成。'
  echo '# （构建期由 npm run prebuild / predev 自动执行，产物不入库）'
  echo '# 用法（与 Claude Code 同形的单行；本脚本自身具备"下载不完整就整体不执行"的结构）：'
  echo '#   curl -fsSL <你的 manager 地址>/install.sh | bash'
  echo '# ⚠️ 入口整段包在一个函数里、**最后一行才调用** ⇒ 下载中途断开时，要么整份语法错、'
  echo '#    要么函数已定义但调用没到达，两种情况都不会执行到一半。'
  echo '# ⚠️ 默认 manager 地址由 manager-web 在响应 /install.sh 时填入：产物里留的是一个占位符'
  echo '#    （常量名与替换逻辑见 manager/web-server/server.mjs 的 MANAGER_URL_PLACEHOLDER），'
  echo '#    替换值来自**部署这台 manager 的人**配置的环境变量 FORGE_PUBLIC_URL。'
  echo '#    ⇒ 别把这个产物当静态文件直接拷去别处发布：那样没有任何东西会替换它，'
  echo '#      客户端会拿到字面占位符并在地址校验那一步响亮失败（不会静默装错机器）。'
  echo ''
  cat "$CORE"
  echo ''
  cat "$ENTRY"
} > "$TMP"

if ! bash -n "$TMP"; then
  rm -f "$TMP"
  echo "✕ 生成的脚本语法不过（${OUT} 保持原样未动）" >&2
  exit 1
fi

# 结构自证：拼进去的东西必须在。少了任何一半，产物依然是"一个能跑的脚本"（少 entry 段就是
# 只定义函数什么都不做，退出码还是 0）——那是一次完整的假成功，必须当场判出来。
#
# 🔴 **必须在 mv 之前查临时文件，不能查 ${OUT}**（reviewer 抓的：原先检查写在 mv 之后）。
# 写在之后的话，检查失败时磁盘上留下的正是那份**内容不完整的产物**——脚本 exit 1 很响，但
# 下一个读 ${OUT} 的流程（vite build 把它拷进 dist/、或有人直接 curl 生产上的它）拿到的是坏
# 文件，而且它的 sha 与语法都是"正常"的，只有段是缺的。检查临时文件 = 不合格的东西从来没有
# 被发布过，失败时的 ${OUT} 自动就是上一份好产物（或者还没有），不需要"失败后再删"这种补救
# ——删是事后动作，而"事后"和"没发生"在并发读取者眼里不是一回事。
missing=''
for pat in \
  '^forge_install_gz_into_prefix()|core函数(forge_install_gz_into_prefix)' \
  'FORGE_MANAGER_URL|入口段(FORGE_MANAGER_URL)' \
  '^forge_web_install_entry() {|入口段：入口函数定义' \
  '^forge_web_install_entry$|入口段：入口函数调用（最后一行）' \
  'forge_download_client "$MANAGER_URL"|下载调用' \
  'forge_verify_gz|校验调用' \
  'forge_install_gz_into_prefix "$TMP_GZ"|安装调用'
do
  grep -q "${pat%%|*}" "$TMP" || missing="$missing ${pat##*|}"
done
if [ -n "$missing" ]; then
  rm -f "$TMP"
  echo "✕ 产物缺少必要的段：${missing# }（${OUT} 保持原样未动，坏内容没有被发布出去）" >&2
  exit 1
fi

# ── 结构自证（二）：占位符与"最后一行才调用"——本次改动的两条承重结构 ──────────────
# 这两条各自对应一种"产物看起来完全正常、但能力已经没了"的退化（§㊽ 那一族）：
#   ① 占位符丢了（被谁改回写死域名，或入口段被换了形态）⇒ 服务端替换退化成 no-op
#      ⇒ 自建 manager 的用户会被装到**另一台**机器上，而产物的语法 / 段 / sha256 全都正常。
#   ② 入口没被包进函数、或调用那一行不在最后 ⇒ `curl … | bash` 时半截脚本会被执行到一半
#      ——这正是这次改动要消灭的风险，退化后同样不响。
# ⚠️ 两条都必须跑在 `$TMP` 上、且在 `mv` 之前（理由同上面那段）。
#
# ⚠️ 口径（**2026-09-17 收紧**）：产物里那个字面占位符**全文恰好 1 处**，且必须是承重的那一行赋值。
#    早先的口径是"注释里出现是允许的、也是想要的"，于是服务端的全局替换会把注释里那份也换成
#    真实地址——那段注释随即变成在描述一个不再存在的形态（reviewer 复核时指出）。
#    ⇒ 现在注释里**不许写**它，想说它在哪儿就指到 `server.mjs` 的 `MANAGER_URL_PLACEHOLDER`
#      常量名；检查口径跟着收紧成全文 1 处（更严，且与"服务端是全局替换"这件事对齐）。
PH='__FORGE_MANAGER_URL_DEFAULT__'
ASSIGN_LINE="MANAGER_URL=\"\${FORGE_MANAGER_URL:-${PH}}\""
a_n="$(grep -c -F "$ASSIGN_LINE" "$TMP" || true)"
ph_all="$(grep -c -F "$PH" "$TMP" || true)"
ph_code="$(grep -F "$PH" "$TMP" | grep -vc '^[[:space:]]*#' || true)"
if [ "$a_n" != "1" ] || [ "$ph_code" != "1" ] || [ "$ph_all" != "1" ]; then
  rm -f "$TMP"
  echo "✕ 默认地址占位符的落点不合格（${OUT} 保持原样未动）：" >&2
  echo "   承重赋值行出现 ${a_n} 次（要求 1）：${ASSIGN_LINE}" >&2
  echo "   非注释行里的占位符 ${ph_code} 处（要求 1）" >&2
  echo "   全文（含注释）里的字面占位符 ${ph_all} 处（要求 1；注释里也不许写——服务端是全局替换）" >&2
  echo "   0 处 ⇒ 默认地址退化成写死的常量，自建 manager 的用户会被装到**别人**那台机器上，" >&2
  echo "          而产物的语法 / 段 / sha256 全都正常，没有任何东西会响。" >&2
  echo "   >1 处 ⇒ 服务端会把每一处都替换掉，其中可能有你没打算替换的位置。" >&2
  exit 1
fi
# 最后一个非空行必须是**裸的**函数调用：带参数/重定向/`|| true` 都会让它不再表达
# "函数完整定义才执行"这一件事（例如写成 `x() {…}; x || true` 会在半截脚本上返回 0）。
last_line="$(awk 'NF { l = $0 } END { print l }' "$TMP")"
if [ "$last_line" != "forge_web_install_entry" ]; then
  rm -f "$TMP"
  echo "✕ 产物最后一个非空行是「${last_line}」，要求恰好是裸函数调用「forge_web_install_entry」——" >&2
  echo "  那一行的职责就是「函数完整才执行」；一旦它带参数、重定向、或后面还跟着别的语句，" >&2
  echo "  「下载不完整就整体不执行」这条性质就不再成立（而那退化不会有别的检查报出来）。" >&2
  exit 1
fi
echo "结构自证（二）：承重赋值行含占位符恰好 1 次 · 全文占位符 1 处 · 最后一个非空行 = forge_web_install_entry ✅"

chmod 755 "$TMP"
mv -f "$TMP" "$OUT" || { echo "✕ 原子替换产物失败：$OUT" >&2; exit 1; }

echo "产物（原始事实）："
echo "  $OUT  $(bytes_of "$OUT") B  sha256=$(sha_of "$OUT")"
echo "✓ 已生成：${OUT}（core+entry 两段都在，语法与结构检查都在 mv 之前通过）"
