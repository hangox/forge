#!/bin/sh
# fixture-executor：PR/smoke 用的极小构建替身。
# 见 docs/testing/04-集成测试.md §5.1。
#
# 行为：
#   读取 src/input.txt（相对当前工作目录，即 JobSpec 挂载的 workspace 根）
#   -> 周期性输出少量 stdout/stderr（模拟真实构建的日志流）
#   -> 按参数可 sleep / 以非零码退出 / 持续写磁盘
#   -> 写 build/out.txt 与 build/out.bin
#
# 用法：
#   build-fixture [--sleep-ms N] [--artifact PATH] [--fail CODE] [--fill-mb N] [--ticks N]
#                 [--line-bytes N] [--line-prefix TEXT] [--line-ending lf|crlf]
set -eu

SLEEP_MS=0
ARTIFACT="build/out.txt"
FAIL_CODE=0
FILL_MB=0
TICKS=3
CURL_URL=""
# 日志生成参数仅供集成测试使用：默认保持原有少量输出语义。
LINE_BYTES=0
LINE_PREFIX=""
LINE_ENDING="lf"
# S12：构建期真实改写受管源。空=不改。有值时在 pre-read 之后把该相对路径写成该字符串
# （仅专用 QA fixture；默认关闭，不影响其它场景）。
MUTATE_SRC=""

while [ $# -gt 0 ]; do
  case "$1" in
    --sleep-ms) SLEEP_MS="$2"; shift 2 ;;
    --artifact) ARTIFACT="$2"; shift 2 ;;
    --fail) FAIL_CODE="$2"; shift 2 ;;
    --fill-mb) FILL_MB="$2"; shift 2 ;;
    --ticks) TICKS="$2"; shift 2 ;;
    --curl) CURL_URL="$2"; shift 2 ;;
    --line-bytes) LINE_BYTES="$2"; shift 2 ;;
    --line-prefix) LINE_PREFIX="$2"; shift 2 ;;
    --line-ending) LINE_ENDING="$2"; shift 2 ;;
    --mutate-src) MUTATE_SRC="$2"; shift 2 ;;
    *) echo "build-fixture: unknown arg: $1" >&2; exit 64 ;;
  esac
done

case "${LINE_ENDING}" in
  lf|crlf) ;;
  *) echo "build-fixture: --line-ending 只能是 lf 或 crlf" >&2; exit 64 ;;
esac
case "${LINE_BYTES}" in
  ''|*[!0-9]*) echo "build-fixture: --line-bytes 必须是非负整数" >&2; exit 64 ;;
esac

# 生成确定字节数的单行。`head -c` 只生成 payload，不依赖 shell 保存整行，
# 因而 512MiB 的长行不会先复制进一个巨大的 shell 变量。
emit_log_line() {
  text="$1"
  if [ "${LINE_BYTES}" -gt 0 ]; then
    prefix_bytes="$(printf '%s' "${LINE_PREFIX}" | wc -c | tr -d ' ')"
    if [ "${prefix_bytes}" -gt "${LINE_BYTES}" ]; then
      echo "build-fixture: --line-prefix 的 UTF-8 字节数超过 --line-bytes" >&2
      exit 64
    fi
    printf '%s' "${LINE_PREFIX}"
    remaining=$((LINE_BYTES - prefix_bytes))
    if [ "${remaining}" -gt 0 ]; then
      head -c "${remaining}" /dev/zero | tr '\000' 'x'
    fi
  else
    printf '%s' "${text}"
  fi
  if [ "${LINE_ENDING}" = "crlf" ]; then
    printf '\r\n'
  else
    printf '\n'
  fi
}

echo "[build-fixture] start pwd=$(pwd) user=$(id -u):$(id -g)"

