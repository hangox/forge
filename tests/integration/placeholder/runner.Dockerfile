# ⚠️ 已废弃，不再被 compose.yaml 引用。
# runner 服务已经切到真实构建镜像 tests/integration/images/forge-runner/Dockerfile
# （crates/forge-runner 的骨架已经能编译，见 T6）。这个文件保留只是为了应急
# 回退——如果真实镜像出问题需要先隔离验证 loopback 拓扑的其他部分，改回
# compose.yaml 引用这个文件即可，不用重新写一遍。
#
# 之所以选 docker:25-cli（而不是纯 alpine）：真实 runner 要通过挂载的
# /var/run/docker.sock 发起 `docker run` 起临时构建容器（DooD）。占位容器
# 虽然没有 runner 的业务逻辑，但必须具备同样的「能对宿主 daemon 发号施令」
# 的能力，marker 读写断言（check-marker.sh）才能借它验证三层路径是否真的
# 打通 —— 真实镜像同样装了 docker.io，这条能力没有丢。
FROM docker:25-cli

RUN apk add --no-cache coreutils

CMD ["sleep", "infinity"]
