#!/usr/bin/env bash
# 三条**页面级断言**的 mutation 复现脚本：
#   ① 遮罩点击的 250ms 宽限真的接到了监听器上（Feedback.tsx / #ui-modal）
#   ② 滚动容器是 #log-box，滚离底部会取消跟随（LogPane.tsx / #log-autoscroll）
#   ③ Esc 先关确认框、再收日志最大化（LogPane.tsx / #log-maximize 的 svg + 文案 + aria）
#
# 为什么需要它：shadcn 皮肤把这三处的 DOM 契约都换掉了（`<div hidden>` → radix 遮罩、
# `<input type=checkbox>` → radix Switch、`⛶ 文字图标` → lucide svg），三条断言随之改写。
# 按本仓库 §㊱「改测试语义的人不能是唯一看过这个改动的人」，改写者必须把**证伪路径**
# 做成一条可重复执行的命令 —— 否则"我把测试改到能过"和"我把测试改弱了"长得一模一样。
#
# 用法（不需要 daemon：这五条变异打红的是 vitest 用例，不是浏览器探针）：
#     bash crates/forge-client/ui-app/scripts/mutation-selftest-assertions.sh
#
# 判据：每个变异必须让**恰好一条**用例变红，且就是它该打红的那条。
# 只要有一条变异红 0 条或红 2 条，脚本失败（前者=断言没判别力，后者=变异打偏了）。
#
# ─────────────────────────────────────────────────────────────────────────────
# 自验记录（2026-09-11，原始输出，不是结论）。改这个脚本之前先看这里。
#
# ① 正常路径 → 退出码 0；末尾打印「5 个变异各自只打红它该打红的那一条」。
#
# ② 失败路径（判据层）→ 退出码 1。原始输出：
#      退出码=1 （期望非 0）
#      5:=== 变异 a：去掉遮罩 250ms 宽限 ===
#      6:原始事实: {"total":111,"failed":1,"names":["页面级：点击与 Esc 的优先级接线 🔴 遮罩点击的 250ms 宽限真的接到了监听器上（不是只有那个纯函数对）"]}
#      7:🔴 红的不是预期那条。期望含「绝不存在的用例名」，实际是「页面级：点击与 Esc 的优先级接线 🔴 遮罩…」
#      8:🔴 变异 a 的判据不成立
#      跑完后工作区相对 HEAD：
#        ?? crates/forge-client/ui-app/scripts/mutation-selftest-assertions.sh   ← 只有本脚本自身未跟踪
#      变异残留检查（期望 0）：Feedback.tsx:0  LogPane.tsx:0  OverviewPane.tsx:0  …（全部 0）
#    ⇒ trap 在**判据失败**这条路径上也把被变异的源码还原了，不是只在正常退出时还原。
#
# ③ 还原精确性：正常跑完 `cmp` 两文件与快照一致，且 `git status` 干净（dist 逐字节重建一致）。
#
# ④ "中断时还原"：**已实测**（2026-09-11），但结论的关键在**信号怎么投递**，别记错：
#    - ✅ 打**整个前台进程组**（= 真实 Ctrl-C 的形态）：`set -m` 让脚本成为组长，
#      `kill -INT -<pgid>` ⇒ 脚本约 0 秒退出、trap 打出「（清理：源码被本脚本改过，正在还原）」、
#      两个源文件与快照 cmp 一致、残留计数 0 ⇒ **中断路径确实会还原**。
#    - ❌ 只打 bash 进程**本身**（`kill -INT <bash 的 pid>`）：bash 正在等前台子进程 vitest，
#      会把 trap 推迟到 vitest 结束后才跑 ⇒ 三次这样测都像是"没还原"。**那不是 Ctrl-C 的形态**
#      （真实 Ctrl-C 是整组信号，bash 和 vitest 一起收到，所以 wait 立刻返回）。
#    - ⛔ **SIGKILL 不可捕获**（信号语义本身决定，不是本脚本能改的）：`kill -9` 一定会把变异
#      留在在制品里。所以别用 -9 停它；真发生了，还原办法是 `git checkout -- src/components/`。
#    复现配方（就是上面 ④ 第一行那次实验的形态，压缩成三行）：
#        set -m; bash <本脚本> >/tmp/int.log 2>&1 & SPID=$!
#        while ! grep -qF 'if (false) return' src/components/Feedback.tsx; do sleep 0.5; done
#        kill -INT -"$(ps -o pgid= -p $SPID | tr -d ' ')"
#      （`set -m` 不可省：没有它后台作业与当前 shell 同组，`-pgid` 会打到你自己。）
#
# ⚠️ 复核这个脚本时**不要把副本拷到别的目录跑**：UI_APP 是按脚本自身位置解析的，拷到 /tmp
#    后会先撞上"找不到源文件"的前置守卫就退出——**退出码确实非 0，但验的是错的那条路径，
#    而且那次一个变异都没施加、trap 根本没被触发**（"退出码非 0" ≠ "我要验的那条路径生效了"）。
#    要验失败路径就把副本放在**同一个 scripts/ 目录**下换个文件名。
# ─────────────────────────────────────────────────────────────────────────────
set -uo pipefail