# 【pre-read 证据，QA S12】在真正读取 src/input.txt **之前**，把当前工作树
# （路径/类型/size/sha256/readlink）落盘。用来区分「构建看到的树」与「构建
# 改写后的树」。默认写 build/pre-read-manifest.txt（产物目录，oracle 的
# ignoreGhostPrefixes 已含 build/）。失败也要尽量落盘（set -e 前完成）。
PRE_READ_OUT="${FORGE_PRE_READ_OUT:-build/pre-read-manifest.txt}"
mkdir -p "$(dirname "${PRE_READ_OUT}")"
{
  echo "phase=pre-read"
  echo "pwd=$(pwd)"
  echo "epoch=$(date +%s)"
  echo "user=$(id -u):$(id -g)"
  find . -path './.git' -prune -o -print 2>/dev/null | LC_ALL=C sort | while IFS= read -r p; do
    if [ -L "${p}" ]; then
      echo "symlink ${p} -> $(readlink "${p}")"
    elif [ -f "${p}" ]; then
      echo "file ${p} $(wc -c < "${p}" | tr -d ' ') $(sha256sum < "${p}" | awk '{print $1}')"
    elif [ -d "${p}" ]; then
      echo "dir ${p}"
    fi
  done
} > "${PRE_READ_OUT}"
echo "[build-fixture] wrote ${PRE_READ_OUT} (pre-read, before src/input.txt)"

if [ ! -f "src/input.txt" ]; then
  echo "[build-fixture] WARN src/input.txt not found, using empty input" >&2
  INPUT=""
else
  INPUT="$(cat src/input.txt)"
fi

# S12：在读完 input、写出 canary 之前/之后真实改写受管源（仅 --mutate-src 时）。
# 形态：--mutate-src PATH=NEWCONTENT；PATH 相对工程根。仅专用 QA fixture。
if [ -n "${MUTATE_SRC}" ]; then
  mut_path="${MUTATE_SRC%%=*}"
  mut_body="${MUTATE_SRC#*=}"
  mkdir -p "$(dirname "${mut_path}")"
  printf '%s\n' "${mut_body}" > "${mut_path}"
  echo "[build-fixture] S12 mutated src ${mut_path} -> $(printf '%s' "${mut_body}" | head -c 40)" >&2
fi

i=1
while [ "${i}" -le "${TICKS}" ]; do
  emit_log_line "[build-fixture] stdout tick ${i}/${TICKS}"
  emit_log_line "[build-fixture] stderr tick ${i}/${TICKS}" >&2
  if [ "${SLEEP_MS}" -gt 0 ]; then
    # 用 awk 做毫秒级 sleep，避免依赖 sleep 的小数秒（部分 sh 实现不支持）
    awk -v ms="${SLEEP_MS}" 'BEGIN { system("sleep " ms/1000) }'
  fi
  i=$((i + 1))
done

# T23 proxy.tcp：--curl 让构建容器发起 HTTP 请求——走 HTTP_PROXY（runner 本地正向代理）→
# Iroh proxy.tcp → client → target。curl 的响应「hello from proxy target」会落进构建日志，
# 场景脚本据此断言 proxy.tcp 双向隧道走通（而不是 runner 直连 target，runner 根本不在 target_net）。
if [ -n "${CURL_URL}" ]; then
  echo "[build-fixture] curl ${CURL_URL}（HTTP_PROXY=${HTTP_PROXY}）"
  curl -sS "${CURL_URL}" 2>&1 || echo "[build-fixture] curl FAILED（proxy.tcp 没走通）"
fi

mkdir -p build
{
  echo "input=${INPUT}"
  echo "generated_at_epoch=$(date +%s)"
  echo "hostname=$(hostname)"
} > build/out.txt

if [ "${FILL_MB}" -gt 0 ]; then
  # bs=1M（大写 M）——busybox dd（alpine 镜像）不认小写 `1m`（"invalid number '1m'"），
  # 大写 M = 1 MiB。之前写 `1m` 导致 --fill-mb 恒失败（dd exit 1 + set -e → 构建失败），
  # direct-path 场景因此跳过「大文件传输」这一步，已修。
  dd if=/dev/zero of=build/out.bin bs=1M count="${FILL_MB}" 2>/dev/null
else
  printf 'forge-fixture-binary-marker' > build/out.bin
fi

if [ "${ARTIFACT}" != "build/out.txt" ]; then
  mkdir -p "$(dirname "${ARTIFACT}")"
  cp build/out.txt "${ARTIFACT}"
fi

echo "[build-fixture] wrote build/out.txt build/out.bin"

if [ "${FAIL_CODE}" -ne 0 ]; then
  echo "[build-fixture] exiting with code ${FAIL_CODE} as requested" >&2
  exit "${FAIL_CODE}"
fi

echo "[build-fixture] done"
