#!/usr/bin/env bash
# `lib/log-color.ts`（日志按行着色）四个变异的**判别力复现脚本**。
#
# 为什么单独一份：13 号「日志着色规则」里有两条是**反例硬要求**——
# ① 有 ANSI 颜色的行不被覆盖（含"颜色从上一行延续下来"那种）；② 警告行只有那个词变色。
# 这两条如果写成"看起来对"的实现，单元测试同样是绿的（比如把警告整行染黄，肉眼更像"生效了"）。
# 所以它们必须有一条可重复执行的证伪路径，而不是靠"我写了测试"。
#
# 用法（不需要 daemon，也不碰 dist）：
#     bash crates/forge-client/ui-app/scripts/mutation-selftest-logcolor.sh
#
# 判据：每个变异必须让**恰好一条**用例变红，且就是它该打红的那条。
set -uo pipefail

UI_APP="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LOGCOLOR="$UI_APP/src/lib/log-color.ts"

fail() { echo "🔴 $*" >&2; exit 1; }

[ -f "$LOGCOLOR" ] || fail "找不到 $LOGCOLOR"

BK_DIR="$(mktemp -d -t mut-logcolor.XXXXXX)"
cp "$LOGCOLOR" "$BK_DIR/log-color.ts"

restore_all() { cp "$BK_DIR/log-color.ts" "$LOGCOLOR"; }

# 🔴 两条都要：`exit "$rc"` 保住致命错误的退出码（EXIT trap **不**自动继承 —— trap 里最后一条
# 命令的状态才是脚本的退出码，而这里是 `rm -rf`，几乎总是成功），
# 加上末尾的"跑完个数"守卫。少任何一条，"脚本半路崩掉"都会表现成"全部通过"（§114）。
cleanup() {
  local rc=$?
  local dirty=0
  cmp -s "$BK_DIR/log-color.ts" "$LOGCOLOR" || dirty=1
  if [ "$dirty" = 1 ]; then
    echo "（清理：源码被本脚本改过，正在还原）" >&2
    restore_all
  fi
  rm -rf "$BK_DIR"
  exit "$rc"
}
trap cleanup EXIT

apply_mutation() {
  local case_id="$1"
  node - "$case_id" "$LOGCOLOR" <<'NODEEOF' || fail "打补丁失败（case=${case_id}）"
const fs = require('fs')
const [caseId, file] = process.argv.slice(2)
const EDITS = {
  // ① 只留 renderedHtml 那半：原始行自带的转义不再被认作"有颜色"
  'ansi-raw': ['if (raw.includes(\'\\x1b\') || renderedHtml.includes(\'style="color:\')) {', 'if (false || renderedHtml.includes(\'style="color:\')) {'],
  // ② 只留 raw 那半：跨行延续的颜色（渲染结果里有 style="color:）不再被认作"有颜色"
  'ansi-rendered': ['if (raw.includes(\'\\x1b\') || renderedHtml.includes(\'style="color:\')) {', 'if (raw.includes(\'\\x1b\') || false) {'],
  // ③ `w: ` 行首不再交出要染的词（整行不上色却没有词被染）
  'warn-paint': ["if (raw.startsWith('w: ')) return 'w:'", "if (raw.startsWith('w: ')) return null"],
  // ④ 少掉一条错误判据（FAILURE:）
  'error-failure': ["raw.includes('FAILURE:') ||", 'false ||'],
  // ⑤ 判据退回裸 `color:`（= D3-F3 修之前的样子）：正文里字面出现 color: 的普通行会被
  //    误判成"工具已上过色" ⇒ 整行不着色。这条 mutation 是为了证明那条用例**真的守得住**
  //    ——它的初版漏传第二个参数、断言恒为真，把判据改回去照样绿（reviewer 抓到的）。
  'color-judgement': ["renderedHtml.includes('style=\"color:')", "renderedHtml.includes('color:')"],
}
const edit = EDITS[caseId]
if (!edit) { console.error('未知 case: ' + caseId); process.exit(2) }
const [from, to] = edit
const s = fs.readFileSync(file, 'utf8')
const n = s.split(from).length - 1
if (n !== 1) { console.error(`锚点命中 ${n} 次（要恰好 1 次）: ${from.slice(0, 60)}`); process.exit(1) }
fs.writeFileSync(file, s.replace(from, to))
NODEEOF
}

