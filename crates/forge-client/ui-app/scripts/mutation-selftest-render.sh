#!/usr/bin/env bash
# `?selftest=render` 判据的 **mutation 复现脚本**。
#
# 为什么需要它：这个判据在迁移时被改写过（旧常数自相矛盾、恒为 false），而"改测试语义"
# 按本仓库 §㊱ 必须由另一个人独立复核。所以这里把**证伪路径**做成一条可重复执行的命令：
# 把日志管线改成"每帧把已累积的行全部重新解析一遍"，重建，再跑同一条探针——
# 判据必须变红。改回去必须变绿。两个方向都跑一遍，才证明这条判据有判别力。
#
# 用法（默认对着本机 127.0.0.1:8002 的临时验收 daemon 跑，见文件末尾的环境变量）：
#     bash crates/forge-client/ui-app/scripts/mutation-selftest-render.sh
#
# 判据与阈值写在 crates/forge-client/ui-app/src/components/LogPane.tsx 的 selftest effect 里
# （注释里记了两次改写的理由）。
set -uo pipefail

UI_APP="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_ROOT="$(cd "$UI_APP/../../.." && pwd)"
BUF="$UI_APP/src/lib/log-buffer.ts"
# 临时验收环境（team-lead 保留给 qa 的那套）：独立 HOME + 它自己的 daemon。
VHOME="${FORGE_UI_VERIFY_HOME:-/tmp/forge-ui-verify}"
BASE="${FORGE_UI_BASE:-http://127.0.0.1:8002}"
TOKEN="${FORGE_UI_TOKEN:-verifytoken1234}"
PROBE="${PROBE:-$UI_APP/scripts/probe-selftest-render.cjs}"

fail() { echo "🔴 $*" >&2; exit 1; }

[ -f "$BUF" ] || fail "找不到 $BUF"
[ -f "$PROBE" ] || fail "找不到探针 $PROBE"
[ -d "$VHOME/.forge" ] || fail "找不到临时验收 HOME $VHOME/.forge（它由 team-lead 保留给 qa；若已清理，先按 crates/forge-client/ui-app/README.md 起一个）"

BACKUP="$(mktemp -t log-buffer.XXXXXX)"
cp "$BUF" "$BACKUP"
restore() { cp "$BACKUP" "$BUF"; rebuild_and_restart >/dev/null 2>&1 || true; }

# 🔴 任何退出路径都要把源码还原：脚本中途 fail 时若把 mutation 留在工作区，
# 下一个人看到的是"被改坏的源码"而脚本已经退出——那个状态看起来跟"本来就长这样"一样。
#
# 🔴🔴 **`exit "$rc"` 这两行不是装饰，去掉它们这个脚本会变成"永远成功"**（2026-09-11 实测）：
# bash 的 EXIT trap **不**自动继承原来的退出码 —— 决定最终退出码的是 trap 里最后一条命令的
# 状态，而这里是 `rm -f`（几乎总是成功）⇒ 脚本因某个致命错误半路中止时照样退出 0。
# 同目录的 `mutation-selftest-assertions.sh` 就是这么中了招：它在 macOS 自带 bash 3.2 下
# 第 147 行崩掉、一个变异都没跑，**退出码 0**（完整现场记在那份脚本的 cleanup 注释里）。
# ⇒ 对本脚本的后果尤其严重：它的全部价值就是"证明那条判据还有判别力"，
# 而"什么都没跑"会被读成"证明通过了"。
cleanup() {
  local rc=$?
  if [ -f "$BACKUP" ]; then
    if ! cmp -s "$BACKUP" "$BUF"; then
      echo "（清理：${BUF} 被本脚本改过，正在还原并重建）"
      restore
    fi
    rm -f "$BACKUP"
  fi
  exit "$rc"
}
trap cleanup EXIT

