# Android 项目接入模板

适用于基于 Gradle 的 Android 工程，通过 Linux Docker Runner 执行远端编译并自动回传 APK / AAB 产物。

## 目录内容

- `.forge/config.toml`：工程注册、调度标签、增量同步排除清单、Gradle 共享缓存卷与产物配置。
- `.forge/.gitignore`：白名单模式，防止本地构建日志与拉回产物误提交。
- `.forge/recipe.md`：给 AI / 开发者的标准构建意图与操作约束说明。
- `AGENTS.md.snippet`：写入工程 `AGENTS.md`（及 `CLAUDE.md` 入口）的远程构建触发段。
- `docker/Dockerfile`：跨架构（`amd64` / `arm64`）Android 构建镜像分层模板。

## 适配步骤

1. 将 `.forge/` 复制到你的 Android 工程根目录。
2. 替换 `.forge/config.toml` 中的占位符：
   - `<PROJECT_NAME>`：在 Forge Manager 注册的项目标识；
   - `<PROJECT_TOKEN>`：Manager 颁发的项目 token（可安全入库）；
   - `https://forge.example.com`：你的 Forge Manager 地址；
   - `registry.example.com/team/android-builder:latest`：项目对应的构建镜像（建议生产锁定 `@sha256:...`）；
   - `<PROJECT_CACHE_DIR>`：各 Runner 宿主机上预先创建的共享缓存目录（须 `chown 1000:1000`）。
3. 根据工程实际模块与渠道，更新 `.forge/config.toml` 的 `[run].artifacts` 与 `.forge/recipe.md` 中的 Gradle 命令。
4. 将 `AGENTS.md.snippet` 内容合入工程根目录 `AGENTS.md`。
5. 验证：
   ```bash
   forge status
   forge run ./gradlew :app:assembleDebug --no-daemon
   ```

## 常见注意事项

- **Windows 开发者 `gradlew` 行尾**：务必保证 `gradlew` 为 LF（`git config core.autocrlf input`），否则远端 Linux 容器执行会报 `exit 127`。
- **避免多渠道产物同名覆盖**：建议在命令中指定具体渠道任务（如 `:app:assembleDevDebug`），并在 `[run].artifacts` 中精确限定渠道子目录。
- **缓存目录权限**：`[[cache]]` 指定的宿主机 `volume` 目录需在目标 Runner 上预先创建并 `chown 1000:1000`，避免非 root 容器写 Gradle 缓存失败。
- **不要在远端执行 `install*` 任务**：远端只执行 `assemble*` / `bundle*`，拉回产物后再在本机 `adb install`。
