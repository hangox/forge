#!/usr/bin/env bash
# tests/integration/ 下所有 shell 脚本的一键静态检查入口。
# 见 tests/integration/harness/LINT.md 里现状评估（多少告警、哪些是真问题、
# 哪些是噪音及为何可接受）与踩坑记录。
#
# 用法：
#   harness/lint.sh
#
# 跑两类检查：
#   1. shellcheck ——常规 shell 脚本静态检查（未加引号导致的 word splitting、
#      非 if-then-else 的 `A && B || C`、无用的 echo 子壳等）。
#   2. 全角标点扫描——本仓库自己撞过两次的坑：macOS 自带 bash 3.2 在 UTF-8
#      locale 下解析裸 `$VAR` 紧跟全角标点（`）`、`，`、`——` 等）有 bug，
#      会把标点的部分字节吞进变量名，报 `unbound variable`。shellcheck 不
#      检查这个（它是 bash 3.2 特有的历史 parser bug，不是通用 shell 问题），
#      靠人眼在 review 时看漏了两次，所以专门写一段扫描代替人眼。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INTEGRATION_DIR="$(cd "${HERE}/.." && pwd)"

FAIL=0

echo "[lint] 收集 shell 脚本 ..."
SCRIPTS=()
while IFS= read -r f; do
  SCRIPTS+=("${f}")
done < <(find "${INTEGRATION_DIR}" -name '*.sh' -type f | sort)
echo "[lint] 共 ${#SCRIPTS[@]} 个脚本"

echo ""
echo "=== 1/2 bash -n 语法检查 ==="
for f in "${SCRIPTS[@]}"; do
  if ! bash -n "${f}" 2>&1; then
    echo "[lint] 语法错误: ${f}" >&2
    FAIL=1
  fi
done
[ "${FAIL}" -eq 0 ] && echo "[lint] 语法全部 OK"

echo ""
echo "=== 2/2a shellcheck ==="
if ! command -v shellcheck >/dev/null 2>&1; then
  echo "[lint] 未安装 shellcheck，跳过这一步（macOS: brew install shellcheck）" >&2
  echo "[lint] 全角标点扫描仍会执行，不能因为 shellcheck 缺失就整体跳过 lint" >&2
else
  # -x 跟随 `. "$var"` 这类非字面量 source（本仓库的 faults/*.sh 都是这么
  # 互相 source 的），-P 给出候选搜索路径。不加 -x -P 的话 SC1091/SC1090
  # 会噪音式刷屏——本仓库实测过，加上这两个参数后噪音全部消失，剩下的
  # 都是真实告警，见 harness/LINT.md 的"现状评估"一节。
  #
  # --enable=require-variable-braces（SC2250）是主要防护，不是可选项：
  # 强制所有变量引用带花括号，让"裸 $VAR 紧跟全角标点"这类 bash 3.2 变量名
  # 截断 bug 的前提本身不成立——这比事后拿正则扫症状更彻底，见 LINT.md。
  # 下面 2/2b 的全角字符扫描依然保留，防的是"变量在字符串/注释里而不是
  # 直接引用"这种 SC2250 管不到的边角，两层不冗余。
  cd "${INTEGRATION_DIR}"
  if ! shellcheck -x -P ".:harness:harness/faults" --enable=require-variable-braces "${SCRIPTS[@]}"; then
    FAIL=1
  else
    echo "[lint] shellcheck（含 SC2250 变量花括号强制）全部通过"
  fi
  cd - >/dev/null
fi

echo ""
echo "=== 2/2b 全角标点扫描（bash 3.2 变量名截断 bug）==="
# 三层管道，专门可移植：不用 `grep -P`——macOS 自带 /usr/bin/grep 是 BSD
# grep，不支持 -P（PCRE），这是这个 lint.sh 第一版自己撞上的真实坑：
# 在这次交互会话的 shell 里手动跑 `grep -P` 一直是好的，是因为这个环境的
# 交互 shell 把 `grep` 包装成了 ugrep（支持 -P）；但脚本文件被
# `bash lint.sh` 当成独立非交互进程执行时不会加载那层 shell 包装，直接
# 落回系统 /usr/bin/grep，`-P` 直接报 "invalid option"——这正是 T7 本身
# 要防的那类问题的一个现场版本："在我这个会话里试过没问题" 不等于
# "脚本本身在干净环境下真的能跑"。
#   1. 先用 -oE（BSD grep 完全支持 ERE）截出 `$VAR` / `${VAR}` 紧跟一个
#      字符的片段；
#   2. 用 `LC_ALL=C grep -E '[^ -~]$'` 判断"结尾是非 ASCII 字节"——C
#      locale 下按字节而不是按 UTF-8 字符处理，`[^ -~]` 精确排除所有
#      可打印 ASCII，剩下的都是非 ASCII 字节，可移植、不需要 -P；
#   3. 再用**不带 LC_ALL=C**（默认 UTF-8 locale）的 `grep -vE
#      '\$\{[A-Za-z_][A-Za-z0-9_]*\}.$'` 排除掉安全的 `${VAR}紧跟非ASCII`
#      形式——这一步反而不能用 C locale：C locale 下 `.` 按字节匹配，一个
#      三字节的全角字符会被拆成 3 个字节，`.$` 匹配不到"花括号后紧跟
#      *一个字符*"这个逻辑意图，必须让 `.` 按 UTF-8 字符语义走。
#      两层故意用不同 locale，都是刻意的，不是疏忽。
FULLWIDTH_HITS="$(grep -noE '\$\{?[A-Za-z_][A-Za-z0-9_]*\}?.' "${SCRIPTS[@]}" 2>/dev/null \
  | LC_ALL=C grep -E '[^ -~]$' \
  | grep -vE '\$\{[A-Za-z_][A-Za-z0-9_]*\}.$' || true)"
