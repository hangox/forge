#!/usr/bin/env bash
# 在本地用 **CI 同款镜像**把 `test-client-ui` job 完整跑一遍 —— 让"我验过"变成"你可以自己复跑"。
#
# 为什么需要它：这个 job 是新加的（把前端判据重新接回发布闸门 + dist 新鲜度校验），
# 而 CI 只在 MR / main 上触发 ⇒ 在没有 MR 的分支上它**从没跑过**。
# "我本地跑过了"这句话本身不是证据（本仓库的规矩），所以把过程做成一条可复跑的命令：
#   · 从 `git archive HEAD` 取出**已提交**的树（等价于 CI 的 fresh checkout）
#   · 里面**没有** node_modules（干净环境，验证 `npm ci`）
#   · 在 **CI 同款镜像**里跑 job 的三步
#   · 回到宿主侧检查新鲜度闸门（git 在宿主上更省事，判据与 job 里那步一致）
#
# 🔴 **镜像必须与 `.gitlab-ci.yml` 里 `test-client-ui` 的 `image:` 一致**：
#    CI 用的是 `$MIRROR/node:22`（= `docker.io/library/node:22`，
#    即 Docker Hub 的 **`node:22`（Debian/glibc）** 经内网镜像）。所以这里的默认值是 `node:22`。
#    ⚠️ **不要用 `node:22-alpine`**：那是 musl libc，而 rollup/esbuild 的可选原生依赖会按 libc
#    装成 `@rollup/rollup-linux-*-gnu` 或 `-musl` 两个不同变体 —— 而"dist 是否逐字节一致"
#    正是这个脚本要证的东西。**默认镜像选错，跑绿了也不等于 CI 会绿**（这条是 reviewer 抓的）。
#    实际用的镜像名会打进输出，别让人默默假设。
#
# 🔴 **平台也要钉住**（reviewer 抓的第二条）：脚本原先不指定 `--platform`，在 Apple Silicon 上
#    跑的就是 `linux/arm64`；而 CI 的 runner 大概率是 **amd64** ⇒ "脚本绿 ⇒ CI 绿"这句话在
#    amd64 上从来没被这个脚本验证过。现在默认 `linux/amd64`（QEMU 模拟，慢一些但**与 CI 同架构**），
#    可用 `CI_SIM_PLATFORM` 覆盖。实际平台同样打进输出。
#
# 用法：bash crates/forge-client/ui-app/scripts/verify-ci-job-locally.sh
# 依赖：docker（能跑 node:22 的 linux/amd64；CI 侧的内网镜像本机未必拉得到，内容等价）
#
# 🔴 **本脚本自己踩过一次"假绿"，所以下面的检查一步都不能省**（2026-09-11，自测发现）：
#   第一版没有检查 `docker run` 的退出码、也没检查 `git status` 自己是否成功。
#   实测那次容器里 `tsc -b` 报 TS2688/TS6053 挂了，而脚本**照样打印"闸门结果：✅ 通过"**
#   —— 因为 `git status` 也失败了（stderr 说 not a git repository），失败输出被 `$()` 捕获成
#   空串，而"空"被读成了"无漂移"。**探针失败与真通过同形**，这正是本仓库 §㊺ 那一族。
#   ⇒ 现在：容器退出码非 0 直接中止；`git status` 自身非 0 直接判失败（不当成"无漂移"）；
#     并在闸门通过时把 dist 的逐文件 sha256 打出来（原始事实，不经过判断逻辑）。
#
# 🔴 **写这个脚本时又踩了一次「`$VAR` 后紧跟非 ASCII 标点」**（`$RC）` → bash 把全角括号的
#    首字节吞进变量名，`set -u` 下 abort，于是**想打印的那句解释永远打不出来**、退出码 1 是
#    撞上的而不是那条 `exit 1` 生效）。本仓库此前已有两处同样记录，reviewer 抽查时才把它认出来：
#      crates/forge-runner/deploy-macos-native/start.sh:34
#      crates/forge-runner/catalog-templates/ios.unsigned-device-build.sh:32
#    ⇒ **本仓库所有 shell 脚本的规矩：`$变量` 后面紧跟中文/全角标点时一律写 `${变量}`。**
#    （`ui-app/scripts/` 全目录已自查过一遍，除本处外无同类写法。）
#
# ⚠️ **另有一个环境陷阱值得记**（2026-09-11 实测踩到一次）：脚本刚 `git archive | tar -x`
#    解出几千个文件、紧接着就 `docker run` 时，容器**可能看到不完整的挂载视图**——
#    现象是 `tsc -b` 报「`vite.config.ts` not found」「Cannot find type definition file for 'node'」
#    这类"明明存在的文件说找不到"，而同一次里 `git` 也报 `not a git repository`。
#    那是 Docker Desktop 的宿主机↔VM 文件共享同步滞后，**不是代码问题**：重跑一次即正常。
#    （修好退出码检查之前，这种失败会**静默变成"✅ 通过"**，所以那次才没被立刻发现。）
#
# 🔴 **`SIM_DIR` 默认是 mktemp 出来的唯一目录，不要改回固定路径。** 固定路径实测出过事故
#    （2026-09-11，两人同时跑这个脚本）：两个 `docker run` 往**同一个 bind mount** 写，
#    `rm -rf` 清不干净、`git archive | tar -x` 叠在残留树上 ⇒ 归档树里带着上一轮的
#    `node_modules`，"干净环境"这个前提被破坏。**比撞车更危险的是它当时的形态**：
#    自检那行打印了"有（不该有）"却**没有失败**，脚本照常跑完并给出一份"看起来正常"的结果
#    —— 正是"错了但什么都不响"。现在两处自检都 `exit 1`，显式指定 SIM_DIR 时还会先查有没有
#    别的容器挂着它。
set -x
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
if [ -n "${SIM_DIR:-}" ]; then
  SIM="$SIM_DIR"
  # 显式给了目录：先查有没有别的容器正挂着它（撞车时两边互相写同一份 bind mount，
  # 而结果看起来"正常"）。没有正在跑的容器就直接用。
  held="$(for cid in $(docker ps -q 2>/dev/null); do docker inspect -f '{{range .Mounts}}{{.Source}}
{{end}}' "$cid" 2>/dev/null; done | grep -Fxc "$SIM" || true)"
  if [ "${held:-0}" != "0" ]; then
    echo "🔴 有 ${held} 个正在运行的容器挂着 $SIM —— 可能有人在并发跑同一个 SIM_DIR。先停掉它，或换一个目录。"
    exit 1
  fi
