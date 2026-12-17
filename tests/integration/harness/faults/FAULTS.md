# 故障注入原语库

设计蓝本：`docs/testing/05-故障注入测试.md`（F01~F39，39 个故障组合）。这里只写
"有哪些原语、怎么调、覆盖哪些 F 编号、哪些还覆盖不了"，设计意图看 05 篇本身。

## 一句话状态

F01~F39 的注入手段其实只有 **6 类物理原语**（不是 39 个脚本）：进程/容器生命周期、
容器外部干预、网络分区、文件系统、git、时序 barrier。每类一个文件，用参数区分具体
场景。**全部原语已用真实 Docker 环境 / 真实 git 仓库 / 真实进程实际跑过一遍**，
证据见本文件"验证记录"一节，不是只写了没跑。

**只做注入，不做断言。** 断言依赖的 debug 接口（`GET /debug/state`、
`GET /api/debug/jobs/:id` 等）业务代码还没实现，所以每类原语只保证"注入手段本身
能可靠、可逆地制造出预期的物理状态"，具体到某条 F 编号的断言留在调用方（未来的
`tests/fault/*.test.ts`）里按 05 篇原文写，不在这里造假占位。

## 怎么调

```bash
cd tests/integration
./harness/inject.sh <category> <action> [args...]
```

或者在自己的测试脚本里 `source harness/faults/<category>.sh` 后直接调用
`xxx_*` 函数，拿到函数返回值/stdout 做更细的编排（比如 `net_in_network` 的返回码
可以直接进 `if`）。

`proc`/`container`/`net` 三类依赖 `harness/env.sh up` 起的 loopback 环境（读
`FORGE_TEST_RUN_ID` / `.last-run-id`，跟 `check-marker.sh` 同一套约定）；
`fs`/`git` 两类不依赖 compose 环境，独立可跑；`barrier` 依赖一个活跃的
testRunId 上下文（不需要真的 docker up，只要有 `FORGE_TEST_RUN_ID` 且
`/tmp/forge-test/<runId>` 目录存在即可）——见下方 §6 的隔离修复说明。

## 六类原语

### 1. `proc.sh` —— 进程 / 容器生命周期

| action | 语义 | 对应 F |
|---|---|---|
| `graceful-stop <service> [timeout=10]` | `docker compose stop -t <timeout>`，先 SIGTERM 再 SIGKILL | 优雅停机路径的通用手段 |
| `graceful-start <service>` | `docker compose start` | 同上 |
| `hard-kill <service>` | `docker compose kill -s KILL`，不移除容器/volume | F01/F04~F07/F33~F35/F38/F39 的"硬崩溃"那一半 |
| `restart-same-volume <service>` | `hard-kill` + `up -d`，复用同一 state/DB volume | 同上，"崩溃后重启，持久化状态还在"那一整条 |
| `freeze <service>` / `unfreeze <service>` | `docker pause`/`unpause`，冻结容器内全部进程 | F02/F17/F34/F35 提到的"测试 gate"的**粗粒度近似**（见下方限制） |
| `signal-pid <pid> <signal> [times=1] [gapSec=1]` | 给指定宿主进程发信号，可带间隔发多次 | F36（client 连续两次 Ctrl+C）的通用底座 |

**限制 1（freeze 不是精确 gate）**：F02/F17/F34/F35 要的"阻止 runner 去 poll 新任务，
但心跳/其他逻辑正常"这种精确到单个逻辑点的暂停，需要业务代码提供一个专用的
debug/test-hook 开关，现在没有。`docker pause` 冻结的是整个容器（SIGSTOP 全部进程），
能模拟"容器完全不响应"，不能模拟"容器还在正常心跳、只是不去 poll"。等业务测试 gate
落地后再补精确版本，这里先占住接口形状。

