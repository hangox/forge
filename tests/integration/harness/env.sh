#!/usr/bin/env bash
# forge 集成测试环境的一键入口。
# 见 docs/testing/04-集成测试.md §2.3。
#
#   harness/env.sh up     [--run-id t_xxx]   起真实三端环回 + 构建两类测试镜像
#   harness/env.sh down   [--run-id t_xxx]   拆除，只清理本 testRunId 的资源
#   harness/env.sh status [--run-id t_xxx]
#
# 不传 --run-id 时：up 会生成一个新的 testRunId 并记到 .last-run-id；
# down/status 不传时读 .last-run-id。
#
# `down` 拆完会自动跑 `verify-clean.sh <RUN_ID>` 做零残留核对（容器/镜像/
# 卷/网络 + 目录 + 状态文件），核对不干净这条命令本身也会以非零码退出——
# 见 verify-clean.sh 文件头和 docs/testing/04-集成测试.md 2.3.2。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# 共享环境解析（#87 收口）：INTEGRATION_DIR/COMPOSE_FILE/STATE_FILE + gen_run_id /
# derive_forge_env / read_recorded_run_id 都从这里来，不再各脚本手写派生规则。
source "${HERE}/lib.sh"

CMD="${1:-}"
[ $# -gt 0 ] && shift

RUN_ID=""
while [ $# -gt 0 ]; do
  case "$1" in
    --run-id) RUN_ID="$2"; shift 2 ;;
    *) echo "env.sh: unknown arg $1" >&2; exit 64 ;;
  esac
done

