#!/usr/bin/env bash
#
# T0.1 **内存版**（docs/design/32 §5.3）：容器里读到的 `MemAvailable`，是宿主的还是它自己的？
#
# 为什么必须单独做：CPU 是【速率量】，`[3.0]` 的负载对照能判；内存是【存量】，
# 而**只有 `MemTotal` 是静态的**——`MemAvailable` 会动，**没有任何静态办法能判它的视角**。
# 分母（MemTotal）的视角由 CPU 版探针的 `[3.3.1]` 判定；**分子（MemAvailable）的视角只能用
# 响应实验**：在有界分配期间，看两侧各降多少。
#
# ══════════════════════════════════════════════════════════════════════════════
# 【本脚本与 CPU 版的三个不同】
#   1. **分配量由噪声决定，不拍数字**（team-lead 2026-09-10）：先测 MemAvailable 的基线极差 σ，
#      分配量必须 ≥ 10σ 才跑，否则**直接拒绝**——不是"跑完再看信噪比"，是"信噪比不够就不跑"。
#      ⚠️ 注意 σ 必须是**内存自己的**：拿 CPU 的基线波动当对照物是量纲错配（我犯过）。
#   2. **`--shm-size` 必须显式给**：这个默认值**随环境变，而且变了不会响**——
#      ```
#      本机 macOS/OrbStack          实测 7.8 G   （team-lead 2026-09-10 实测）
#      Docker 官方文档的默认        64 m        （引用，非本机实测）
#      runner-linux-1 (docker 27.3.1)  实测 64.0 M  ← 生产上就是会炸的那个值
#      ```
#      ⇒ 在 runner-linux-1 那种 64M 默认下，`dd` 2 GiB 会 "No space left on device" 而容器立刻退出
#      （会被 State.Running 校验拦住，但白跑一轮生产机器）。
#      ⚠️ 显式设置的理由**不依赖知道默认值是多少**：它把"取决于那台机器怎么配的"变成
#      "取决于我写了什么"。（这一格最早是我按记忆写成"默认 64MB"、被 team-lead 更正后才实测的。）
#   3. **swap 要打印**：tmpfs 页可被换出 ⇒ "驻留"的分配可能被换出 ⇒ `MemAvailable` 回升
#      ⇒ 降幅变小，而现象与"视角不同"同形。10 秒热页被换出概率很低，但**这是前提，不是默认**。
#
# 【安全边界】分配量 ≤ 4 GiB 硬上限；`--memory` 自带上限；限时 + `--rm` + State.Running 校验。
#   🔴 不许在**没有余量**的机器上跑（如 32 G 且正在跑别人构建的 runner-linux-3：4 G 是 12.5%，
#      而 Android 构建峰值 20 GB+ ⇒ 会把别人推进 swap/OOM）。判据：打扰的量级按对别人的影响算。
# ══════════════════════════════════════════════════════════════════════════════
#
# 用法（在生产 Linux 宿主上）：
#   bash scripts/probe-host-memory-visibility.sh
# 可选环境变量：
#   IMAGE=<镜像>       默认取本机第一个（会打印出来）
#   RUNNER_CTR=<名字>  runner 容器名（默认 forge-runner）
#   HOLD_SECS=10       持有时长
#   FORCE_ALLOC_MIB=<n> 强制分配量（**只用于验证噪声守卫的拒绝分支**，见文末自检说明）
#   MEMINFO_PATH=<路径> 宿主 /proc/meminfo 的替代路径（**只用于本地自检**：macOS 没有 /proc，
#                      指向一个合成文件即可验证脚本逻辑；生产上不要设它）

set -uo pipefail

IMAGE=${IMAGE:-}
RUNNER_CTR=${RUNNER_CTR:-forge-runner}
HOLD_SECS=${HOLD_SECS:-10}
FORCE_ALLOC_MIB=${FORCE_ALLOC_MIB:-}
NOISE_SAMPLES=5          # 基线采样次数（≥5，取极差）
NOISE_INTERVAL=2         # 采样间隔秒
NOISE_MULT=10            # 分配量必须 ≥ NOISE_MULT × σ
MIN_ALLOC_MIB=2048       # 起始分配量 2 GiB
MAX_ALLOC_MIB=4096       # 硬上限 4 GiB

RC_MEMMAX=""; RC_MEMTOTAL=""
MEMINFO_PATH=${MEMINFO_PATH:-/proc/meminfo}

