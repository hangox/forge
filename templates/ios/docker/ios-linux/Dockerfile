# 三包分层离线 iOS-on-Linux 构建镜像模板。
# 分层顺序严格按变化频率从低到高排列：
#   1. 锁定摘要的 Ubuntu 24.04 基础层
#   2. 非 root（1000:1000）目录骨架
#   3. sdk.tar（体积最大、变化最少）
#   4. swift.tar（工具链，次稳定）
#   5. 离线 deb 系统依赖安装（绑定挂载，安装包不进入镜像层）
#   6. runtime-tools.tar（运行时小工具，更新相对频繁）
#   7. 轻量入口 shim 与 inputs.sha256 版本锁
# 这样修改系统包、shim 或轻量工具时，底层十余 GB 的 SDK 与 Swift 层可 100% 复用缓存。

ARG BASE=ubuntu@sha256:b7521181b30c566b297c6b60a0a59124213353c05552c67c76285ffef2866486
FROM ${BASE}

# 预先以 1000:1000 建立父目录骨架，避免 ADD 解包隐式创建 root 属主父目录。
RUN install -d -o 1000 -g 1000 /job /job/compat \
    /job/.swiftpm /job/.swiftpm/swift-sdks \
    /job/.local /job/.local/share \
    /job/.cache

ENV HOME=/job
WORKDIR /job

# 底层：SDK 与 Swift 工具链（变化频率最低）
ADD --chown=1000:1000 sdk.tar /job/
ADD --chown=1000:1000 swift.tar /job/

# 中层：完全断网安装本地已校验的 deb 套件
RUN --mount=type=bind,source=debs,target=/debs \
    HOME=/root DEBIAN_FRONTEND=noninteractive apt-get -y \
        -o Dir::Etc::sourceparts=- \
        -o Dir::Etc::sourcelist=/dev/null \
        --no-install-recommends install /debs/*.deb && \
    ln -sfn bash /bin/sh

# 上层：运行时工具、shim 脚本与输入版本锁
ADD --chown=1000:1000 runtime-tools.tar /job/
COPY --chmod=444 inputs.sha256 /etc/forge-ios-inputs.sha256

# 仅修正属主或属组不符的目录，避免将底层 SDK 与工具链文件复制到顶层。
RUN find /job -type d \( ! -uid 1000 -o ! -gid 1000 \) -exec chown 1000:1000 {} +

USER 1000:1000
CMD ["bash"]
