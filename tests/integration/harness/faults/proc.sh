#!/usr/bin/env bash
# 原语类别 1：进程 / 容器生命周期。
# 覆盖 docs/testing/05-故障注入测试.md 的 F01~F08、F33~F36 一类场景的注入手段：
# 优雅停机、硬崩溃+复用同一 state/DB volume 重启、启动后先"冻结"不处理
# （近似"领活前阻断"的测试 gate，见下方限制说明）、给宿主进程发信号（F36 的连续 Ctrl+C）。
#
# 被 harness/inject.sh 以 `inject.sh proc <action> ...` 的形式调用；
# 也可以 `source` 后直接调用 proc_* 函数。
set -euo pipefail
# shellcheck source=./common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# --- 优雅停机 / 启动 --------------------------------------------------------
# 对应 F* 里"优雅停机路径"一类：docker compose stop 会先发 SIGTERM，等 timeout
# 秒再 SIGKILL——这是生产里进程收到 SIGTERM 后做收尾清理的路径，跟硬崩溃
# （proc_hard_kill）刻意区分开，不要混用。
proc_graceful_stop() {
  local service="${1:?usage: proc graceful-stop <service> [timeoutSec=10]}"
  local timeout="${2:-10}"
  faults_dc stop -t "${timeout}" "${service}"
  _faults_ok "graceful-stop ${service}（timeout=${timeout}s）"
}

proc_graceful_start() {
  local service="${1:?usage: proc graceful-start <service>}"
  faults_dc start "${service}"
  _faults_ok "graceful-start ${service}"
}

# --- 硬崩溃 + 复用同一 volume 重启 -------------------------------------------
# 对应 F01/F04/F05/F06/F07/F33/F34/F35/F38/F39：docker compose kill -s KILL
# 不会移除容器、不会碰 volume，紧接着 up -d 会用同一份 state/DB 数据重新起——
# 这正是"进程崩溃但持久化状态还在"这个场景要的效果。不要用 `down` 再 `up`，
# 那样会连 volume 一起冲掉（下面 proc_full_reset 才是那个语义，明确区分）。
proc_hard_kill() {
  local service="${1:?usage: proc hard-kill <service>}"
  faults_dc kill -s KILL "${service}"
  _faults_ok "hard-kill ${service}（SIGKILL，容器/volume 保留）"
}

proc_restart_same_volume() {
  local service="${1:?usage: proc restart-same-volume <service>}"
  proc_hard_kill "${service}"
  faults_dc up -d "${service}"
  _faults_ok "restart-same-volume ${service}（同一 state/DB volume 复用）"
}

# --- 冻结（近似"启动后不领活"的测试 gate）-----------------------------------
# 真正的"ready 后阻断 runner 领活"（F02/F17/F34/F35 用到的"测试 gate"）需要
# 业务代码提供一个可控开关（比如一个专用的 debug/test-hook endpoint），现在
# 还没有。docker pause 是当前能拿到的最接近的通用替代：对整个容器发 SIGSTOP
# 冻结所有进程，不是精确冻结"领活"这一个逻辑点，因此：
#   - 能模拟"容器还在、但完全不响应任何请求"这类粗粒度场景；
#   - 不能模拟"容器还在正常处理心跳，只是不去 poll 新任务"这种细粒度场景——
#     那类场景等业务的测试 gate 落地后再补，这里先留出接口占位，不用假装
#     已经等价实现。
proc_freeze() {
  local service="${1:?usage: proc freeze <service>}"
  local id
  id="$(faults_container_id "${service}")"
  [ -n "${id}" ] || _faults_die "服务 ${service} 没有运行中的容器"
  docker pause "${id}"
  _faults_ok "freeze ${service}（docker pause，粗粒度近似，见脚本头部注释里的限制说明）"
}

proc_unfreeze() {
  local service="${1:?usage: proc unfreeze <service>}"
  local id
  id="$(faults_container_id "${service}")"
  [ -n "${id}" ] || _faults_die "服务 ${service} 没有运行中的容器"
  docker unpause "${id}"
  _faults_ok "unfreeze ${service}"
}

# --- 给宿主进程发信号（F36：client 连续两次 Ctrl+C）-------------------------
# client 还是占位容器，没有真实 CLI 前台进程可按。这里提供的是通用原语本身
# （给指定 PID 发指定信号，可选间隔两次），等 host-client profile 落地、
# 真的有一个 client CLI 前台 PID 时直接复用；已经用一个 dummy trap 进程验证过
# "发一次 SIGINT 和发两次 SIGINT 能被区分" 这条机制本身是可靠的。
proc_signal_pid() {
  local pid="${1:?usage: proc signal-pid <pid> <signal> [times=1] [gapSec=1]}"
  local sig="${2:?usage: proc signal-pid <pid> <signal> [times=1] [gapSec=1]}"
  local times="${3:-1}"
  local gap="${4:-1}"
  kill -0 "${pid}" 2>/dev/null || _faults_die "pid ${pid} 不存在或不可达"
  local i=1
  while [ "${i}" -le "${times}" ]; do
    kill -s "${sig}" "${pid}"
    _faults_ok "第 ${i}/${times} 次向 pid=${pid} 发送 ${sig}"
    if [ "${i}" -lt "${times}" ]; then
      sleep "${gap}"
    fi
    i=$((i + 1))
  done
}

# --- CLI dispatch（供 harness/inject.sh 转发）-------------------------------
proc_dispatch() {
  local action="${1:?usage: inject.sh proc <action> ...}"
  shift
  case "${action}" in
    graceful-stop)        proc_graceful_stop "$@" ;;
    graceful-start)       proc_graceful_start "$@" ;;
    hard-kill)             proc_hard_kill "$@" ;;
    restart-same-volume)  proc_restart_same_volume "$@" ;;
    freeze)                proc_freeze "$@" ;;
    unfreeze)               proc_unfreeze "$@" ;;
    signal-pid)             proc_signal_pid "$@" ;;
    *) _faults_die "未知 proc action: ${action}（可选：graceful-stop/graceful-start/hard-kill/restart-same-volume/freeze/unfreeze/signal-pid）" ;;
  esac
}
