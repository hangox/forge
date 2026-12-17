#!/usr/bin/env bash
# 故障注入原语的统一入口。
# 见 tests/integration/harness/faults/FAULTS.md 里"哪个原语覆盖哪些 F 编号"的对照表；
# 设计意图见 docs/testing/05-故障注入测试.md。
#
# 用法：
#   harness/inject.sh <category> <action> [args...]
#
# 例：
#   harness/inject.sh proc hard-kill runner
#   harness/inject.sh proc restart-same-volume runner
#   harness/inject.sh net partition-control
#   harness/inject.sh net heal-control
#   harness/inject.sh container kill-labeled job-123
#   harness/inject.sh fs mode-set ./build.sh 0644
#   harness/inject.sh git corrupt-bundle /tmp/x.bundle
#   harness/inject.sh barrier wait race-a 2
#
# 每个 category 对应 faults/<category>.sh 里的一组函数，可以：
#   1. 像上面一样通过本脚本以子命令方式调用；
#   2. 或者在自己的测试脚本里 `source faults/<category>.sh` 后直接调用
#      对应的 xxx_* 函数（比如 barrier_wait），拿到函数返回值/stdout 做更细的编排。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FAULTS_DIR="${HERE}/faults"

# shellcheck source=./faults/common.sh
. "${FAULTS_DIR}/common.sh"
. "${FAULTS_DIR}/proc.sh"
. "${FAULTS_DIR}/container.sh"
. "${FAULTS_DIR}/net.sh"
. "${FAULTS_DIR}/fs.sh"
. "${FAULTS_DIR}/git.sh"
. "${FAULTS_DIR}/barrier.sh"

usage() {
  cat >&2 <<'EOF'
usage: inject.sh <category> <action> [args...]
categories: proc | container | net | fs | git | barrier
跑 `inject.sh <category> help` 或直接看 faults/<category>.sh 头部注释了解每个 action 的参数。
EOF
  exit 64
}

CATEGORY="${1:-}"
[ -n "${CATEGORY}" ] || usage
shift

case "${CATEGORY}" in
  proc)       proc_dispatch "$@" ;;
  container)  container_dispatch "$@" ;;
  net)        net_dispatch "$@" ;;
  fs)         fs_dispatch "$@" ;;
  git)        git_dispatch "$@" ;;
  barrier)    barrier_dispatch "$@" ;;
  *) usage ;;
esac
