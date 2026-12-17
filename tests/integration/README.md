# forge 集成测试环境（本机 Docker 真实三端环回）

设计蓝本：`docs/testing/04-集成测试.md`（尤其 §一 ~ §五、§十）。这里只写"怎么用"和当前实况，不重复设计意图。

> 🔴 **这套环回环境和 `scenarios/` 下的全部场景不在 CI 上跑**（2026-09-01 核实 `.gitlab-ci.yml`：test stage 只有
> `cargo test` / manager vitest / web build / web Playwright）。**"CI 全绿"不构成任何一条集成/同步场景通过的证据**；
> 它们的运行证据只能是本机手动 `env.sh up` + 跑脚本 + 把原始输出贴进 PR/记录。为什么进不了 CI（DooD 同宿主路径在
> docker executor 下不成立）与出路，见 `docs/testing/21-同步端到端方案.md` §七.2。
> ⚠️ 下面「一句话状态」那段写于 2026-08-18，manager/runner/client 早已不是骨架（见 `compose.yaml` 文件头）——按
> CLAUDE.md「不要用开头快照 + 尾部追记写状态」的纪律，这段本该重写，本次只加这条指路，未重写。

## 一句话状态

**manager / runner / client 三端现在都是真实构建的镜像。**（T6 第 2 步，
2026-08-18）`tests/integration/images/forge-{runner,client,manager}/Dockerfile`
分别用仓库根的 Cargo workspace / manager npm workspace 真实编译，镜像里跑的
是真实产物，不是 alpine/sleep 空壳。但三边目前都还只是"链路通、没有
HTTP/daemon 事件循环"的骨架——manager 有 schema + 状态机模型 + 持久化层，
没有 HTTP 路由；forge-runner/forge-client 是"打印一行、链接 forge-proto
就退出"的骨架。三者跑起来都会退出，所以 compose.yaml 全部用
`entrypoint: [sleep, infinity]` 覆盖镜像默认 ENTRYPOINT 让容器继续保活；
需要时可以手动进容器验证（`docker compose exec runner
/usr/local/bin/forge-runner`、`docker compose exec manager npx tsx ...`）。
`placeholder/*.Dockerfile` 三个占位文件都已废弃不再被引用，仅供应急回退。

manager 的 SQLite 用**持久化文件**（不是 `:memory:`），挂在
`${FORGE_TEST_ROOT}/manager/manager.db`——理由和实测证据见
`images/forge-manager/verify-db-persistence.ts` 头部注释：已经用
`proc restart-same-volume` 真实 `SIGKILL` 重启过 manager 容器，重启后
DB 里的数据还在，证明"manager 重启后从 DB 重建状态"这类测试在这个方案下
是可测的（`:memory:` 会在这一层直接堵死这类场景）。

DooD 挂载、同宿主路径、两张网络分离、testRunId 隔离、两类测试镜像、marker
读写断言、6 类故障注入原语——这些**都是真的、已经真实跑通验证过**，每次接入
新的真实镜像（T6 第 1 步的 runner/client，这次的 manager）都重新完整跑一遍，
没有被破坏。

## 快速开始

```bash
cd tests/integration   # 仓库根即是 forge workspace（Cargo.toml、crates/、manager/ 都在根），不需要再进一层 forge/

# 先为本轮测试保存唯一 runId；不要依赖 .last-run-id 管理并发环境
source ./harness/lib.sh
RUN_ID="$(gen_run_id)"

# 起环境：build 三个占位服务镜像 + docker compose up -d + 构建两个测试镜像
./harness/env.sh up --run-id "${RUN_ID}"
# 或：npm run test:env:up -- --run-id "${RUN_ID}"

# 核心断言：验证 host / runner 容器 / 构建容器三层同宿主路径真的打通
./harness/check-marker.sh --run-id "${RUN_ID}"

# 改完这些脚本之后，跑一次静态检查（shellcheck + SC2250 + 全角标点扫描，见 LINT.md）
./harness/lint.sh
# 提交前建议跑仓库根的总入口（多了全仓 NUL 字节扫描，见 ../../scripts/LINT.md）：
#   scripts/lint.sh

# 拆除：无论测试成功、失败、超时还是中断，都必须执行
./harness/env.sh down --run-id "${RUN_ID}"
```

