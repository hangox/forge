#!/usr/bin/env bash
#
# tests/ 下测试脚本的「固定 FORGE_HOME」守卫（docs/design/38 §7.2 T4）。
#
# ── 它防的是什么 ─────────────────────────────────────────────────────────────
# 测试脚本的 FORGE_HOME 一旦带上 `$PID` / 时间戳 / 随机数，**或者**被放回清理列表，
# `endpoint-secret.key` 就会每跑一次重新生成（`config/global.rs` 的 `endpoint_secret_path`
# 是 `clientEndpointId` 的来源）⇒ 每次运行都算一台"新机器" ⇒ 管理页机器下拉里多一个
# `winTestHost (xxx)`，合成测试把统计拉偏（实测 31 个、全库约 1/5 的记录）。
#
# 🔴 **这个失效是静默的**：脚本照样全绿、构建照样成功、退出码照样 0，只有管理页上多出来
# 的那一行看得见（§㊽ 第 1 档）。所以修法不能是"下次注意"，得是一个会响的东西——就是这个脚本。
#
# ── 三条规则 ───────────────────────────────────────────────────────────────
# 规则 1（路径稳定）：给 `$forgeHomeRoot` / `$env:FORGE_HOME` 赋值的行，右边不得含
#    `$PID` / `$runStamp` / `Get-Date` / `Get-Random` / `[guid]`。
#    例外：同一行出现 `$FreshIdentity` 时放行——那是**显式开关**的 opt-in 分支（默认关），
#    正是 38 号要的"要验全新机器首次接入"入口。放行的行照样打印，看得见才有意义。
# 规则 2（key 不被清）：`$deletedRoots` 的赋值（清理列表的单一真相源）里不得出现
#    `$forgeHomeRoot`；任何 `Remove-Item` 行里也不得出现它。
#    ⚠️ 为什么盯 `$deletedRoots` 这个名字：两个脚本里"会被删的根"只写一次，清理与
#    "留档落点会不会被一起删掉"的检查都读它 ⇒ 只要它不含 `$forgeHomeRoot`，两处就都对。
#    代价是这个规则**依赖一个命名约定**——所以两个脚本的赋值处都写了说明。
# 规则 3（正对照，§91）：**被点名的脚本**必须真的被抽出上面那两种行来。抽不到 ⇒ 报
#    "抽取方法失效"，而不是打印"0 条违规"通过——"没有违规"与"压根没抽到"在输出上同形。
#
# ⚠️ **本守卫盖不住什么**（写在这里，不写在心里 —— §110：扫源码的守卫拦的是"长得像"）：
#    · 先把路径算进另一个变量再赋给它（`$p = "...$PID"; $forgeHomeRoot = $p`）——扫不到；
#    · 从参数/环境变量传进来的路径——扫不到；
#    · 不是 `$PID` 但同样"每进程必然不同"的东西（进程启动时间、随机端口）——不在词表里；
#    · 用别的变量名承载清理列表（不叫 `$deletedRoots`）——规则 2 的第一半会漏，
#      但规则 2 的第二半（`Remove-Item` 行）仍然兜得住"直接删 `$forgeHomeRoot`"。
#
# ── 扫描范围（三条要求，防的是 docs/testing/09 §78 那个坑）────────────────────
#   1. 锚仓库根的绝对前缀（SCAN_ROOT 由 REPO_ROOT 拼出，不做相对路径 glob）
#   2. 显式排除 `.claude/worktrees/`——实测该目录下有 12 棵副本，从仓库根天真扫会多出
#      31 个命中，而那些副本多半还带着旧 `$PID` ⇒ 守卫会长期报红，且**那不是本仓能修的**
#   3. 打印扫到的文件数 + 逐个文件名——范围塌了要看得见（"0 个文件里没违规"也会打印通过）
#
# 用法：bash scripts/check-test-fixed-forge-home.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HERE}/.." && pwd)"

SCAN_ROOT="${REPO_ROOT}/tests"
EXCLUDE_PREFIX="${REPO_ROOT}/.claude/worktrees/"
# 规则 3 的正对照只对这两个文件要求"必须抽到"——它们是 38 号 §7.2 点名的对象，
# 其余被扫文件（harness/healthcheck 之类）本来就不碰 FORGE_HOME，"抽不到"是正常的。
MUST_SCAN=(
  "${SCAN_ROOT}/ci-smoke/run-windows-fixture.ps1"
  "${SCAN_ROOT}/ci-smoke/run-windows-b-layer.ps1"
)

FILES=()
while IFS= read -r -d '' f; do
  FILES+=("${f}")
# 兼容性：用 `!` 而不是 `-not`（与 scripts/check-skill-flags.sh 同一个理由，那边也在 CI 镜像里跑）。
done < <(find "${SCAN_ROOT}" -type f \( -name '*.ps1' -o -name '*.sh' \) \
           ! -path "${EXCLUDE_PREFIX}*" -print0)

fail=0

echo "扫描范围（仓库根绝对前缀）：${SCAN_ROOT}"
echo "显式排除：${EXCLUDE_PREFIX}*"
echo "扫到脚本：${#FILES[@]} 个"
for f in "${FILES[@]}"; do echo "  · ${f#"${REPO_ROOT}/"}"; done
echo

