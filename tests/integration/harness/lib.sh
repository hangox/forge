#!/usr/bin/env bash
# forge 集成测试 harness 的共享环境解析——三个由 testRunId 决定论派生的变量的唯一权威推导处。
#
# 【#87：env.sh 的 export 不跨进程 + 派生规则多处复制】`FORGE_TEST_RUN_ID` /
# `COMPOSE_PROJECT_NAME` / `FORGE_TEST_ROOT` 三个变量由 testRunId 决定论派生，但这个
# 派生规则原本在 env.sh / check-marker.sh / verify-clean.sh 里各写了一份，且 env.sh 的
# `export` 只在它自己那个 shell 进程里生效、进程一退就没了——后续每个独立脚本都得
# 自己重新拼一遍，没有任何机制保证拼对（改一处落点要同时改三处，漏一处就是静默读错对象）。
# 这里把「派生」收口成唯一一份：所有 harness 脚本 source 本文件后调 `derive_forge_env`，
# 派生规则一变只改这一个函数。
#
# 约定（docs/testing/04-集成测试.md §2.3.4）：
#   FORGE_TEST_RUN_ID    = RUN_ID
#   COMPOSE_PROJECT_NAME = "forge-${RUN_ID}"
#   FORGE_TEST_ROOT      = "/tmp/forge-test/${RUN_ID}"
# 任何脚本不得绕过 `derive_forge_env` 手写这三个值的拼法。

# 本文件所在目录 = harness/，据此推导 integration/ 及 compose 与状态文件路径——这些
# 也是各脚本原本重复声明的路径，一并收口（各脚本自己需要的 `HERE` 等价于 HARNESS_DIR）。
# 先赋值再统一 export（SC2155：`export X=$(...)` 会吞掉 $(...) 的退出码；SC2034：这些是
# 供 source 本文件的脚本消费的公共接口，不是在本文件内被读取的局部变量）。对子进程无副作用
# ——脚本都显式传 -f / 用这些变量拼参数，不依赖它们作为 env 变量透传。
HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INTEGRATION_DIR="$(cd "${HARNESS_DIR}/.." && pwd)"
COMPOSE_FILE="${INTEGRATION_DIR}/compose.yaml"
STATE_FILE="${INTEGRATION_DIR}/.last-run-id"
export HARNESS_DIR INTEGRATION_DIR COMPOSE_FILE STATE_FILE

# 生成一个新的 testRunId（纯小写：compose project name 只允许小写字母数字和 -_，
# 且必须字母/数字开头，所以 t_ 开头 + epoch 秒 + 4 位小写十六进制随机后缀）。
gen_run_id() {
  printf 't_%s_%04x' "$(date -u +%s)" "$((RANDOM % 65536))"
}

# 从 testRunId 派生并导出三个环境变量——唯一的权威推导，不要在手写重复。
derive_forge_env() {
  local run_id="${1:?derive_forge_env: 需要 run_id 参数}"
  export FORGE_TEST_RUN_ID="${run_id}"
  export COMPOSE_PROJECT_NAME="forge-${run_id}"
  export FORGE_TEST_ROOT="/tmp/forge-test/${run_id}"
}

# runner TOML 的 byte-size 合同：**按"数值 × 单位"判正值**，与 runner 侧解析同构。
# 判据是"解析后的字节数 >= 1"（runner 走 `(value * mult) as u64`，所以归零输入一律拒绝）。
#
# 🔴 判据必须是数值比较，不能是字符串/正则的形态判断。两个真实踩过的坑：
#   · `^0[BKMG]?` 这类前缀正则会把 **`0512MiB`**（前导零，数值上完全合法）错拒；
#   · 反过来，只查"是不是全 0"又会让 `0.4B`（解析后 0 字节）溜过去。
# 允许小数（`0.4KiB` = 409 字节，合法），但要求乘完 >= 1。
# 返回 0 表示合法，1 表示非法/空值。
validate_test_byte_size() {
  local raw="${1:-}"
  local num mult
  case "${raw}" in
    *GiB) num="${raw%GiB}"; mult=1073741824 ;;
    *MiB) num="${raw%MiB}"; mult=1048576 ;;
    *KiB) num="${raw%KiB}"; mult=1024 ;;
    *B)   num="${raw%B}";   mult=1 ;;
    *)    num="${raw}";     mult=1 ;;
  esac
  [[ "${num}" =~ ^[0-9]+(\.[0-9]*)?$ ]] || return 1
  # 用 awk 而不是 bash 算术：大值（10GiB 这类）在 macOS bash 的整数算术里会溢出。
  awk -v n="${num}" -v m="${mult}" 'BEGIN { exit !(n * m >= 1) }'
}

# 从 .last-run-id 读回上次的 testRunId（down/status/check-marker 用）；无文件时输出空串。
read_recorded_run_id() {
  cat "${STATE_FILE}" 2>/dev/null || true
}
