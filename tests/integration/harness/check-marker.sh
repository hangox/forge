#!/usr/bin/env bash
# 验证「host / runner 容器 / 构建容器 三层同宿主路径」是否真的打通。
# 这是 DooD 下 `docker run -v <path>:<path>` 的路径由宿主 daemon 解析这条铁律的
# 最小可执行断言，也是本环境骨架任务（TaskList #6）的核心交付。
# 见 docs/testing/04-集成测试.md §四。
#
# 用法：harness/check-marker.sh [--run-id t_xxx]
# 前置：harness/env.sh up 已经跑过（runner 容器需处于运行状态）。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# 共享环境解析（#87 收口）：INTEGRATION_DIR/COMPOSE_FILE/STATE_FILE + derive_forge_env /
# read_recorded_run_id 都从这里来，不再各脚本手写派生规则。
source "${HERE}/lib.sh"

RUN_ID=""
while [ $# -gt 0 ]; do
  case "$1" in
    --run-id) RUN_ID="$2"; shift 2 ;;
    *) echo "check-marker.sh: unknown arg $1" >&2; exit 64 ;;
  esac
done
RUN_ID="${RUN_ID:-$(read_recorded_run_id)}"
if [ -z "${RUN_ID}" ]; then
  echo "[check-marker] 没有活跃的 testRunId；先跑 harness/env.sh up，或用 --run-id 指定" >&2
  exit 64
fi

derive_forge_env "${RUN_ID}"
WS="${FORGE_TEST_ROOT}/runner/ws"

dc() { docker compose -f "${COMPOSE_FILE}" "$@"; }
fail() { echo "[check-marker] FAIL: $*" >&2; exit 1; }
ok()   { echo "[check-marker] OK:   $*"; }

mkdir -p "${WS}"

if ! dc ps runner 2>/dev/null | grep -q "Up\|running"; then
  fail "runner 容器未运行，先执行 harness/env.sh up --run-id ${RUN_ID}"
fi

# ---------------------------------------------------------------------------
# 第 1 步：host 在同宿主路径写 marker
# ---------------------------------------------------------------------------
HOST_TOKEN="host-$$-$(date +%s)"
echo "${HOST_TOKEN}" > "${WS}/marker-host.txt"
ok "host 在 ${WS}/marker-host.txt 写入 token=${HOST_TOKEN}"

# ---------------------------------------------------------------------------
# 第 2 步：runner 容器（挂了同一路径）读同一文件，证明 host<->runner 路径一致
# ---------------------------------------------------------------------------
RUNNER_SEEN="$(dc exec -T runner cat "${WS}/marker-host.txt" 2>/dev/null || true)"
[ "${RUNNER_SEEN}" = "${HOST_TOKEN}" ] \
  || fail "runner 容器读到的内容不一致（host=${HOST_TOKEN}, runner=${RUNNER_SEEN}）—— host<->runner 路径没对齐"
ok "runner 容器在同一绝对路径读到 host 写入的 marker"

# ---------------------------------------------------------------------------
# 第 3 步：runner 容器内发起 DooD（docker run，挂同一绝对路径），
#          让「构建容器」读 host marker 并写回一个新 marker
# ---------------------------------------------------------------------------
BUILD_HELPER="${WS}/write-build-marker.sh"
cat > "${BUILD_HELPER}" <<'EOF'
#!/bin/sh
set -e
src="$1"
dst="$2"
content="$(cat "$src")"
echo "build-${content}" > "$dst"
EOF
chmod 0755 "${BUILD_HELPER}"

BUILD_MARKER="${WS}/marker-build.txt"
dc exec -T runner docker run --rm \
  -v "${FORGE_TEST_ROOT}:${FORGE_TEST_ROOT}" \
  alpine:3.19 \
  "${BUILD_HELPER}" "${WS}/marker-host.txt" "${BUILD_MARKER}" \
  || fail "runner 容器内的 docker run（DooD 嵌套构建容器）失败"
ok "runner 容器内成功用宿主 Docker daemon 起了一个临时构建容器（DooD 验证通过）"

