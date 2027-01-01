# Android 工程远程构建说明书（模板）

> 本文件供 Forge Skill 与开发者读取；机器面配置（tags、sync、cache、artifacts）以同目录 `config.toml` 为准。

## 意图

- `debug-apk`：日常可安装的 Debug APK（默认主渠道，不一次构建全部渠道）。

## 本机前置（构建机不要做）

1. 检查 Forge CLI 可用且满足 `config.toml` 的 `min_forge_version`（`forge --version`、`forge status`）。
2. Windows 环境确认 `gradlew` 行尾为 LF（`core.autocrlf = input`）。
3. 如 CLI 缺失或无可用 Runner，直接报告阻塞，**不要静默回退本机 `./gradlew`**。

## 远端命令

### debug-apk

```bash
forge run ./gradlew :app:assembleDebug --no-daemon
```

> 多渠道工程请改为精确渠道任务（例如 `:app:assembleDevDebug`），避免不同渠道产物覆盖。

## 查看进度与拉取产物

```bash
forge jobs
forge logs <job_id>
forge pull <job_id>
```

## 拉回后

- 产物自动下载到 `.forge/outputs/`，以 CLI 实际输出路径为准。
- 仅在用户要求装机时执行本机安装：
  ```bash
  adb -s <serial> install -r <本次作业拉回的APK绝对路径>
  ```

## 不要做

- 不要在远端执行 `installDebug` 等 `install*` 任务。
- 不要无筛选执行会同时打出所有渠道的 `assembleDebug`（若工程包含多个 flavor）。
- 不要忽略作业状态仅凭日志断流重复提交构建。