else
  SIM="$(mktemp -d "${TMPDIR:-/tmp}/forge-ci-job-sim.XXXXXX")"
fi
IMAGE="${CI_SIM_IMAGE:-node:22}"
# 🔴 默认钉 linux/amd64：CI 的 runner 大概率是 amd64，而本机（Apple Silicon）不指定就跑 arm64
# ⇒ 那等于**没验过 CI 那一侧**。QEMU 模拟会慢些，但这是"脚本绿=CI绿"成立的前提。
PLATFORM="${CI_SIM_PLATFORM:-linux/amd64}"
DIST_REL="crates/forge-client/ui-app/dist"

# 成功就清掉临时树（mktemp 目录，不清会一直堆在 /var/folders）；
# **失败时保留**——那种时候它是唯一的现场（要能进去翻 dist、翻 node_modules 到底什么样）。
cleanup() {
  rc=$?
  if [ "$rc" -eq 0 ]; then
    rm -rf "$SIM"
  else
    echo "（未清理 ${SIM}：这次没成功，留着你进去翻现场）"
  fi
}
trap cleanup EXIT

rm -rf "$SIM"
mkdir -p "$SIM"
git -C "$REPO" archive HEAD | tar -x -C "$SIM"
cd "$SIM"
git init -q
git add -A
git -c user.email=ci-sim@local -c user.name=ci-sim commit -qm "simulated checkout"

