# forge-client —— 测试环境专用镜像，用真实 crates/forge-client 二进制替换
# tests/integration/placeholder/client.Dockerfile 的 sleep-infinity 占位。
#
# 跟 forge-runner 的 Dockerfile 是同一套两阶段缓存思路，注释不重复，见那边。
# 唯一区别：生产里 client 实际是跑在开发者 macOS 上的 CLI + daemon，并不需要
# 打成生产部署镜像；这里打镜像纯粹是因为 docs/testing/04-集成测试.md 的
# loopback profile 要求三端都在容器里跑（client 也不例外），所以这是
# "测试环回专用"镜像，不对应任何生产 deploy/ 产物。
#
# build context 必须是仓库根，理由同 forge-runner（forge-proto 的 build.rs
# 要读仓库根 schema/*.json）。
# 钉到 1.91（T00）：跟仓库根 rust-toolchain.toml 的 channel = "1.91" 保持同一语义，
# 是 Iroh 依赖要求的最低 Rust 版本。原来 `rust:1` 浮动到最新 stable，本地/CI/镜像三处
# 各解析到不同版本，工具链回归不可复现。
# 基础镜像走 ARG，理由同 forge-runner：公司网络拉 Docker Hub 不可靠（2026-08-26 实测）。
# 🔴 reviewer 2026-09-10 复核 9ed6bd9 指出的第二处平行副本不一致（跟 COPY third_party
# 那处是同一对文件、同一条纪律 §67）：runner 这份半年前就把两个基础镜像改成 ARG 可覆盖，
# 这份仍然硬编码 `FROM rust:1.91-slim-bookworm`——同一个"公司网络拉不动 Docker Hub"的
# 问题，runner 有绕行手段，client 没有。改成跟 runner 一致的 ARG 形态，不发明新形态。
ARG RUST_BASE=rust:1.91-slim-bookworm
ARG RUNTIME_BASE=debian:bookworm-slim
# 测试专用 rendezvous（design/43 R05）：可选 build arg，默认空（不改变正式发行）。
# QA 测试镜像构建时传 `--build-arg FORGE_CLIENT_FEATURES=test-hooks`。
ARG FORGE_CLIENT_FEATURES=
FROM ${RUST_BASE} AS builder
ARG FORGE_CLIENT_FEATURES
WORKDIR /workspace

COPY Cargo.toml Cargo.lock ./
COPY crates/forge-proto/Cargo.toml crates/forge-proto/Cargo.toml
COPY crates/forge-runner/Cargo.toml crates/forge-runner/Cargo.toml
COPY crates/forge-client/Cargo.toml crates/forge-client/Cargo.toml
COPY crates/forge-plugin-git/Cargo.toml crates/forge-plugin-git/Cargo.toml
COPY crates/forge-proto/build.rs crates/forge-proto/build.rs
COPY schema ./schema
# 🔴 vendored 的打过补丁的 iroh（根 Cargo.toml 的 [patch.crates-io] 指向它）必须在
# 依赖预热层【之前】就位——cargo 解析依赖图时就要读它的 Cargo.toml，读不到直接
# `failed to load source for dependency iroh`。见 forge-runner 的 Dockerfile 同一处
# 注释：v0.11.0 的 build-runner-image 就是漏了这一行而失败的，那次只修了 runner
# 这一份、没同步这份平行副本（本文件），2026-09-10「让计划第一次非空」验收时
# `harness/env.sh up` 在 client 镜像上原样撞了一次同一个错误——两份 Dockerfile
# 是同一个动作的两个调用点，改一份不代表另一份跟着对（§67）。
COPY third_party ./third_party

RUN mkdir -p crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src \
    && echo '// dep-warmup stub, 真实源码会在下一层覆盖' > crates/forge-proto/src/lib.rs \
    && echo 'fn main() {}' > crates/forge-runner/src/main.rs \
    && echo 'fn main() {}' > crates/forge-client/src/main.rs \
    && echo 'fn main() {}' > crates/forge-plugin-git/src/main.rs \
    && cargo build --release --workspace \
    && rm -rf crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src

# touch 是关键，不是装饰——见 forge-runner Dockerfile 同一处的详细注释：
# BuildKit 的 COPY 保留宿主源文件原始 mtime，如果它比上一层 stub 编译的
# mtime 更早，Cargo 会误判"源码没变"而复用 stub 产物，镜像里跑的其实是
# 空壳 `fn main(){}`。这不是假设的风险，是本地实测撞上后修的。
# 同一类风险的 Node/TS 版本（及其未来可能失效的前提）见
# images/forge-manager/Dockerfile.draft。
COPY crates ./crates
RUN find crates -name '*.rs' -exec touch {} + \
    && if [ -n "${FORGE_CLIENT_FEATURES}" ]; then \
         cargo build --release --bin forge --features "${FORGE_CLIENT_FEATURES}"; \
       else \
         cargo build --release --bin forge; \
       fi

# --- 运行时阶段 ---
# client 不需要 docker CLI（它不发起 DooD），运行时基础镜像比 runner 更轻。
FROM ${RUNTIME_BASE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /workspace/target/release/forge /usr/local/bin/forge
ENTRYPOINT ["/usr/local/bin/forge"]