**限制 2（signal-pid 未能端到端验证信号真的被目标进程处理）**：`kill -s <sig> <pid>`
这个系统调用本身已经验证有效（用 `kill -TERM` 杀死一个真实的 `sleep` 后台进程，进程
确实消失）；但用 `trap 'SIGNAL' ...` 在一个真实的 bash 后台脚本里观测"信号是否被
处理"这一步，在**当前跑这些验证的 Bash 工具沙盒环境**里没有成功——`kill -0` 存在性
检查通过、`kill -s INT/USR1` 调用本身不报错，但目标进程的 trap handler 没有被触发。
怀疑是非交互式 shell 对通过 `&` 启动的后台任务，如果 `SIGINT` 的初始 disposition 是
从父进程继承来的 `SIG_IGN`，`trap` 无法覆盖这个继承来的忽略（这是 POSIX shell 一条
存在已久的规则，不是这个原语的 bug）。这不影响 `signal-pid` 原语本身的正确性——它就是
标准的 `kill(2)` 封装——只是在这个特定沙盒里没能找到一种能可靠触发 trap 的验证方式；
等 `host-client` profile 落地、真的有一个用户终端里跑的 client CLI 前台进程时，直接
复用这个原语即可，不需要改代码。**如实标注，没有为了让测试"看起来通过"而放宽验证。**

### 2. `container.sh` —— 容器外部干预

| action | 语义 | 对应 F |
|---|---|---|
| `find-build <jobId>` | 按当前 testRunId + jobId 精确定位构建容器，逐条比对 label 后返回容器 ID | F08 的定位部分 |
| `kill-labeled <jobId>` | `find-build` 之后 `docker kill` | F08 |

label 校验不是可选项：`find-build`/`kill-labeled` 内部会分别取 `forge.testRunId`
和 `forge.jobId` 两个 label 跟期望值逐条比对，对不上直接报错退出，不会返回一个
"看起来像"的容器 ID 让调用方手滑杀错——这条已经用负向测试验证过（见下）。
`find-build` 还会检查匹配结果**正好是 1 个**——如果业务侧对同一 jobId 起了多个
构建容器（业务 bug），会明确报出"匹配到 N 个"而不是把多行 ID 糊在一起传给
`docker inspect` 得到一个读不懂的原始错误（review 的 minor 意见，已修）。

### 3. `net.sh` —— 网络分区

| action | 语义 | 对应 F |
|---|---|---|
| `partition-control` | 只断 runner 的 control 网络，data 网络原样保留 | **F09/F10 的核心手段**——"心跳断了但容器还在跑"必须精确制造这个状态 |
| `heal-control` | 恢复 control 网络 | F09/F10 恢复分支 |
| `partition-full` | control + data 都断 | 对照组，用于证明"只断 control"确实不同于"全断" |
| `heal-full` | 恢复两张网络 | 同上 |
| `in-network <netName>` | 直接问 Docker daemon "这张网络当前成员列表里有没有 runner"，不是看命令返回码 | 上面四个动作的自证手段 |

这是 05 篇里最容易做错的一条（团队提醒过），设计上刻意把"只断 control"和
"两张都断"做成两个不共享参数的独立函数，防止调用方传错一个 flag 就把语义改了。

### 4. `fs.sh` —— 文件系统

| action | 语义 | 对应 F |
|---|---|---|
| `mode-set <path> <mode>` | `chmod` | F21（mode 丢失） |
| `delete-path <path>` | 删除文件/目录（`trash` 优先） | 通用："制造异常后验证恢复"类场景的辅助工具 |
| `flip-bytes <path> [count=8] [minOffset=0]` | 原地 XOR 翻转文件里若干随机字节，长度不变；`minOffset` 控制翻转范围下限 | 被 `git.sh` 的 `corrupt-bundle` 复用（F26） |
| `make-small-disk <mountpoint> <sizeMB>` | 建一个专用小文件系统并挂载（macOS: `hdiutil` APFS 稀疏镜像；Linux: `truncate`+`mkfs.ext4`+`mount`，见下方限制） | F22/F24/F25 的前置 |
| `fill-until-enospc <mountpoint> [blockMB=1] [maxFiles=4096]` | 持续写入直到 ENOSPC，返回实际写入的文件数 | F22/F24/F25 |
| `cleanup-small-disk <mountpoint>` | 卸载 + 删除镜像文件 | 配套清理 |

