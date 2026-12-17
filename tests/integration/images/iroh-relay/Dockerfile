# iroh-relay 镜像（版本冻结 1.0.3，docs/design/13-05 §3）。
#
# 本轮（13-08 Phase 0.5 配套的 Relay 部署）场景是「公司办公网段内互通」：
#   - 不对公网开放端口、不涉及防火墙规则；
#   - relay 以 --dev 模式跑（纯 HTTP，见 docker-compose.yml 的 command），
#     因此本镜像不需要生产版那张 TLS/证书路径的复杂构造；
#   - 镜像必须在目标架构（linux/amd64）上构建，不从开发 Mac（arm64）交叉生成。
#
# 构建镜像：在 runner-linux 上 `docker build -t forge-iroh-relay:1.0.3-r1 .`
#   （GL runner 无宿主 cargo，cargo 全部发生在 builder stage 内部，宿主只装 Docker。）

# 固定 1.0.3：1.0.3 的 build.rs 用 rustversion 探测编译器版本，1.91 满足它的下限要求
#（13-05 文档钉的 Rust 1.91）。
FROM rust:1.91-bookworm AS builder
WORKDIR /src

# 方案一（首选，纯 crates.io）：cargo install 固定版本 + 固定 lockfile。
#   --features server 是否能被 cargo install 正确透传，13-05 注明"实现时真实构建验证"；
#   若构建失败，改用方案二（下方注释掉的那段），两者在镜像测试里锁住一个。
RUN cargo install iroh-relay \
    --version 1.0.3 \
    --locked \
    --features server \
    --root /out

# 方案二（备选）：从锁定源码 workspace 内构建。
#   COPY 锁定源码到 build context 后：
#   RUN cargo build --profile optimized-release --package iroh-relay --features server \
#       && cp target/optimized-release/iroh-relay /out/bin/iroh-relay

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl tini \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay
COPY healthcheck.sh /usr/local/bin/healthcheck.sh
RUN chmod +x /usr/local/bin/healthcheck.sh
USER 65532:65532
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/iroh-relay"]
# dev 模式默认 http_bind_addr 为 [::]:3340；配置见 config.example.toml。
# 非 root 绑定 3340 无特权端口问题（13-05 §6 的高容器端口方案本轮不需要）。
CMD ["--config-path=/etc/iroh-relay/config.toml", "--dev"]
