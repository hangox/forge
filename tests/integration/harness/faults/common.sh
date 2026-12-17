#!/usr/bin/env bash
# 故障注入原语的公共部分：读取当前活跃的 testRunId / compose 环境变量。
# 被 harness/inject.sh 以及各 faults/*.sh 直接 source，不单独执行。
#
# 约定（与 harness/env.sh 一致）：所有变量引用一律 ${VAR} 加花括号——
# macOS 自带 bash 3.2 在 UTF-8 locale 下解析裸 `$VAR` 紧跟全角标点有 bug，
# 见 tests/integration/README.md「踩过的坑」第 2 条。
set -euo pipefail

FAULTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# common.sh 在 harness/faults/ 下，要两级 .. 才到 tests/integration/
# （faults -> harness -> integration）。曾经只写一级，导致 COMPOSE_FILE
# 指向不存在的 harness/compose.yaml——这个 bug 被下面验证过程真实抓到过。
INTEGRATION_DIR="$(cd "${FAULTS_DIR}/../.." && pwd)"
COMPOSE_FILE="${INTEGRATION_DIR}/compose.yaml"
STATE_FILE="${INTEGRATION_DIR}/.last-run-id"

_faults_log() { echo "[inject] $*" >&2; }
_faults_ok()  { echo "[inject] OK: $*" >&2; }
_faults_die() { echo "[inject] FAIL: $*" >&2; exit 1; }

# 加载 testRunId 相关环境变量。不强制要求环境已 up（部分原语——git、barrier、
# fs 的部分子命令——不依赖 compose 环境，独立可跑）。
faults_load_run_id() {
  RUN_ID="${FORGE_TEST_RUN_ID:-}"
  if [ -z "${RUN_ID}" ]; then
    RUN_ID="$(cat "${STATE_FILE}" 2>/dev/null || true)"
  fi
  if [ -n "${RUN_ID}" ]; then
    export FORGE_TEST_RUN_ID="${RUN_ID}"
    export COMPOSE_PROJECT_NAME="forge-${RUN_ID}"
    export FORGE_TEST_ROOT="/tmp/forge-test/${RUN_ID}"
  fi
}

faults_require_run_id() {
  faults_load_run_id
  [ -n "${FORGE_TEST_RUN_ID:-}" ] || _faults_die "没有活跃的 testRunId；先跑 harness/env.sh up，或传 --run-id / 设 FORGE_TEST_RUN_ID"
}

faults_dc() {
  faults_require_run_id
  docker compose -f "${COMPOSE_FILE}" "$@"
}

faults_control_net() {
  faults_require_run_id
  echo "${COMPOSE_PROJECT_NAME}_control"
}

faults_data_net() {
  faults_require_run_id
  echo "${COMPOSE_PROJECT_NAME}_data"
}

faults_container_id() {
  # $1 = compose service name (manager/runner/client)
  faults_dc ps -q "$1"
}
