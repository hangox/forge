#!/bin/sh
# echo-artifact：用于同步与文件系统测试的最小 synthetic project。
# 见 docs/testing/04-集成测试.md §6.1。真实 Docker 执行走 fixture-executor 镜像，
# 本脚本只在需要验证「client 同步的内容与 workspace 一致」时被直接调用。
set -eu

echo "[echo-artifact] pwd=$(pwd)"
mkdir -p build
{
  echo "input=$(cat src/input.txt 2>/dev/null || echo '<missing>')"
  echo "commit=${FORGE_COMMIT:-<unset>}"
  echo "marker=echo-artifact-ok"
} > build/out.txt
echo "[echo-artifact] wrote build/out.txt"
