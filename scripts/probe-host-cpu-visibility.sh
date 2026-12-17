#!/usr/bin/env bash
#
# T0.1 探针（docs/design/33 §五 阶段 0 阻断项）：**容器里读到的 CPU/内存，是宿主的还是它自己的？**
#
# 为什么它是阻断项：阶段 A 的 CPU 利用率主源是 `/proc/stat` 的累计忙碌时间差。如果 runner
# 或构建容器里的 `/proc/stat` 是**被虚拟化/改写过的**（lxcfs、cgroup namespace、私有 proc），
# 那么"满载机器"会被读成"很闲"——**比没有这个功能更糟**（32 号 §5.1 / §5.2）。
#
# ══════════════════════════════════════════════════════════════════════════════
# 【🔴 边界：本地 macOS 上的结果不能外推到生产】
#
#   生产那 5 台是 **裸 Linux 宿主 → 容器**（一层）。
#   本地是 **macOS → Docker Desktop/OrbStack 的 Linux VM → 容器**（两层）。
#
# ⇒ 在 macOS 上跑本脚本，验的是 **VM 内** 的 proc 语义，**不是**生产 Linux 宿主上的语义；
#   连"宿主视角"这一路在 macOS 上都不存在（宿主没有 /proc/stat）。
# ⇒ 本地跑只有一个合法用途：**证明脚本自己跑得通、正对照成立、输出格式可用**（§104）。
#   **不得**从本地结果得出任何关于生产的结论（§74：实验条件与生产条件不同）。
#
# 生产 runner 的实测形态（.claude/skills/forge-deploy/SKILL.md:659-666）：
#   docker run -d --name forge-runner --network host \
#     -v /var/run/docker.sock:/var/run/docker.sock -v /srv/forge:/srv/forge \
#     --user 1000:1000 --group-add 999 ...
#   —— 没有 --pid=host、没有挂宿主 /proc。所以它的 /proc 是 runc 给的视角，不是宿主的。
# ══════════════════════════════════════════════════════════════════════════════
#
# 用法（在**生产 Linux 宿主**上执行；需要能 docker）：
#   bash scripts/probe-host-cpu-visibility.sh                # 静态并排快照
#   bash scripts/probe-host-cpu-visibility.sh --load         # 加有界兄弟负载（推荐，判别力在这里）
#   bash scripts/probe-host-cpu-visibility.sh --allow-non-linux   # 只在 macOS 上做**脚本自检**用
#
# 🔴 `--allow-non-linux` 是给"证明脚本自己跑得通"用的（本地 macOS）。它会让脚本在**没有宿主
#    /proc** 的情况下继续跑容器视角，**产出的任何数字都不能用来回答 T0.1 的问题**。
#
# 可选环境变量：
#   IMAGE=<镜像>       用于起"构建容器"和"兄弟负载容器"（默认取本机第一个镜像，会打印出来）
#   RUNNER_CTR=<名字>  runner 容器名（默认 forge-runner；不存在时该路标"不可用"）
#   LOAD_SECS=12       兄弟负载持续时间；LOAD_CPUS=2 负载核数
#
# 【本脚本的纪律】
#   - 不写 `2>/dev/null`：stderr 一律落文件并在结论旁打印行数（跨机器时工具集逐跳不同，
#     被吞掉的 stderr 往往正是"命令不存在"这类信息）。
#   - 第一条语句是**正对照**，失败即 exit（§104）。
#   - 只读宿主文件、只起有界容器；不 privileged、不用 --pid=host、不改任何生产配置。
#
# ══════════════════════════════════════════════════════════════════════════════
# 【2026-09-10 一轮里踩到的三个 bug——共同形态：数据"看起来只是小一点"】
#
#   1. 负载只吃到 ~1 核：`while [ $(date +%s) -lt $end ]` 每轮 fork `date`
#      （docker stats 实测 102.9%；fork-free 忙循环 ×2 是 199.4%）⇒ 实测/预期 = 0.16。
#   2. 恢复期窗口夹着半段负载：t1 取在负载中途、t2 在负载结束后 3s ⇒ 恢复期被抬高
#      （11.34% vs 空载基线 6.96%）⇒ 信号被压成 2.00pp。
#      修法：`docker wait` 等负载自然结束后**另起一个完整 W 窗口**。
#   3. 🔴 镜像 ENTRYPOINT 吃掉命令：生产 runner 镜像 `ENTRYPOINT ["/usr/local/bin/forge-runner"]`
#      ⇒ `docker run IMAGE cat /proc/stat` 把 `cat` 当参数喂给 runner ⇒ 视角 B 读不到，
#      **而且负载容器根本没跑**（信号 0.14pp —— 会被读成"这台机器信号很弱、存疑"）。
#      修法：所有 docker run 显式 `--entrypoint`，且启动后校验 `State.Running`。
#
#   ⇒ 三个都不是靠"看数据"发现的，是靠**对照物**：[3.2] 幅度核对、exit 码、stderr 行数。
#   ✅ #3 之所以能查清，是因为 forge-runner 自己坚持「未知参数一律拒绝启动，不静默忽略」——
#      同一条纪律，一次挨打（docs/verification/05：一条被静默忽略的 --version 制造了
#      7 小时隧道重连循环），一次救命。**别把这条纪律改回去。**
# ══════════════════════════════════════════════════════════════════════════════