`up` 会生成一组后台常驻的测试容器；成功返回不代表资源已经清理。默认一轮测试只起一套环境，
不要让多个 Agent、worktree 或测试用例各自重复执行 `up`。需要并行时必须明确写出并行目的，为每套环境
显式使用不同 `runId`，并在结束时逐套执行 `down --run-id`。

每个 `testRunId` 会派生独立的容器名、Compose project、网络名、镜像 tag 和
`/tmp/forge-test/<runId>` 目录。`.last-run-id` 只保存一个 worktree 的最后一次 run；并发或多个 worktree
场景下它会被覆盖，不能依赖不带 `--run-id` 的 `status`/`down` 找全资源。

`up` 中途失败（比如镜像 build 报错）会自动回滚本次创建的容器/网络/目录/状态文件；但测试流程成功后、
测试进程超时或终端中断时不会由 Docker 自动回收，必须显式执行对应的 `down` 并确认零残留核对通过。

## 目录结构

```text
tests/integration/            # 仓库根/tests/integration，不是 forge/tests/integration
├── compose.yaml              # manager/client/runner 三服务 + control/data 两张网络
├── harness/
│   ├── env.sh                 # up / down / status 入口
│   ├── build-images.sh        # 构建 fixture-executor / gradle-executor 两个测试镜像
│   ├── check-marker.sh        # 核心：三层同宿主路径读写断言
│   ├── inject.sh               # 故障注入原语统一入口，见 faults/FAULTS.md
│   ├── lint.sh                 # 一键静态检查（shellcheck + 全角标点扫描），见 LINT.md
│   ├── LINT.md                  # T7：静态检查的现状评估、方法论、踩坑记录
│   └── faults/                 # 6 类故障注入原语（进程/容器生命周期、容器外部干预、
│                                # 网络分区、文件系统、git、时序 barrier），覆盖 F01~F39
│                                # 的注入手段部分；FAULTS.md 有完整对照表和验证记录
├── placeholder/               # 三个占位 Dockerfile，全部已废弃不再引用，
│                                # 仅供应急回退，见各自文件头注释
├── images/
│   ├── fixture-executor/      # 几十 MB 的 alpine 小镜像，PR/smoke 用
│   ├── gradle-executor/       # 真 JDK17 + 真 Gradle wrapper，走真实 ./gradlew
│   ├── forge-runner/          # 真实编译 crates/forge-runner，build context 是仓库根
│   ├── forge-client/          # 真实编译 crates/forge-client，同上
│   └── forge-manager/         # 真实构建 manager/（两阶段），build context 也是仓库根；
│                                # verify-db-persistence.ts 是 DB 持久化验证工具，不打进镜像
├── projects/
│   ├── echo-artifact/         # 同步/文件系统测试用的最小 synthetic project
│   └── gradle-minimal/        # gradle-executor 镜像内置的真实 gradle 工程（gradlew 已 0755）
└── package.json                # npm run test:env:{up,down,status,check-marker}
```

## 已验证的事实（2026-08-18，本机 macOS + OrbStack）

- `env.sh up` / `env.sh down` 全链路跑通，`down` 后容器、网络、镜像、`/tmp/forge-test/<runId>`
  目录**零残留**（用 `docker ps -a` / `docker network ls` / `docker images` 逐一核对过）。
- `check-marker.sh` 六步全部 `OK`：
  1. host 写 marker → runner 容器同路径读到，内容一致；
  2. runner 容器内发起 **真实 DooD**（`docker run` 打给宿主 daemon，不是纯本地文件操作）；
  3. 嵌套的"构建容器"读 host marker、写回新 marker，host 直接可见；
  4. `exec-check.sh`（host 上 `chmod 0755`）经 host → runner 容器 → 构建容器三层 bind mount
     后仍可执行，且 `--user 1000:1000` 能跑起来；
  5. `--user 1000:1000` 的构建容器能在 workspace 里新建文件（对应生产的 B7：workspace 权限）。
- `gradle-executor` 镜像用**真实 `./gradlew forgeFixture --no-daemon`**（不是 `sh gradlew`）
  以 `--user 1000:1000` 跑成功，产出 `build/forge-marker.txt`。
