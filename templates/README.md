# Forge 项目接入模板（Templates）

本目录提供开箱即用的脱敏项目适配模板，帮助新项目快速接入 Forge 远程构建，无需从零拼装 `.forge/config.toml`、`recipe.md`、插件钩子或分层构建镜像。

| 模板 | 适用场景 | 包含内容 |
|---|---|---|
| [android/](android/README.md) | Android Gradle 项目（Linux Docker 构建机） | `.forge/config.toml`、`recipe.md`、AI 指令触发段、跨架构构建镜像 `Dockerfile` |
| [ios/](ios/README.md) | iOS Xcode 项目（支持 Linux 容器优先 + macOS 原生自动回退、本机签名） | `.forge/config.toml`、`recipe.md`、双后端构建脚本骨架、FPP v2 防泄漏插件骨架、三包分层离线镜像 `Dockerfile` 模板 |

## 通用接入流程

1. 选择对应平台目录，将 `.forge/` 复制到目标工程根目录（如需自建镜像，再按需复制 `docker/`）。
2. 在 Forge Manager 注册项目并获取 `token`，替换模板中所有 `<...>` 占位符（`name`、`token`、`manager_url`、`tags`、`image`、缓存卷路径与产物 glob）。
3. 将 `AGENTS.md.snippet` 的触发段写入工程根 `AGENTS.md`（若使用 Claude Code，同时在 `CLAUDE.md` 写入 `@AGENTS.md` 或双端同步）。
4. 运行基础体检与空跑验证：
   ```bash
   forge status
   forge run --dry-run ...
   ```
5. 完整字段契约见 [客户端配置与注册](https://github.com/hangox/forge/wiki/Client-CLI-and-Observatory)。
