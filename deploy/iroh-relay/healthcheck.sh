#!/bin/sh
# iroh-relay 容器健康检查（--dev 模式，docs/design/13-05 §7.1）。
#
# dev 模式下 relay 在纯 HTTP 3340 上服务，/ping 是 server.rs 里注册的 GET probe
#（net_report probe 路径，iroh-relay/src/server.rs 的 RELAY_PROBE_PATH），
# 2xx 即视为服务可达。仅做「能收到 HTTP 应答」这一层健康检查；端到端 relay-only
# 转发正确性由 13-05 §7.2 的 synthetic probe 覆盖，不塞进容器 healthcheck。
set -eu

curl -fsS --max-time 4 "http://127.0.0.1:3340/ping" >/dev/null