set -uo pipefail   # 刻意不用 -e：探针要跑完所有视角，一条失败不能中断整轮

IMAGE=${IMAGE:-}
RUNNER_CTR=${RUNNER_CTR:-forge-runner}
LOAD_SECS=${LOAD_SECS:-12}
LOAD_CPUS=${LOAD_CPUS:-2}
WITH_LOAD=0
ALLOW_NON_LINUX=0
for arg in "$@"; do
  case "$arg" in
    --load) WITH_LOAD=1 ;;
    --allow-non-linux) ALLOW_NON_LINUX=1 ;;
    *) echo "未知参数: ${arg}（可用: --load --allow-non-linux）" >&2; exit 64 ;;
  esac
done

# 下列变量在「runner 容器不存在」或「宿主不是 Linux」的机器上**不会被赋值**；`set -u` 下
# 引用未定义变量会让脚本直接退出（2026-09-10 在 macOS 自检时踩到，生产上因容器存在而没暴露）。
RC_CPUMAX=""; RC_MEMMAX=""; HOST_MEMTOTAL=""; RC_MEMTOTAL=""

WORK=$(mktemp -d "${TMPDIR:-/tmp}/probe-t01.XXXXXX")
LOAD_NAME="probe-t01-load-$$"
cleanup() {
  docker rm -f "$LOAD_NAME" >/dev/null 2>&1 || true
  # ⚠️ `${WORK}` 的花括号不能省：macOS 自带的 bash 3.2 会把紧跟变量名的非 ASCII 字节
  # 当成标识符的一部分，`$WORK（` 会被解析成未定义变量 `WORK\xef`。
  echo "[清理] 临时目录 ${WORK}（原始输出都留在这里，供事后复核）"
}
trap cleanup EXIT

hr() { printf '\n────────────────────────────────────────────────────────────\n'; }
# 跑一条命令，stderr 落文件（不吞），回显退出码与 stderr 行数——§104 的"原始事实 + 结论"并排
run_capture() { # $1=标签 $2..=命令
  local label=$1; shift
  local out="$WORK/${label}.out" err="$WORK/${label}.err"
  "$@" >"$out" 2>"$err"
  local rc=$?
  printf '[%s] exit=%d stdout=%s行 stderr=%s行\n' "$label" "$rc" "$(wc -l <"$out" | tr -d ' ')" "$(wc -l <"$err" | tr -d ' ')"
  return $rc
}

echo "════ T0.1 探针：容器内 CPU/内存视角 ════"
echo "本机 uname: $(uname -srm)"
echo "时间: $(date -u '+%Y-%m-%dT%H:%M:%SZ')  (UTC)"
echo "工作目录: $WORK"

# ─────────────────────────────────────────────
# 0. 正对照（§104：先证明探针自己合法，再谈被测对象）
# ─────────────────────────────────────────────
hr
echo "【0】正对照——先证明探针自己合法，再谈被测对象"
echo "  PC-1（两平台都必然成立）：docker 可用"
if ! command -v docker >/dev/null 2>"$WORK/pc_docker.err"; then
  echo "🔴 正对照失败：没有 docker（stderr $(wc -l <"$WORK/pc_docker.err" | tr -d ' ') 行）⇒ 起不了兄弟容器，退出"
  exit 2
fi
echo "  ✅ docker 可用：$(docker version --format '{{.Server.Version}}' 2>"$WORK/pc_dockerver.err" || echo '取版本失败，见 stderr')"

echo "  PC-2（平台守卫）：宿主 /proc 可读"
HOST_VIEW_OK=1
if ! ls /proc/self/status >/dev/null 2>"$WORK/pc_proc.err"; then
  HOST_VIEW_OK=0
  echo "  ⚠️ 本机没有 /proc/self/status（stderr $(wc -l <"$WORK/pc_proc.err" | tr -d ' ') 行）⇒ 宿主视角不可用"
  if [ "$ALLOW_NON_LINUX" != "1" ]; then
    echo "🔴 退出：这不是'生产机器不满足条件'，是【探针跑错了地方】——本脚本必须在 Linux 宿主上跑。"
    echo "   若你只想验证脚本自身在非 Linux 上跑得通（不产生任何生产结论），加 --allow-non-linux。"
    exit 2
  fi
  echo "  ⚠️ 已显式 --allow-non-linux：继续跑容器视角，**以下所有数字都不能回答 T0.1 的问题**。"
else
  echo "  ✅ /proc/self/status 可读"
fi

# ─────────────────────────────────────────────
# 1. 环境身份：先说清"这是谁在哪儿"
# ─────────────────────────────────────────────
hr
echo "【1】环境身份"
if [ "$HOST_VIEW_OK" = "1" ]; then
  echo "--- /proc/self/cgroup ---"; cat /proc/self/cgroup 2>&1 | sed 's/^/  /'
  echo "--- /proc/1/cgroup ---";    cat /proc/1/cgroup    2>&1 | sed 's/^/  /'
  echo "--- 本进程 pid namespace（与 PID 1 比对 inode：相同=同一 namespace）---"
  echo "  self: $(readlink /proc/self/ns/pid 2>&1)"
  echo "  pid1: $(readlink /proc/1/ns/pid 2>&1)"
  echo "--- /proc 挂载来源 ---"; grep -E ' /proc ' /proc/mounts 2>&1 | sed 's/^/  /'
  echo "--- cgroup 版本布局 ---"
  if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
    echo "  cgroup v2（/sys/fs/cgroup/cgroup.controllers 存在）"
  else
    echo "  cgroup v1 或未知（无 /sys/fs/cgroup/cgroup.controllers）"
  fi
