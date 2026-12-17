# manager/Dockerfile
#
# 生产实际在用的构建方式（#39 首次部署到 forge-ctrl-01 时写的，#48 取回仓库）。运行方式是
# `npx tsx src/index.ts` 直接跑 TS 源码，没有编译产出 JS 的构建步骤，所以这里不区分
# "生产依赖"和"构建期依赖"——tsx 虽然是 devDependency，但运行时确实要用到，
# 不能 `npm ci --omit=dev` 之后再补一次 `npm install tsx`：那样做过两件坏事——
#   ① 补装那次落在 `COPY src` 之后，改一行业务代码就会让"装 tsx"这层重新跑一遍；
#   ② 两次 npm install 本身就是信号，说明第一次的 --omit=dev 假设错了。
# 老实承认"这个镜像需要全部依赖"，一次装完，装在 COPY src 之前，业务代码怎么改都不会
# 让这层重新跑。
#
# ── 基础镜像：必须按部署目标的 Docker 版本挑，没有一个放之四海皆准的默认值 ──────
#
# 这是三条真实撞出来的约束交叉在一起，缺一条都会得出错误结论：
#
#   ① better-sqlite3（当前锁定 13.x）的官方 linux-x64（glibc）预编译包要求
#      **GLIBC_2.33 或更高**——实测过：Debian 11 bullseye（glibc 2.31）直接
#      `ERR_DLOPEN_FAILED: version 'GLIBC_2.33' not found`，容器起不来。
#   ② glibc **2.34 及以上**会让 Node 的 worker/线程创建路径底层调用 `clone3`
#      系统调用——部分生产机器 Docker 版本 < 20.10.10（比如 forge-ctrl-01，实测
#      Docker 19.03.5）默认 seccomp profile 不放行 `clone3`，容器直接 abort，
#      这也是真实事故复现出来的，不是理论推测。
#   ③ 真实存在的 Debian 发行版里，没有一个 glibc 版本同时满足"≥2.33 且 <2.34"——
#      bullseye 是 2.31（够不到①），bookworm 是 2.36（撞上②）。**两条约束在
#      glibc 系发行版里根本没有交集**，"选一个居中的 Debian 版本"这条路走不通。
#
# 所以实际选择必须看**部署目标机器的 Docker 版本**，不是看这台构建机器：
#
#   - **目标机器 Docker ≥ 20.10.10**（`docker --version` 自己查）：用
#     `node:22-bookworm-slim`——glibc 2.36 满足①，Docker 够新不会撞②。
#     实测构建 ~50s，容器起来正常（这是 #47 home 服务器用的路径，home 是
#     Docker 28.0.1）。
#   - **目标机器 Docker < 20.10.10**：glibc 系全部不安全，只能用
#     `node:22-alpine`（musl，不受 clone3 那条约束管辖）。目前是唯一在老 Docker
#     上验证跑通的路径（forge-ctrl-01 的 forge-manager:0.3.0 就是这样构建部署的）。
#
# 用 ARG 而不是写死，两条命令切换：
#   docker build -t forge-manager .                                    # 默认 bookworm，目标 Docker 新
#   docker build --build-arg NODE_BASE=node:22-alpine -t forge-manager .  # 目标 Docker 老（如 forge-ctrl-01）
#
# ── python3/make/g++ 工具链：结构性必需，不是"万一用得上"的兜底 ──────────────
#
# 曾经想过删掉这层（`better-sqlite3` 的 `files` 字段包含 `prebuilds/**`，8 个平台的
# 预编译二进制直接打包进 npm tarball，`package.json` 里也**没有 `install`/
# `postinstall` 钩子**——单看这两条像是"预编译已经够用，装包时不该再触发编译"）。
# 实测证伪了这个推论：删掉工具链后 `npm ci` **直接构建失败**，`--progress=plain`
# 逐行核对过的证据摆在这——
#
#   npm error command sh -c node-gyp rebuild
#   npm error gyp ERR! find Python  Python is not set ...
#
# `node-gyp rebuild` 确确实实被跑了，即使 `better-sqlite3` 自己没有声明任何
# install/postinstall 脚本。原因是 npm 自己的隐式规则：**一个包的根目录有
# `binding.gyp`、又没有显式声明 install 脚本时，npm 会自动把 `node-gyp rebuild`
# 当成这个包的默认 install 脚本**——这条规则不管这个包是否已经在 `prebuilds/`
# 里带了一份能直接用的预编译产物，触发是无条件的。所以工具链装不装不是"看运气"，
# 是这个隐式规则决定的，装了才能装完包；不装，`npm ci` 直接报错退出，不会优雅地
# 退化成"用现成的预编译"。
#
# （这条踩坑经过很值得记一下：#48 一开始误以为 alpine 构建慢是"退化成 node-gyp
# 现场编译"，后来怀疑"prebuild 已经够用、根本不需要装工具链"，两边都各对一半——
# node-gyp 确实会跑，但跑不跑得动取决于工具链在不在，不在就直接失败，不是变慢。）
#
# ── 但只需要 python3 + make，不需要 g++ ──────────────────────────────────
#
# `better-sqlite3` 的 `binding.gyp` 里有一段专门针对"npm 隐式触发 node-gyp"设计的
# 逻辑（原文注释是"npm's implicit node-gyp rebuild should do nothing when the
# package contains a prebuild for the host"）：探测到本机有匹配的预编译产物时，
# 编译 target 会被设成 `type: 'none'`——不会真的编译一行 C++。但 `node-gyp rebuild`
# 走到这一步之前，仍然要用 python3 跑 `gyp_main.py` 生成构建文件、再用 `make`
# 去"执行"这个空 target，所以 `python3`/`make` 两个都还是硬前提，只有 `g++`
# 是真正用不上的——实测证据：
#
#   只装 python3（无 make/g++）：npm error gyp ERR! stack Error: not found: make
#   装 python3 + make（无 g++）：alpine 58s / bookworm 30s，容器起来正常
#
# 去掉 g++ 之后两条路径都快了一个数量级（alpine 原来要装完整 gcc 工具链，是之前
# ~10 分钟里的大头）。
ARG NODE_BASE=node:22-bookworm-slim
FROM ${NODE_BASE}
WORKDIR /app/manager

