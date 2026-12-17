#!/usr/bin/env bash
# 原语类别 6：时序 barrier。
# 覆盖 F16（reserve 与最后一个 changeset 竞争）这类"让两个操作同时释放，
# 看谁先到"的场景。业务代码还没有 reserve/changeset 接口，所以这里先把
# "barrier 本身能不能让多个参与者近似同时被放行"这个机制单独做出来、
# 单独验证——等两个真实请求需要挂到 barrier 上时，直接在各自发起请求前
# 调 `barrier wait`，不用再碰这个文件。
#
# 实现方式：不用 flock（macOS 默认没有这个命令），用"落地一个 arrived 标记
# 文件 + 轮询计数直到全员到齐"这个更朴素但可移植的办法。所有参与者到齐后
# 幾乎同时从各自的 wait 调用返回——"幾乎同时"的精度受轮询间隔限制（默认
# 50ms），比真实生产竞态窗口（网络请求的 RTT 级别）粗，但用于测试目的
# 制造"两个请求几乎同时打到服务端"已经足够；如果将来需要更高精度，
# 换成一个真正的信号量/socket rendezvous，接口（barrier_wait 的参数和
# 返回语义）不用变。
#
# review 发现的真实问题（两条根因相同，一次修复解决两条）：
#   1. 旧版目录固定是 /tmp/forge-fault-barrier/<name>，不带 testRunId，
#      不在 env.sh down 的清理范围内——一次没清干净就是永久残留。
#   2. F16 场景大概率会给两个并发的 testRunId 传同一个固定 barrier 名字
#      （比如 "reserve-vs-changeset"），旧版会让它们共享同一个目录：一个
#      运行的 arrived 标记被算进另一个运行的计数，barrier 会提前放行、
#      两个请求并没有真正同时到达，而且这个失败是**静默的**——不会报错，
#      只是语义上测错了东西。
# 现在把 barrier 目录挪进 ${FORGE_TEST_ROOT}/fault-barrier/<name>——天然按
# testRunId 隔离（不同 run 的 FORGE_TEST_ROOT 不同），且 env.sh down 删
# FORGE_TEST_ROOT 整个目录时会一并带走，不再是孤儿状态。代价是 barrier
# 现在要求有一个活跃的 testRunId 上下文（`faults_require_run_id`）——
# 不再支持完全脱离 testRunId 裸跑；需要单独验证 barrier 机制本身时，
# 手动 `export FORGE_TEST_RUN_ID=t_manual_xxx && mkdir -p /tmp/forge-test/$FORGE_TEST_RUN_ID`
# 造一个即可，用完自己 trash 那个目录。
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

_barrier_dir() {
  local name="${1:?barrier name required}"
  faults_require_run_id
  echo "${FORGE_TEST_ROOT}/fault-barrier/${name}"
}

barrier_reset() {
  local name="${1:?usage: barrier reset <name>}"
  local dir
  dir="$(_barrier_dir "${name}")"
  if command -v trash >/dev/null 2>&1; then
    trash "${dir}" 2>/dev/null || true
  else
    rm -rf "${dir}"
  fi
  mkdir -p "${dir}"
  _faults_ok "reset barrier ${name}"
}

# 阻塞直到 <parties> 个参与者都调用过 wait，或超时。
# 用法：barrier_wait <name> <parties> [timeoutSec=10] [participantId=$$]
barrier_wait() {
  local name="${1:?usage: barrier wait <name> <parties> [timeoutSec=10] [participantId]}"
  local parties="${2:?usage: barrier wait <name> <parties> [timeoutSec=10] [participantId]}"
  local timeout="${3:-10}"
  local participant_id="${4:-$$}"
  local dir
  dir="$(_barrier_dir "${name}")"
  mkdir -p "${dir}"
  : > "${dir}/${participant_id}.arrived"

  local waited_ms=0
  local poll_ms=50
  while true; do
    local count
    count="$(find "${dir}" -maxdepth 1 -name '*.arrived' 2>/dev/null | wc -l | tr -d ' ')"
    if [ "${count}" -ge "${parties}" ]; then
      break
    fi
    if [ "${waited_ms}" -ge $((timeout * 1000)) ]; then
      _faults_die "barrier ${name} 超时：${timeout}s 内只等到 ${count}/${parties} 个参与者"
    fi
    perl -e "select(undef,undef,undef,${poll_ms}/1000)" 2>/dev/null || sleep 0.05
    waited_ms=$((waited_ms + poll_ms))
  done
  date +%s%N 2>/dev/null || date +%s
}

barrier_dispatch() {
  local action="${1:?usage: inject.sh barrier <action> ...}"
  shift
  case "${action}" in
    reset)   barrier_reset "$@" ;;
    wait)     barrier_wait "$@" ;;
    *) _faults_die "未知 barrier action: ${action}（可选：reset/wait）" ;;
  esac
}
