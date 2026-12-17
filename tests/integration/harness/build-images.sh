#!/usr/bin/env bash
# 构建两类测试用构建镜像（不是常驻 compose 服务 —— 它们是 runner 按需 `docker run`
# 起来的临时构建容器镜像，等价于生产里的镜像B）。
# 见 docs/testing/04-集成测试.md §五。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INTEGRATION_DIR="$(cd "${HERE}/.." && pwd)"
RUN_ID="${1:?usage: build-images.sh <testRunId>}"

FIXTURE_TAG="forge-test/fixture-executor:${RUN_ID}"
GRADLE_TAG="forge-test/gradle-executor:${RUN_ID}"

echo "[build-images] building ${FIXTURE_TAG} ..."
docker build -t "${FIXTURE_TAG}" "${INTEGRATION_DIR}/images/fixture-executor"

echo "[build-images] building ${GRADLE_TAG} ..."
# build context 必须是 tests/integration/，因为 Dockerfile 要 COPY 同级的 projects/gradle-minimal/
docker build -t "${GRADLE_TAG}" -f "${INTEGRATION_DIR}/images/gradle-executor/Dockerfile" "${INTEGRATION_DIR}"

echo "[build-images] 镜像大小："
docker images --filter "reference=forge-test/*:${RUN_ID}" --format '{{.Repository}}:{{.Tag}}  {{.Size}}'
