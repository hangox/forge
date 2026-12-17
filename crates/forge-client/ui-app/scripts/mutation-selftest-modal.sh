#!/usr/bin/env bash
# `?selftest=modal` 判据的 **mutation 复现脚本**。
#
# 为什么需要它：`#ui-modal-message` 上那个 `[overflow-wrap:anywhere]` 是**整条判据的唯一依据**，
# 而它看起来只是一个"等价写法"（`break-words` 是它的近亲，同仓另外几处也写着 `break-words`）。
# 按本仓库 §㊱，**把判据改弱**和**把实现改对**在改的人眼里长得一模一样，所以证伪路径必须做成
# 一条可重复执行的命令：把那一个类名换回 `break-words`、重建、再跑同一条探针 ⇒ 判据必须变红；
# 换回来必须变绿。两个方向都跑一遍，才证明这条判据有判别力。
#
# 用法（**不需要 daemon**：这次的被测对象是**纯本地对话框的布局**，只依赖打包好的 `dist/`）：
#     bash crates/forge-client/ui-app/scripts/mutation-selftest-modal.sh
#
# 判据与阈值写在 crates/forge-client/ui-app/src/selftest/modal-overflow.ts 里。
# 探针复用的是同目录的通用件 `probe-selftest-render.cjs`（它只认 `#selftest-result`，与具体判据无关）。
set -uo pipefail

UI_APP="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$UI_APP/src/components/Feedback.tsx"
PROBE="${PROBE:-$UI_APP/scripts/probe-selftest-render.cjs}"
VITE="$UI_APP/node_modules/.bin/vite"
PORT="${PREVIEW_PORT:-8123}"
BASE="http://127.0.0.1:${PORT}"

# 🔴 只改**那一个类名**，别的一律不动：mutation 的破坏面大于目标检查点时会被上游判据截住，
# 于是"这条检查有没有判别力"这个问题根本没被问到（§107 的假红变体）。
GOOD='[overflow-wrap:anywhere] whitespace-pre-wrap'
BAD='break-words whitespace-pre-wrap'
# 参与区分好坏实现的档。
DISCRIMINATING='cwd cmd token'
# 🔴 假红哨兵：两个状态下都必须是绿的。它同时证明这条 mutation **不是"把所有档都弄红"**。
SENTINEL='tall'
ALL="$DISCRIMINATING $SENTINEL"

TMP="$(mktemp -d -t modal-selftest.XXXXXX)"
BAK="$TMP/Feedback.tsx.orig"
PV=""

fail() { echo "🔴 $*" >&2; exit 1; }

[ -f "$SRC" ] || fail "找不到 $SRC"
[ -f "$PROBE" ] || fail "找不到探针 $PROBE"
[ -x "$VITE" ] || fail "找不到 $VITE（先在 crates/forge-client/ui-app 下跑 npm ci）"

cp "$SRC" "$BAK"

preview_down() {
  [ -n "$PV" ] && kill "$PV" 2>/dev/null
  PV=""
  pkill -f "vite preview --port ${PORT}" 2>/dev/null
  sleep 1
}

# 🔴 任何退出路径都要还原源码 + 收掉 preview。`exit "$rc"` 那两行**不是装饰**：
# bash 的 EXIT trap **不**自动继承原退出码——决定最终退出码的是 trap 里最后一条命令的状态，
# 而这里是 `rm -rf`（几乎总是成功）⇒ 脚本因致命错误半路中止时照样退出 0。
# 对本脚本后果尤其严重：它的全部价值就是"证明那条判据还有判别力"，
# 而"什么都没跑"会被读成"证明通过了"（同目录 mutation-selftest-render.sh 有完整现场记录）。
cleanup() {
  local rc=$?
  preview_down
  if ! cmp -s "$BAK" "$SRC"; then
    echo "（清理：$SRC 被本脚本改过，正在还原）"
    cp "$BAK" "$SRC"
  fi
  rm -rf "$TMP"
  exit "$rc"
}
trap cleanup EXIT

build() {
  echo "  · npm run build"
  ( cd "$UI_APP" && npm run build ) >"$TMP/build.log" 2>&1 || {
    tail -25 "$TMP/build.log" >&2
    fail "npm run build 失败（上面是它的尾部输出）"
  }
}

# 起 preview 并等到**真的能应答**再返回；起不来就当场失败，不要带着一个死 shell 往下跑。
preview_up() {
  ( cd "$UI_APP" && exec "$VITE" preview --port "$PORT" --strictPort --host 127.0.0.1 ) \
    >"$TMP/preview.log" 2>&1 &
  PV=$!
  local code=""
  for _ in $(seq 1 60); do
    code="$(curl -s -o /dev/null -w '%{http_code}' "${BASE}/" || true)"
    [ "$code" = "200" ] && return 0
    sleep 0.3
  done
  cat "$TMP/preview.log" >&2
  fail "vite preview 在 ${BASE} 起不来（最后 http=${code}）——上面是它的原始输出"
}