- `fixture-executor` 镜像 **12.7MB**，`gradle-executor` 镜像 ~2.15GB（真 JDK+Gradle，不追求小）。
- **T6（2026-08-18）**：`forge-runner`/`forge-client` 镜像真实编译 `crates/` 下的 Rust
  workspace 通过，数字见下方专门一节；接入 compose.yaml 后重新完整跑过一遍
  `up`/`check-marker.sh`/网络分区原语/`down`，全部依然通过，容器内真实二进制
  也验证过能跑（打印骨架信息后退出，符合当前业务代码只到"链路通"这一步的预期）。

### T6：Rust 构建管道的数字

两阶段构建（先拷 `Cargo.toml`/`Cargo.lock`/`build.rs`/`schema/` + 空壳源码把外部依赖
编译一遍缓存住，再拷真实 `crates/` 源码只重编 workspace 成员本身），builder 用
`rust:1-slim-bookworm`，runtime 用 `debian:bookworm-slim`：

| | forge-runner | forge-client |
|---|---|---|
| 镜像体积 | 446MB（多装了 `docker.io`，DooD 要用） | 151MB |
| 冷构建（拉基础镜像 + 装 apt 包 + 编译全部依赖，首次无任何缓存） | 49.5s | 13.2s（复用了 runner 已拉的 base 镜像层） |
| 改一行代码后的增量构建（依赖层完全命中缓存） | ~9s（其中真实 `cargo build` 约 6.7s） | 同量级，未单独重测 |

判断：**这个速度完全支撑得起后面的集成测试迭代**——个位数到十几秒的增量构建，
比 gradle-executor 那条真实 Gradle 链路（构建期间预热就要几十秒）快得多，不会成为
迭代瓶颈。目前 workspace 很小（只有 `forge-proto` 的 typify/schemars 代码生成
稍微重一点），依赖层缓存命中后重编的主要是 `forge-proto`（因为 touch 策略见下）
+ 目标 crate 本身；等业务逻辑变多、尤其如果引入 `tokio`/`reqwest` 这类重依赖后，
应该重新测一次这两个数字，不能假设现在的结论一直成立。

> 🔴 **2026-09-01 补记：上面这两行数字已经过期，不要再引用。** 那句"如果引入 tokio/reqwest 这类重依赖"
> 的前提早已发生——`crates/forge-client/Cargo.toml` 现在有 `iroh 1.0.3`、`tokio`（full）、`reqwest`、`notify`，
> workspace 早不是"只有 forge-proto 稍重"的形态。这两个数字**没有重测过**。2026-09-01 本机（macOS + OrbStack）
> 实测的只有一个数：**镜像层基本全部缓存命中时，`env.sh up` 全程 35s**（含 compose build + up + fixture/gradle 两个测试镜像；
> runId `t_1788254784_4779`，见 `docs/testing/21` 附录 A）。**冷构建（无缓存）时长仍未知**，不能拿 13.2s / 9s 做任何预算估算。
> 谁下次 `docker compose build --no-cache` 跑通，请把 `time` 结果回填到这里，并把这条补记改成实测。

**目前没有触发 openssl/musl/链接器类问题**——当前依赖（`serde`/`serde_json`/
`anyhow`/`thiserror`/`regress`/`typify`/`schemars`）都是纯 Rust 或已经 vendor 了
C 依赖的成熟 crate，builder 走的是 glibc（`rust:1-slim-bookworm`），没有交叉编译
到 musl，运行时镜像也是 glibc（`debian:bookworm-slim`），两边 libc 一致，没有
"builder 编的 glibc 二进制装进 alpine/musl 跑不了"这类经典坑。**这是"目前没有"，
不是"以后也不会有"**：一旦业务代码引入需要 TLS 的网络库（`reqwest` 默认走
`native-tls`/`openssl`），跨阶段的 libc/openssl 版本匹配就要重新验证，这次的
"零踩坑"不能当作那个场景的保证。

### T6 第 2 步：manager（Node/TS）构建管道的数字

