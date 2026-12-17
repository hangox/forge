# Forge CLI PATH 陷阱

这个目录用于验证 Android Studio 插件的 forge 调用是否绕过统一 CLI 来源解析。`forge` 陷阱一旦被继承 PATH 命中，会记录时间、工作目录和完整 argv，然后向 stderr 打印 `FORGE_PATH_TRAP_TRIGGERED` 并以退出码 `86` 失败；它不会代理或执行真实 forge。

请通过 `verify-path-trap.sh` 执行验证。harness 把“先做阳性对照”变成强制状态：阳性对照通过后写 marker；正式验证没有与**当前陷阱文件内容、路径和日志位置**匹配的 marker 时直接失败。

## 1. 阳性对照

在 `android-studio-plugin/` 目录执行：

```bash
./path-trap/verify-path-trap.sh positive
```

harness 会自行把 `path-trap/` 放到 PATH 最前，断言：

- `forge` 陷阱文件存在且可执行；
- `command -v forge` 精确指向 `path-trap/forge`；
- `forge --version` 退出码为 `86`；
- trap 日志非空，且包含 marker 与 `argv[1]=--version`；
- 对照前后脚本的 POSIX `cksum` 一致。

全部通过后，marker 记录 trap 绝对路径、日志路径、`cksum` 与 exit 86。`cksum` 足以防意外替换或损坏，不是对恶意篡改的密码学保证。

默认文件：

```text
${TMPDIR:-/tmp}/forge-path-trap.log
${TMPDIR:-/tmp}/forge-path-trap-positive.marker
```

可分别用 `FORGE_PATH_TRAP_LOG`、`FORGE_PATH_TRAP_MARKER` 指定。路径、日志位置、脚本内容或执行位变化后都必须重新运行阳性对照。

## 2. 正式验证

先给插件配置明确的显式 CLI 绝对路径，例如本地构建出的 `target/debug/forge`；不要把陷阱路径填进插件配置。然后让 harness 包住一个**阻塞到全部相关子进程结束、不会留下后台任务**的验证命令：

```bash
./path-trap/verify-path-trap.sh run -- \
  ./gradlew --no-daemon test \
  --tests '*ForgeCliSettingsServicePlatformTest' \
  --tests '*ForgeProcessHandlerTest'
```

`run` 的执行顺序固定：

1. 取得该 `(marker, log)` 组合的互斥锁；拿不到锁直接失败，避免并发 positive/run 互相截断日志；
2. 在清日志前验证 marker 非空、trap 存在且可执行、当前 `cksum` 与 marker 完全一致；
3. 清空 trap 日志；
4. 保持陷阱位于 PATH 最前，执行正式命令；
5. 正式命令结束后断言日志为空；只要出现一条记录就打印 cwd/argv 并失败；
6. trap 日志为空但正式命令非零时，仍按正式命令失败退出。

marker 是“当前 trap 版本与日志位置已通过阳性对照”的前置条件，不是单条正式命令的验收记录；内容、路径、执行位和日志位置不变时，可覆盖多次**串行** run。

正式判据是：**阳性 marker 有效，完整流程执行成功，且清空后的 trap 日志仍为空。**

## 并发和后台进程边界

- positive 与整个 run 都持有同一把 POSIX `mkdir` 锁；同一 `(marker, log)` 不允许并发，宁可假红，也不让另一轮截断已经发生的命中。锁目录只能由 marker/log 派生，不能用环境变量改到另一处绕过互斥。
- 进程被 `SIGKILL` 时可能留下空锁目录。**先确认没有任何同 marker/log 的 harness 仍在运行**，再按错误信息里的绝对路径手工执行 `rmdir <lock-dir>`；harness 不自动猜测或删除残留锁，否则会把并发保护重新变成竞态。
- harness 只能在“正式命令退出 = 所有可能调用 forge 的子进程都已结束”时证明日志为空。
- `runIde`、常驻 Gradle daemon、或命令自行放到后台的子进程**不在保证范围内**：父命令返回后，后台进程仍可能晚到调用 forge。短暂 sleep/grace 只能降低概率，不能构成证明。
- 若必须验证真实 sandbox，需要外部 supervisor 明确跟踪 IDE 进程树、确认 PATH 确实继承，并等进程树全部退出后再检查 trap 日志；在这些证据具备前，不能用 harness 的即时“通过”宣称 IDE 场景已覆盖。

## 其它检测边界

- 插件通过 resolver 得到**绝对 CLI 路径**后直接执行，不会命中 PATH 陷阱；这是正确行为，也是本验证期望看到的结果。
- 子进程若自行覆盖 PATH、刻意移除陷阱目录，已超出“捕获插件误走继承 PATH”的检测范围。
- `sh -c 'forge ...'`、`exec forge ...`、`env forge ...` 只要继承 harness 设置的 PATH，都会命中陷阱。
- 当前产品没有 `attach --last` 的运行时入口；命令构造函数虽已统一 executable，但该命令面不能列入真实流程覆盖。验收记录必须明确标注“无运行时入口，未验证”，不能用纯函数测试冒充产品验证。
