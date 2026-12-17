#!/usr/bin/env bash
# 原语类别 2：容器外部干预（不通过 runner，直接对宿主 Docker daemon 动手）。
# 覆盖 F08：外部 `docker kill` running 中的构建容器。
#
# 见 docs/testing/05-故障注入测试.md §2.1："外部杀构建容器必须先验 label"——
# 这条硬约束在这里就是代码，不是靠人记住：找到容器后先逐条比对
# forge.testRunId / forge.jobId 两个 label，对不上就拒绝 kill，防止手滑
# 杀到别的 testRunId、甚至别的项目的容器。
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# 按 testRunId + jobId 精确定位构建容器，返回其 container ID（找不到/label
# 校验不通过则报错退出，不返回空结果让调用方误判"已经不在了"）。
container_find_build() {
  local job_id="${1:?usage: container find-build <jobId>}"
  faults_require_run_id
  local id
  id="$(docker ps -q \
    --filter "label=forge.testRunId=${FORGE_TEST_RUN_ID}" \
    --filter "label=forge.jobId=${job_id}")"
  [ -n "${id}" ] || _faults_die "按 testRunId=${FORGE_TEST_RUN_ID} jobId=${job_id} 找不到运行中的构建容器"

  # review 发现的 minor：正常情况下 testRunId+jobId 精确匹配只会有一个容器，
  # 但如果调用方手滑对同一个 jobId 起了两个构建容器（业务本身的 bug，不该
  # 发生但不能排除），多行 id 会被当成一个含换行符的字符串传给下面的
  # docker inspect，报出的是 "No such object" 这类原始错误、不知道根因。
  # 提前数一下行数，报出更直接的诊断。
  local id_count
  id_count="$(echo "${id}" | grep -c .)"
  [ "${id_count}" -eq 1 ] || _faults_die "按 testRunId=${FORGE_TEST_RUN_ID} jobId=${job_id} 匹配到 ${id_count} 个容器（期望正好 1 个），说明业务侧对同一 jobId 起了多个构建容器，这本身就是个 bug：$(echo "${id}" | tr '\n' ' ')"

  local seen_run_id seen_job_id
  seen_run_id="$(docker inspect -f '{{ index .Config.Labels "forge.testRunId" }}' "${id}")"
  seen_job_id="$(docker inspect -f '{{ index .Config.Labels "forge.jobId" }}' "${id}")"
  [ "${seen_run_id}" = "${FORGE_TEST_RUN_ID}" ] || _faults_die "label 校验失败：容器 ${id} 的 forge.testRunId=${seen_run_id}，期望 ${FORGE_TEST_RUN_ID}"
  [ "${seen_job_id}" = "${job_id}" ] || _faults_die "label 校验失败：容器 ${id} 的 forge.jobId=${seen_job_id}，期望 ${job_id}"

  echo "${id}"
}

# F08：验完 label 直接 docker kill（不是 docker compose kill——构建容器不是
# compose 管理的服务，是 runner 用 `docker run` 起的独立容器）。
container_kill_labeled() {
  local job_id="${1:?usage: container kill-labeled <jobId>}"
  local id
  id="$(container_find_build "${job_id}")"
  docker kill "${id}" >/dev/null
  _faults_ok "kill-labeled jobId=${job_id} -> container ${id}（label 校验通过后才 kill）"
}

container_dispatch() {
  local action="${1:?usage: inject.sh container <action> ...}"
  shift
  case "${action}" in
    find-build)     container_find_build "$@" ;;
    kill-labeled)   container_kill_labeled "$@" ;;
    *) _faults_die "未知 container action: ${action}（可选：find-build/kill-labeled）" ;;
  esac
}