UI_APP="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FEEDBACK="$UI_APP/src/components/Feedback.tsx"
LOGPANE="$UI_APP/src/components/LogPane.tsx"

fail() { echo "🔴 $*" >&2; exit 1; }

[ -f "$FEEDBACK" ] || fail "找不到 $FEEDBACK"
[ -f "$LOGPANE" ] || fail "找不到 $LOGPANE"

BK_DIR="$(mktemp -d -t mut-assert.XXXXXX)"
cp "$FEEDBACK" "$BK_DIR/Feedback.tsx"
cp "$LOGPANE" "$BK_DIR/LogPane.tsx"

restore_all() {
  cp "$BK_DIR/Feedback.tsx" "$FEEDBACK"
  cp "$BK_DIR/LogPane.tsx" "$LOGPANE"
}

# 🔴 任何退出路径都要还原。中途 fail 时若把 mutation 留在工作区，下一个人看到的是
# "被改坏的源码"而脚本已经退出 —— 那个状态看起来跟"本来就长这样"完全一样（§㊽ 同族）。
#
# 🔴🔴 **`exit "$rc"` 那两行不是装饰，去掉它们这个脚本会变成"永远成功"**（2026-09-11 实测）：
# bash 里 EXIT trap **不会**自动继承原来的退出码 —— 决定脚本最终退出码的是 trap 里最后一条
# 命令的状态。而这个 cleanup 的最后一条是 `rm -rf`（几乎总是成功）⇒ **bash 自己在第 147 行
# 因 `declare -A` 不兼容而中止时，脚本照样退出 0**。实测现场：
#     $ bash scripts/mutation-selftest-assertions.sh; echo $?
#     scripts/…: line 147: a: unbound variable      ← 只此一行
#     （退出码）0                                     ← 一个变异都没跑
# ⇒ 而脚本头部的自验记录里写着"只在某个判据不成立时非零退出"。**"脚本崩了什么都不做"与
# "全部通过"在退出码上同形**，正是本仓库 §114/§㊽ 那一族。先把入参状态存下来再还原。
cleanup() {
  local rc=$?
  local dirty=0
  cmp -s "$BK_DIR/Feedback.tsx" "$FEEDBACK" || dirty=1
  cmp -s "$BK_DIR/LogPane.tsx" "$LOGPANE" || dirty=1
  if [ "$dirty" = 1 ]; then
    echo "（清理：源码被本脚本改过，正在还原）" >&2
    restore_all
  fi
  rm -rf "$BK_DIR"
  exit "$rc"
}
trap cleanup EXIT

# 施加一个变异。锚点必须**恰好命中一次**，否则当场失败（命中 0 次会静默什么都不改，
# 现象是"变异之后判据照样绿"—— 差点被读成"这条断言没有判别力"）。
apply_mutation() {
  local case_id="$1"
  node - "$case_id" "$FEEDBACK" "$LOGPANE" <<'NODEEOF' || fail "打补丁失败（case=${case_id}）"
const fs = require('fs')
const [caseId, feedbackPath, logPanePath] = process.argv.slice(2)
const EDITS = {
  // ① 去掉遮罩的 250ms 宽限判定 ⇒ 宽限期内点遮罩也会关掉
  a: [feedbackPath, 'if (shouldIgnoreModalBackdropClick(performance.now() - openedAtRef.current)) return', 'if (false) return'],
  // ② 滚离底部也继续自动滚动
  b: [logPanePath, 'const next = shouldAutoScroll(distance)', 'const next = true'],
  // ③ 三种让 #log-maximize 退化的写法，各自都该被这条断言咬住
  'c-icon': [logPanePath, '{maximized ? <Minimize2 className="size-3.5" /> : <Maximize2 className="size-3.5" />}', '{null}'],
  'c-label': [logPanePath, "{maximized ? '收起' : '展开'}", "{'收起'}"],
  'c-aria': [logPanePath, 'aria-pressed={maximized}', 'aria-pressed={true}'],
}
const edit = EDITS[caseId]
if (!edit) { console.error('未知 case: ' + caseId); process.exit(2) }
const [file, from, to] = edit
const s = fs.readFileSync(file, 'utf8')
const n = s.split(from).length - 1
if (n !== 1) { console.error(`锚点命中 ${n} 次（要恰好 1 次）: ${from.slice(0, 60)}`); process.exit(1) }
fs.writeFileSync(file, s.replace(from, to))
NODEEOF
}

