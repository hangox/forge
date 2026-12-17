# forge-pause

多步 task 计划执行路径的**常驻占位程序**（`docs/design/32` §4.2）。容器 PID1，只做三件事：
撑着容器不退出、回收孤儿进程、收到 TERM 后向容器内广播再退。行为依据与实测数据见 `main.go` 文件头。

## 为什么它自己是一个目录、一门 Go

它**不能**被编进 `forge-runner`：它要能被只读挂进**任意用户镜像**（含 distroless / alpine），
所以必须是**静态**二进制。选 Go 的决定性理由是**能验证**——本机（macOS）用
`CGO_ENABLED=0` 就能交叉编译出 Linux 产物，并真的在容器里当 PID1 验过（僵尸回收差分、
stop 语义、跨步骤存活）。Rust 也能做（要 musl target），但开发机没有 rustup ⇒ 编不出来、
也就无从验证；把"验不了的东西"当"已完成"提交，比多一门语言糟得多。

## 构建

```bash
cd crates/forge-runner/pause
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags="-s -w" -o /tmp/forge-pause-linux-amd64 .
```

CI：`.gitlab-ci.yml` 的 `build-runner-pause`（打 tag 时出两个架构的产物）与
`test-runner-pause`（代码变更时只验能编译 + 仍是静态，防止写坏了要等到发版才发现）。

## 🔴 交付方式（DooD 约束，做错了不会报错）

`-v <源>:<目标>` 的**源路径由宿主 daemon 解析**，不是由运行器容器的文件系统解析。
实测（32 号 §4.3.1 ⑧）：拿一个"只在运行器容器里存在"的路径当源，`docker run`
**不报错**，容器里那个路径变成**空目录**。

⇒ 因此 runner 侧必须把这个二进制写到**同路径挂载可见**的目录（`<workspace_root>/.forge-bin/`
——🔴 **是 workspace_root 本身，不是它的父目录**：`workspace_root` 就是被
`docker run -v {workspace_root}:{workspace_root}` 同路径挂载的那一层，其父目录既不在挂载范围
也没有写权限。2026-09-14 三台 docker runner 实测更正，原写的"父目录"与 `install()` 的旧实现同源、
也同错，生产上表现为 `创建 /srv/.forge-bin 失败: Permission denied`），
**不能**放在 runner 容器自己的文件系统里；并且启动时要跑一次 D2 自检——真起一个用它做
entrypoint 的空容器再删掉，失败就**不宣称** `job.execution-plan.v1`（单发路径照常可用）。
这条自检正是把上面那个"静默变空目录"变成"启动时就响"的东西。

⚠️ runner 侧的 install/自检代码与部署脚本把二进制放到哪，见 `docs/design/32` §七 D2 与
`crates/forge-runner/src/exec/`（实施中）。
