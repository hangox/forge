# ⚠️ 已废弃，不再被 compose.yaml 引用。
# client 服务已经切到真实构建镜像 tests/integration/images/forge-client/Dockerfile
# （crates/forge-client 的骨架已经能编译，见 T6）。保留仅供应急回退，理由同
# runner.Dockerfile 头部注释。
FROM alpine:3.19

CMD ["sleep", "infinity"]