**限制（Linux 路径未本地验证）**：`make-small-disk` 的 Linux 分支（`truncate` +
`mkfs.ext4` + `mount`）是照抄 `docs/testing/04-集成测试.md` §4.4 的模板实现的，
需要 root/mount 特权，本机是 macOS，没有环境验证它。macOS 分支（`hdiutil`）已经
完整跑通"建 16MB 镜像 → 挂载 → 写 14 个 1MB 文件后触发 ENOSPC → 卸载清理"全流程，
见下方验证记录。这跟 05 篇自己的定位一致：F22/F24/F25 的真实小文件系统验证本来就
标记为 `privileged` profile，只在 Linux CI/staging 上跑。

**review 修复（2026-08-18）**：
- `fill-until-enospc` 原来把 `dd` 的 stderr 丢进 `/dev/null`，只看退出码非零就
  报"触发 ENOSPC"——权限问题、瞬时 I/O 错误也会被误判成功。现在接住 stderr，
  必须匹配到 `No space left on device` 才算数，另外交叉核对一次 `df -k` 的
  剩余空间打进日志，不再只信 dd 的返回码。
- `make-small-disk` 原来遇到镜像已存在直接 `_faults_die` 拒绝重建——一次没
  清理干净就把这个挂载点**永久卡死**。现在检测到残留会自动 `cleanup-small-disk`
  后重建，不再需要人工介入。
- 使用约定新增：`mountpoint` 建议放在 `${FORGE_TEST_ROOT}` 下，这样
  `harness/env.sh down` 会在整体删目录前 sweep 一遍、卸载残留挂载点，不然
  这类资源不在任何清理范围内（review 发现的状态泄漏问题）。

### 5. `git.sh` —— git 损坏 / 分叉

| action | 语义 | 对应 F |
|---|---|---|
| `make-bundle <workDir> <bundlePath>` | 建一个最小真实仓库并导出 bundle | F26 的前置 |
| `corrupt-bundle <bundlePath> [byteCount=16]` | 找到 `PACK` 魔数偏移，跳过 12 字节 PACK 头，只在真正的压缩对象数据区翻转 | F26 |
| `verify-bundle-invalid <bundlePath> [expectedKind=deep]` | `git clone` 到临时目录，按报错信息分类 `shallow`（bundle 格式层）/`deep`（pack 数据层），不符合 `expectedKind` 直接报错 | F26 的自证 |
| `diverge-history <workDir>` | 在同一仓库上制造一条 orphan 历史并强制切到 main，用 `git merge-base` 确认新旧两个 tip 没有公共祖先 | F27 |

这两个原语只操作真实 git 对象，不依赖 runner 的 git-base 实现——等 runner 的
git-base 逻辑落地后，直接把这里产出的 bundle/仓库路径喂给它即可。

**review 修复（2026-08-18，本次最严重的一条）**：旧版 `corrupt-bundle` 注释写
"跳过头部只翻尾部"，但复用的 `fs_flip_bytes` 是全文件均匀随机——一个 301 字节
的最小 fixture，PACK 魔数在偏移 74（头部占 24.6%），默认 16 字节翻转全部避开
头部的概率只有约 1.1%，也就是**约 99% 的调用其实在测"bundle 格式识别失败"这种
浅层错误，不是文档要的"结构完整、内容损坏"**。而且光避开头部还不够：本地实测
发现 `git bundle verify` 根本不解压 pack 数据，对着一个 pack 数据区被翻烂的
bundle 会报"is okay"（假阴性！），真正会走到 pack 校验路径的是 `git clone`
（触发 index-pack 的 zlib 校验）。现在两处一起改：`corrupt-bundle` 用 python3
定位 PACK 偏移、显式传 `minOffset` 给 `fs_flip_bytes`；`verify-bundle-invalid`
改用 `git clone` 并按报错信息分类，默认要求 `deep`，5 次连续重跑全部稳定命中
`deep` 分类（报错形如 `inflate: data stream error`），不再是"verify 失败就算
过"这种只看表面现象、不看失败原因的断言。