run_vitest() {
  local out="$1"
  rm -f "$out"
  ( cd "$UI_APP" && npx vitest run src/lib/log-color.test.ts --reporter=json --outputFile="$out" >"$out.stdout" 2>&1 )
  [ -s "$out" ] || fail "vitest 没有产出 JSON（${out}）——**这是工具故障，不是断言故障**。原始输出见 ${out}.stdout"
}

summary_of() {
  local out="$1"
  node - "$out" <<'NODEEOF'
const fs = require('fs')
const j = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'))
const names = []
for (const f of j.testResults || []) {
  for (const a of f.assertionResults || []) {
    if (a.status === 'failed') names.push(a.fullName || a.title)
  }
}
console.log(JSON.stringify({ total: j.numTotalTests, failed: j.numFailedTests, names }))
NODEEOF
}

CASES=(ansi-raw ansi-rendered warn-paint error-failure color-judgement)
expect_of() {
  case "$1" in
    ansi-raw) echo '原始行自带转义' ;;
    ansi-rendered) echo '颜色是从上一行延续下来的' ;;
    warn-paint) echo '行首 ⇒ 整行样式为空' ;;
    error-failure) echo '错误行的六种形态' ;;
    *) echo '字面出现' ;;
  esac
}
what_of() {
  case "$1" in
    ansi-raw) echo '原始行自带的转义不再算"有颜色"' ;;
    ansi-rendered) echo '跨行延续的颜色不再算"有颜色"' ;;
    warn-paint) echo '`w: ` 行首不再交出要染的那个词' ;;
    error-failure) echo '去掉 `FAILURE:` 这条错误判据' ;;
    *) echo 'ANSI 判据退回裸 `color:`（D3-F3 之前的样子）' ;;
  esac
}

echo "=== ⓪ 基线：干净树上跑一次，应当全绿 ==="
BASE_JSON="$(mktemp -t mut-logcolor-base.XXXXXX.json)"
run_vitest "$BASE_JSON"
BASE="$(summary_of "$BASE_JSON")"
echo "原始事实: $BASE"
node -e 'const j=JSON.parse(process.argv[1]); if(j.failed!==0){console.error("🔴 基线不是全绿（failed="+j.failed+"）"); process.exit(1)}' "$BASE" || fail "基线不绿"
echo "✅ 基线全绿"
echo

PASS=0
for c in "${CASES[@]}"; do
  WANT="$(expect_of "$c")"
  echo "=== 变异 ${c}：$(what_of "$c") ==="
  apply_mutation "$c"
  J="$(mktemp -t mut-logcolor-$c.XXXXXX.json)"
  run_vitest "$J"
  S="$(summary_of "$J")"
  echo "原始事实: $S"
  node - "$S" "$WANT" <<'NODEEOF'
const s = JSON.parse(process.argv[2])
const want = process.argv[3]
if (s.failed !== 1) {
  console.error(`🔴 期望恰好红 1 条，实际红 ${s.failed} 条`)
  console.error('   红的用例: ' + JSON.stringify(s.names, null, 1))
  process.exit(1)
}
if (!s.names.some((n) => n.includes(want))) {
  console.error(`🔴 红的不是预期那条。期望含「${want}」，实际是「${s.names[0]}」`)
  process.exit(1)
}
console.log(`✅ 恰好红 1 条，且是「${want}」`)
NODEEOF
  [ $? -eq 0 ] || { restore_all; fail "变异 $c 的判据不成立"; }
  PASS=$((PASS + 1))
  restore_all
  rm -f "$J"
  echo
done

echo "=== 还原后复跑一次，必须回到全绿 ==="
FINAL_JSON="$(mktemp -t mut-logcolor-final.XXXXXX.json)"
run_vitest "$FINAL_JSON"
FINAL="$(summary_of "$FINAL_JSON")"
echo "原始事实: $FINAL"
node -e 'const j=JSON.parse(process.argv[1]); if(j.failed!==0){console.error("🔴 还原后不是全绿"); process.exit(1)}' "$FINAL" || fail "还原后不绿"
echo "✅ 还原后全绿"

cmp -s "$BK_DIR/log-color.ts" "$LOGCOLOR" || fail "还原不精确：源码与跑之前不一致"
echo "✅ 源文件逐字节还原（cmp 通过）"
echo
[ "$PASS" = "${#CASES[@]}" ] || fail "只跑了 $PASS/${#CASES[@]} 个变异（脚本半路停了）"
echo "结论：${PASS} 个变异各自只打红它该打红的那一条 ⇒ 着色规则表（含两条反例）有判别力。"
echo "⚠️ 退出码可判读：只在某个判据不成立时非零退出。"