WORK=$(mktemp -d "${TMPDIR:-/tmp}/probe-mem.XXXXXX")
HOLD_NAME="probe-mem-hold-$$"
cleanup() {
  docker rm -f "$HOLD_NAME" >/dev/null 2>&1 || true
  echo "[清理] 临时目录 ${WORK}（原始输出都留在这里，供事后复核）"
}
trap cleanup EXIT

hr() { printf '\n────────────────────────────────────────────────────────────\n'; }

echo "════ T0.1 内存探针：容器内 MemAvailable 的视角 ════"
echo "本机 uname: $(uname -srm)"
echo "时间: $(date -u '+%Y-%m-%dT%H:%M:%SZ')  (UTC)"
echo "工作目录: $WORK"

# ─────────────────────────────────────────────
# 0. 正对照（§104）
# ─────────────────────────────────────────────
hr
echo "【0】正对照"
if ! ls "$MEMINFO_PATH" >/dev/null 2>"$WORK/pc.err"; then
  echo "🔴 正对照失败：读不到 ${MEMINFO_PATH}（stderr $(wc -l <"$WORK/pc.err" | tr -d ' ') 行）"
  echo "   ⇒ 这是【探针跑错了地方】（非 Linux 宿主），不是"被测机器不满足条件"。退出。"
  exit 2
fi
echo "  ✅ $MEMINFO_PATH 可读${MEMINFO_PATH:+$([ "$MEMINFO_PATH" != "/proc/meminfo" ] && echo "（⚠️ 非生产路径：仅本地自检用）")}"
if ! command -v docker >/dev/null 2>"$WORK/pcd.err"; then
  echo "🔴 正对照失败：没有 docker（stderr $(wc -l <"$WORK/pcd.err" | tr -d ' ') 行）⇒ 退出"
  exit 2
fi
echo "  ✅ docker 可用：$(docker version --format '{{.Server.Version}}' 2>"$WORK/pcdv.err" || echo '取版本失败')"

# ─────────────────────────────────────────────
# 1. 环境身份 + swap（swap 是"驻留"能否成立的前提）
# ─────────────────────────────────────────────
hr
echo "【1】环境与前提"
if [ -z "$IMAGE" ]; then
  IMAGE=$(docker images --format '{{.Repository}}:{{.Tag}}' 2>"$WORK/img.err" | grep -v '<none>' | head -1)
  echo "  [IMAGE 自动取：${IMAGE:-（没取到）}；stderr $(wc -l <"$WORK/img.err" | tr -d ' ') 行]"
