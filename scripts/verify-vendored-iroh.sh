#!/usr/bin/env bash
#
# 校验 third_party/iroh-1.0.3-multihome/ 没有相对「上游 iroh 1.0.3 + 我们的补丁」漂移。
#
# ── 为什么存在（2026-09-07，grbs iroh-multihome 第 3 步，用户拍板） ─────────────
# 多 home relay 能力需要一个打了补丁的 iroh，team-lead 决定把它 vendor 进本仓库
# （third_party/iroh-1.0.3-multihome/，workspace Cargo.toml 用 [patch.crates-io] 指过去），
# 不放个人 gitea——理由是「拔掉它，这个项目还能构建吗」这条红线：生产二进制的构建不该
# 依赖一台别人访问不到的私人服务器。
#
# 但 vendor 进仓库天然有一个「错了但什么都不响」的缺口：`experiments/patches/
# iroh-1.0.3-multihome.patch` 是人类可读的真相源（"我们到底改了 iroh 什么"），
# 而 third_party/ 里的实际文件是构建真正吃的东西——**两者不一致时，没有任何编译器/
# 类型系统会报错**（third_party/ 的内容才是真正被编译的，patch 文件只是一份文档）。
#
# ── 三步各自独立打印，不要只打一句"✅通过/❌失败" ────────────────────────────
# 2026-09-07 隔壁会话指出的真实风险：这个脚本**依赖网络**（要下载上游 tarball）——
# 受限环境里网络请求本身可能失败，而"网络失败"和"内容真的不一致"这两种红**长得
# 一模一样**（都是脚本 exit 非零），如果只打一句笼统的失败信息，没人能一眼分清是
# "环境问题，重试/检查网络"还是"真的有人改坏了 third_party/，需要认真看"。
# ⇒ 固定动作：① 下载 ② apply patch ③ diff 逐一打印各自的原始事实（字节数/hunk 数/
# 差异行数），不是只打结论——本仓库自己的纪律：任何"结果是 0"的探针要同时打印
# "我扫了多少个"，避免"一次下载失败也能给出好看的绿/一眼分不清是哪步红"这类假象。
#
# 离线可验的部分：tarball 的真实性用 sha256（硬编码在下面，来自 2026-09-07 实测核对，
# 跟当时 Cargo.lock 记录的值一致）独立校验，不依赖"下载过程本身有没有被篡改"这件事
# 网络能不能保证——网络只影响"能不能拿到 tarball"（① 那一步失败），不影响"拿到的
# 东西是不是原版"（sha256 校验在提取/diff 之前做，篡改的 tarball 校验不过直接停）。
#
# 判据（仓库自己的纪律）：假设做这件事的人完全不知道这条规矩，他还会不会犯这个错？
# 会——所以这个脚本必须接进 CI/lint，不能只是"有需要的时候手动跑一下"。
#
# 用法：bash scripts/verify-vendored-iroh.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HERE}/.." && pwd)"
VENDORED_DIR="${REPO_ROOT}/third_party/iroh-1.0.3-multihome"
PATCH_FILE="${REPO_ROOT}/experiments/patches/iroh-1.0.3-multihome.patch"
DOWNLOAD_URL="https://crates.io/api/v1/crates/iroh/1.0.3/download"

# 2026-09-07 实测核对：crates.io 的 iroh 1.0.3 crate 包（不是仓库快照，是发布的 .crate
# 包体）sha256。硬编码而不是从 Cargo.lock 读——[patch.crates-io] 生效后 Cargo.lock
# 不会再记录未打补丁那份的 source/checksum。这个值本身独立于网络是否可用，是离线可比对
# 的部分——网络只决定"拿不拿得到 tarball"，不决定"拿到的是不是原版"。
EXPECTED_CRATE_SHA256="460de6bc52163b41b1646931f2897e5ab986f0966ade444467fec25024751a72"

if [[ ! -d "${VENDORED_DIR}" ]]; then
  echo "❌ ${VENDORED_DIR} 不存在" >&2
  exit 1
fi
if [[ ! -f "${PATCH_FILE}" ]]; then
  echo "❌ ${PATCH_FILE} 不存在" >&2
  exit 1
fi

WORKDIR="$(mktemp -d)"
trap 'rm -rf "${WORKDIR}"' EXIT

# ── ① 下载：跟 ③ 的"内容不一致"必须长得不一样 ────────────────────────────────
# 不用 curl -f 直接让 set -e 杀掉脚本——那样看到的只是一个笼统的非零退出，跟下面
# ③ diff 失败的非零退出**在 CI 摘要行上完全同形**。这里显式捕获 curl 的退出码，
# 打印"从哪个 URL、拿到多少字节、curl 自己怎么说"，让"网络失败"在日志里一眼可辨。
echo "① 下载上游 iroh 1.0.3：URL=${DOWNLOAD_URL}"
CURL_LOG="${WORKDIR}/curl.log"
curl -sSL \
  -A "grbs-verify-vendored-iroh (internal CI check; see scripts/verify-vendored-iroh.sh)" \
  "${DOWNLOAD_URL}" \
  -o "${WORKDIR}/iroh-1.0.3.crate" \
  -w '  http_code=%{http_code} bytes=%{size_download} url_effective=%{url_effective}\n' \
  >"${CURL_LOG}" 2>&1