**F28 未覆盖**：F28（"checkout conflict → full → 再次 git-base"）测的是 runner
内部 git-base 实现在 worktree 冲突后的降级/恢复逻辑，不是纯 git 仓库操作能模拟的
——"在 tracked path 制造未提交冲突"这个动作本身可以用 `fs.sh` 的 `mode-set`/
写文件直接做到，但"降级到 full、再次 git-base 成功"这条断言必须跑真实 runner 代码，
等 runner 落地后再补场景脚本，不是原语层面的缺口。

### 6. `barrier.sh` —— 时序 barrier

| action | 语义 | 对应 F |
|---|---|---|
| `reset <name>` | 清空/初始化一个命名 barrier | F16 前置 |
| `wait <name> <parties> [timeoutSec=10] [participantId=$$]` | 阻塞直到 `<parties>` 个参与者都调用过，全员到齐后近乎同时返回（各自 stdout 打印一个纳秒级时间戳，供调用方核对释放时间差） | **F16**（reserve 与最后一个 changeset 竞争，需要让两个请求"同时"打到服务端） |

不用 `flock`（macOS 默认没有这个命令），用"落地 arrived 标记文件 + 50ms 轮询计数
直到全员到齐"这个更朴素但可移植的办法。精度受轮询间隔限制，验证记录里两个并发
参与者的实测释放时间差是 **9.2ms**，够用于制造"两个请求几乎同时打到服务端"这个
测试场景；F16 真正需要的是"循环两种到达顺序都验证一遍"，不是纳秒级精确同步。

**review 修复（2026-08-18）**：旧版 barrier 目录固定是
`/tmp/forge-fault-barrier/<name>`，不带 testRunId，有两个后果，一次修复解决
两条：
1. **状态泄漏**：不在 `env.sh down` 的清理范围内，一次没清干净就是永久残留。
2. **并发隔离缺口**：F16 场景大概率会给两个并发 testRunId 传同一个固定 barrier
   名字，旧版会让它们共享同一个目录——一个 run 的 `.arrived` 标记被算进另一个
   run 的计数，barrier 提前放行、两个请求并没有真正同时到达，**这个同步失败是
   静默的**，不会报错，只是测错了东西。这条之前在覆盖总览表里标了 ✅ 已就绪，
   实际是"单进程可用、并发场景有缺口"，标错了。

现在 barrier 目录挪进 `${FORGE_TEST_ROOT}/fault-barrier/<name>`，天然按
testRunId 隔离，且随 `env.sh down` 整体清理。代价是 `barrier_wait`/
`barrier_reset` 现在要求有活跃的 testRunId（`faults_require_run_id`），不再
支持完全脱离 testRunId 裸跑——已用两个独立 testRunId 同时跑同名 barrier
验证过物理隔离（`/tmp/forge-test/t_manual_a/fault-barrier/race-test` 与
`t_manual_b` 下互不影响，A 单独等待时正确超时而不是被 B 的到达提前放行）。

## F 编号覆盖总览