for f in "${MUST_SCAN[@]}"; do
  if [ ! -f "$f" ]; then
    echo "✕ 必须被扫到的文件不见了：${f} —— 扫描范围变了，这不是「通过」" >&2
    fail=1
  fi
done
if [ "${#FILES[@]}" -eq 0 ]; then
  echo "✕ 一个脚本都没扫到 —— 探针坏了，不是「通过」" >&2
  fail=1
fi
echo

# 某个文件是否属于"必须抽到"的那批
is_must_scan() {
  local target="$1"
  for m in "${MUST_SCAN[@]}"; do [ "$target" = "$m" ] && return 0; done
  return 1
}

for f in "${FILES[@]}"; do
  rel="${f#"${REPO_ROOT}/"}"
  must=0; is_must_scan "$f" && must=1
  echo "── ${rel}"

  # ── 规则 1：FORGE_HOME 的取值必须稳定 ──────────────────────────────────────
  asn=0
  while IFS= read -r line; do
    [ -n "${line}" ] || continue
    asn=$((asn + 1))
    num="${line%%:*}"
    body="${line#*:}"
    if [[ "${body}" == *'$FreshIdentity'* ]]; then
      echo "   ← 规则1 放行（含 \$FreshIdentity，显式开关）：:${num}"
      echo "      ${body}"
      continue
    fi
    for tok in '$PID' '$runStamp' 'Get-Date' 'Get-Random' '[guid]'; do
      if [[ "${body}" == *"${tok}"* ]]; then
        echo "✕ ${rel}:${num} 的 FORGE_HOME 赋值里出现 ${tok} —— 每跑一次就是一台新机器" >&2
        echo "    ${body}" >&2
        echo "    （docs/design/38 §7.2；判据是「跑两次 endpoint-secret.key 不变」）" >&2
        fail=1
      fi
    done
  # ⚠️ 匹配**不锚行首**：`if ($x) { $forgeHomeRoot = "...$PID" }` 这种写法同样要扫得到
  #    （锚行首的版本漏过它——那是一条一行就能写完的绕过）。
  done < <(grep -nE '\$forgeHomeRoot[[:space:]]*=|\$env:FORGE_HOME[[:space:]]*=' "$f" || true)

  # ── 规则 2：清理列表与 Remove-Item 都不得碰 FORGE_HOME ─────────────────────
  dr=0
  while IFS= read -r line; do
    [ -n "${line}" ] || continue
    dr=$((dr + 1))
    num="${line%%:*}"
    if [[ "${line}" == *'$forgeHomeRoot'* ]]; then
      echo "✕ ${rel}:${num} 的 \$deletedRoots 里出现 \$forgeHomeRoot —— key 会被清掉，下次又是新 deviceId" >&2
      echo "    ${line#*:}" >&2
      echo "    （真要删它就不是「复用固定身份」了；38 号 §7.2 明写它必须从删除列表里拿掉）" >&2
      fail=1
    fi
  done < <(grep -nE '\$deletedRoots[[:space:]]*=' "$f" || true)

  rmh=0
  while IFS= read -r line; do
    [ -n "${line}" ] || continue
    rmh=$((rmh + 1))
    num="${line%%:*}"
    echo "✕ ${rel}:${num} 的 Remove-Item 里出现 \$forgeHomeRoot —— 同上，key 会被清掉" >&2
    echo "    ${line#*:}" >&2
    fail=1
  done < <(grep -nE 'Remove-Item[^|]*\$forgeHomeRoot' "$f" || true)

  echo "   · FORGE_HOME 赋值行：${asn} 条；\$deletedRoots 赋值：${dr} 条；Remove-Item 命中：${rmh} 条"

  # ── 规则 3：正对照（只对被点名的脚本）──────────────────────────────────────
  if [ "${must}" -eq 1 ]; then
    if [ "${asn}" -eq 0 ]; then
      echo "✕ ${rel} 是点名文件，却一条 FORGE_HOME 赋值都没抽到 —— 抽取方法失效，不是「通过」" >&2
      fail=1
    fi
    if [ "${dr}" -eq 0 ]; then
      echo "✕ ${rel} 是点名文件，却没有 \$deletedRoots 赋值 —— 清理列表换写法了，规则 2 会漏，不是「通过」" >&2
      fail=1
    fi
  fi
done

echo
if [ "${fail}" -ne 0 ]; then
  cat >&2 <<'MSG'
✕ 未通过。FORGE_HOME 必须固定且不被清理：
  · 路径：`Join-Path "$env:SystemRoot\Temp" "<固定名>"`，不含 $PID / 时间戳 / 随机数；
  · 要验"全新机器首次接入"时用 `-FreshIdentity` 显式开关（默认关）；
  · `$deletedRoots`（会被删的根的单一真相源）与任何 Remove-Item 都不得含 `$forgeHomeRoot`。
  · 若你是有意把 `$forgeHomeRoot` 加回清理列表（例如某天不再需要复用身份了），
    请同时改 tests/ci-smoke/README.md 的规则与 docs/design/38 §7.2，别只改脚本。
  规则与机制见 tests/ci-smoke/README.md 与 docs/design/38 第 7.2 节。
MSG
  exit 1
fi
echo "✓ 通过：${#FILES[@]} 个脚本里，FORGE_HOME 路径均固定、清理列表均不含它"