case "${CMD}" in
  up)
    RUN_ID="${RUN_ID:-$(gen_run_id)}"
    derive_forge_env "${RUN_ID}"

    # 仅隔离环回的 runner TOML 覆盖：默认不设置，保持生产默认 max_log_bytes。
    # 显式值必须先过 byte-size 格式守卫，不能让 compose/runner 静默吞掉拼写错误。
    if [ -n "${FORGE_TEST_MAX_LOG_BYTES:-}" ]; then
      if ! validate_test_byte_size "${FORGE_TEST_MAX_LOG_BYTES}"; then
        printf '%s\n' "[env] 非法 FORGE_TEST_MAX_LOG_BYTES=${FORGE_TEST_MAX_LOG_BYTES}（只允许整数+B|KiB|MiB|GiB）" >&2
        exit 64
      fi
      echo "[env] FORGE_TEST_MAX_LOG_BYTES=${FORGE_TEST_MAX_LOG_BYTES}（仅本次隔离 runner 生效）"
    else
      echo "[env] FORGE_TEST_MAX_LOG_BYTES 未设置（runner 使用生产默认日志保留上限）"
    fi

    # up 中途失败（build/up/build-images 任一步出错）时自动回滚，
    # 避免留下没有对应容器/网络、却仍占着 /tmp 的孤儿目录和过期状态文件。
    cleanup_on_up_failure() {
      status=$?
      if [ "${status}" -ne 0 ]; then
        echo "[env] up 失败（exit=${status}），回滚本次创建的资源 ..." >&2
        docker compose -f "${COMPOSE_FILE}" down --volumes --remove-orphans >/dev/null 2>&1 || true
        if [ -d "${FORGE_TEST_ROOT}" ]; then
          # 不用 `A && B || C`（shellcheck SC2015）：那种写法下，如果 A 成立
          # 但 B（trash）执行失败，C（rm -rf）也会连带跑——这里其实正是
          # 想要的兜底效果（trap 的目标是"无论如何把目录清理掉"），但写成
          # 显式 if/else 更不容易被下一个读者误判成"纯粹二选一"。
          if command -v trash >/dev/null 2>&1 && trash "${FORGE_TEST_ROOT}" 2>/dev/null; then
            :
          else
            rm -rf "${FORGE_TEST_ROOT}"
          fi
        fi
        [ -f "${STATE_FILE}" ] && rm -f "${STATE_FILE}"
      fi
    }
    trap cleanup_on_up_failure EXIT

    mkdir -p "${FORGE_TEST_ROOT}/runner/ws"
    # manager 的 SQLite 持久化文件目录，显式 mkdir 而不是指望 bind mount
    # 隐式创建——不同 docker 版本/后端对"host 路径不存在时自动 mkdir"这个
    # 行为不完全一致，显式一点更可靠。
    mkdir -p "${FORGE_TEST_ROOT}/manager"
    echo "${RUN_ID}" > "${STATE_FILE}"

    echo "[env] testRunId=${RUN_ID}"
    echo "[env] COMPOSE_PROJECT_NAME=${COMPOSE_PROJECT_NAME}"
    echo "[env] FORGE_TEST_ROOT=${FORGE_TEST_ROOT}"

    echo "[env] docker compose build ..."
    docker compose -f "${COMPOSE_FILE}" build

    echo "[env] docker compose up -d ..."
    docker compose -f "${COMPOSE_FILE}" up -d

    docker compose -f "${COMPOSE_FILE}" ps

    echo "[env] building test images (fixture-executor / gradle-executor) ..."
    "${HERE}/build-images.sh" "${RUN_ID}"

    echo "[env] up 完成。接下来可跑："
    echo "  harness/check-marker.sh --run-id ${RUN_ID}"
    ;;

  down)
    RUN_ID="${RUN_ID:-$(read_recorded_run_id)}"
    if [ -z "${RUN_ID}" ]; then
      echo "[env] 没有找到 testRunId（未 up 过，或已经 down 过），无需拆除"
      exit 0
    fi
    derive_forge_env "${RUN_ID}"

    # 真实撞过的坑：这里以前只有 --volumes --remove-orphans，没有 --rmi
    # local。docker compose down 默认不删镜像——manager/runner/client 三个
    # 服务是 build: 出来的（compose 自动打 tag forge-<runId>-<service>），
    # 每 up 一次不清理就多一个几百 MB 的镜像。这条缺口存在了很多轮
    # up/down（每次都手动 grep "forge-test/" 核对"零残留"，但那个 grep
    # 只匹配 build-images.sh 打的 fixture-executor/gradle-executor 镜像，
    # 从没覆盖到 compose 自动生成的这批），直到这次接入 manager 后专门去
    # 全量 `docker images` 核对才发现——27 次历史 up 攒下 39 个残留镜像，
    # 加上 gradle-executor 的量级，磁盘吃掉了几十 GB。`--rmi local` 精确
    # 删除"这个 compose 项目里 build: 出来、没有自定义 image: 标签"的
    # 镜像，不会动 node:22-slim/rust:1-slim 这些 FROM 来源的上游基础镜像
    # （已实测确认）。
    echo "[env] docker compose down --volumes --remove-orphans --rmi local (project=${COMPOSE_PROJECT_NAME}) ..."
    docker compose -f "${COMPOSE_FILE}" down --volumes --remove-orphans --rmi local

    # 精确按 testRunId label 再核对一次，防止遗漏（例如手工起过的临时构建容器）。
    # 注意：只按本 testRunId 的 label 精确匹配删除，不用 docker system prune / 宽泛 docker rm。
    # 用数组接住多行 ID：docker ps -aq 匹配到多个容器时每行一个 ID，这里是
    # 真的想把它们拆成多个参数传给 docker rm -f（shellcheck SC2086 提示给
    # $leftover 加引号，但加了引号反而是 bug——多行内容会被当成一个含换行符
    # 的单一参数，docker 会去找一个名字里带换行符的容器，找不到直接报错）。
    # 用数组而不是裸展开，把"故意要 word splitting"这个意图写明白。
    # 不用 `mapfile`——macOS 自带 bash 3.2 没有这个内置命令（bash 4+ 才有），
    # 这几个脚本的目标运行环境明确是 bash 3.2，用 while read 循环兼容写法。
    leftover_ids=()
    while IFS= read -r id; do
      [ -n "${id}" ] && leftover_ids+=("${id}")
    done < <(docker ps -aq --filter "label=forge.testRunId=${RUN_ID}" 2>/dev/null || true)
    if [ "${#leftover_ids[@]}" -gt 0 ]; then
      echo "[env] 清理遗留的带 label 容器: ${leftover_ids[*]}"
      docker rm -f "${leftover_ids[@]}" >/dev/null
    fi

    for role in fixture-executor gradle-executor; do
      docker rmi -f "forge-test/${role}:${RUN_ID}" >/dev/null 2>&1 || true
    done

    # 精确按 testRunId label 再核对一次镜像（同上面对容器的 leftover 核对
    # 是同一个道理）：不信"--rmi local 应该已经清干净了"这句自我安慰，
    # 实测确认清理动作真的生效，清不掉就报出来而不是静默放过。
    leftover_images=()
    while IFS= read -r img; do
      [ -n "${img}" ] && leftover_images+=("${img}")
    done < <(docker images -q --filter "label=forge.testRunId=${RUN_ID}" 2>/dev/null || true)
    if [ "${#leftover_images[@]}" -gt 0 ]; then
      echo "[env] 清理遗留的带 label 镜像: ${leftover_images[*]}"
      docker rmi -f "${leftover_images[@]}" >/dev/null 2>&1 || true
    fi

    # sweep：faults/fs.sh 的 make-small-disk 按约定把挂载点/镜像放在
    # $FORGE_TEST_ROOT 下（见 fs.sh 头部注释），这里在整体删目录之前先把
    # 它们逐个卸载——直接 rm -rf/trash 一个还挂着盘的目录会失败或留下
    # 卡死的挂载点，必须先 detach 才能安全删除父目录。
    # （faults/barrier.sh 的临时状态是普通文件，不需要这一步，随整体
    # 目录删除自然清理。）
    if [ -d "${FORGE_TEST_ROOT}" ]; then
      while IFS= read -r img; do
        [ -n "${img}" ] || continue
        mp="${img%.*}"
        echo "[env] sweep: 发现遗留磁盘镜像 ${img}，尝试卸载挂载点 ${mp}"
        if [ "$(uname -s)" = "Darwin" ]; then
          hdiutil detach "${mp}" >/dev/null 2>&1 || true
        else
          umount "${mp}" >/dev/null 2>&1 || true
        fi
      done < <(find "${FORGE_TEST_ROOT}" \( -name '*.dmg' -o -name '*.img' \) 2>/dev/null)
    fi

    if [ -d "${FORGE_TEST_ROOT}" ]; then
      if command -v trash >/dev/null 2>&1; then
        trash "${FORGE_TEST_ROOT}"
      else
        rm -rf "${FORGE_TEST_ROOT}"
      fi
    fi

    [ -f "${STATE_FILE}" ] && rm -f "${STATE_FILE}"
    echo "[env] down 完成，testRunId=${RUN_ID} 的容器/网络/卷/目录/镜像已清理"

    # 零残留核对是拆除流程的一部分，不是一个需要人记得单独跑的动作——
    # 见 verify-clean.sh 文件头："同一份核对模板，两个人在两小时内各自
    # 漏了同一类"，脚本化就是为了不再依赖任何人的记忆去凑齐检查项。
    # 不吞它的退出码：verify-clean.sh 发现残留时非零退出，这里 `set -e`
    # 生效，down 本身也会以非零退出收尾，把"清理是否真的干净"如实反映
    # 到调用方能看到的地方，而不是"命令跑完了=一切正常"这种自我安慰。
    "${HERE}/verify-clean.sh" "${RUN_ID}"
    ;;

  status)
    RUN_ID="${RUN_ID:-$(read_recorded_run_id)}"
    if [ -z "${RUN_ID}" ]; then
      echo "[env] 当前没有活跃的 testRunId"
      exit 0
    fi
    derive_forge_env "${RUN_ID}"
    echo "[env] testRunId=${RUN_ID}"
    docker compose -f "${COMPOSE_FILE}" ps
    ;;

  *)
    echo "usage: env.sh {up|down|status} [--run-id t_xxx]" >&2
    exit 64
    ;;
esac
