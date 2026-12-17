#!/usr/bin/env bash
# 原语类别 3：网络分区。
# 覆盖 F09/F10（runner→manager 网络分区，"不判死"）以及一般意义上的
# "只断控制面、保数据面"这个手段本身。
#
# 见 docs/testing/05-故障注入测试.md §4.1："必须证明不判死"——这是 39 条里
# 最容易做错的一条：一刀切把 runner 的两张网络都断了，测出来的就不是
# "心跳断了但容器还在跑"这个场景，而是"整个 runner 失联"，期望行为完全不同。
# 所以这里刻意把"只断 control"和"两张都断"做成两个不同的函数，不共用参数，
# 防止调用方传错一个 flag 就把语义改了。
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# --- 只断控制面，保留数据面（F09/F10 的核心手段）----------------------------
net_partition_control() {
  faults_require_run_id
  local runner_id control_net
  runner_id="$(faults_container_id runner)"
  [ -n "${runner_id}" ] || _faults_die "runner 容器不存在或未运行"
  control_net="$(faults_control_net)"
  docker network disconnect "${control_net}" "${runner_id}"
  _faults_ok "partition-control：runner 已从 ${control_net} 断开（data 网络原样保留）"
}

net_heal_control() {
  faults_require_run_id
  local runner_id control_net
  runner_id="$(faults_container_id runner)"
  [ -n "${runner_id}" ] || _faults_die "runner 容器不存在或未运行"
  control_net="$(faults_control_net)"
  docker network connect "${control_net}" "${runner_id}"
  _faults_ok "heal-control：runner 已重新接入 ${control_net}"
}

# --- 两张网络都断（对照组 / 用于验证"只断 control"确实不同于"全断"）--------
net_partition_full() {
  faults_require_run_id
  local runner_id control_net data_net
  runner_id="$(faults_container_id runner)"
  [ -n "${runner_id}" ] || _faults_die "runner 容器不存在或未运行"
  control_net="$(faults_control_net)"
  data_net="$(faults_data_net)"
  docker network disconnect "${control_net}" "${runner_id}"
  docker network disconnect "${data_net}" "${runner_id}"
  _faults_ok "partition-full：runner 已从 ${control_net} 和 ${data_net} 同时断开"
}

net_heal_full() {
  faults_require_run_id
  local runner_id control_net data_net
  runner_id="$(faults_container_id runner)"
  [ -n "${runner_id}" ] || _faults_die "runner 容器不存在或未运行"
  control_net="$(faults_control_net)"
  data_net="$(faults_data_net)"
  docker network connect "${control_net}" "${runner_id}"
  docker network connect "${data_net}" "${runner_id}"
  _faults_ok "heal-full：runner 已重新接入 ${control_net} 和 ${data_net}"
}

# --- 验证：runner 当前是否真的在某张网络里 ----------------------------------
# 不是"看 docker network disconnect 命令没报错就当它生效了"，而是直接问
# Docker daemon "这张网络当前的成员列表里有没有 runner 的容器 ID"——这是
# 判断网络分区是否真的发生、而不是只发生在命令返回码层面的权威依据。
# 返回 0 = 在网络里（可达这张网），1 = 不在（已断开）。
net_in_network() {
  local net_name="${1:?usage: net in-network <netName>}"
  faults_require_run_id
  local runner_id
  runner_id="$(faults_container_id runner)"
  [ -n "${runner_id}" ] || _faults_die "runner 容器不存在或未运行"
  # 用 if 包裹而不是让 grep -q 的非零退出码直接冒泡：这个函数的退出码本身
  # 就是调用方要用的布尔结果（0=在网里），在 `set -e` 下如果不用 if 包裹，
  # grep -q 找不到匹配会导致整个脚本因 errexit 提前退出，调用方根本拿不到
  # "不在网里"这个结果去做判断，只会看到脚本意外终止。
  if docker network inspect "${net_name}" \
      --format '{{json .Containers}}' 2>/dev/null | grep -q "${runner_id}"; then
    _faults_ok "in-network ${net_name}：runner（${runner_id}）在这张网里"
    return 0
  else
    _faults_log "in-network ${net_name}：runner（${runner_id}）不在这张网里"
    return 1
  fi
}

net_dispatch() {
  local action="${1:?usage: inject.sh net <action> ...}"
  shift
  case "${action}" in
    partition-control)   net_partition_control "$@" ;;
    heal-control)         net_heal_control "$@" ;;
    partition-full)       net_partition_full "$@" ;;
    heal-full)             net_heal_full "$@" ;;
    in-network)             net_in_network "$@" ;;
    *) _faults_die "未知 net action: ${action}（可选：partition-control/heal-control/partition-full/heal-full/in-network）" ;;
  esac
}