else
  echo "  ⚠️ 跳过：宿主视角不可用（本机不是 Linux，或没有 /proc）"
fi

# ─────────────────────────────────────────────
# 2. 三个视角的静态并排（原样打印，不做加工）
# ─────────────────────────────────────────────
hr
echo "【2】静态并排：同一个 /proc/stat 与 /proc/meminfo，四个视角各读一遍"
echo
echo "── 视角 A：宿主全局（本脚本直接跑在宿主上）──"
if [ "$HOST_VIEW_OK" = "1" ]; then
  echo "  /proc/stat cpu 行: $(awk '/^cpu /{print; exit}' /proc/stat 2>&1)"
  grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>&1 | sed 's/^/  /'
  HOST_MEMTOTAL=$(awk '/^MemTotal:/{print $2}' /proc/meminfo 2>>"$WORK/memtotal.err")
else
  echo "  ⚠️ 不可用（本机不是 Linux 宿主）——**这正是本地 macOS 跑本脚本的合法用途边界**"
fi

if [ -z "$IMAGE" ]; then
  IMAGE=$(docker images --format '{{.Repository}}:{{.Tag}}' 2>"$WORK/img.err" | grep -v '<none>' | head -1)
  echo
  echo "  [IMAGE 未指定，自动取本机第一个镜像：${IMAGE:-（没取到）}；stderr $(wc -l <"$WORK/img.err" | tr -d ' ') 行]"
fi

echo
echo "── 视角 B：构建容器内（docker run，与生产构建容器同形：--user 1000:1000 --network host）──"
if [ -n "$IMAGE" ]; then
  # 🔴 必须 `--entrypoint`：生产 runner 镜像带 `ENTRYPOINT ["/usr/local/bin/forge-runner"]`，
  # 不覆盖的话 `cat /proc/stat` 会被当成 runner 的参数 ⇒ "未知参数：cat" ⇒ exit=2
  # （2026-09-10 在 runner-linux-2 上实测；同一个坑也让下面的负载容器根本没跑起来）。
  if run_capture build_stat docker run --rm --network host --user 1000:1000 --entrypoint cat "$IMAGE" /proc/stat; then
    echo "  /proc/stat cpu 行: $(awk '/^cpu /{print; exit}' "$WORK/build_stat.out")"
  else
    echo "  ⚠️ 读不到，见 $WORK/build_stat.err"
  fi
  if run_capture build_mem docker run --rm --network host --user 1000:1000 --entrypoint cat "$IMAGE" /proc/meminfo; then
    grep -E '^(MemTotal|MemAvailable):' "$WORK/build_mem.out" | sed 's/^/  /'
  else
    echo "  ⚠️ 读不到，见 $WORK/build_mem.err"
  fi
else
  echo "  ⚠️ 没有可用镜像，跳过视角 B"
fi

echo
echo "── 视角 C：runner 容器内（docker exec ${RUNNER_CTR}）──"
if docker inspect "$RUNNER_CTR" >/dev/null 2>"$WORK/rc.err"; then
  echo "  /proc/stat cpu 行: $(docker exec "$RUNNER_CTR" awk '/^cpu /{print; exit}' /proc/stat 2>&1)"
  docker exec "$RUNNER_CTR" grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>&1 | sed 's/^/  /'
  RC_MEMTOTAL=$(docker exec "$RUNNER_CTR" awk '/^MemTotal:/{print $2}' /proc/meminfo 2>>"$WORK/rc_memtotal.err")
else
  echo "  ⚠️ 容器 $RUNNER_CTR 不存在（stderr $(wc -l <"$WORK/rc.err" | tr -d ' ') 行）——本地 macOS 上属于预期"
fi

echo
echo "── 视角 D：runner 容器**自身 cgroup** 的累计用量（这就是"改读自身 cgroup"那个变异体会读的东西）──"
if docker inspect "$RUNNER_CTR" >/dev/null 2>&1; then
  echo "  --- v2: /sys/fs/cgroup/cpu.stat ---"
  docker exec "$RUNNER_CTR" cat /sys/fs/cgroup/cpu.stat 2>&1 | sed 's/^/    /'
  echo "  --- v2: /sys/fs/cgroup/cpu.max ---"
  RC_CPUMAX=$(docker exec "$RUNNER_CTR" cat /sys/fs/cgroup/cpu.max 2>>"$WORK/rc_cpumax.err" | tr -d '\n')
  echo "    ${RC_CPUMAX:-（读不到，stderr $(wc -l <"$WORK/rc_cpumax.err" | tr -d ' ') 行）}"
  echo "  --- v2: /sys/fs/cgroup/memory.current | memory.max ---"
  docker exec "$RUNNER_CTR" sh -c 'cat /sys/fs/cgroup/memory.current /sys/fs/cgroup/memory.max' 2>>"$WORK/rc_mem.err" | sed 's/^/    /'
  RC_MEMMAX=$(docker exec "$RUNNER_CTR" cat /sys/fs/cgroup/memory.max 2>>"$WORK/rc_memmax.err" | tr -d '\n')
  echo "  --- 容器内 /proc 挂载来源（说明『为什么』，不只是『是不是』）---"
  docker exec "$RUNNER_CTR" grep -E ' /proc ' /proc/mounts 2>>"$WORK/rc_procmount.err" | sed 's/^/    /'
  echo "  --- v1 兜底（若上面是空的）: cpuacct.usage / cpu.cfs_quota_us ---"
  docker exec "$RUNNER_CTR" sh -c 'cat /sys/fs/cgroup/cpuacct/cpuacct.usage /sys/fs/cgroup/cpu/cpu.cfs_quota_us 2>&1' | sed 's/^/    /'
