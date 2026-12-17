# forge-manager —— 测试环境专用镜像，用真实 manager/ 代码替换
# tests/integration/placeholder/manager.Dockerfile 的 sleep-infinity 占位。
#
# 跟 forge-runner/forge-client 同一套定位：验证构建管道，不是生产部署镜像
# （那个在 docs/design/08-交付范围.md 规划的 deploy/manager/ 下，会有额外的
# 生产要求）。manager/ 目前还没有 HTTP 层（只有 schema + 状态机模型 +
# 持久化层），构建出来能做的事情止步于 typecheck + schema:generate +
# DB 迁移可用性——这是从 Dockerfile.draft 定稿而来，探索阶段的实测数据见
# 那次的 SendMessage 汇报，关键结论摘录在下面对应位置。
#
# build context 必须是仓库根：manager/scripts/generate-schema.ts 往
# `manager/../../schema`（即仓库根 schema/）写生成物——跟 forge-proto 的
# build.rs 读仓库根 schema/*.json 是同一个"协议单一真相源在仓库根"的架构
# 决定，不是巧合，见 images/forge-runner/Dockerfile 同一处注释。
FROM node:22-slim AS builder

# better-sqlite3 是原生模块，node-gyp 需要 python3 + make + g++——
# node:22-slim 默认没有，直接 npm ci 会在这一步失败（已实测确认：
# "Could not find any Python installation to use"）。装上这三样后
# npm ci（含编译 better-sqlite3）实测约 10s。
RUN apt-get update -qq \
    && apt-get install -y -qq --no-install-recommends python3 make g++ \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace/manager
COPY manager/package.json manager/package-lock.json ./
RUN npm ci

WORKDIR /workspace
COPY schema ./schema
COPY manager/schema ./manager/schema
COPY manager/scripts ./manager/scripts
COPY manager/src ./manager/src
COPY manager/drizzle ./manager/drizzle
COPY manager/drizzle.config.ts ./manager/drizzle.config.ts
COPY manager/tsconfig.json ./manager/tsconfig.json
# manager/schema/__tests__/client-progress.test.ts 从 crates/forge-client/ui-app/src/lib
# 跨目录 import（stages/sync-progress/types）。tsconfig include 含 schema/ ⇒ typecheck
# 会编这些测试；不 COPY 这几棵文件则 `npm run build` 在镜像里必红（2026-10-22 实测）。
# 路径相对仓库根（build context），与 import 的 ../../../crates/... 逐段对齐。
COPY crates/forge-client/ui-app/src/lib ./crates/forge-client/ui-app/src/lib

# ⚠️ 条件式失效前提，读到这里的人请留意：
#
# 这套两阶段缓存（先装依赖、再 COPY 源码）目前**没有** forge-runner/
# forge-client 那个 Dockerfile 里 `find crates -name '*.rs' -exec touch {} +`
# 要解决的 mtime 问题——不是侥幸，是探过机制原因的：`manager/tsconfig.json`
# 没开 `incremental`，`tsc --noEmit` 每次全量类型检查，不产生
# `.tsbuildinfo` 持久化缓存；`npm ci` 本身按 `package-lock.json` 内容
# hash 判定要不要重装，也不是按 mtime。两层都不依赖 mtime，BuildKit 的
# COPY 保留宿主源文件原始 mtime 这件事在这套管道里就构不成风险——已经
# 用同款手段验证过：故意在 src 里加一行类型错误重新构建，`tsc` 真的检测
# 到了、构建真的失败（不是被缓存悄悄放过）。
#
# **但这个结论绑定在"没开 incremental"这个前提上**：如果以后为了给这个
# 项目变大之后的 typecheck 提速，在 tsconfig.json 里加了
# `"incremental": true`，会引入 `.tsbuildinfo`，那时候 tsc 自己就有了
# 一个基于文件内容/时间戳的增量缓存，跟 Cargo 是同一类风险——必须重新
# 用这次的方法验证一遍（临时改一行代码引入类型错误，确认 `npm run build`
# 在这层两阶段缓存下依然会失败，而不是被 .tsbuildinfo 判定为"没变"跳过）。
# 改 tsconfig.json 加 incremental 的人，大概率不会想到来查这个
# Dockerfile——所以这条写在这里，而不是只留在某次聊天记录里。
#
# 这是"同一类 mtime/增量缓存风险，在两种语言构建管道里的不同表现"——
# Rust 那边的对照写法见 images/forge-runner/Dockerfile 和
# images/forge-client/Dockerfile 里 `COPY crates ./crates` 之后那段
# `find ... touch` 的注释。
WORKDIR /workspace/manager
RUN npm run build

# --- 运行时阶段：两阶段拆分，去掉编译工具链和 apt 缓存 ---
# 探索阶段的草稿是单阶段 1.05GB（运行时镜像里还留着 python3/make/g++/
# npm 内部缓存）；这里只从 builder 拷「跑起来需要的东西」过去。
#
# node_modules 能直接跨阶段拷贝、不用在 runtime 阶段重新 npm ci：
# better-sqlite3 编译出的 .node 原生二进制文件跟 Node ABI + glibc 版本
# 绑定，两阶段用同一个 node:22-slim（同 Node 主版本、同 glibc），直接
# COPY 过去就能跑——已实测验证（见下方 runtime 阶段验证记录），不是假设。
FROM node:22-slim

WORKDIR /app
COPY --from=builder /workspace/manager/node_modules ./node_modules
COPY --from=builder /workspace/manager/package.json ./package.json
COPY --from=builder /workspace/manager/src ./src
COPY --from=builder /workspace/manager/schema ./schema
COPY --from=builder /workspace/manager/drizzle ./drizzle
COPY --from=builder /workspace/manager/drizzle.config.ts ./drizzle.config.ts
COPY --from=builder /workspace/manager/tsconfig.json ./tsconfig.json

# #58 遗留未接线问题（TODO.md 有记录）：`manager/src/lib/protocol.ts` 里
# `import ... from '../../../schema/_protocol.json'` 在 /app/src/lib/protocol.ts
# 下解析到 `/schema/_protocol.json`（仓库根 schema/ 的生成物）。上面那一行
# `/app/schema` 拷的是 manager 自己的本地 schema（纯 .ts，不含生成物），
# 之前从未把仓库根 schema/ 拷到 import 解析路径 —— 结果从 #58 起这个镜像里
# 的真实 manager HTTP 服务一启动就 ERR_MODULE_NOT_FOUND，只是没人真正跑过
# tests/integration 的 docker 环回才一直没被发现。这里按 import 解析路径
# /schema 补拷仓库根 schema/（含 _protocol.json 与全部生成物）。
COPY --from=builder /workspace/schema /schema

# 保留 devDependencies（含 tsx）：这是测试环境镜像，不是生产部署镜像，
# 需要能直接用 tsx 跑 .ts（比如验证 DB 迁移用的一次性脚本）、也可能要在
# 容器里跑 vitest。生产部署时的体积裁剪（npm prune --omit=dev）留给
# docs/design/08 规划的 deploy/manager/ 那份正式 Dockerfile 去做。
CMD ["sleep", "infinity"]
