# forge Skill 版本闸门、历史沿革与安装器边界说明

本文件保留 `SKILL.md` 运行时规则背后的历史实证与维护约束，避免主 `SKILL.md` 超过宿主上下文长度上限。

## 1. 为什么版本闸门（`forge --version`）必须排在 `forge ui` 之前

- 老版本客户端没有 `ui` 子命令，会把 `ui` 当作需要提交到远端的命令参数；等输出「已提交 job_…」时，那次探测已经白排了一次真实构建。
- `--version` 由 CLI 在子命令分发前直接处理：即便老二进制完全不认识它，也只会在本地报错退出，**零网络连接、零构建提交**（2026-09-05 实测：manager 指向黑洞地址时 `forge --version` 在 2 秒内正常输出版本号并退出）。
- 同样地，探测能力时**禁止使用 `forge run --help` 或其他子命令**：在没有对应子命令的旧版本上，它们同样会被提交为一次远程构建。历史上曾出现过用户照着引导敲子命令却在 runner 侧以「命令不存在」失败的事故。

## 2. 为什么版本号门槛是 `0.10.0`

- **调度 `tags` 最低要求**：按 `docs/design/26` 准则 3，client 端从 `0.10.0` 起才会在构建请求中携带 `tags` 字段；2026-09-08 起 manager 侧（`manager/src/lib/tags.ts::runnerSatisfiesJobTags`）拒绝未声明 `tags` 的 job 落入已配置明确归属的在线 runner，低于 `0.10.0` 会直接返回 `RUNNER_TAG_UNSATISFIED`。
- **前序门槛 `0.9.8`**：引入显式 `forge run` 入口与 `forge update` 自更新能力；`0.10.0` 门槛高于 `0.9.8`，过闸门的客户端自然具备 `run`/`update`/`ui`。
- **维护纪律（更新此阈值时必查）**：不允许凭印象调高版本号——阈值写高会导致全体同事的构建被拒绝。必须核对目标能力对应 commit 及首个包含它的发布 tag（例如 2026-09-08 核查 `99d297f` 首个包含 tag 为 `v0.10.0`，正对照 `v0.9.8` 未命中，并实测正式发布包 `macos-arm64` gzip 压缩 9,726,964 字节解压后自报 `forge v0.10.0`）。查法与判据见 `docs/design/18-iOS远程构建实施与验证计划.md` §8.5.5 与仓库根目录的 flag 守卫脚本。

## 3. 干净开发构建（`vX.Y.Z-<N>-g<sha>`）放行背景

- 2026-10-08 精确化：`git describe` 格式 `<tag>-<N>-g<sha>` 且**不含 `-dirty`** 的开发构建，其提交基线必然不低于该 `<tag>`，可直接按 `<tag>` 的 `X.Y.Z` 过 `0.10.0` 闸门，避免打断本地源码编译版本用户的日常构建。
- 只有带 `-dirty`（工作区有未提交改动）或兜底无 `v` 前缀版本（如 `0.1.0-unknown`）才需人工确认或升级。

## 4. 宿主实时进度展示说明

- **Claude Code ≥ 2.1.290**：官方 `CHANGELOG.md` 的 2.1.287 引入 Claude Mods，2.1.290 修复 mod band 绘制；`AbovePrompt` band 会自动渲染实时进度，且 job id 可点击跳转完整页面。
- **Antigravity**：通过原生插件提供的 MCP 进度工具 `show_progress` 在右侧 `Forge Build` 面板（或对话内联卡片）实时轮询本机 `forge daemon`；以当前工作区 `.forge/config.toml` 的工程名优先置顶。
- **Codex / 旧版 Claude Code / 其他宿主**：沿用 `forge ui --no-open` 输出的本机 URL 作为文字链接，构建期间不依赖额外插件守护进程。

## 5. Windows 安装器（`install-forge.ps1`）的验证边界

- 当前已验证：**纯逻辑契约**（`manager_url` 与环境变量地址优先级、非本机明文 http 拒绝、响应头与 sha256/gzip 完整性校验、`%LOCALAPPDATA%\Programs\forge\` 版本目录与 `current` 指针切换、失败回滚不破坏旧版本）。
- **尚未在真实 Windows 上完整验证**：运行期 `exe` 文件被占用锁定、用户级 `PATH` 写入、`bin\forge.cmd` 垫片在 `cmd.exe` 中的真实执行链路。用户反馈这几类症状时须如实说明不确定，不得宣称已验证通过。
