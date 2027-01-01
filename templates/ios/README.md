# iOS 项目接入模板（支持 macOS 原生 + Linux 容器多后端）

适用于 Xcode / CocoaPods iOS 工程，基于 Forge 开放插件体系（FPP v2，要求 `forge >= 0.30.0`）提供：
- **标准单命令入口**：`forge run --task ios-sim` / `ios-device-archive` / `ios-device-ipa`；
- **多后端惰性选路**：默认优先 Linux 容器（如已配置），无匹配在线节点时自动回退 macOS 原生构建机；
- **签名留在 Mac 本机**：远端永远产出无签名归档，`.p12` / `.p8` / `.mobileprovision` / `.keychain*` 由插件 `sync.audit` 执行 0 字节拦截，绝不上构建机；
- **三包分层离线镜像模板**：`docker/ios-linux/` 示范如何将大型 SDK / Swift 工具链 / 运行时工具按变化频率分层，避免改脚本重传数十 GB 镜像层。

## 目录内容

- `.forge/config.toml`：多后端（`linux` / `macos`）任务配置、FPP v2 插件注册、防泄漏同步排除清单。
- `.forge/.gitignore`：白名单模式，仅追踪配置、脚本与说明书。
- `.forge/recipe.md`：给 AI / 开发者的 iOS 工程远程构建说明书模板。
- `.forge/build-ios-macos.sh`：macOS 原生构建机脚本骨架（支持模拟器与真机归档、zstd 未压缩 `.tar` 差量直传兼容）。
- `.forge/build-ios-sim-linux.sh`：Linux 容器构建脚本骨架（可根据实际工具链补齐编译命令）。
- `.forge/plugins/ios-project/plugin.py`：通用 FPP v2 插件骨架（含 `route.guard`、`sync.audit` 0 字节防泄漏拦截与 `artifact.process` 回调入口）。
- `AGENTS.md.snippet`：写入工程 `AGENTS.md` 的远程构建触发段。
- `docker/ios-linux/`：可选的三包分层离线构建镜像 `Dockerfile` 与依赖清单模板（若只用 macOS 构建机可不复制此目录）。

## 适配步骤

1. 将 `.forge/` 复制到你的 iOS 工程根目录（若需要 Linux 容器构建，再按需复制 `docker/ios-linux/`）。
2. 替换 `.forge/config.toml` 与脚本中的占位符：
   - `<PROJECT_NAME>` / `<PROJECT_TOKEN>` / `https://forge.example.com`；
   - `<APP_WORKSPACE>`（如 `MyApp.xcworkspace`）、`<APP_SCHEME>`、`<APP_NAME>`、`<BUNDLE_ID>`、`<APPLE_TEAM_ID>`；
   - `tags`（例如 macOS 构建池标签 `["ios-macos"]` 与 Linux 构建池标签 `["linux", "ios-linux"]`）；
   - 如暂不启用 Linux 构建，将 `default_variants` 改为 `["macos"]` 即可。
3. 在 `.forge/plugins/ios-project/plugin.py` 的 `handle_artifact_process` 中补充你工程的本地签名导出（`xcodebuild -exportArchive` / `codesign`）与产物校验逻辑。
4. 将 `AGENTS.md.snippet` 内容合入工程根目录 `AGENTS.md`。
5. 验证插件与配置：
   ```bash
   forge plugin list
   forge plugin doctor
   forge run --task ios-sim --dry-run
   ```

## 核心安全边界

- **严禁把证书、私钥、描述文件同步到任何远端构建机**：`.forge/config.toml` 的 `[sync].exclude` 与插件 `sync.audit` 形成双层防护。
- **CocoaPods 必须自包含且与 `Podfile.lock` 一致**：确认 `Pods/Manifest.lock` 与 `Podfile.lock` 一致，且不存在指向本机仓库外缓存目录的符号链接。
- **离线镜像套件不得进入 Git**：`docker/ios-linux/.gitignore` 已设为白名单，大体积工具归档与 `debs/` 始终存放在仓库外独立目录。