CURL_EXIT=$?
cat "${CURL_LOG}"
DOWNLOADED_BYTES=0
[[ -f "${WORKDIR}/iroh-1.0.3.crate" ]] && DOWNLOADED_BYTES=$(wc -c <"${WORKDIR}/iroh-1.0.3.crate" | tr -d ' ')
if [[ ${CURL_EXIT} -ne 0 || ${DOWNLOADED_BYTES} -eq 0 ]]; then
  echo "❌ ① 下载失败：curl exit=${CURL_EXIT}，实际拿到 ${DOWNLOADED_BYTES} 字节" >&2
  echo "   这是网络/环境问题（DNS、代理、防火墙、crates.io 限流……），不代表 third_party/" >&2
  echo "   里的内容有问题——受限网络环境（比如某些沙箱）本来就可能连不上 crates.io。" >&2
  echo "   本地/CI 网络正常时应该能看到 http_code=200 且 bytes 是几十万量级。" >&2
  exit 2
fi
echo "  ① 下载完成：${DOWNLOADED_BYTES} 字节"

ACTUAL_CRATE_SHA256="$(shasum -a 256 "${WORKDIR}/iroh-1.0.3.crate" | awk '{print $1}')"
echo "  ① sha256：期望 ${EXPECTED_CRATE_SHA256}，实际 ${ACTUAL_CRATE_SHA256}"
if [[ "${ACTUAL_CRATE_SHA256}" != "${EXPECTED_CRATE_SHA256}" ]]; then
  echo "❌ ① 下载的 iroh 1.0.3 crate sha256 对不上（不是网络问题，是拿到的内容不是原版）" >&2
  echo "   如果这是因为 crates.io 上 1.0.3 这个版本号被撤回重发过，需要人工核实后更新" >&2
  echo "   本脚本里的 EXPECTED_CRATE_SHA256 常量——不要在不理解原因的情况下直接改掉它。" >&2
  exit 3
fi

mkdir -p "${WORKDIR}/pristine"
tar -xzf "${WORKDIR}/iroh-1.0.3.crate" -C "${WORKDIR}/pristine" --strip-components=1

# ── ② apply patch：打印 hunk 数，成功也要打，不能只在失败时才有输出 ───────────
echo "② apply ${PATCH_FILE#"${REPO_ROOT}"/} …"
PATCH_LOG="${WORKDIR}/patch.log"
patch -p1 -d "${WORKDIR}/pristine" <"${PATCH_FILE}" >"${PATCH_LOG}" 2>&1
PATCH_EXIT=$?
cat "${PATCH_LOG}"
HUNKS_APPLIED="$(grep -c '^patching file' "${PATCH_LOG}" || true)"
if [[ ${PATCH_EXIT} -ne 0 ]]; then
  echo "❌ ② apply patch 失败（exit=${PATCH_EXIT}，成功 patch 了 ${HUNKS_APPLIED} 个文件后失败）——" >&2
  echo "   patch 文件本身可能已经过期（比如上游 tarball 内容跟当初生成 patch 时的基准不一样了），" >&2
  echo "   需要人工重新生成 patch，不是简单重跑能解决的。" >&2
  exit 4
fi
echo "  ② apply 成功：patch 了 ${HUNKS_APPLIED} 个文件"

# ── ③ diff：打印差异行数，不是只打布尔结论 ────────────────────────────────────
echo "③ diff 「上游 + patch」 vs third_party/iroh-1.0.3-multihome/ …"
DIFF_LOG="${WORKDIR}/diff.txt"
diff -rq "${WORKDIR}/pristine" "${VENDORED_DIR}" >"${DIFF_LOG}" 2>&1
DIFF_EXIT=$?
DIFF_LINES="$(wc -l <"${DIFF_LOG}" | tr -d ' ')"
echo "  ③ diff 差异行数 = ${DIFF_LINES}"
if [[ ${DIFF_EXIT} -ne 0 || ${DIFF_LINES} -ne 0 ]]; then
  echo "❌ ③ third_party/iroh-1.0.3-multihome/ 跟「上游 iroh 1.0.3 + 补丁」不一致（${DIFF_LINES} 处差异）：" >&2
  cat "${DIFF_LOG}" >&2
  echo >&2
  echo "   要么是有人直接改了 third_party/ 里的文件而没有同步 experiments/patches/" >&2
  echo "   iroh-1.0.3-multihome.patch，要么反过来是 patch 文件过期了。两种情况都要" >&2
  echo "   重新生成 patch 去反映真实差异（对着上面这份 diff，'pristine 目录' 是基准、" >&2
  echo "   'third_party/ 目录' 是目标），不要手工改 third_party/ 去凑一致——那样这份" >&2
  echo "   patch 文件作为"我们到底改了 iroh 什么"的单一真相源就名不副实了。" >&2
  exit 5
fi

echo "✅ third_party/iroh-1.0.3-multihome/ 与「上游 iroh 1.0.3 + experiments/patches/iroh-1.0.3-multihome.patch」逐字节一致（下载 ${DOWNLOADED_BYTES} 字节，apply ${HUNKS_APPLIED} 个文件，diff 0 处差异）"
