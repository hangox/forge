// forge-pause —— 多步 task 计划执行路径的常驻占位程序（`docs/design/32` §4.2）。
//
// 作为容器 PID1 的最小占位程序，只做三件事：
//
//  1. 让容器在**两步之间**保持运行（等价于 k8s 的 pause 容器）——一个 job 一个常驻容器、
//     步骤用 `docker exec` 逐个执行，所以两步之间必须有个东西撑着容器不退出；
//  2. 作为 PID1 **收养并回收**被 reparent 过来的孤儿进程。这条不是洁癖，是量出来的：
//     32 号 §4.3.1 ⑦ 的差分实测（同一镜像、同一 payload，只变 PID1）显示，
//     PID1 用 `sleep` 这类不 reap 的进程时 6 个孤儿留下 **6 个僵尸**，而自带回收是 **0 个**。
//     而且“能撑住容器”的常见写法（`sleep` / `tail -f /dev/null`）**恰好就是**会攒僵尸的那一类；
//  3. 收到 SIGTERM/SIGINT 时向容器内**全部**进程广播 SIGTERM，再给一段有界宽限后退出。
//     32 号 §4.3.1 ⑥ 实测：`docker stop` 只对 **PID1** 发信号，容器里的后台进程
//     **全程收不到任何信号**（实测 0 次），而且 PID1 一退出容器立刻被拆、后台进程零宽限被带走。
//     ⇒ “给后台进程正常退出的机会”这件事只能由 PID1 自己做，docker 的 `-t 10` 不会替你做。
//
// # 为什么是 Go
//
// 需要的是一个**静态**二进制：它要能只读挂进**任意**用户镜像（含 distroless / alpine 这类
// 没有 glibc 的），所以不能依赖镜像里的动态库。Go 用 `CGO_ENABLED=0` 交叉编译出的就是静态
// 二进制，且**本机（macOS）就能编出 Linux 产物并真的在容器里验过**——这一点是选型的决定因素，
// 不是“更优雅”。（Rust 也能做，但要 musl target；本机无 rustup，编不出、也就验不了。）
//
// # 交叉编译
//
//	CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags="-s -w" -o forge-pause-linux-amd64 .
//	CGO_ENABLED=0 GOOS=linux GOARCH=arm64 go build -trimpath -ldflags="-s -w" -o forge-pause-linux-arm64 .
//
// 只依赖 Linux 系统调用，不读镜像里的任何文件 ⇒ 可以只读挂进任意镜像。
package main

import (
	"fmt"
	"os"
	"os/signal"
	"strconv"
	"syscall"
	"time"
)

const defaultGraceSeconds = 9

// 解析停止宽限。默认刻意**小于** docker stop 的默认 `-t 10`：
// 让本进程自己走完宽限、以 0 退出，而不是被 docker 的计时器 SIGKILL 掉。
// 这样 `Exited (0)` / `Exited (137)` 才能表达"宽限内退干净"与"被强杀"两种事实。
func resolveGrace() time.Duration {
	raw := os.Getenv("FORGE_PAUSE_GRACE_SECONDS")
	if raw == "" {
		return defaultGraceSeconds * time.Second
	}
	n, err := strconv.Atoi(raw)
	if err != nil || n < 0 {
		fmt.Fprintf(os.Stderr, "[forge-pause] FORGE_PAUSE_GRACE_SECONDS=%q 不是合法非负整数，用默认值 %ds\n", raw, defaultGraceSeconds)
		return defaultGraceSeconds * time.Second
	}
	return time.Duration(n) * time.Second
}

// 回收孤儿。作为 PID1，被 reparent 的进程都以本进程为父；不回收就变成僵尸。
func reapLoop(ch chan os.Signal) {
	for range ch {
		for {
			var ws syscall.WaitStatus
			pid, err := syscall.Wait4(-1, &ws, syscall.WNOHANG, nil)
			if pid <= 0 || err != nil {
				break
			}
		}
	}
}

func main() {
	grace := resolveGrace()
	fmt.Fprintf(os.Stderr, "[forge-pause] pid=%d 启动，停止宽限=%s\n", os.Getpid(), grace)

	chld := make(chan os.Signal, 32)
	signal.Notify(chld, syscall.SIGCHLD)
	go reapLoop(chld)

	stop := make(chan os.Signal, 4)
	signal.Notify(stop, syscall.SIGTERM, syscall.SIGINT)
	for sig := range stop {
		fmt.Fprintf(os.Stderr, "[forge-pause] 收到 %v：向容器内全部进程广播 SIGTERM，宽限 %s\n", sig, grace)
		// pid=-1：PID 命名空间内除自己以外的全部进程（PID1 被内核排除，不会自杀）。
		if err := syscall.Kill(-1, syscall.SIGTERM); err != nil {
			fmt.Fprintf(os.Stderr, "[forge-pause] 广播 SIGTERM 失败: %v\n", err)
		}
		time.Sleep(grace)
		fmt.Fprintf(os.Stderr, "[forge-pause] 宽限结束，退出；未退出的进程由命名空间销毁带走\n")
		os.Exit(0)
	}
}
