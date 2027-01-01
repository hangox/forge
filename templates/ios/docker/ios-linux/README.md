# iOS-on-Linux 三包分层离线镜像模板说明

本目录仅保留与业务无关的镜像分层架构模板（`Dockerfile` 与 `packages.txt`）。

## 为什么拆成三个归档层

如果把 Xcode SDK、Swift 工具链和轻量运行工具全部打包进单个 `tools.tar`，任何一次对 shim 脚本或系统依赖包的微调都会导致超过 20 GB 的镜像层失效并重传。

按变化频率拆层后：
1. `sdk.tar`：Darwin SDK 等大体积稳定资产，最底层；
2. `swift.tar`：Swift 编译器工具链，次底层；
3. `debs/*.deb`：经 `inputs.sha256` 锁定的离线 APT 系统依赖；
4. `runtime-tools.tar` 与入口 shim：轻量工具层，位于最顶层。

## 落地到新项目时的建议做法

1. 在有权使用对应 SDK 的内部 Linux amd64 机器上，于**仓库外独立目录**准备 `sdk.tar`、`swift.tar`、`runtime-tools.tar` 与 `debs/`。
2. 用 `sha256sum` 锁定三包与全部 `.deb` 摘要写入 `inputs.sha256`，构建前逐项 `sha256sum --check --strict`。
3. 使用 `DOCKER_BUILDKIT=1 docker build --pull=false --network none --platform linux/amd64` 断网构建，并运行容器自检验证非 root（`1000:1000`）、无签名材料/旧工程残留与最小 Swift 双平台编译。
4. 推送私有镜像仓库后，在项目 `.forge/config.toml` 中引用不可变 `@sha256:...` digest，避免 tag 漂移。