# 跑 vitest 并取结构化结果。用 JSON reporter 而不是 grep 文本：
# 文本形态里"汇总行"和"用例名"会互相污染，而我们要断言的是"恰好红一条 + 是哪一条"。
run_vitest() {
  local out="$1"
  rm -f "$out"
  ( cd "$UI_APP" && npx vitest run --reporter=json --outputFile="$out" >"$out.stdout" 2>&1 )
  # ⚠️ 退出码在这里**不判失败**：有红色用例时 vitest 本来就非零退出。
  #    真正的判据是"JSON 有没有产出并且能解析" —— 解析不了说明是探针/工具故障，
  #    不是被测对象故障（§㉺：探针坏了和被测对象坏了同形），必须当场喊出来。
  [ -s "$out" ] || fail "vitest 没有产出 JSON（${out}）——**这是工具故障，不是断言故障**。原始输出见 ${out}.stdout"
}

# 从 JSON 里取 {total, failed, names}。打印**原始事实 + 结论**并排，不只打印结论。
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

# 跑一个 case：打补丁 → 跑测试 → 断言"恰好红一条且是它" → 还原
CASES=(a b c-icon c-label c-aria)

# 🔴 **不用关联数组（`declare -A`）**：macOS 自带的 `/bin/bash` 是 **3.2**，不支持它。
# 2026-09-11（D3 改版）实测到的现象比"报错退出"严重得多 —— 见下面 cleanup 的注释：
# `bash scripts/mutation-selftest-assertions.sh` 打印一行 `a: unbound variable`、
# **一个变异都没施加、基线都没跑**，而**退出码是 0**。所以这里退回 case 分支（3.2 也能跑）。
expect_of() {
  case "$1" in
    a) echo '遮罩点击的 250ms 宽限真的接到了监听器上' ;;
    b) echo '滚动容器是 #log-box（日志盒子本身），滚离底部会让「跟随」自动取消勾选' ;;
    *) echo 'Esc 先关确认框、再收日志最大化' ;;
  esac
}
what_of() {
  case "$1" in
    a) echo '去掉遮罩 250ms 宽限' ;;
    b) echo '滚离底部不取消跟随' ;;
    c-icon) echo '最大化按钮的图标整块删掉' ;;
    c-label) echo '最大化按钮文案写死「收起」' ;;
    *) echo 'aria-pressed 写死 true' ;;
  esac
}

# 基线：干净树上必须先全绿，否则后面的"只红一条"没有意义
echo "=== ⓪ 基线：干净树上跑一次，应当全绿 ==="
BASE_JSON="$(mktemp -t mut-base.XXXXXX.json)"
run_vitest "$BASE_JSON"
BASE="$(summary_of "$BASE_JSON")"
echo "原始事实: $BASE"
node -e 'const j=JSON.parse(process.argv[1]); if(j.failed!==0){console.error("🔴 基线不是全绿（failed="+j.failed+"）——后面的断言都建立在不干净的地基上"); process.exit(1)}' "$BASE" \
  || fail "基线不绿"
echo "✅ 基线全绿"
echo

PASS=0
for c in "${CASES[@]}"; do
  WANT="$(expect_of "$c")"
  echo "=== 变异 ${c}：$(what_of "$c") ==="
  apply_mutation "$c"
  J="$(mktemp -t mut-$c.XXXXXX.json)"
  run_vitest "$J"
  S="$(summary_of "$J")"
  echo "原始事实: $S"
  # 判据：恰好红一条 + 就是预期那条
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
FINAL_JSON="$(mktemp -t mut-final.XXXXXX.json)"
run_vitest "$FINAL_JSON"
FINAL="$(summary_of "$FINAL_JSON")"
echo "原始事实: $FINAL"
node -e 'const j=JSON.parse(process.argv[1]); if(j.failed!==0){console.error("🔴 还原后不是全绿"); process.exit(1)}' "$FINAL" \
  || fail "还原后不绿"
echo "✅ 还原后全绿"

# 源码有没有被逐字节还原（残留会让"下次跑"从被污染的状态出发）
dirty=0
cmp -s "$BK_DIR/Feedback.tsx" "$FEEDBACK" || dirty=1
cmp -s "$BK_DIR/LogPane.tsx" "$LOGPANE" || dirty=1
[ "$dirty" = 0 ] || fail "还原不精确：源码与跑之前不一致"
echo "✅ 两个源文件逐字节还原（cmp 通过）"
echo
# 结构守卫：跑完的变异数必须等于定义的个数。上面那条 `exit "$rc"` 修的是"退出码"，
# 这一条修的是"跑没跑完"——两者都要，因为**半路停下的脚本同样可能带着 0 退出**。
[ "$PASS" = "${#CASES[@]}" ] || fail "只跑了 $PASS/${#CASES[@]} 个变异（脚本半路停了）"
echo "结论：${PASS} 个变异各自只打红它该打红的那一条 ⇒ 这三条断言在 shadcn 皮肤下仍有判别力。"
echo "⚠️ 退出码可判读：只在某个判据不成立时非零退出。"