# ---------------------------------------------------------------------------
# 第 4 步：host 直接读构建容器写的文件，证明三层路径完全一致
# ---------------------------------------------------------------------------
[ -f "${BUILD_MARKER}" ] || fail "host 侧看不到构建容器写的 marker-build.txt —— 三层路径不一致"
BUILD_SEEN="$(cat "${BUILD_MARKER}")"
[ "${BUILD_SEEN}" = "build-${HOST_TOKEN}" ] || fail "构建容器写回的内容不符合预期（got=${BUILD_SEEN}）"
ok "host 直接读到构建容器写入的内容（${BUILD_SEEN}）—— host / runner 容器 / 构建容器三层路径确认一致"

# ---------------------------------------------------------------------------
# 第 5 步：executable bit 经三层 bind mount 后是否保留 + --user 1000:1000 能否执行/写入
# ---------------------------------------------------------------------------
EXEC_SCRIPT="${WS}/exec-check.sh"
cat > "${EXEC_SCRIPT}" <<'EOF'
#!/bin/sh
echo "executed-by-uid-$(id -u)"
echo "uid1000-write-ok" > "$(dirname "$0")/uid1000-marker.txt"
EOF
chmod 0755 "${EXEC_SCRIPT}"

EXEC_OUT="$(dc exec -T runner docker run --rm \
  --user 1000:1000 \
  -v "${FORGE_TEST_ROOT}:${FORGE_TEST_ROOT}" \
  alpine:3.19 \
  "${EXEC_SCRIPT}" 2>&1)" \
  || fail "构建容器以 --user 1000:1000 执行 exec-check.sh 失败（很可能是 executable bit 在 bind mount 中丢失，或 UID 1000 不可写 workspace）：${EXEC_OUT}"

echo "${EXEC_OUT}" | grep -q '^executed-by-uid-1000$' \
  || fail "exec-check.sh 输出不符合预期: ${EXEC_OUT}"
ok "exec-check.sh 的 0755 executable bit 经 host -> runner -> 构建容器三层 bind mount 后仍保留，且 --user 1000:1000 能执行它"

[ -f "${WS}/uid1000-marker.txt" ] || fail "--user 1000:1000 的构建容器未能在 workspace 写入新文件（对应 B7：mode=0755 workspace 可写性）"
ok "构建容器以 --user 1000:1000 成功在 workspace 写入新文件（uid1000-marker.txt）"

# ---------------------------------------------------------------------------
# 第 6 步：owner 记录 —— macOS 只记录现象，Linux 才做精确 uid/gid 断言
# ---------------------------------------------------------------------------
UNAME_S="$(uname -s)"
if [ "${UNAME_S}" = "Darwin" ]; then
  OWNER_INFO="$(stat -f '%u:%g' "${WS}/uid1000-marker.txt")"
  echo "[check-marker] NOTE (macOS 平台限制): uid1000-marker.txt 在宿主上的 owner 是 ${OWNER_INFO}。"
  echo "  macOS 上 Docker 后端（Docker Desktop / OrbStack 等）的 bind mount 文件共享层会重映射 uid/gid，这里只记录现象、不作为通过/失败依据；"
  echo "  精确 owner 断言必须在 Linux CI/staging 上做 —— 见 docs/testing/04-集成测试.md §3.2 的诚实标注。"
else
  OWNER_INFO="$(stat -c '%u:%g' "${WS}/uid1000-marker.txt")"
  [ "${OWNER_INFO}" = "1000:1000" ] || fail "Linux 上 --user 1000:1000 写出的文件 owner 应为 1000:1000，实际为 ${OWNER_INFO}"
  ok "Linux 精确 owner 断言通过：uid1000-marker.txt owner=${OWNER_INFO}"
fi

echo
echo "[check-marker] ================================================================"
echo "[check-marker] 全部通过：host / runner 容器 / 构建容器 三层同宿主路径确认打通"
echo "[check-marker] testRunId=${RUN_ID}"
echo "[check-marker] workspace=${WS}"
echo "[check-marker] ================================================================"