| 覆盖状态 | F 编号 | 说明 |
|---|---|---|
| ✅ 注入手段已就绪 | F01, F02, F03, F04, F05, F06, F07, F33, F34, F35, F38, F39 | `proc.sh` 的 hard-kill/restart-same-volume；F02/F34/F35 的"领活前阻断"部分用 `freeze` 粗粒度近似 |
| ✅ 注入手段已就绪 | F08 | `container.sh` |
| ✅ 注入手段已就绪（且是本次重点） | F09, F10 | `net.sh` 的 partition-control/heal-control |
| ✅ 注入手段已就绪 | F16 | `barrier.sh`（2026-08-18 修了并发隔离缺口后，这个 ✅ 才真正名副其实，见 §6 的 review 修复说明） |
| ✅ 注入手段已就绪 | F21 | `fs.sh` mode-set |
| ✅ 注入手段已就绪 | F22, F24, F25 | `fs.sh` make-small-disk/fill-until-enospc（macOS 验证过，Linux 未验证见上） |
| ✅ 注入手段已就绪 | F26 | `git.sh` corrupt-bundle |
| ✅ 注入手段已就绪 | F27 | `git.sh` diverge-history |
| ⚠️ 部分就绪 | F36 | `proc.sh` signal-pid 机制已就绪，但端到端信号触达验证受当前沙盒限制，见上 |
| ⚠️ 部分就绪 | F17, F18 | `net.sh`/`proc.sh` 的分区/重启手段可以复用，但断言依赖 reservation/心跳的业务字段，需业务 debug endpoint |
| ⚠️ 部分就绪 | F23, F28 | 注入侧动作（删文件/改内容/制造冲突）可以用 `fs.sh` 拼，但断言要跑真实 runner 的 git-base/切换逻辑 |
| ❌ 未做（需要业务真实 HTTP endpoint） | F11, F12, F13, F37 | client/daemon 进程崩溃类；client 还是占位容器（`sleep infinity`），没有真实前台 CLI/daemon 可按，等 `crates/forge-client` 落地后直接复用 `proc.sh` 的 hard-kill/signal-pid |
| ❌ 未做（需要业务真实 HTTP endpoint） | F14, F15, F19, F20 | daemon watcher/sync 逻辑，需要真实 client daemon 的 `debug-state` 和 sync 实现 |
| ❌ 未做（需要业务真实 HTTP endpoint） | F29, F30 | 依赖真实代理组件 |
| ❌ 未做（需要业务真实 HTTP endpoint，非原语能力缺口） | F31, F32 | SSE/下载半途断线。05 篇建议用 Toxiproxy 或 fake endpoint 读 N 字节后断——这个手段本身（"代理转发 + 读够 N 字节就断/reset"）跟业务代码无关，本可以现在就做成一个通用原语，但没有真实 manager/runner HTTP endpoint 可指向，先验证不出"代理装对了地方"，所以没有强行实现一个自己都验证不了的东西。等 manager/runner 的 HTTP 接口落地，这类原语可以补一个 `net.sh half-close-proxy <listenPort> <upstreamHost:Port> <byteLimit>`，机制上不难，是本次故意留出的缺口，不是漏项 |

## 验证记录（2026-08-18，本机 macOS + OrbStack）

以下全部用真实命令跑过，不是纸面推演。

**git**（独立，不需要 docker 环境）：
```
make-bundle：/tmp/.../orig.bundle
原始 bundle 校验: 合法（预期）
flip-bytes：翻转了 64 个随机字节（文件长度不变）
verify-bundle-invalid：确认不是合法 bundle（git bundle verify 失败，符合预期）
diverge-history：main 从 47f2c8ef9970 被强制改写到 5f8fa3bfcbd8（无公共祖先，已用 merge-base 验证）
```

**barrier**（独立）：两个并发参与者，一个故意延迟 0.3s 到达，到齐后释放时间差 **9.239ms**
（远小于 50ms 轮询间隔，说明"到齐后几乎同时放行"这条机制成立）。

**fs**（独立）：`mode-set` 0644→0755 往返、`delete-path` 都按预期生效；
`make-small-disk`（macOS/hdiutil）16MB 镜像 → `fill-until-enospc` 写入 **14 个
1MB 文件后触发 ENOSPC**（`df` 显示 Capacity 90%）→ `cleanup-small-disk` 卸载后
挂载点确认不存在。

**proc**（需要 `env.sh up` 的 loopback 环境）：
- `graceful-stop`/`graceful-start` manager：`docker inspect` 确认状态
  `running → exited → running`。
- `hard-kill` + `restart-same-volume` runner：重启前后**容器 ID 完全一致**
  （`ae946854af9a...`），证明 kill 不移除容器/volume。
- `freeze`/`unfreeze` runner：`docker inspect` 确认状态
  `running → paused → running`。

**net**（同上环境，这是本次最关键的验证）：
```
断开前：control exit=0（在网）  data exit=0（在网）
执行 partition-control 后：
  control exit=1（不在网，符合预期）
  data   exit=0（仍在网，符合预期——控制面断、数据面通）
heal-control 后：两者都恢复 exit=0
partition-full 对照组：control exit=1，data exit=1（两者都断，跟 partition-control 的关键区别）
heal-full 后：两者都恢复 exit=0
```
用的是 `docker network inspect` 直接查询网络成员列表，不是只看命令返回码。

