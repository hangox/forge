# ⚠️ 已废弃，不再被 compose.yaml 引用。
# manager 服务已经切到真实构建镜像 tests/integration/images/forge-manager/Dockerfile
# （T6 第 2 步）。保留仅供应急回退，理由同 runner.Dockerfile/client.Dockerfile
# 头部注释。
FROM node:22-alpine

CMD ["sleep", "infinity"]
