# forge-runner —— 🔴 2026-09-03 更正：这份文件同时是生产镜像，不是"测试环境专用"。
#
# 本文件曾经写着"这不是 docs/runner/06-部署.md 规划的生产部署镜像（那个在
# deploy/runner/Dockerfile）"——**那句话是错的，而且比没写还糟**：`deploy/runner/Dockerfile`
# 从来没有被创建过（`find . -name Dockerfile` 全仓库核实过），但 CI 的 `build-runner-image`
# job 一直在用**这份文件**构建并推到 NCR，runner-linux-1/runner-linux-2/runner-pool-1 生产上跑的
# 就是这个镜像（2026-08-28 就已经容器化）。旧注释指向一个不存在的文件，会让每个读到的人
# 以为"生产用的是另一个、更讲究的镜像"，而实际上**这就是唯一的那个**。
#
# ⇒ 改这份文件要按生产标准来，不能只考虑 tests/integration 的集成测试场景。
#   已知的一次教训：运行时阶段原来靠 `apt-get install docker.io` 装 Docker CLI，
#   Debian bookworm 的这个包停在 20.10.24（API 1.41）；生产 runner 池里但凡有一台宿主
#   docker daemon 版本较新（实测 29.1.2 会强制要求 API ≥ 1.44），这个旧 CLI 直接被拒绝
#   连接，runner 启动自检失败、连 manager 心跳都注册不上。2026-09-03 改成从官方
#   `docker:<ver>-cli` 镜像里拷静态二进制（见下方 DOCKER_CLI_BASE），不再依赖发行版
#   仓库里那份可能过时的 docker.io。修复前后已经在真实的 24.0.2 / 27.3.1 / 29.1.2 三个
#   宿主 daemon 版本上分别验证过握手（`docker version` 双端打印一致，不是假设）。
#
# tests/integration/placeholder/runner.Dockerfile 是这份文件之前的 sleep-infinity 占位，
# 已废弃。这里的目的除了服务集成测试环回，也是生产 runner 唯一的构建来源。
# build context 必须是仓库根（不是本目录）：forge-proto 的 build.rs 在构建期从
# 仓库根 schema/*.json 现场生成 Rust 类型（见 crates/forge-proto/build.rs），
# 所以镜像需要 Cargo.toml/Cargo.lock/crates/schema 这一整套，COPY 不能越过
# build context 边界去拿 tests/integration/ 外面的文件。见 ../../compose.yaml
# 里 runner 服务的 build.context。
#
# 两阶段缓存关键点：先只拷贝决定依赖图的文件（各 Cargo.toml + Cargo.lock +
# forge-proto/build.rs + schema/）、塞入空壳源码、编译一次——这一层只在依赖
# 版本变化时失效。真实源码在它之后才 COPY 进来，改业务代码不会让外部依赖
# （syn/typify/schemars/regress 等，是这个 workspace 里编译最慢的部分）重新编译。
# 钉到 1.91（T00）：跟仓库根 rust-toolchain.toml 的 channel = "1.91" 保持同一语义，
# 是 Iroh 依赖要求的最低 Rust 版本。原来 `rust:1` 浮动到最新 stable，本地/CI/镜像三处
# 各解析到不同版本，工具链回归不可复现。
# 基础镜像走 ARG，理由同 manager/web-server：公司网络拉 Docker Hub 不可靠（2026-08-26 实测）。
ARG RUST_BASE=rust:1.91-slim-bookworm
ARG RUNTIME_BASE=debian:bookworm-slim
# 运行时阶段要用的 Docker CLI 来源（2026-09-03 新增，见文件头教训）：从官方 docker CLI
# 镜像拷静态二进制，不走发行版包管理器。27-cli 是已实测版本（API 1.47），不是随手选的——
# 27.5.1 的客户端跟 24.0.2/27.3.1/29.1.2 三个真实宿主 daemon 版本握手都成功，向下能协商到
# 对方的更低 API（跟 24.0.2 握手时降到 1.43），向上不会被新 daemon 的最低版本要求拒绝。
ARG DOCKER_CLI_BASE=docker:27-cli
FROM ${RUST_BASE} AS builder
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
# `failed to load source for dependency iroh`。v0.11.0 的 build-runner-image 就是
# 漏了这一行而失败的：本地 cargo build 和容器内 cargo build 都通过，唯独走
# Dockerfile 的这条路没验，而 build-runner-image 只在 tag 上跑 ⇒ 失败发生在发布之后。
COPY third_party ./third_party

# 空壳源码：forge-proto 的 build.rs 只依赖 schema/ 目录和 CARGO_MANIFEST_DIR，
# 跟 lib.rs 内容无关，用空壳先把整个 workspace 的外部依赖编译一遍并缓存。
RUN mkdir -p crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src \
    && echo '// dep-warmup stub, 真实源码会在下一层覆盖' > crates/forge-proto/src/lib.rs \
    && echo 'fn main() {}' > crates/forge-runner/src/main.rs \
    && echo 'fn main() {}' > crates/forge-client/src/main.rs \
    && echo 'fn main() {}' > crates/forge-plugin-git/src/main.rs \
    && cargo build --release --workspace \
    && rm -rf crates/forge-proto/src crates/forge-runner/src crates/forge-client/src crates/forge-plugin-git/src