两阶段构建，builder 和 runtime 都用 `node:22-slim`（同 Node 主版本 + 同 glibc，
让 builder 装出来的 `better-sqlite3` 原生模块能跨阶段直接 `COPY`，不用在
runtime 阶段重新 `npm ci`——已实测验证，不是假设）：

| | 数值 |
|---|---|
| 镜像体积 | 519MB（单阶段草稿是 1.05GB，两阶段拆分砍掉了编译工具链 python3/make/g++ 和 npm 内部缓存，约省了一半） |
| 冷构建（`--no-cache`，装 apt 工具链 + `npm ci` 编译 `better-sqlite3` + typecheck + `schema:generate`） | 50.9s |
| 改一行代码的增量构建（依赖层缓存命中） | 7.8s |

跟 forge-runner（446MB/49.5s/9s）同一量级，不会成为迭代瓶颈。**必须装
`python3 make g++`**——`better-sqlite3` 是原生模块走 node-gyp 编译，
`node:22-slim` 默认没有这三样，直接 `npm ci` 会在这步失败
（`Could not find any Python installation to use`）。

**mtime 等价问题：重新用同款手段在两阶段定稿版本上又验证了一遍**（探索阶段
只在单阶段草稿上测过）——故意在 `manager/src/core/model/types.ts` 追加一行
类型错误，重新构建，`tsc` 真实检测到并让构建失败（`error TS2322`，
`exit code: 2`），不是被缓存悄悄放过。结论没变：`manager/tsconfig.json`
没开 `incremental`，`tsc --noEmit` 每次全量类型检查，`npm ci` 按
`package-lock.json` 内容 hash 判定，两层都不依赖 mtime——但这个结论**绑定
在"没开 incremental"这个前提上**，完整推理和失效条件写在
`images/forge-manager/Dockerfile` 的 `npm run build` 前那段注释里。

**DB 方案：持久化文件，不是 `:memory:`。** 挂载在
`${FORGE_TEST_ROOT}/manager/manager.db`，理由和实测证据见
`images/forge-manager/verify-db-persistence.ts`：写一条 `devices` 记录、
用 `proc restart-same-volume` 真实 `SIGKILL` 杀掉 manager 容器再复用同一
volume 重启、重新连接同一个 DB 文件，数据还在。`:memory:` 会让"manager
重启后从 DB 重建 Model"这整类未来必测的场景在环境这一层就测不了——今天
manager 还没有 HTTP 层用不上这个场景，但环境形态一旦定成 `:memory:`，
以后想测这条就要回头重搭，不如现在就按持久化文件的形态搭对。

## 踩过的坑（对下一个改这份脚本的人有用）

1. **gradle-executor 镜像最初以 `--user 1000:1000` 跑不起来**：Dockerfile 预热阶段的
   `RUN ./gradlew --no-daemon help` 默认以 root 执行，把 `$GRADLE_USER_HOME`
   （`/home/gradle/.gradle`）写成了 root 属主。运行期切到 `--user 1000:1000` 后，
   Gradle 想在缓存目录里建 `.lck` 锁文件、想对守护进程注册表目录 `chmod 700`，
   两者都因为不是文件属主而 `Permission denied`——**单纯 `chmod -R a+rwX` 不够**，
   POSIX 语义下非 owner 即便有写权限也无权 `chmod`。最终修法：
   `RUN chown -R gradle:gradle /home/gradle/.gradle /project`（`gradle:8.9-jdk17`
   镜像自带的 `gradle` 用户本身就是 uid/gid 1000，直接复用）。

   **这几乎就是设计文档里 [B7-b](../../deploy/runner/README.md)
   那条 BLOCKER 的镜像内版本。** B7-b 讲的是 runner **运行期**：
   `workspace_root` 下的文件必须 `chown` 成 `workspace_uid/gid = 1000`，
   否则和构建容器的 `--user 1000:1000` 对不上、容器写不进 root 属主的目录。
   我撞上的是同一个错位在**镜像构建期**的另一种形式：`RUN` 指令默认以 root
   执行，预热阶段写出的 `$GRADLE_USER_HOME` 缓存天然是 root 属主，运行期
   一旦按生产要求切到 `--user 1000:1000`，立刻复现 B7-b 描述的那类
   `Permission denied`——**同一个"谁创建、谁运行"的 uid 错位，只是把
   "谁创建"从 runner 进程换成了 `docker build` 的默认 RUN 身份**。也因此
   单纯放宽权限位（`chmod -R a+rwX`）解决不了：POSIX 语义下非 owner 即便
   有写权限也无权再 `chmod`，必须像 B7-b 要求的那样真的 `chown` 成 1000。
   这条留着，将来实现 runner 的 workspace owner 策略（B7-b 的落地代码）时，
   它是"这类问题真实存在、而且换个位置就会再犯一次"的活证据。
