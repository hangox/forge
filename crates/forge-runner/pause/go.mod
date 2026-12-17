// 版本下限刻意压低到 Debian bookworm 自带的 `golang-go`（1.19）能满足的程度：
// CI 复用**已验证存在**的 `$MIRROR/rust:1.91-slim-bookworm` 镜像 + apt 装 Go，
// 而不是引入一个我们无法核实是否存在于镜像仓库里的 golang 镜像 tag。
// 这个程序只用了 fmt/os/os-signal/strconv/syscall/time，1.19 足够；
// 冻结在这个下限是刻意的——它不需要新语言特性，换来的是 CI 不依赖新镜像。
module forge-pause

go 1.19