# touch 是关键，不是装饰：BuildKit 的 COPY 会保留宿主源文件原有的 mtime
# （为了构建可复现），而不是设成"现在"。如果宿主上的真实源码文件本来就比
# 上一层 stub 编译产生的 mtime 更早（本地开发时早就写好的文件，比这次
# docker build 触发的时间点早很多），Cargo 的增量编译按 mtime 判断"没变"，
# 会直接复用 stub 阶段编译出的 `fn main(){}` 产物——构建"成功"、镜像也能跑，
# 但跑的是空壳，不是真实业务代码，且没有任何报错。这是本地实测撞上的真实
# 坑：第一版没有这行 touch，起出来的镜像里 forge-runner 二进制完全不含
# main.rs 里的字符串，被 `grep -a` 直接测出来。
#
# 这是"mtime/增量缓存 + 两阶段 Docker 缓存"这一类风险的 Rust/Cargo 版本；
# 同一类风险在 Node/TypeScript 侧的表现（以及为什么 manager 目前反而
# 不受影响、和这个前提未来可能失效的条件）见
# images/forge-manager/Dockerfile.draft 里 `npm run build` 前那段注释——
# 两处放一起看，能看出这不是 Rust 独有的怪癖，是"构建工具自己的增量缓存
# 用 mtime 判断新旧"这一类问题的两种语言实例。
COPY crates ./crates
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --bin forge-runner

# Docker CLI 单独一个阶段，只是为了把静态二进制 COPY 出来，不装其它任何东西。
FROM ${DOCKER_CLI_BASE} AS dockercli

# forge-shim 静态二进制构建阶段（docs/design/47 §4.4）：
# 复用已通过 ARG 传入的 RUNTIME_BASE（debian:bookworm-slim 自带 golang-go 1.19），不新增未核实的外部基础镜像。
FROM ${RUNTIME_BASE} AS shimbuilder
RUN apt-get update \
    && apt-get install -y --no-install-recommends golang-go \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /shim
COPY crates/forge-runner/shim ./
RUN mkdir -p /out \
    && CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /out/forge-shim .

# --- 运行时阶段 ---
# 生产 runner 运行时要有 docker CLI（DooD 发起 `docker run`）/ git / zstd / curl。
# 🔴 2026-09-03 改动：docker CLI 不再用 `apt-get install docker.io`——Debian bookworm
# 的这个包停在 20.10.24（API 1.41），新版 daemon（实测 29.1.2）会拒绝这么老的客户端连接，
# 见文件头教训。现在从上面 dockercli 阶段直接拷官方静态二进制，其余包（ca-certificates、
# git）不变。原有注释历史：这里原先只装了 docker.io + ca-certificates（够让本镜像通过
# tests/integration/harness/check-marker.sh 的三层路径断言）；2026-08-19 git/refs、
# git-bundle、git-base 三个端点落地（`9029089`）后补了 git（runner 会真的 fork `git`
# 子进程，少了它直接 500）。zstd/curl 仍按原计划留到各自端点真正用到时再加，不提前加全。
FROM ${RUNTIME_BASE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=dockercli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=builder /workspace/target/release/forge-runner /usr/local/bin/forge-runner
COPY --from=shimbuilder /out/forge-shim /usr/local/bin/forge-shim

# 🔴 2026-09-30：默认 `RUST_LOG=info`，**写在镜像里**，不靠 `docker run -e` 记得加。
#
# 背景（`crates/forge-runner/src/main.rs` 只有一层 `EnvFilter::from_default_env()`）：
# **不设 `RUST_LOG` 时它只放行 `ERROR`**——WARN/INFO/DEBUG 一条都不打印。对本镜像是
# 「容器正常跑、心跳正常、构建照常成败，但运维从 `docker logs` 里几乎什么都看不到」，
# 而且那个"什么都看不到"与"这台机器本来就没出事"**完全同形**。
#
# 现状核查（2026-09-30）：五台 docker runner（runner-linux-1/2/3、runner-pool-1）都靠
# `docker run` 时的 `-e RUST_LOG=info`（或 `--env-file` 里带的同名项）带上它，
# **镜像本身没有兜底**。于是"漏写一个 flag"就等于把这台的 INFO/WARN 静默关掉，
# 而这类 flag 恰恰是照 `docker inspect` 快照派生的（见 `.claude/skills/forge-deploy`
# 目标 B 那两段"派生 `docker run` 参数模板坑"）——派生漏项是已经真实发生过的事故形态。
#
# 【为什么不破坏"运行时仍允许覆盖"】Docker 的优先级是 `docker run -e` / compose 的
# `environment:` 覆盖镜像 `ENV`，所以：
#   * 生产照旧可以 `-e RUST_LOG=forge_runner=debug` 之类精确控制；
#   * `tests/integration/compose.yaml` 已经显式写了 `RUST_LOG: ${RUST_LOG:-forge_runner=info}`，
#     compose 的 `environment:` 同样赢过这里的 `ENV`，集成测试行为逐字节不变
#     （`scenarios/log-view-e2e.mjs` 依赖能把它覆盖成 `forge_runner=debug`）。
# ⇒ 这一行只影响"谁都没设"的默认值：从 `ERROR`（静默）变成 `info`。
#
# ⚠️ 它与"macOS runner 自己按大小轮转日志"是两件事：Docker 这条路的日志所有权本来就在
# dockerd（`docker run --log-opt max-size=50m --log-opt max-file=3`，见 forge-deploy 目标 B），
# 读者是 `docker logs`；runner 进程在这条路上**不接管** stdout/stderr。
ENV RUST_LOG=info

# 统一容器内 Docker CLI 凭据读取路径到持久化挂载卷 `/srv/forge/.docker`，
# 避免部分宿主机（如 HOME=/ 的 runner-linux-1/2/3）将凭据落入可写层导致重建丢失。
# 运行时仍可用 `-e DOCKER_CONFIG=...` 覆盖；目录不存在时 Docker CLI 静默按空配置处理，
# 不影响集成测试与无需私仓鉴权的镜像。
ENV DOCKER_CONFIG=/srv/forge/.docker

ENTRYPOINT ["/usr/local/bin/forge-runner"]