fi
grep -E '^(MemTotal|MemAvailable|SwapTotal|SwapFree):' "$MEMINFO_PATH" 2>>"$WORK/mem.err" | sed 's/^/  /'
SWAP_TOTAL=$(awk '/^SwapTotal:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
SWAP_FREE=$(awk '/^SwapFree:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
echo "  ⚠️ swap 前提：tmpfs 页可被换出 ⇒ 分配若被换出，MemAvailable 会回升，现象与"视角不同"同形"
if [ -n "$SWAP_TOTAL" ] && [ "$SWAP_TOTAL" != "0" ]; then
  echo "  ⚠️ 本机 swap 非零（Total=${SWAP_TOTAL} kB / Free=${SWAP_FREE} kB）⇒ 结论须连同这一行读"
else
  echo "  ✅ 本机 SwapTotal=0 ⇒ 不存在换出这条干扰路径"
fi
if docker inspect "$RUNNER_CTR" >/dev/null 2>"$WORK/rc.err"; then
  RC_MEMTOTAL=$(docker exec "$RUNNER_CTR" awk '/^MemTotal:/{print $2}' /proc/meminfo 2>>"$WORK/rcmem.err")
  RC_MEMMAX=$(docker exec "$RUNNER_CTR" cat /sys/fs/cgroup/memory.max 2>>"$WORK/rcmax.err" | tr -d '\n')
  echo "  runner 容器内 MemTotal = ${RC_MEMTOTAL:-未取到} kB；memory.max = ${RC_MEMMAX:-未取到}"
else
  echo "  ⚠️ runner 容器 $RUNNER_CTR 不存在（stderr $(wc -l <"$WORK/rc.err" | tr -d ' ') 行）⇒ 只测宿主侧"
fi

# ─────────────────────────────────────────────
# 2. 基线噪声 σ（**内存自己的**，不是 CPU 的）
# ─────────────────────────────────────────────
hr
echo "【2】基线噪声（${NOISE_SAMPLES} 次 × ${NOISE_INTERVAL}s，取极差）"
host_samples=(); rc_samples=()
for i in $(seq 1 "$NOISE_SAMPLES"); do
  h=$(awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
  host_samples+=("$h")
  if [ -n "$RC_MEMTOTAL" ]; then
    r=$(docker exec "$RUNNER_CTR" awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/rcmem.err")
    rc_samples+=("$r")
  fi
  echo "    #$i 宿主 MemAvailable = ${h} kB${r:+   runner 容器内 = ${r} kB}"
  [ "$i" -lt "$NOISE_SAMPLES" ] && sleep "$NOISE_INTERVAL"
done
range_of() { printf '%s\n' "$@" | awk 'NR==1{mn=$1;mx=$1} {if($1<mn)mn=$1; if($1>mx)mx=$1} END{printf "%.0f", mx-mn}'; }
# 🔴 极差里混了两种东西：**趋势**（单调）与**噪声**（无向）。2026-09-10 team-lead 从 runner-linux-1 的
# 5 个原始点算出来：那台的"σ=184 MiB"几乎全是趋势（首末差 183 MiB、斜率 +22.9 MiB/s），
# 去趋势后的残差才是真噪声。**把趋势当噪声 ⇒ σ 被高估 ⇒ 守卫过严、降幅被系统性低估。**
# 注意：残差必须先存数组再求极差——单行 `for(...){r=...; if(r<mn)mn=r}` 在 macOS 的 awk 上
# 求不出极差（实测常量序列会返回 a[1]），分成两个循环才对。
detrended_range() { printf '%s\n' "$@" | awk '{a[NR]=$1} END{n=NR; if(n<2){print 0; exit} s=(a[n]-a[1])/(n-1); for(i=1;i<=n;i++) r[i]=a[i]-(a[1]+s*(i-1)); mn=r[1]; mx=r[1]; for(i=1;i<=n;i++){ if(r[i]<mn) mn=r[i]; if(r[i]>mx) mx=r[i] } printf "%.0f", mx-mn}'; }
slope_of() { printf '%s\n' "$@" | awk '{a[NR]=$1} END{n=NR; if(n<2){print 0; exit} printf "%.1f", (a[n]-a[1])/(n-1)/1024*2}'; }   # MiB/s（相邻点间隔 2s）
SIGMA_HOST=$(range_of "${host_samples[@]}")
SIGMA_RC=0
[ "${#rc_samples[@]}" -gt 0 ] && SIGMA_RC=$(range_of "${rc_samples[@]}")
SIGMA_RAW=$(( SIGMA_HOST > SIGMA_RC ? SIGMA_HOST : SIGMA_RC ))
TRUE_H=$(detrended_range "${host_samples[@]}")
TRUE_RC=0
[ "${#rc_samples[@]}" -gt 0 ] && TRUE_RC=$(detrended_range "${rc_samples[@]}")
SIGMA=$(( TRUE_H > TRUE_RC ? TRUE_H : TRUE_RC ))
echo "  ⇒ 极差（含趋势）：宿主 ${SIGMA_HOST} kB / runner ${SIGMA_RC} kB"
echo "  ⇒ 去趋势残差（**真 σ**）：宿主 ${TRUE_H} kB / runner ${TRUE_RC} kB ⇒ 取 σ = ${SIGMA} kB"
echo "  ⇒ 趋势斜率 = $(slope_of "${host_samples[@]}") MiB/s（单调 ⇒ 它不是噪声，见 [6] 的说明）"

# ─────────────────────────────────────────────
# 3. 事前守卫：噪声不够小就**不跑**
# ─────────────────────────────────────────────
hr
echo "【3】事前守卫（分配量必须 ≥ ${NOISE_MULT}σ，否则拒绝执行——不是"跑完再看信噪比"）"
REQUIRED_MIB=$(( SIGMA * NOISE_MULT / 1024 ))
echo "  σ × ${NOISE_MULT} = ${REQUIRED_MIB} MiB"
ALLOC_MIB=""
if [ -n "$FORCE_ALLOC_MIB" ]; then
  ALLOC_MIB=$FORCE_ALLOC_MIB
  echo "  [FORCE_ALLOC_MIB=${FORCE_ALLOC_MIB} —— 仅用于验证拒绝分支]"
elif [ "$MIN_ALLOC_MIB" -ge "$REQUIRED_MIB" ]; then
  ALLOC_MIB=$MIN_ALLOC_MIB
elif [ "$MAX_ALLOC_MIB" -ge "$REQUIRED_MIB" ]; then
  ALLOC_MIB=$MAX_ALLOC_MIB
fi
if [ -z "$ALLOC_MIB" ] || [ "$ALLOC_MIB" -lt "$REQUIRED_MIB" ]; then
  echo "  🔴 拒绝执行：本机基线噪声过大（σ=${SIGMA} kB ⇒ 需要 ≥ ${REQUIRED_MIB} MiB，"
  echo "     而硬上限是 ${MAX_ALLOC_MIB} MiB）⇒ **本机不做分配**。"
  echo "     ⇒ 这不是"没测出差异"，是"这台机器上这个实验的信噪比不成立"。"
  echo "     ⇒ 该机器的 memory_scope 应保持 unsupported。"
  exit 3
fi
echo "  ✅ 采用分配量 = ${ALLOC_MIB} MiB（≥ 10σ）"

# ─────────────────────────────────────────────
# 4. 有界分配（独立 sibling 容器；显式 --shm-size）
# ─────────────────────────────────────────────
hr
echo "【4】有界分配（${ALLOC_MIB} MiB 写 /dev/shm，持 ${HOLD_SECS}s，容器名 ${HOLD_NAME}）"
SHM_MIB=$(( ALLOC_MIB + 512 ))
MEM_LIMIT_MIB=$(( ALLOC_MIB + 1024 ))
docker run -d --rm --name "$HOLD_NAME" --memory="${MEM_LIMIT_MIB}m" --shm-size="${SHM_MIB}m" \
  --network host --entrypoint sh "$IMAGE" \
  -c "dd if=/dev/zero of=/dev/shm/hold bs=1M count=${ALLOC_MIB} status=none; sleep ${HOLD_SECS}" \
  >"$WORK/hold.out" 2>"$WORK/hold.err"
sleep 2
if [ "$(docker inspect -f '{{.State.Running}}' "$HOLD_NAME" 2>>"$WORK/holdstate.err")" != "true" ]; then
  echo "  🔴 分配容器没有在跑（exit=$(docker inspect -f '{{.State.ExitCode}}' "$HOLD_NAME" 2>>"$WORK/holdstate.err")）⇒ 本轮无效："
  docker logs "$HOLD_NAME" 2>>"$WORK/holdlogs.err" | sed 's/^/      /'
  exit 4
fi
echo "  ✅ 分配容器在跑"
# 正对照：**分配真的发生了吗**（否则数据看起来只是"没降多少"——与 2026-09-10 那三个 bug 同形）
HOLD_USED=$(docker exec "$HOLD_NAME" cat /sys/fs/cgroup/memory.current 2>>"$WORK/holdmem.err")
echo "  分配容器 memory.current = ${HOLD_USED:-未取到} bytes（期望 ≈ $(( ALLOC_MIB * 1024 * 1024 ))）"
if [ -n "$HOLD_USED" ]; then
  DEV=$(awk -v u="$HOLD_USED" -v a="$(( ALLOC_MIB * 1024 * 1024 ))" 'BEGIN{d=(u-a)/a; if(d<0)d=-d; printf "%.3f", d}')
  if awk -v d="$DEV" 'BEGIN{exit !(d>0.2)}'; then
    echo "  🔴 分配偏差 ${DEV} > 20% ⇒ **分配未生效，本轮数据无效**（不进入判定）"
    exit 4
  fi
  echo "  ✅ 分配已生效（偏差 ${DEV} ≤ 20%）"
fi

# ─────────────────────────────────────────────
# 5. 持有期 / 释放后 采样
# ─────────────────────────────────────────────
hr
echo "【5】响应采样"
h_during=$(awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
# swap 假说的**排除探针**：若分配被换出，SwapFree 应下降 ~缺口大小；不降 ⇒ 排除该假说。
SWAP_FREE_DURING=$(awk '/^SwapFree:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
r_during=""
[ -n "$RC_MEMTOTAL" ] && r_during=$(docker exec "$RUNNER_CTR" awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/rcmem.err")
# 🔴 基线取**末点**（最接近分配时刻），不是首点：基线在单调上升时，首点会把趋势算进降幅里
# （runner-linux-1 实测：首点基线 ⇒ 降幅 1894 MiB / 缺口 −154 MiB；末点基线 ⇒ 2077 MiB / +29 MiB）。
N_H=${#host_samples[@]}
h_before=${host_samples[$((N_H-1))]}
r_before=""
[ "${#rc_samples[@]}" -gt 0 ] && r_before=${rc_samples[$((${#rc_samples[@]}-1))]}
echo "  基线取点：第 ${N_H} 点（末点，最接近分配时刻）——首点基线会额外带上 ${SIGMA_RAW} kB 的趋势"
echo "  分配中：宿主 MemAvailable = ${h_during} kB${r_during:+   runner 容器内 = ${r_during} kB}"
docker wait "$HOLD_NAME" >"$WORK/holdwait.out" 2>"$WORK/holdwait.err" || true
sleep 2
h_after=$(awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/mem.err")
r_after=""
[ -n "$RC_MEMTOTAL" ] && r_after=$(docker exec "$RUNNER_CTR" awk '/^MemAvailable:/{print $2}' "$MEMINFO_PATH" 2>>"$WORK/rcmem.err")
echo "  释放后：宿主 MemAvailable = ${h_after} kB${r_after:+   runner 容器内 = ${r_after} kB}"

# ─────────────────────────────────────────────
# 6. 判定（原始事实与结论并排；不自动下结论的那部分照旧留给读的人）
# ─────────────────────────────────────────────
hr
echo "【6】降幅对照（原始事实）"
drop_mib() { awk -v a="$1" -v b="$2" 'BEGIN{if(a==""||b==""){print "n/a"}else{printf "%.0f", (a-b)/1024}}'; }
DH=$(drop_mib "$h_before" "$h_during")
DR=$(drop_mib "$r_before" "$r_during")
printf '  %-24s %s MiB\n' "宿主降幅" "$DH"
printf '  %-24s %s MiB\n' "runner 容器内降幅" "$DR"
printf '  %-24s %s MiB\n' "本次分配量" "$ALLOC_MIB"
echo "  回落核对：宿主 ${h_during} → ${h_after} kB"
echo "  swap 假说排除：分配中 SwapFree = ${SWAP_FREE_DURING:-未取到} kB（基线 ${SWAP_FREE:-未取到} kB）"
echo "    ⇒ 若换出假说成立，SwapFree 应下降 ~缺口；不降 ⇒ 排除（判据用数据，不用解释）"

# ── 事后校验 σ：事前守卫在 σ=0 时恒真（「分配量 ≥ 0」），而 σ=0 有两种成因、输出相同：
#    ① 真的很稳 ② 噪声的时间尺度长于 8s 采样窗口（闲机器的 MemAvailable 可能几分钟不动）
#    用「释放后的基线」当第二段基线来补这一格（§105：采样能证明"波动出现过"，证不了"没有波动"）。
SUSPECT=0
SIGMA_MIB=$(( SIGMA / 1024 ))
EFF_SIGMA_MIB=$SIGMA_MIB
DRIFT_MIB=$(awk -v a="$h_before" -v b="$h_after" 'BEGIN{if(a==""||b==""){print "n/a"}else{d=(a-b)/1024; if(d<0)d=-d; printf "%.0f", d}}')
if [ "$DRIFT_MIB" != "n/a" ] && [ "$DRIFT_MIB" -gt "$EFF_SIGMA_MIB" ]; then
  EFF_SIGMA_MIB=$DRIFT_MIB
  echo "  🔴 事后校验：|释放后基线 − 初始基线| = ${DRIFT_MIB} MiB > σ(${SIGMA_MIB} MiB)"
  echo "     ⇒ **σ 被低估**（噪声的时间尺度长于采样窗口，事前守卫看不见这一格）"
  echo "     ⇒ 以 ${EFF_SIGMA_MIB} MiB 重算 10σ = $(( EFF_SIGMA_MIB * 10 )) MiB"
  if [ "$ALLOC_MIB" -lt $(( EFF_SIGMA_MIB * 10 )) ]; then
    SUSPECT=1
    echo "     🔴 分配量 ${ALLOC_MIB} MiB 已不够 ⇒ **本轮判定标「存疑」，不出结论**"
  fi
else
  echo "  ✅ 事后校验：|释放后基线 − 初始基线| = ${DRIFT_MIB} MiB ≤ σ(${SIGMA_MIB} MiB) ⇒ σ 的估计成立"
fi

# ── 容差与三分支：`≈` 必须给一个数，否则"2.0 GiB vs 1.9 GiB 算不算同源"没有答案。
TOL_MIB=$(awk -v s="$EFF_SIGMA_MIB" -v a="$ALLOC_MIB" 'BEGIN{t=3*s; p=a*0.1; if(p>t)t=p; printf "%.0f", t}')
LO_MIB=$(( ALLOC_MIB - TOL_MIB )); HI_MIB=$(( ALLOC_MIB + TOL_MIB ))
echo "  容差 = max(3σ, 分配量×10%) = ${TOL_MIB} MiB ⇒ 合格区间 [${LO_MIB}, ${HI_MIB}] MiB"
in_range() { awk -v d="$1" -v a="$ALLOC_MIB" -v t="$TOL_MIB" 'BEGIN{if(d=="n/a"){exit 1} dd=d-a; if(dd<0)dd=-dd; exit !(dd<=t)}'; }
HOK=0; ROK=0
in_range "$DH" && HOK=1
in_range "$DR" && ROK=1

# ── 第五条判据：**「两侧都在区间内」≠「两侧相同」**（team-lead 2026-09-10）──
# 容差区间是相对【分配量】的，不是相对【两侧之差】的 ⇒ 一个 1850、一个 2250（差 400 MiB）
# 两侧都在区间内、会被判成同源，而那是"部分同源/两侧读不同账"的形态。
# ⇒ 这条才是"同源"的直接度量。§㊸ 自查：上面那条判据**一个"两侧差 400 MiB"的实现也能通过**。
DIFF_MIB=$(awk -v a="$DH" -v b="$DR" 'BEGIN{if(a=="n/a"||b=="n/a"){print "n/a"}else{d=a-b; if(d<0)d=-d; printf "%.0f", d}}')
DIFF_TOL_MIB=$(awk -v s="$EFF_SIGMA_MIB" -v a="$ALLOC_MIB" 'BEGIN{t=a*0.02; if(s>t)t=s; printf "%.0f", t}')
DIFF_OK=1
echo
echo "  两侧一致性：|宿主降幅 − 容器内降幅| = ${DIFF_MIB} MiB；判据 ≤ max(σ, 分配量×2%) = ${DIFF_TOL_MIB} MiB"
if [ "$DIFF_MIB" != "n/a" ]; then
  awk -v d="$DIFF_MIB" -v t="$DIFF_TOL_MIB" -v s="$EFF_SIGMA_MIB" 'BEGIN{
    if(s>0) printf "  差/σ = %.2f\n", d/s; else print "  差/σ = n/a（σ=0）";
    if(d>t) print "  🔴 两侧响应不一致（差 > 容差）⇒ **不判同源**，本轮存疑";
    else print "  ✅ 两侧响应一致";
  }'
  awk -v d="$DIFF_MIB" -v t="$DIFF_TOL_MIB" 'BEGIN{exit !(d>t)}' && DIFF_OK=0
fi

echo
echo "  三分支判定（**第三种必须独立**——「两侧都没降」若被归进"只有一侧降"的反面，会被读成 Plan A）："
if [ "$SUSPECT" = "1" ]; then
  echo "  🔴 存疑：σ 事后校验不过 ⇒ 本轮**不出结论**"
elif [ "$DIFF_OK" = "0" ]; then
  echo "  🔴 存疑：两侧降幅之差超过容差 ⇒ **不判同源**（"都在区间内"不等于"两者相同"）"
elif [ "$ROK" = "0" ] && [ "$DR" = "n/a" ]; then
  echo "  ⚠️ 只测到宿主侧（runner 容器不可用）⇒ **无法判同源**，本轮不出结论"
elif [ "$HOK" = "1" ] && [ "$ROK" = "1" ]; then
  echo "  ⇒ 两侧都在区间内 ⇒ **同源（Plan A 方向）**"
elif [ "$HOK" = "1" ] || [ "$ROK" = "1" ]; then
  echo "  ⇒ 只有一侧在区间内 ⇒ **视角不同（Plan B 方向）**"
else
  echo "  🔴 两侧都**不**在区间内 ⇒ **数据异常，不判定**"
  echo "     例：两侧都没降 ⇒ 可能这个内核的 MemAvailable 不把 tmpfs 算进去"
  echo "     ⇒ 那是**探针假设不成立**，不是被测对象的属性（§㉺）"
fi
echo "  ⚠️ 本轮 swap：Total=${SWAP_TOTAL:-?} kB / Free=${SWAP_FREE:-?} kB —— 若分配被换出，降幅会偏小而现象同形"

hr
echo "【7】本脚本**没有**回答的"
cat <<'EOF'
  - macOS 侧的对应口径（那需要另一套接口，且 `memory_pressure` 的语义与 Linux 不同）
  - 长时程换出行为（10s 热页不足以覆盖）
  - `MemTotal` 的视角（那是 CPU 版探针的 [3.3.1]）
EOF
echo
echo "原始输出全部留在: $WORK"