# 跑全部档，把每档的 RAW **原样**打出来（不只打结论，§㊺：结论旁必须有一段不经过判断逻辑的
# 原始事实，否则探针坏了永远看不出来），并把每个判定字段存进 $TMP/<case>.json。
refresh() {
  local c out raw
  for c in $ALL; do
    out="$(node "$PROBE" "${BASE}/?selftest=modal&case=${c}" 2>&1)"
    printf '%s\n' "$out"
    raw="$(printf '%s\n' "$out" | sed -n 's/^RAW = //p')"
    # ⚠️ 探针故障（找不到 playwright-core / 对话框没渲染出来）在这里必须**响亮失败**，
    # 不能变成"判据没通过"——两者在只看退出码时同形（§㊺）。
    [ -n "$raw" ] || fail "case=${c}：探针没有产出 RAW 行（上面是它的原始输出）——**这是探针故障，不是被测对象故障**"
    printf '%s' "$raw" >"$TMP/${c}.json"
  done
}

# 断言某一档的 passes；失败时把该档的原始 JSON 打出来。
expect() { # expect <标签> <case> <true|false>
  local label="$1" c="$2" want="$3" got
  got="$(python3 -c 'import json,sys; print(str(json.load(open(sys.argv[1])).get("passes")).lower())' "$TMP/${c}.json" 2>/dev/null)"
  [ -n "$got" ] || fail "${label}：case=${c} 的 RAW 里没有 passes 字段（上面是它的原始 JSON）——探针与被测组件的契约脱节了"
  if [ "$got" != "$want" ]; then
    echo "  case=${c} 的实际 JSON：$(cat "$TMP/${c}.json")" >&2
    fail "${label}：case=${c} 期望 passes=${want}，实际 ${got}"
  fi
  echo "  ✅ case=${c} passes=${got}"
}

# 把五个判定 × 四档打成矩阵——**mutation 之后要看红了几条、是哪几条**（§㊸），
# 只报一个总的"红了"看不出防线有多宽。
matrix() {
  python3 - "$TMP" $ALL <<'PY'
import json, sys, pathlib
tmp = pathlib.Path(sys.argv[1]); cases = sys.argv[2:]
checks = ["cardNoHScroll", "msgNoHOverflow", "confirmInsideCard", "confirmReachable", "messageIntact"]
rows = {}
for c in cases:
    try:
        rows[c] = json.load(open(tmp / f"{c}.json"))
    except Exception as e:
        print(f"  （{c}: 读不出 JSON：{e}）"); continue
print(f"  {'判定':<20}" + "".join(f"{c:<8}" for c in cases))
for k in checks:
    cells = "".join(("  ✅    " if rows.get(c, {}).get(k) else "  ❌    ") if c in rows else "  ?     " for c in cases)
    print(f"  {k:<20}{cells}")
print(f"  {'passes':<20}" + "".join(f"{str(rows.get(c, {}).get('passes')):<8}" for c in cases))
PY
}

echo "=== ① 原状：四档都必须 passes:true ==="
build
preview_up
refresh
for c in $ALL; do expect "原状" "$c" true; done
matrix
preview_down
echo

echo "=== ② mutation：${GOOD} → ${BAD} ==="
python3 - "$SRC" "$GOOD" "$BAD" <<'PY' || fail "打补丁失败（锚点没命中），本次不产生任何结论"
import sys
p, good, bad = sys.argv[1], sys.argv[2], sys.argv[3]
s = open(p, encoding='utf-8').read()
n = s.count(good)
if n != 1:
    sys.exit(f"锚点命中 {n} 次（期望 1）——Feedback.tsx 的写法被改过了？")
open(p, 'w', encoding='utf-8').write(s.replace(good, bad))
print("  · 补丁已写入")
PY
cmp -s "$BAK" "$SRC" && fail "补丁后文件与备份相同 ⇒ 改动根本没发生（§114）"
build
preview_up
refresh
for c in $DISCRIMINATING; do expect "mutation 之后" "$c" false; done
expect "mutation 之后（假红哨兵）" "$SENTINEL" true
matrix
preview_down
echo "✅ mutation 之后判据变红（红集 = ${DISCRIMINATING}；${SENTINEL} 保持绿 ⇒ 不是把所有档都弄红）"
echo

echo "=== ③ 还原：四档必须回到 passes:true ==="
cp "$BAK" "$SRC"
build
preview_up
refresh
for c in $ALL; do expect "还原之后" "$c" true; done
matrix
echo "✅ 还原后判据变绿"
echo
echo "结论：这条判据能区分「消息体能参与 min-content 计算」与「不能」两种写法。"
echo "⚠️ 若要退出码可判读：脚本只在某个断言不成立时非零退出（fail 里的 exit 1）。"