**container**（同上环境）：
- 正向：用 runner 的 DooD 起一个带 `forge.testRunId`+`forge.jobId` 正确 label
  的假构建容器 → `find-build` 精确定位 → `kill-labeled` 杀掉 → 容器（带 `--rm`）
  确认彻底消失。
- 负向：起一个 **testRunId 不匹配**、jobId 相同的容器 → `find-build` 精确报错
  "找不到"，不会误杀——证明 label 校验是真的按当前 testRunId 过滤，不是只查
  jobId。

**过程中真实抓到一个 bug**：`common.sh` 计算 `INTEGRATION_DIR` 时少写了一级
`..`（`faults/` 到 `integration/` 要两级：`faults → harness → integration`，
最初只写了一级，停在 `harness/`），导致 `COMPOSE_FILE` 指向不存在的
`harness/compose.yaml`。第一轮跑 `hard-kill`+`restart-same-volume` 时被
`docker compose up -d` 的 "open .../harness/compose.yaml: no such file" 报错
真实抓到，修复后（`../..`）重新完整跑了一遍上面所有 docker 相关原语才算数——
不是改完就假设没事了。

**down 后确认零残留**：容器、网络、镜像、`/tmp/forge-test/<runId>` 目录，以及
`fs`/`barrier` 独立原语在 `/tmp/forge-fault-*` 下产生的临时目录/镜像，全部手动
核对清理干净。

## 二次验证记录：reviewer 独立审查后的修复（2026-08-18）

reviewer 没有停在"读代码看起来对不对"，实际执行验证抓出 4 major + 1 minor，
逐条修完后重新实测：

- **corrupt-bundle 的深浅层分类**：用同一个 make-bundle 产出的 fixture 连续跑
  5 次 `corrupt-bundle` + `verify-bundle-invalid`，**5 次全部稳定命中
  `deep` 分类**（报错形如 `inflate: data stream error (invalid code lengths
  set)` / `(incorrect header check)` / `(invalid bit length repeat)`，
  错误细节每次不同但分类结果稳定），不再有 99% 落进浅层错误的问题。
- **fill-until-enospc 的自证**：修复后重新完整跑一遍 `make-small-disk` →
  `fill-until-enospc` → `cleanup-small-disk`，日志现在会打印出 dd 的真实
  stderr（`No space left on device`）和 `df -k` 剩余空间（1624KB），不是只有
  一个"OK"。
- **make-small-disk 自愈**：连续调用两次不清理，第二次自动检测残留、
  `cleanup-small-disk` 后重建成功（`exit=0`），不再永久卡死。
- **env.sh down 的 sweep**：故意在 `${FORGE_TEST_ROOT}/fault-fs/disktest` 建
  一个 16MB 挂载点、**不手动清理**，直接跑 `env.sh down`——sweep 正确识别
  `.dmg` 镜像、反推挂载点、`hdiutil detach` 成功，`mount | grep forge-test`
  确认无残留，目录也被彻底删除（原来这种情况会让 `rm -rf` 卡在一个还挂着的
  目录上）。
- **barrier 的 testRunId 隔离**：手工造两个独立 testRunId（`t_manual_a`/
  `t_manual_b`），同名 barrier `race-test` 分别 reset，确认落在两个物理隔离的
  目录下；让 A 单独等待（parties=2 但只有 1 个参与者到场）确认**正确超时**而
  不是被 B 的到达信号提前放行；另外单独验证同一 testRunId 内两个参与者正常
  到齐、正确释放，机制本身没被隔离改动破坏。
- **container.sh 数量检查**：正向（1 个匹配容器）流程照旧跑通，负向
  （testRunId 不匹配）照旧被拒绝——这两条 review 确认过是 CLEAN 的，只加了
  minor 的数量诊断，没有回归。

全部改动完成后，用真实 docker 环境完整重跑了一遍 `env.sh up` → 制造 fs/barrier
残留 → container 正负向 → `env.sh down`，确认没有引入新的回归，`down` 后
容器/网络/镜像/挂载点/目录全部零残留。