rebuild_and_restart() {
  ( cd "$UI_APP" && npm run build ) || return 1
  ( cd "$REPO_ROOT" && cargo build -p forge-client ) || return 1
  local pid
  pid="$(node -e 'process.stdout.write(String(JSON.parse(require("fs").readFileSync(process.argv[1]+"/.forge/ui.json","utf8")).pid))' "$VHOME" 2>/dev/null)"
  [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null
  sleep 2
  ( cd "$REPO_ROOT" && HOME="$VHOME" nohup ./target/debug/forge daemon run > "$VHOME/daemon.out" 2>&1 & )
  sleep 6
}

probe() {
  # ⚠️ **不要在这里过滤输出**：第一版写的是 `... | sed -n 's/^RAW = //p'`，于是探针自己
  # 失败时（找不到 playwright-core、daemon 没起来）错误行被 sed 滤掉，`MUTATED` 变成空字符串，
  # 现象是"判据没有变红"——把探针故障读成了被测对象故障（§㉺ 探针坏了和被测对象坏了同形）。
  # 现在原样透传，RAW 行由调用方解析。
  node "$PROBE" "${BASE}/?t=${TOKEN}&selftest=render" 2>&1
}

# 从探针输出里取 RAW 那一行（= #selftest-result 的 JSON）。
raw_of() { printf '%s\n' "$1" | sed -n 's/^RAW = //p'; }

# 跑一次探针并断言 passes；失败时把**原始输出**整段打出来（不是只打结论）。
expect_pass() {
  local want="$1" label="$2" out raw
  out="$(probe)"
  echo "$out"
  raw="$(raw_of "$out")"
  if [ -z "$raw" ]; then
    fail "${label}：探针没有产出 RAW 行（上面是它的原始输出）——**这是探针故障，不是被测对象故障**"
  fi
  # ⚠️ 冒号后的空格**不能写死**：探针输出的是单行压缩 JSON（`"passes":true`），
  # 而 pretty-print 形态是 `"passes": true`——写死空格会让断言在一种形态下永远不匹配，
  # 而它读起来仍然像"判据没通过"。
  if ! printf '%s' "$raw" | grep -Eq "\"passes\":[[:space:]]*${want}([,}]|$)"; then
    fail "${label}：期望 passes=${want}，实际不是（上面是原始 JSON）"
  fi
}

echo "=== ① 原状：判据应当 passes:true（callsPerLine 比值 ≈ 1.0） ==="
rebuild_and_restart || fail "重建/重启失败"
expect_pass true "原状"
echo

echo "=== ② mutation：每次 flush 把已累积的行**全部重新解析**一遍（O(n²) 的形态之一） ==="
node - "$BUF" <<'EOF' || fail "打补丁失败"
const fs = require('fs')
const p = process.argv[2]
let s = fs.readFileSync(p, 'utf8')
// 🔴 锚点必须是 `this.lines.push(...batch)` **之后**：第一版锚在解析循环后面，而那一刻
// `this.lines` 还没包含本批（push 在几行之后）⇒ 变异循环遍历的是空数组、等于什么都没改，
// 现象是"mutation 之后判据照样绿"（差点被读成"这条判据没有判别力"）。
const anchor = `    this.lines.push(...batch)`
if (!s.includes(anchor)) { console.error('锚点没找到（LogBuffer.flush 被改过了？）'); process.exit(1) }
s = s.replace(
  anchor,
  anchor +
    `\n    // === MUTATION（本脚本临时注入，稍后还原）===\n` +
    `    this.rendered.length = 0\n` +
    `    for (const line of this.lines) this.rendered.push(ansiToHtml(line, this.sgr))\n` +
    `    // === /MUTATION ===`,
)
fs.writeFileSync(p, s)
EOF
rebuild_and_restart || fail "重建/重启失败（补丁后）"
expect_pass false "mutation 之后"
echo "✅ mutation 之后判据变红（有判别力）"
echo

echo "=== ③ 还原：判据必须回到 passes:true ==="
restore
expect_pass true "还原之后"
echo "✅ 还原后判据变绿"
rm -f "$BACKUP"
echo
echo "结论：这条判据能区分「每行解析一次」与「每帧全量重解析」两种实现。"
echo "⚠️ 若要退出码可判读：脚本只在某个断言不成立时非零退出（fail 里的 exit 1）。"