if [ -n "${FULLWIDTH_HITS}" ]; then
  echo "[lint] 发现裸 \$VAR 紧跟非 ASCII 字符（bash 3.2 下会截断变量名，改成 \${VAR} 花括号形式）：" >&2
  echo "${FULLWIDTH_HITS}" >&2
  FAIL=1
else
  echo "[lint] 全角标点扫描：未发现裸 \$VAR 紧跟非 ASCII 字符的写法"
fi

# ── 3. `validate_test_byte_size` 的成对真值表（数值 × 单位） ─────────────────────
# 它判的是 `FORGE_TEST_MAX_LOG_BYTES` 这类由【数值 + 单位】拼成的配置值，判据必须是
# `(int(n * mult) >= 1)`：单位不仅要被**识别**，还要真的参与**换算**。只认后缀不换算的实现
# 会把 `0.0001KiB` 也当正数放行 ⇒ 日志上限被设成不足 1 字节 ⇒ 构建日志一行都写不下，
# 而现象是"日志是空的"，与"这次构建没有日志"完全同形。
#
# **成对（正反两个方向都写）**，否则最笨的实现能全过：只放"收"的行，一个永远返回 0 的实现
# 全过；只放"拒"的行，一个永远返回 1 的实现全过。§㊸ 的原话是"先问有没有一个更笨的实现也能
# 通过我这条验收"——两个方向都写就是对这个问题的回答。也顺带覆盖两个边界形状：
# 前导零（`0512MiB`）与纯小数（`0.4KiB`）。
#
# ⚠️ **哪几行是承重的（mutation 实测，判别力只在这一处）**：把 `n * m >= 1` 改成 `n >= 1`
# （＝认得后缀但不换算单位）之后，**只有 `0.4KiB` 与 `0.4MiB` 两行变红**，其余 9 行照样通过
# ——它们的数值本身已经 `>= 1`，换不换算都过。所以这两行是"单位真的参与了换算"这件事的
# 唯一防线：**删掉它们，这一维就静默失去覆盖**，而表格看上去仍然完整、仍然全绿。
echo "[lint] validate_test_byte_size 成对真值表（数值 × 单位）："
# 🔴 被测函数必须真的存在，否则整张表都是假的：`lib.sh` 没被 source 时
# `validate_test_byte_size` 是"命令不存在"，它的退出码与"正确地拒绝了"**完全一样**
# ⇒ 表格里所有 `reject` 行会**假绿**。（本段第一版就踩了这个：没 source lib.sh，
# 6 条 accept 行全红、5 条 reject 行全过——**只有成对表看得见这件事**，单向表会安静地
# 全绿。§㊾：两条看起来重复的防线覆盖相反的错误类，砍掉任一方向都留下完整盲区。）
# shellcheck source=./lib.sh
. "${HERE}/lib.sh"
if ! declare -F validate_test_byte_size >/dev/null; then
  echo "[lint] 🔴 validate_test_byte_size 未定义（lib.sh 没被 source？）——本段检查不成立，不是通过" >&2
  FAIL=1
fi
BYTE_SIZE_CASES=(
  "reject:0" "reject:0B" "reject:0.4B" "reject:0.0001KiB" "reject:"
  "accept:1B" "accept:64KiB" "accept:0.4KiB" "accept:0.4MiB" "accept:0512MiB" "accept:10GiB"
)
BYTE_TABLE_FAIL=0
for byte_case in "${BYTE_SIZE_CASES[@]}"; do
  want="${byte_case%%:*}"
  value="${byte_case#*:}"
  if validate_test_byte_size "${value}" 2>/dev/null; then got="accept"; else got="reject"; fi
  if [ "${got}" = "${want}" ]; then
    printf '[lint]   ✓ %-6s %s\n' "${want}" "${value:-<空>}"
  else
    printf '[lint]   🔴 期望 %s 实得 %s：%s\n' "${want}" "${got}" "${value:-<空>}" >&2
    BYTE_TABLE_FAIL=1
  fi
done
[ "${BYTE_TABLE_FAIL}" -eq 0 ] || FAIL=1

echo ""
if [ "${FAIL}" -eq 0 ]; then
  echo "[lint] ============================================"
  echo "[lint] 全部检查通过"
  echo "[lint] ============================================"
  exit 0
else
  echo "[lint] ============================================"
  echo "[lint] 存在需要处理的问题，见上方输出"
  echo "[lint] ============================================"
  exit 1
fi
