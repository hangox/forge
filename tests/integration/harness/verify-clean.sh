#!/usr/bin/env bash
# 拆除后的零残留核对——容器/镜像/卷/网络四类 + 宿主机目录 + `.last-run-id`，
# 每一类都做"label 精确核对 + 不依赖 label 的 name grep"双重核对
# （`docs/testing/04-集成测试.md` 2.3.1 的模板落成脚本，理由见那节）。
#
# 用法：
#   harness/verify-clean.sh <testRunId>
#
# 退出码：0 = 全部检查项都干净；非零 = 至少一类有残留，具体点名哪一类、
# 哪些资源，写在 stderr，不是只打一堆输出让人自己去看。
#
# 【为什么要脚本化，不能只留文档模板，2026-08-18】同一份四类核对模板，
# 两个人在两小时内各自漏了同一类（镜像）——一次是执行者自己核对时漏的，
# 一次是队友替他核对时也漏的。人凭记忆敲命令会漏项，而漏项本身不报错，
# 只是安静地不检查那一类，跟没跑过看起来一样。这不是靠"更仔细"解决的，
# 是结构性问题：让"查哪几类"不再依赖任何人的记忆，脚本把全部检查项焊
# 死在一起，想漏都漏不掉——跟这批 DB 改 named volume、`lint.sh` 收口
# clippy 是同一个思路："结构上不会做错"，不是"文档要求别做错"。
#
# 【每类都要有"已检查"的痕迹，不能只在有问题时才输出】只在失败时打印的
# 脚本，跟没跑过看起来一样——今天已经吃过这种教训，这里不重蹈。

set -euo pipefail

RUN_ID="${1:-}"
if [ -z "${RUN_ID}" ]; then
  echo "usage: verify-clean.sh <testRunId>" >&2
  exit 64
fi

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# 共享环境解析（#87 收口）：INTEGRATION_DIR/STATE_FILE + derive_forge_env 都从这里来。
source "${HERE}/lib.sh"
derive_forge_env "${RUN_ID}"

_verify_log() { echo "[verify] $*" >&2; }

# 用数组收集问题，不是发现一条就立刻退出——一次核对要把四类都跑完，
# 让调用方一次性看到全部残留，不是修一个漏洞、重跑、再发现下一个。
problems=()

check_containers() {
  _verify_log "核对容器 ..."
  local by_label by_name
  by_label="$(docker ps -a -q --filter "label=forge.testRunId=${RUN_ID}" 2>/dev/null || true)"
  by_name="$(docker ps -a --format '{{.Names}}' 2>/dev/null | grep -i "${RUN_ID}" || true)"
  if [ -n "${by_label}" ] || [ -n "${by_name}" ]; then
    problems+=("容器残留: label匹配=[$(echo "${by_label}" | tr '\n' ' ')] name匹配=[$(echo "${by_name}" | tr '\n' ' ')]")
  else
    _verify_log "容器: 干净（label + name 双重核对，均为空）"
  fi
}

check_images() {
  _verify_log "核对镜像 ..."
  local by_label by_name
  by_label="$(docker images -q --filter "label=forge.testRunId=${RUN_ID}" 2>/dev/null || true)"
  by_name="$(docker images --format '{{.Repository}}:{{.Tag}}' 2>/dev/null | grep -i "${RUN_ID}" || true)"
  if [ -n "${by_label}" ] || [ -n "${by_name}" ]; then
    problems+=("镜像残留: label匹配=[$(echo "${by_label}" | tr '\n' ' ')] name匹配=[$(echo "${by_name}" | tr '\n' ' ')]")
  else
    _verify_log "镜像: 干净（label + name 双重核对，均为空）"
  fi
}

check_volumes() {
  _verify_log "核对卷 ..."
  # 卷现在没有打 label（compose.yaml 顶层 `volumes:` 只给了 `name:`，没给
  # `labels:`；手工 `docker volume create` 起的更不会有任何 label）——
  # `docs/testing/04` 2.3.1 明确写过这条边界：容器会继承它所基于镜像的
  # label，卷/网络不继承任何东西。所以这里只能靠 name grep，没有 label
  # 这第二道防线兜底，反而更该认真查、不能漏。
  local by_name
  by_name="$(docker volume ls --format '{{.Name}}' 2>/dev/null | grep -i "${RUN_ID}" || true)"
  if [ -n "${by_name}" ]; then
    problems+=("卷残留: name匹配=[$(echo "${by_name}" | tr '\n' ' ')]（卷没有 label，这是唯一的核对手段，务必认真处理）")
  else
    _verify_log "卷: 干净（name 核对，为空——卷没有 label 可作第二道核对）"
  fi
}

check_networks() {
  _verify_log "核对网络 ..."
  local by_name
  by_name="$(docker network ls --format '{{.Name}}' 2>/dev/null | grep -i "${RUN_ID}" || true)"
  if [ -n "${by_name}" ]; then
    problems+=("网络残留: name匹配=[$(echo "${by_name}" | tr '\n' ' ')]")
  else
    _verify_log "网络: 干净（name 核对，为空）"
  fi
}

check_directory() {
  _verify_log "核对宿主机目录 ..."
  if [ -d "${FORGE_TEST_ROOT}" ]; then
    problems+=("目录残留: ${FORGE_TEST_ROOT} 仍然存在")
  else
    _verify_log "目录: 干净（${FORGE_TEST_ROOT} 不存在）"
  fi
}

check_state_file() {
  _verify_log "核对 .last-run-id ..."
  if [ -f "${STATE_FILE}" ]; then
    local recorded
    recorded="$(cat "${STATE_FILE}" 2>/dev/null || true)"
    if [ "${recorded}" = "${RUN_ID}" ]; then
      problems+=(".last-run-id 仍指向 ${RUN_ID}（应该已经在 down 时被清掉）")
    else
      _verify_log ".last-run-id 存在但指向别的 testRunId（${recorded}），跟本次核对的 ${RUN_ID} 无关，不计入残留"
    fi
  else
    _verify_log ".last-run-id: 干净（文件不存在）"
  fi
}

check_containers
check_images
check_volumes
check_networks
check_directory
check_state_file

echo >&2
if [ "${#problems[@]}" -gt 0 ]; then
  echo "[verify] ❌ testRunId=${RUN_ID} 有 ${#problems[@]} 类残留：" >&2
  for p in "${problems[@]}"; do
    echo "  - ${p}" >&2
  done
  exit 1
fi
echo "[verify] ✅ testRunId=${RUN_ID} 全部检查项（容器/镜像/卷/网络/目录/状态文件）已核对，干净" >&2
