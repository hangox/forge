# manager/web-server/Dockerfile
#
# 零依赖，所以这个镜像不需要 npm install——直接把 server.mjs 拷进去，用 node 自带的
# http/fs/path 跑。前端静态资源（manager/web/dist）在构建这个镜像之前先由
# manager/web 那个独立的 vite 工程产出，dist/ 作为构建上下文的一部分拷进来
# （见仓库根 build-images.sh，或手动：cd manager/web && npm ci && npm run build，
# 然后把 dist/ 复制到这个 Dockerfile 的构建上下文里再 build）。
#
# 基础镜像选 node:22-bullseye-slim——**跟 manager/Dockerfile 不是同一个理由，两个
# 镜像现在用的 base 本来就不一样**（manager 默认 bookworm，这里是 bullseye），别以为
# 两边保持一致，各自的选择依据完全独立：
#
# `manager/Dockerfile` 里 glibc 2.31（bullseye）够不到 better-sqlite3 预编译要求的
# GLIBC_2.33，是那条路径**失败**的原因（实测 `ERR_DLOPEN_FAILED`）——但那条约束是
# **只针对 better-sqlite3 这一个原生模块**的，这个镜像完全用不上（零依赖，没有任何
# 原生模块，见文件头注释），所以那条约束对它压根不适用。
#
# 这里选 bullseye 的真实理由是**反过来**的那条：glibc 2.31 低于触发 clone3 的 2.34
# 门槛，天然在老 Docker（比如 forge-ctrl-01 实测的 19.03.5）上安全，不会撞 seccomp
# abort——对一个没有 glibc 版本下限要求的零依赖镜像，选一个既没有上限风险、
# 版本又足够新、还是 Debian 系（跟 manager 那边至少是同一个发行版系列，运维
# 排查时心智负担小一点）的选项，bullseye 比 bookworm 更稳，没有理由跟着
# manager 那边一起用 bookworm。
# 基础镜像走 ARG：2026-08-26 实测公司网络（forge-ctrl-01 与 runner-linux 都是）拉 Docker Hub
# 会 connection reset，CI 里必须换成 NCR 的 Docker Hub 镜像源。默认值保留原样，
# 本机手工构建不受影响。
ARG NODE_BASE=node:22-bullseye-slim
FROM ${NODE_BASE}
WORKDIR /app
COPY server.mjs ./
COPY dist/ ./dist/
EXPOSE 80
ENV STATIC_ROOT=/app/dist
CMD ["node", "server.mjs"]