2. **macOS 自带 bash 3.2 在 UTF-8 locale 下解析 `$VAR` 紧跟全角标点（如 `）`、`——`）
   有 bug**，会把标点的部分字节吞进变量名，报 `unbound variable`。规避方法：所有
   变量引用一律写 `${VAR}` 加花括号，不要写裸 `$VAR`——这几个脚本里已经统一改过，
   新增代码时继续遵守。
3. **compose project name 必须全小写**：不能用 `date +%Y%m%dT%H%M%SZ`（含大写 T/Z）
   做 testRunId，会被 `docker compose` 直接拒绝。改用纯小写的 `t_<epoch秒>_<hex>`。
4. **（T6）Cargo 依赖层缓存的两阶段 Dockerfile，第一版悄悄编出了一个"假"二进制**：
   先用空壳源码把外部依赖编译一遍缓存住，再 `COPY crates ./crates` 换成真实源码
   重新 `cargo build` ——这是标准套路，但第一版换上真实源码后 `cargo build`
   显示 `Finished ... in 0.02s`，可疑地快。查下来是 BuildKit 的 `COPY` 会保留
   **宿主源文件原始 mtime**（不是设成"现在"，是为了构建可复现），而宿主上
   `main.rs` 真实的 mtime 比空壳阶段 `RUN` 命令执行的时间点更早——Cargo 的
   增量编译按 mtime 判断"源码没变"，于是直接复用了空壳阶段编译出的
   `fn main(){}` 产物。**镜像构建"成功"、容器也能正常跑，但跑的是空壳，
   不是真实业务代码，且没有任何报错**——是用 `grep -a '预期字符串'
   /usr/local/bin/forge-runner` 找不到才揪出来的，不是靠日志觉得可疑。
   修法：`COPY crates ./crates` 之后先
   `find crates -name '*.rs' -exec touch {} +` 再 `cargo build`，强制刷新
   mtime 到构建时刻。**这条对任何用"空壳源码预热依赖 + 真实源码覆盖"这个
   套路做 Rust/Docker 缓存的人都成立，不是这个仓库特有的坑**，且验证一次
   "构建没报错"不等于"产物是对的"——这是本次任务里最值得记住的一条。

   **这条和这份测试环境骨架里另外两次踩坑同属一族**——表面现象是"绿的"
   （构建成功/脚本跑通/退出码 0），真相是错的，且没有任何报错会主动告诉你：

   | 什么时候 | 表面现象 | 真相 |
   |---|---|---|
   | T2 gradle-executor 镜像 | 构建成功 | 运行期 `--user 1000:1000` 写不进 root 属主的 wrapper 缓存 |
   | T3 `common.sh` 路径计算 | 脚本"跑通了"、graceful-stop/start 看着正常 | 少写一级 `..`，`COMPOSE_FILE` 指向不存在的文件（只是恰好之前的操作没触发那条路径） |
   | T6 Rust 镜像 | 构建成功、容器能跑、`exit 0`、零报错 | 二进制是空壳，不是真实业务代码 |
   | T6 第 2 步「零残留」核对 | 每一轮 `env.sh down` 后都汇报"零残留" | `grep '^forge-test/'` 这个过滤器从设计上就没覆盖 compose 自动生成的服务镜像，39 个残留了从 T2 到现在的每一轮，直到换成全量核对才暴露 |

   共同判据（可以直接当 checklist 用）：**这个东西失败时，我看到的现象和
   它成功时有区别吗？** 如果没区别——verify 失败但不知道为什么失败、
   构建"成功"但没人验证过产物内容、脚本"跑通"但从没让它在真实失败路径下
   报过错——那它就没有自证能力，得靠独立于构建/执行系统本身的手段去验证
   （`grep -a` 二进制内容、`docker inspect` 实际状态、故意制造一次真实失败
   看错误信息，而不是只看退出码）。