echo "--- 模拟树取自 HEAD ---"
git -C "$REPO" rev-parse HEAD
echo "--- 实际使用的镜像与平台（必须与 .gitlab-ci.yml 的 test-client-ui 同款/同架构）---"
echo "IMAGE=$IMAGE"
echo "PLATFORM=${PLATFORM}（容器里实际架构见下一行；可用 CI_SIM_PLATFORM 覆盖）"
echo "SIM=${SIM}（默认为 mktemp 出来的唯一目录，避免并发跑撞同一个 bind mount）"
# ⚠️ 打印的是**容器里实际看到的**架构，不是宿主缓存的那份镜像的属性 ——
#    `--platform` 会去取 manifest 里对应架构的变体，宿主上 inspect 出来的可能不是跑的那份。
echo "容器内实际架构（uname -m / node process.arch）：$(docker run --rm --platform "$PLATFORM" "$IMAGE" sh -c 'uname -m; node -p process.arch' 2>/dev/null | tr '\n' ' ')"
echo "--- 归档树里的 dist 文件数 / node_modules 是否存在（应为无）---"
DIST_COUNT="$(git ls-files crates/forge-client/ui-app/dist | wc -l | tr -d ' ')"
REPO_DIST_COUNT="$(git -C "$REPO" ls-files crates/forge-client/ui-app/dist | wc -l | tr -d ' ')"
echo "dist 文件数：归档树 $DIST_COUNT / 源仓库 $REPO_DIST_COUNT"
# 🔴 这里原本硬编码「期望 7」，而实际入库文件是 **12**（5 个 woff2 + index.js/css + 5 个顶层文件）
#   ⇒ 那个自检**每次都会命中并 exit 1**（"归档树不对，中止"）。2026-09-12 实测发现。
#   危害不是"多跑一次"：这个脚本是唯一能本地复跑 CI 那个 job 的工具，
#   而它**恒红**⇒ 谁跑谁得到"中止（不要拿这份结果当证据）"，久而久之没人再跑它
#   ——§㊼ 那族：一个已知的红灯会掩盖其它红灯，也会让人放弃这条通路。
#   改成**与源仓库对比**（两边都取自 HEAD）：既不写死数字，又能真的抓到"解包丢文件"。
if [ "$DIST_COUNT" != "$REPO_DIST_COUNT" ]; then
  echo "🔴 归档树里的 dist 文件数是 ${DIST_COUNT}，源仓库是 ${REPO_DIST_COUNT}——归档树不对，中止（不要拿这份结果当证据）。"
  exit 1
fi
# 形状自检：数字对上但少了关键产物（例如只剩字体）也是坏的。
if [ ! -f crates/forge-client/ui-app/dist/index.html ] || [ -z "$(find crates/forge-client/ui-app/dist/assets -name 'index-*.js' -print -quit)" ]; then
  echo "🔴 归档树里的 dist 缺 index.html 或 assets/index-*.js —— 中止。"
  exit 1
fi
if [ -d crates/forge-client/ui-app/node_modules ]; then
  echo "🔴 归档树里出现了 node_modules —— 「干净环境」这个前提已被破坏（多半是 SIM_DIR 被并发复用），中止。"
  exit 1
fi
echo "node_modules: 无（干净环境 ✅）"

# ① job 脚本本体：与 .gitlab-ci.yml 里 test-client-ui 的前四行一致
set +e
docker run --rm --platform "$PLATFORM" -v "$SIM":/app -w /app/crates/forge-client/ui-app "$IMAGE" \
  sh -c "npm ci && npm run build && npm test"
RC=$?
set -e
echo "容器退出码 = $RC"
if [ "$RC" -ne 0 ]; then
  echo "🔴 容器里的 job 失败了（退出码 ${RC}）—— 后面的新鲜度闸门不再有任何意义，就此中止。"
  exit 1
fi

# ② 新鲜度闸门（在宿主侧跑；判据与 job 里那步完全相同）
cd "$SIM"
if ! out=$(git status --porcelain --untracked-files=all -- "$DIST_REL"); then
  echo '🔴 git status 自身失败（不是「没有漂移」，是「查不了」）——闸门无从判定，判失败。'
  exit 1
fi
if [ -n "$out" ]; then
  echo "闸门结果：🔴 会红"
  echo "$out"
  exit 1
fi
echo "闸门结果：✅ 通过（容器里 rebuild 出的 dist 与已提交的逐字节一致）"
echo "--- 原始事实：容器构建后的 dist 逐文件 sha256 ---"
shasum -a 256 "$DIST_REL"/index.html "$DIST_REL"/assets/* 2>/dev/null || find "$DIST_REL" -type f -exec shasum -a 256 {} +
echo "--- 对照：同一个工作区里 git diff --exit-code 的退出码 ---"
# ⚠️ 早先这里写成 `git diff … || true` 再 `echo $?` —— 取到的是 **`true` 的退出码，恒为 0**，
#    也就是说那行"原始事实"不管有没有漂移都打印 0（探针假读数，看起来还很正常）。
#    现在显式捕获它自己的退出码。
set +e
git diff --exit-code -- "$DIST_REL" >/dev/null 2>&1
DIFF_RC=$?
set -e
echo "git diff --exit-code 退出码 = ${DIFF_RC}（0 = 无漂移；常规漂移「删旧文件 + 增新文件」下应为 1）"
echo "--- node_modules 是否被闸门看见（应为 0，即被 gitignore 挡住）---"
git status --porcelain --untracked-files=all -- crates/forge-client/ui-app/ | grep -c node_modules || true
