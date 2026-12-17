# fixture-executor：几十 MB 的极小构建镜像，PR/smoke 用。
# 见 docs/testing/04-集成测试.md §5.1、§十「替代旧 smoke test」。
FROM alpine:3.19

# T23 proxy.tcp 场景需要构建容器发起 HTTP 请求（走 HTTP_PROXY → runner 本地代理 → proxy.tcp）
# ——curl 是常见工具，加进替身镜像不影响其它场景。
RUN apk add --no-cache curl

COPY build-fixture.sh /usr/local/bin/build-fixture
RUN chmod +x /usr/local/bin/build-fixture

ENTRYPOINT ["/usr/local/bin/build-fixture"]