5. **（T6 第 2 步）"零残留"核对了很多轮，每轮都是真的干净——因为核对用的
   过滤器从设计上就有盲区，不是核对本身松懈了。** `env.sh down` 只做了
   `docker compose down --volumes --remove-orphans`，没有 `--rmi`，
   compose 默认不删 `build:` 出来的服务镜像；每轮核对残留时用的是
   `docker images | grep '^forge-test/'`，这个 pattern 从一开始就只覆盖
   `build-images.sh` 打的 `fixture-executor`/`gradle-executor` 测试镜像，
   从没设计成能匹配 compose 自动生成的 `forge-<runId>-{manager,runner,client}`
   这批。后果：**这条泄漏从 T2 存在到 T6 第 2 步，攒了 39 个残留镜像，
   `docker system df` 显示 88% 磁盘可回收**，而每一轮的"零残留"汇报都是
   在诚实地报告"我核对的那部分确实是空的"——只是核对的范围本身不完整。

   是这次接入 manager 后专门跑了一次**无过滤的全量 `docker images`**（不是
   照旧 grep 一个已知前缀）才暴露出来的。修法两层：`env.sh down` 加
   `--rmi local`（已实测确认只删这个 compose 项目 `build:` 出来、没有
   自定义 `image:` 标签的镜像，不动 `node:22-slim`/`rust:1-slim` 这些
   FROM 来源的上游基础镜像）；更根本的是给 compose.yaml 三个服务的
   `build:` 段都加了 `labels:`（镜像级，不是只加在服务级只应用于容器的
   `labels:`），这样核对可以用 `docker images --filter
   "label=forge.test=true"` 精确过滤，**不用再猜命名前缀**——命名约定是
   人定的、会漏、会过时；label 是构建时机器打上去的，覆盖面和过滤条件
   绑在一起，不会跑偏。

   **这条和上面表格里那几条是同一族问题（表面绿、真相错、没人告诉你），
   只是换了个位置——这次错的不是被测系统，是我自己写的验证工具本身。**
   操作层面的建议：**核对残留时，过滤条件本身要能被验证，定期做一次无
   过滤的全量核对去校准它**——不要一直沿用"上次这么查是对的"这个假设，
   过滤器不会自己告诉你它有盲区。

## 平台限制（如实标注，不是要修的 bug）

`check-marker.sh` 最后一步会打印 `--user 1000:1000` 写出文件在宿主上的 owner，
**但只在 macOS 上记录现象、不做硬断言**——本机实测是 `501:0`（宿主用户 uid，不是
1000），这是 macOS Docker 后端（本机是 OrbStack；Docker Desktop 同理）的 bind mount
文件共享层重映射 uid/gid 的已知行为，`docs/testing/04-集成测试.md` §3.2 对此有
明确的诚实标注："精确 owner 断言仍需 Linux CI 门禁"。如果哪天这条在 macOS 上也开始
断言失败/通过得不一致，先怀疑 OrbStack/Docker Desktop 版本行为变化，而不是怀疑
DooD 路径设计本身。

## 尚未做 / 有意不做

- `manager`/`runner`/`client` 三端虽然已经是真实构建的镜像，但代码本身还只是
  骨架（manager 没有 HTTP 层，`crates/forge-{runner,client}` 只链接
  forge-proto 就退出），**没有**真实的
  register / POST build / SSE / reservation 等业务闭环测试（那些要等 developer
  的代码落地，且是 `05-故障注入测试.md` / `06-端到端与验收.md` 的范畴，不在
  这次任务的验收范围内）。
- `projects/git-history-fixture/`（docs §2.2 提到的第三个 synthetic project）
  暂未创建——当前验收标准只需要能验证三层路径和两类镜像，git 历史相关的同步测试
  等 client 的同步逻辑落地后再补。
- `host-client` / `runner-component` / `control-component` 三个 profile
  （docs §2.1 表格）暂未实现，当前只有默认的 `loopback`（三端都在容器里）。