else
  echo "  ⚠️ 跳过（容器不存在）"
fi

# ─────────────────────────────────────────────
# 3. 有界兄弟负载：静态数值相近不构成证明，必须看**响应**
# ─────────────────────────────────────────────
if [ "$WITH_LOAD" = "1" ] && [ -n "$IMAGE" ]; then
  hr
  echo "【3】有界兄弟负载（$LOAD_CPUS 核 × ${LOAD_SECS}s，容器名 ${LOAD_NAME}）"
  echo "  判据：宿主 /proc/stat 与构建容器 /proc/stat **都必须明显上抬**；"
  echo "        runner 自身 cgroup 的增量应远小于它们（它没干这活）——若三者一起涨，说明读的是同一份宿主计数。"

  # 🔴 一律 `%.0f` 而不是 `%d`：Ubuntu 的 awk 是 **mawk**，它的 `%d` 在 2^31 处**饱和**
  # （实测：真实值 18516347744 被打印成 2147483647）。2026-09-09 在 runner-linux-1 上真实踩到。
  #
  # ⚠️ **要记的不是「下次用 %.0f」，而是这个 bug 有两种运气、只有一种会被发现**：
  #     饱和后差值 = 0   ⇒ 打印 n/a            ← 看得见，于是去查了（这次是这一种）
  #     饱和后差值 ≠ 0   ⇒ 打印一个正常的百分比 ← **看不见，会直接写进判定**
  #   ⇒ 它的**正常形态是一个可信的错误数字**，不是一片空白。所以看到本段有数字时，
  #     先问一句「这个数字是量出来的，还是饱和/溢出之后剩下来的」。
  #   ⇒ 本地 macOS 的 awk 不复现（§104：我写的命令在我设想的那套工具上是对的，生产是 mawk）。
  cpu_busy() { # stdin: /proc/stat 全文；stdout: 忙碌 jiffies（user+nice+system+irq+softirq+steal）
    awk '/^cpu /{printf "%.0f", $2+$3+$4+$7+$8+$9; exit}'
  }
  cpu_total() { awk '/^cpu /{printf "%.0f", $2+$3+$4+$5+$6+$7+$8+$9; exit}'; }

  read_host()    { [ "$HOST_VIEW_OK" = "1" ] && cat /proc/stat; }
  read_build()   { docker run --rm --network host --user 1000:1000 --entrypoint cat "$IMAGE" /proc/stat 2>>"$WORK/read_build.err" || true; }
  read_runner()  { docker exec "$RUNNER_CTR" cat /proc/stat 2>>"$WORK/read_runner.err" || true; }
  read_rcgroup() { docker exec "$RUNNER_CTR" sh -c 'cat /sys/fs/cgroup/cpu.stat 2>/dev/null || cat /sys/fs/cgroup/cpuacct/cpuacct.usage 2>/dev/null' 2>>"$WORK/read_rcgroup.err" || true; }
  cgroup_usec()  { awk '/^usage_usec/{printf "%.0f", $2}' <<<"$1"; }

  pct() { # $1=busy0 $2=total0 $3=busy1 $4=total1 → 窗口内忙碌百分比（两位小数）
    awk -v b0="$1" -v t0="$2" -v b1="$3" -v t1="$4" 'BEGIN{d=t1-t0; if(d<=0){print "n/a"}else{printf "%.2f", 100*(b1-b0)/d}}'
  }
  absdiff() { awk -v a="$1" -v b="$2" 'BEGIN{if(a=="n/a"||b=="n/a"||a==""||b==""){print "n/a"}else{d=a-b; if(d<0)d=-d; printf "%.2f", d}}'; }
  minus()   { awk -v a="$1" -v b="$2" 'BEGIN{if(a=="n/a"||b=="n/a"||a==""||b==""){print "n/a"}else{printf "%.2f", a-b}}'; }
  snr()     { awk -v x="$1" -v n="$2" 'BEGIN{if(x=="n/a"||n=="n/a"){print "n/a"}else if(n==0){print "inf"}else{printf "%.1f", x/n}}'; }

  W=$(( LOAD_SECS / 2 ))   # 基线/负载/恢复三段**同一个窗口长度**，否则不可比

  # ── 3.0 空载基线：同样长度的两个窗口，不加任何负载 ──
  # 没有这一步，「三行同动」在一台基线本来就抖的机器上会**假阳**：三行都在噪声里一起晃，
  # 看起来完全像同动（team-lead 2026-09-10 顶回来的那半）。
  echo
  echo "  [3.0] 空载基线对照（三个 ${W}s 窗口，不加负载）"
  bh0=$(read_host); bb0=$(read_build); br0=$(read_runner)
  sleep "$W"
  bh1=$(read_host); bb1=$(read_build); br1=$(read_runner)
  sleep "$W"
  bh2=$(read_host); bb2=$(read_build); br2=$(read_runner)
  sleep "$W"
  bh3=$(read_host); bb3=$(read_build); br3=$(read_runner)
  base_h1=$(pct "$(cpu_busy <<<"$bh0")" "$(cpu_total <<<"$bh0")" "$(cpu_busy <<<"$bh1")" "$(cpu_total <<<"$bh1")")
  base_h2=$(pct "$(cpu_busy <<<"$bh1")" "$(cpu_total <<<"$bh1")" "$(cpu_busy <<<"$bh2")" "$(cpu_total <<<"$bh2")")
  noise_h=$(absdiff "$base_h1" "$base_h2")
  base_b1=$(pct "$(cpu_busy <<<"$bb0")" "$(cpu_total <<<"$bb0")" "$(cpu_busy <<<"$bb1")" "$(cpu_total <<<"$bb1")")
  base_b2=$(pct "$(cpu_busy <<<"$bb1")" "$(cpu_total <<<"$bb1")" "$(cpu_busy <<<"$bb2")" "$(cpu_total <<<"$bb2")")
  noise_b=$(absdiff "$base_b1" "$base_b2")
  base_r1=$(pct "$(cpu_busy <<<"$br0")" "$(cpu_total <<<"$br0")" "$(cpu_busy <<<"$br1")" "$(cpu_total <<<"$br1")")
  base_r2=$(pct "$(cpu_busy <<<"$br1")" "$(cpu_total <<<"$br1")" "$(cpu_busy <<<"$br2")" "$(cpu_total <<<"$br2")")
  noise_r=$(absdiff "$base_r1" "$base_r2")
  # 第 3 个窗口（只加不改：上面 w1/w2 与"波动"的算法一个字没动）
  base_h3=$(pct "$(cpu_busy <<<"$bh2")" "$(cpu_total <<<"$bh2")" "$(cpu_busy <<<"$bh3")" "$(cpu_total <<<"$bh3")")
  base_b3=$(pct "$(cpu_busy <<<"$bb2")" "$(cpu_total <<<"$bb2")" "$(cpu_busy <<<"$bb3")" "$(cpu_total <<<"$bb3")")
  base_r3=$(pct "$(cpu_busy <<<"$br2")" "$(cpu_total <<<"$br2")" "$(cpu_busy <<<"$br3")" "$(cpu_total <<<"$br3")")
  printf '    宿主:      窗口1=%s%% 窗口2=%s%% 窗口3=%s%%  波动=%s pp\n' "$base_h1" "$base_h2" "$base_h3" "$noise_h"
  printf '    构建容器:  窗口1=%s%% 窗口2=%s%% 窗口3=%s%%  波动=%s pp\n' "$base_b1" "$base_b2" "$base_b3" "$noise_b"
  printf '    runner:    窗口1=%s%% 窗口2=%s%% 窗口3=%s%%  波动=%s pp\n' "$base_r1" "$base_r2" "$base_r3" "$noise_r"
  # 🔴 极差里混着【趋势】与【噪声】——team-lead 2026-09-10 从内存那轮得出：单调上升不是噪声。
  # runner-linux-3 的 3.89–4.09pp 至今不知道是哪种。字段名与内存探针**逐字一致**（横向可 diff）。
  detrended_range() { printf '%s\n' "$@" | awk '{a[NR]=$1} END{n=NR; if(n<2){print 0; exit} s=(a[n]-a[1])/(n-1); for(i=1;i<=n;i++) r[i]=a[i]-(a[1]+s*(i-1)); mn=r[1]; mx=r[1]; for(i=1;i<=n;i++){ if(r[i]<mn) mn=r[i]; if(r[i]>mx) mx=r[i] } printf "%.2f", mx-mn}'; }
  trend_slope() { printf '%s\n' "$@" | awk '{a[NR]=$1} END{n=NR; if(n<2){print "0.00"; exit} printf "%.2f", (a[n]-a[1])/(n-1)}'; }
  printf '    ⇒ 极差（含趋势）：宿主 %s pp / 构建容器 %s pp / runner %s pp\n' \
    "$(printf '%s\n' "$base_h1" "$base_h2" "$base_h3" | awk '{a[NR]=$1} END{mn=a[1];mx=a[1]; for(i=1;i<=NR;i++){if(a[i]<mn)mn=a[i]; if(a[i]>mx)mx=a[i]} printf "%.2f", mx-mn}')" \
    "$(printf '%s\n' "$base_b1" "$base_b2" "$base_b3" | awk '{a[NR]=$1} END{mn=a[1];mx=a[1]; for(i=1;i<=NR;i++){if(a[i]<mn)mn=a[i]; if(a[i]>mx)mx=a[i]} printf "%.2f", mx-mn}')" \
    "$(printf '%s\n' "$base_r1" "$base_r2" "$base_r3" | awk '{a[NR]=$1} END{mn=a[1];mx=a[1]; for(i=1;i<=NR;i++){if(a[i]<mn)mn=a[i]; if(a[i]>mx)mx=a[i]} printf "%.2f", mx-mn}')"
  printf '    ⇒ 去趋势残差（**真 σ**）：宿主 %s pp / 构建容器 %s pp / runner %s pp\n' \
    "$(detrended_range "$base_h1" "$base_h2" "$base_h3")" "$(detrended_range "$base_b1" "$base_b2" "$base_b3")" "$(detrended_range "$base_r1" "$base_r2" "$base_r3")"
  printf '    ⇒ 趋势斜率 = 宿主 %s pp/窗口 / 构建容器 %s / runner %s\n' \
    "$(trend_slope "$base_h1" "$base_h2" "$base_h3")" "$(trend_slope "$base_b1" "$base_b2" "$base_b3")" "$(trend_slope "$base_r1" "$base_r2" "$base_r3")"

  # ── 3.1 负载期 / 恢复期 ──
  h0=$(read_host); b0=$(read_build); r0=$(read_runner); c0=$(read_rcgroup)
  # ⚠️ 负载命令必须**真的**跑满 LOAD_CPUS 核：`while [ $(date +%s) -lt $end ]; do :; done`
  # 每次迭代都 fork `date`，实测只吃 ~1 核（docker stats 102.9%），而 `--cpus 2` 下
  # fork-free 忙循环 × 2 实测 199.4%。负载没跑满会让 [3.2] 的幅度核对判"不可信"——
  # 2026-09-10 在 runner-linux-1 上就是这样被 [3.2] 抓出来的（实测/预期 = 0.16）。
  docker run -d --name "$LOAD_NAME" --cpus "$LOAD_CPUS" --network host --entrypoint sh "$IMAGE" \
    -c "end=\$((\$(date +%s)+$LOAD_SECS)); i=0; while [ \$i -lt $LOAD_CPUS ]; do (while :; do :; done) & i=\$((i+1)); done; while [ \"\$(date +%s)\" -lt \"\$end\" ]; do sleep 1; done" \
    >"$WORK/load.out" 2>"$WORK/load.err"
  echo
  echo "  [3.1] 负载期（${LOAD_CPUS} 核 × ${LOAD_SECS}s）"
  echo "  负载容器已启动（stdout $(wc -l <"$WORK/load.out" | tr -d ' ') 行 / stderr $(wc -l <"$WORK/load.err" | tr -d ' ') 行）"
  # 🔴 启动 ≠ 在跑：镜像的 ENTRYPOINT/缺 sh 都能让容器**立刻退出**，而 `docker run -d` 照样
  # 返回 0、stdout 一行（容器 id）。不校验的话，负载静默不生效，而数据看起来只是"信号很小"
  # ——2026-09-10 在 runner-linux-2 上正是这样（信号 0.14pp，靠 [3.2] 幅度核对才发现）。
  sleep 1
  if [ "$(docker inspect -f '{{.State.Running}}' "$LOAD_NAME" 2>>"$WORK/loadstate.err")" != "true" ]; then
    echo "  🔴 负载容器**没有在跑**（exit=$(docker inspect -f '{{.State.ExitCode}}' "$LOAD_NAME" 2>>"$WORK/loadstate.err")）⇒ 本轮负载期数据无效："
    docker logs "$LOAD_NAME" 2>>"$WORK/loadlogs.err" | sed 's/^/      /'
  else
    echo "  ✅ 负载容器在跑（State.Running=true）"
  fi
  sleep "$W"
  h1=$(read_host); b1=$(read_build); r1=$(read_runner); c1=$(read_rcgroup)
  # 等负载**自然结束**，然后**另起一个完整的 W 窗口**做恢复期——
  # 否则恢复期窗口里夹着半段负载，"没回落"会被读成"信号很小"（2026-09-10 实测踩到）。
  docker wait "$LOAD_NAME" >"$WORK/loadwait.out" 2>"$WORK/loadwait.err" || true
  h2=$(read_host); b2=$(read_build); r2=$(read_runner); c2=$(read_rcgroup)
  sleep "$W"
  h3=$(read_host); b3=$(read_build); r3=$(read_runner)

  load_h=$(pct "$(cpu_busy <<<"$h0")" "$(cpu_total <<<"$h0")" "$(cpu_busy <<<"$h1")" "$(cpu_total <<<"$h1")")
  recov_h=$(pct "$(cpu_busy <<<"$h2")" "$(cpu_total <<<"$h2")" "$(cpu_busy <<<"$h3")" "$(cpu_total <<<"$h3")")
  load_b=$(pct "$(cpu_busy <<<"$b0")" "$(cpu_total <<<"$b0")" "$(cpu_busy <<<"$b1")" "$(cpu_total <<<"$b1")")
  recov_b=$(pct "$(cpu_busy <<<"$b2")" "$(cpu_total <<<"$b2")" "$(cpu_busy <<<"$b3")" "$(cpu_total <<<"$b3")")
  load_r=$(pct "$(cpu_busy <<<"$r0")" "$(cpu_total <<<"$r0")" "$(cpu_busy <<<"$r1")" "$(cpu_total <<<"$r1")")
  recov_r=$(pct "$(cpu_busy <<<"$r2")" "$(cpu_total <<<"$r2")" "$(cpu_busy <<<"$r3")" "$(cpu_total <<<"$r3")")

  echo
  printf '  %-22s %-10s %-10s %-10s %-10s %-8s\n' "视角" "负载期" "恢复期" "信号" "基线波动" "信噪比"
  for v in host build runner; do
    case "$v" in
      host)   vname="宿主 /proc/stat";       L="$load_h"; R="$recov_h"; N="$noise_h" ;;
      build)  vname="构建容器 /proc/stat";   L="$load_b"; R="$recov_b"; N="$noise_b" ;;
      runner) vname="runner 容器 /proc/stat"; L="$load_r"; R="$recov_r"; N="$noise_r" ;;
    esac
    sig=$(minus "$L" "$R")
    printf '  %-22s %-10s %-10s %-10s %-10s %-8s\n' "$vname" "${L}%" "${R}%" "$sig" "$N" "$(snr "$sig" "$N")"
  done
  echo "  （信噪比 = 信号 ÷ 基线波动；**≤ 5 ⇒ 信噪比不足，「三行同动」不成立**）"

  # ── 3.1.1 事后校验（与内存版同名同位置）：恢复期应回到基线附近 ──
  # ⚠️ 只打印、**不 gate**（"只加不改"）：它的判据是 |恢复期 − 基线末窗| ≤ 真 σ，而真 σ 需要
  # 3 个基线窗口才不退化。gl1/gl2 的历史数据只有 2 窗 ⇒ 对它们这条会是退化判据，不应据此翻案。
  # 🔴 是否让它 gate 判定，需要 team-lead 定（它会同时影响 gl1/gl2 的历史结论）。
  echo
  echo "  [3.1.1] 事后校验（恢复期 vs 基线，只打印、不 gate）"
  post() { awk -v r="$1" -v b="$2" 'BEGIN{if(r=="n/a"||b=="n/a"){print "n/a"; exit} d=r-b; if(d<0)d=-d; printf "%.2f", d}'; }
  sig_h_true=$(detrended_range "$base_h1" "$base_h2" "$base_h3")
  sig_b_true=$(detrended_range "$base_b1" "$base_b2" "$base_b3")
  sig_r_true=$(detrended_range "$base_r1" "$base_r2" "$base_r3")
  printf '    |恢复期 − 基线末窗|：宿主 %s pp（真 σ=%s）/ 构建容器 %s pp（真 σ=%s）/ runner %s pp（真 σ=%s）\n' \
    "$(post "$recov_h" "$base_h3")" "$sig_h_true" "$(post "$recov_b" "$base_b3")" "$sig_b_true" "$(post "$recov_r" "$base_r3")" "$sig_r_true"

  # ── 3.2 幅度核对：预期抬升 vs 实测抬升 ──
  CORES=$(nproc 2>>"$WORK/nproc.err" || true)
  if [ -n "$CORES" ]; then
    expected=$(awk -v c="$CORES" -v l="$LOAD_CPUS" 'BEGIN{printf "%.2f", 100*l/c}')
    ratio=$(awk -v e="$expected" -v s="$load_h" -v r="$recov_h" 'BEGIN{if(e<=0){print "n/a"}else{printf "%.2f", (s-r)/e}}')
    echo
    echo "  [3.2] 幅度核对：核数 nproc = ${CORES}，${LOAD_CPUS} 核满载预期抬升 = ${expected} pp"
    echo "        实测抬升（宿主 负载期−恢复期）= $(minus "$load_h" "$recov_h") pp；实测/预期 = ${ratio}"
    echo "        ⚠️ 比值 < 1/3 ⇒ 负载没跑满或窗口没对齐，**本次判定不可信**；比值 ≈ 1 ⇒ 负载与窗口都对上。"
  else
    echo
    echo "  [3.2] 取不到 nproc（stderr $(wc -l <"$WORK/nproc.err" | tr -d ' ') 行）⇒ 无法做幅度核对"
  fi

  # ── 3.3 限额维度（与「读的是谁的计数」是两个独立维度）──
  echo
  echo "  [3.3] 限额维度：cpu.max = ${RC_CPUMAX:-未取到}    memory.max = ${RC_MEMMAX:-未取到}"
  echo "        两者为 max ⇒ 本容器无配额/无上限 ⇒ 容器视角与宿主视角的『总量』本来就相同；"
  echo "        有限额的机器上同一份代码读到的是配额 —— **那台必须单独判，这台不能外推**。"
  echo
  echo "  [3.3.1] 内存分母候选（team-lead 2026-09-10：分子分母必须同源，混源一律 failed）"
  echo "        宿主 MemTotal   = ${HOST_MEMTOTAL:-未取到} kB"
  echo "        容器内 MemTotal = ${RC_MEMTOTAL:-未取到} kB"
  if [ "${RC_MEMMAX}" = "max" ]; then
    echo "        ⇒ 无限额：分母应取**宿主** MemTotal = ${HOST_MEMTOTAL:-未取到} kB（容器里看到的也正是它）"
  elif [ -n "${RC_MEMMAX}" ]; then
    echo "        ⇒ 有限额：分母应取**限额值** ${RC_MEMMAX}（⚠️ 与宿主 ${HOST_MEMTOTAL:-未取到} kB 不同 ⇒ 混源风险）"
  else
    echo "        ⇒ memory.max 读不到：分母来源**无法判定**（不要猜）"
  fi
  echo "        ⚠️ 分母错时**光看百分比看不出来**（分子宿主/分母限额=750% 一眼假，"
  echo "           但分子限额/分母宿主=6.25% 是完全合法的数）⇒ 必须把两个候选分母并排才有对照物。"

  # ── 3.4 自身 cgroup 对照：**不需要注入负载就能判**，在忙机器上比 [3.0]/[3.1] 更耐噪声 ──
  # team-lead 2026-09-10 提出（runner-linux-3 上它是唯一站得住的判据）：runner 容器自己几乎没干活，
  # 却报出很高的忙碌度 ⇒ 它读的不是自身 cgroup。前提：容器 cgroupns 必须是 private。
  echo
  # 与前三条**互补**：忙机器上它强、前两条被噪声淹（runner-linux-3 实测信噪比 0.7–1.2，只有它定论）；
  # 闲机器上前两条强、它弱。⇒ 四条都留着，不是"留最强的那条"。
  echo "  [3.4] 自身 cgroup 对照（不依赖注入负载；忙机器强 / 闲机器弱，与前三条互补）"
  CGROUPNS=$(docker inspect -f '{{.HostConfig.CgroupnsMode}}' "$RUNNER_CTR" 2>>"$WORK/cgroupns.err")
  echo "        前提：cgroupns = ${CGROUPNS:-未取到}"
  if [ "$CGROUPNS" != "private" ]; then
    echo "        🔴 本条【不适用】：cgroupns != private ⇒ 容器内看到的是宿主的账（cpu.stat/memory.current"
    echo "           会变成宿主的），比值必然塌到 ~1 ⇒ 判成 Plan B 是**假红**。**故意不输出比值**，"
    echo "           免得那个数字被读成结论（§㊺：探针拿错对象时输出依然好看）。"
  elif [ -n "$c1" ] && [ -n "$c0" ]; then
    own_usec=$(awk -v a="$(cgroup_usec "$c0")" -v b="$(cgroup_usec "$c1")" 'BEGIN{if(a==""||b==""){print "n/a"}else{printf "%.0f", b-a}}')
    echo "        自身 cgroup 增量（负载期）= ${own_usec} usec"
    if [ "$own_usec" != "n/a" ]; then
      own_pct=$(awk -v u="$own_usec" -v w="$W" 'BEGIN{printf "%.4f", (u/1000000.0)/w*100}')
      echo "        ⇒ 折合单核占用 = ${own_pct}%（${W}s 窗口）；同时上报值 = ${load_r}%（runner 容器视角）"
      awk -v rep="$load_r" -v own="$own_pct" -v hostp="$load_h" 'BEGIN{
        if(own+0<=0){print "        比值 = inf ⇒ 自身 cgroup 几乎为零 ⇒ 读的不是自身 cgroup"; exit}
        r=rep/own;
        printf "        比值 = %.0f 倍（上报 %.2f%% ÷ 自身 %.4f%%）\n", r, rep, own;
        if(hostp+0 < 1.0){
          print "        🔴 宿主侧负载 < 1% ⇒ 本条【判别力不足，不适用】：比值小可能只是宿主本来就闲，";
          print "           既不能读成 Plan A，也不得读成 Plan B。";
        } else if(r>=100){
          print "        ⇒ 比值 ≥ 100 ⇒ 读的**不是**自身 cgroup（Plan A 方向）";
        } else if(r<=10){
          print "        🔴 比值 ≤ 10 ⇒ 读的**可能**就是自身 cgroup（Plan B 方向），必须单独核";
        } else {
          print "        🔴 10 < 比值 < 100 ⇒ 灰区，本条【不适用】，不得当结论（看 [3.0]/[3.1]）";
        }
      }'
      echo "        阈值来源（不是普适常数）：实测 runner-linux-1 注入负载时 13.09%/0.0248% = 528；"
      echo "          同一台**不注入**（恢复期）1.40%/0.0248% = 57，掉一个数量级；"
      echo "          极闲机器 + 不注入可塌到个位数 ⇒ **判别力是「宿主侧负载」的函数**。"
      echo "          ⇒ 本判据在【配合注入负载】时总是有效（注入的 2 核不在 runner 容器里 ⇒ 分子涨分母不涨）。"
    fi
  else
    echo "        跳过（runner 容器不存在或读不到 cgroup）"
  fi
  echo
  echo "  ⚠️ 判定留给读的人：脚本只打印原始百分比，**不自动下结论**——"
  echo "     '都涨' 与 '只有宿主涨' 指向完全不同的 Plan A/Plan B 分支（32 号 §5.2）。"
else
  hr
  echo "【3】跳过有界兄弟负载（未传 --load 或没有镜像）"
  echo "  ⚠️ **静态数值相近不构成证明**：没有这一步，本探针的判别力为零。"
fi

# ─────────────────────────────────────────────
# 4. 结论区：原始事实与结论分开写
# ─────────────────────────────────────────────
hr
echo "【4】本脚本**没有**回答的问题（避免把'跑完了'读成'验过了'）"
cat <<'EOF'
  - 宿主 /proc/stat 是否被 lxcfs / 私有 proc 改写（要拿 A 与 B 的**响应**比对，不是比静态值）
  - 热插拔 / 计数回退（CPU 计数倒退）——需要长窗口观测，本轮不做
  - macOS 上的对应口径（那是 T0.2，另一台机器、另一套接口）
  - 容器自身 cgroup 能否作为备选源（32 号 §5.2 的 Plan B 选项）
  ⚠️ 若本脚本在 macOS 上运行：以上**一条都不能下结论**，本地只证明了"脚本自己跑得通"。
EOF
echo
echo "原始输出全部留在: $WORK"