# alpine 用 apk、debian 系用 apt——两条都跑一遍，`|| true` 让不适用的那条静默跳过，
# 不按 base image 名字字符串分支（那样更脆弱）。
RUN (apt-get update && apt-get install -y --no-install-recommends python3 make && rm -rf /var/lib/apt/lists/*) || \
    (apk add --no-cache python3 make) || true

COPY manager/package.json manager/package-lock.json ./
RUN npm ci

COPY manager/tsconfig.json ./
COPY manager/schema ./schema
COPY manager/drizzle ./drizzle
COPY manager/src ./src
# 仓库根 `schema/`（zod → JSON Schema 生成物，`src/lib/protocol.ts` 里
# `import protocolManifest from '../../../schema/_protocol.json'` 要读它）。
# 所以 build context 从 `manager/` 改成仓库根，就是为了能同时拷这个目录。
COPY schema /app/schema
# relay 部署模板（docs/manager/08 §3.4）：WebUI「部署新 relay」面板的物料来源——**同源自
# deploy/iroh-relay/**（不手抄第二份），/api/relays/deploy-template 运行时从这里读。
# 只带 config.example.toml（占位 token）与 docker-compose.yml 两份；README/healthcheck 不
# 需要进镜像。真实 token 不进镜像——路由从 manager 内存（env）返回。
COPY deploy/iroh-relay/config.example.toml deploy/iroh-relay/docker-compose.yml /app/relay-template/

# CLI 发布物的冷启动种子（docs/design/24 §5.3 / §6.3）：由 CI 的 `package-client-release`
# job 产出、`build-manager` 通过 needs:artifacts 放进构建上下文，随镜像一起走。
# 路径**故意不在 /data 上**——/data 是持久卷，种子必须"随镜像版本变"，而不是"被卷里的旧
# 内容粘住"。里面只有两份 .gz 与一份 manifest.json（公开可下载的二进制+校验值），无凭据。
# ⚠️ 本地手工 build（不在 CI 里、没有 needs 带进来的 artifacts）时这个目录不存在，COPY 会失败：
#    先 `mkdir -p client-releases` 可以让 build 过去，但**别以为这样就能跑**——
#    空目录带进镜像就是一个空 seed 目录，而 §5.3/§5.5 的语义是：只要配了
#    FORGE_CLIENT_RELEASES_DIR，启动期就会尝试种子导入，导入任一步失败 ⇒ **不调用 serve()、
#    进程非零码退出**（文档 §5.3 分支 2 的 a 步 + §5.5 末段；§5.3"已知代价"里那条
#    "允许构建不含种子的降级镜像"明确**这次不做**）。这不是 bug，是刻意的：静默降级会把
#    "忘了放种子"和"这功能还没做完"重新抹成同一个样子。
#    ⇒ 本地/自建镜像要能起来，两条路选一：
#      ① **不配** FORGE_CLIENT_RELEASES_DIR —— CLI 分发整体关闭、相关端点回 503，其余功能不受影响；
#      ② 真要用这个功能 —— 镜像里必须有 package-client-release 产出的 manifest.json + 两份 .gz。
#    CI 路径（build-manager 已 needs 该 job）天然满足 ②，本段只影响绕开 CI 的手工 build。
COPY client-releases /app/client-releases-seed

# ── 版本/commit 注入（2026-09-15）──────────────────────────────────────────
# 管理页侧边栏底部与 job 详情页头部要显示 `manager <version> · <commit>`。值的来源是 CI 在
# 打 tag 时算出来的 `VERSION` 与 `CI_COMMIT_SHORT_SHA`（`.gitlab-ci.yml` 的 build-manager job
# 用 `--build-arg` 传进来）；manager 侧读取与兜底见 `src/lib/config.ts`，出口是 `/healthz`。
#
# 🔴 **这两行必须在所有 `RUN`/`COPY` 之后、`EXPOSE` 之前——位置不是随手放的：**
# `ENV` 会写进镜像 config，**改它的值会让它之后的所有层缓存全部失效**。本地实测（2026-09-15，
# OrbStack/docker 29.4，`FROM alpine:3` + 一个 `RUN echo` 的最小复现）：
#   ARG+ENV 放在 RUN 之前、只改 build-arg 值 ⇒ 那个 RUN **重新执行**（`[2/2] RUN`，无 CACHED）
#   ARG+ENV 放在 RUN 之后、只改 build-arg 值 ⇒ 那个 RUN **命中缓存**（`[2/2] RUN ... CACHED`）
# 而 `FORGE_MANAGER_VERSION` 每个 tag 都变 ⇒ 一旦放在 `RUN npm ci` 之前，**每次发版都要重装
# 一遍全部依赖**（本文件上面那段说过这个镜像需要全部依赖，代价不是几十毫秒）。
# 放在最后一个 COPY 之后时，它变化的代价是零：后面只剩 EXPOSE/CMD，本来就不产生层。
#
# ⚠️ 本地 `docker build`（不带 --build-arg）落在 dev/unknown 两档上，这是**正常状态**不是错误：
# 管理页会如实显示 `manager dev · unknown`，而不是留空或报错（同 adminClientReleases 那类
# "没配就说没配"的判法）。
ARG FORGE_MANAGER_VERSION=dev
ARG FORGE_MANAGER_COMMIT=unknown
ENV FORGE_MANAGER_VERSION=${FORGE_MANAGER_VERSION} \
    FORGE_MANAGER_COMMIT=${FORGE_MANAGER_COMMIT}

EXPOSE 7878
CMD ["npx", "tsx", "src/index.ts"]
