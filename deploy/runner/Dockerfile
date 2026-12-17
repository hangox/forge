# Forge Linux Docker Runner 部署镜像（生产与集成测试同源）
#
# 构建上下文必须是 forge 仓库根目录（而非本目录）：
#   forge-proto 的 build.rs 会在编译期读取根目录 schema/*.json 生成 Rust 协议类型，
#   Root Cargo.toml 通过 [patch.crates-io] 引用 third_party/iroh-1.0.3-multihome。
#   示例：docker build -f deploy/runner/Dockerfile -t forge-runner:latest .
#
# 运行时需通过 DooD（Docker-outside-of-Docker）挂载宿主 /var/run/docker.sock，
# 并在宿主机与容器内使用一致的工作空间路径（如 /srv/forge:/srv/forge）。

ARG RUST_BASE=rust:1.91-slim-bookworm
ARG RUNTIME_BASE=debian:bookworm-slim
# 从官方 docker:<ver>-cli 镜像拷贝静态 docker 二进制，避免发行版包管理器中过旧的 docker.io
# 因 API 版本过低（如 1.41）被新版宿主 Docker daemon（要求 API >= 1.44）拒绝连接。
ARG DOCKER_CLI_BASE=docker:27-cli

FROM ${RUST_BASE} AS builder
WORKDIR /workspace

# 第一阶段仅拷贝依赖图定义与空壳源码，最大化缓存第三方 crate 编译层
COPY Cargo.toml Cargo.lock ./
COPY crates/forge-proto/Cargo.toml crates/forge-proto/Cargo.toml
COPY crates/forge-runner/Cargo.toml crates/forge-runner/Cargo.toml
COPY crates/forge-client/Cargo.toml crates/forge-client/Cargo.toml
COPY crates/forge-plugin-git/Cargo.toml crates/forge-plugin-git/Cargo.toml
COPY crates/forge-proto/build.rs crates/forge-proto/build.rs
COPY schema ./schema
COPY third_party ./third_party

RUN mkdir -p crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src \
    && echo '// dep-warmup stub, 真实源码会在下一层覆盖' > crates/forge-proto/src/lib.rs \
    && echo 'fn main() {}' > crates/forge-runner/src/main.rs \
    && echo 'fn main() {}' > crates/forge-client/src/main.rs \
    && echo 'fn main() {}' > crates/forge-plugin-git/src/main.rs \
    && cargo build --release --workspace \
    && rm -rf crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src

# BuildKit COPY 会保留宿主 mtime；显式 touch 确保真实源码时间戳晚于 stub 缓存，避免 Cargo 误复用空壳
ARG CI_COMMIT_TAG=
COPY crates ./crates
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --bin forge-runner

FROM ${DOCKER_CLI_BASE} AS dockercli

# 构建静态 forge-shim（用于容器内按需命令虚拟化与插件调用）
FROM ${RUNTIME_BASE} AS shimbuilder
RUN apt-get update \
    && apt-get install -y --no-install-recommends golang-go \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /shim
COPY crates/forge-runner/shim ./
RUN mkdir -p /out \
    && CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /out/forge-shim .

FROM ${RUNTIME_BASE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=dockercli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=builder /workspace/target/release/forge-runner /usr/local/bin/forge-runner
COPY --from=shimbuilder /out/forge-shim /usr/local/bin/forge-shim

# 默认打开 INFO 级日志，避免未显式配置 RUST_LOG 时静默仅输出 ERROR
ENV RUST_LOG=info

ENTRYPOINT ["/usr/local/bin/forge-runner"]
