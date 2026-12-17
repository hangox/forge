#!/usr/bin/env bash
# 原语类别 5：git 损坏 / 分叉。
# 覆盖 F26（bundle 内容损坏）、F27（force-push 历史分叉）。
#
# 这两个原语只操作真实 git 仓库/bundle，不依赖 runner 的 git-base 实现——
# 用真实 `git bundle verify` / `git merge-base` 能验证注入确实生效，
# 等 runner 的 git-base 逻辑落地后，直接把这里产出的 bundle/仓库路径
# 喂给它即可，注入手段本身不用改。
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# --- F26：bundle 内容损坏 -----------------------------------------------------
# 先在给定目录建一个最小真实仓库并导出 bundle，再复用 fs.sh 的 flip-bytes
# 翻转若干字节。返回损坏后的 bundle 路径；调用方可用 `git bundle verify`
# 确认它确实不再是合法 bundle。
git_make_bundle() {
  local work_dir="${1:?usage: git make-bundle <workDir> <bundlePath>}"
  local bundle_path="${2:?usage: git make-bundle <workDir> <bundlePath>}"
  mkdir -p "${work_dir}"
  git -C "${work_dir}" init -q -b main
  git -C "${work_dir}" config user.email "forge-fault@example.com"
  git -C "${work_dir}" config user.name "forge-fault"
  echo "forge fault-injection fixture" > "${work_dir}/README.md"
  git -C "${work_dir}" add README.md
  git -C "${work_dir}" commit -q -m "init"
  git -C "${work_dir}" bundle create "${bundle_path}" main >/dev/null
  _faults_ok "make-bundle：${bundle_path}"
}

# review 发现的两个真实问题，这个函数同时修：
#
# 1. 旧版复用 fs_flip_bytes 是全文件均匀随机翻转，注释写"跳过头部"但代码
#    根本没跳过——小 bundle 的头部（"# v2 git bundle" signature + ref 行）
#    能占文件的 1/4，默认翻 16 字节时约 99% 的调用全部落在头部之外的概率
#    只有 1%，也就是说 99% 的调用其实在制造"bundle 格式都识别不出来"这种
#    浅层错误，不是"结构完整、pack 内容损坏"这个真正要测的深层错误。
#    现在改成先用 python3 找到 "PACK" 魔数的真实偏移，再跳过 PACK 头本身
#    （魔数 4B + 版本 4B + 对象数 4B，共 12B），把 minOffset 显式传给
#    fs_flip_bytes，确保翻转点必然落在压缩对象数据区。
# 2. 光避开头部还不够——本地实测发现 `git bundle verify` 根本不解压 pack
#    数据，对着一个 pack 数据区被翻烂的 bundle，`git bundle verify` 会报
#    "is okay"（假阴性）！它只检查 bundle 的文本头/ref 行/prerequisite
#    是否满足，不触发 index-pack 的 zlib 校验。真正会走到 pack 数据校验
#    路径的是 `git clone`（或 `git bundle unbundle`）。所以下面
#    `git_verify_bundle_invalid` 已经不用 `git bundle verify`，改用
#    `git clone` 到临时目录，并按错误信息分类 shallow（bundle 格式层，
#    形如 "does not look like a v2 or v3 bundle file" / "invalid gitfile
#    format"）还是 deep（pack 数据层，形如 "inflate" / "index-pack died" /
#    "bad object"）——这两种错误信息本机实测确认互斥、可靠区分。
git_corrupt_bundle() {
  local bundle_path="${1:?usage: git corrupt-bundle <bundlePath> [byteCount=16]}"
  local byte_count="${2:-16}"
  [ -f "${bundle_path}" ] || _faults_die "bundle 不存在：${bundle_path}"

  local pack_offset
  pack_offset="$(python3 - "${bundle_path}" <<'PYEOF'
import sys
data = open(sys.argv[1], "rb").read()
idx = data.find(b"PACK")
if idx < 0:
    print(-1)
else:
    print(idx)
PYEOF
)"
  [ "${pack_offset}" -ge 0 ] || _faults_die "在 ${bundle_path} 里没找到 PACK 魔数，它可能不是一个正常生成的 bundle"
  # +12 跳过 PACK 魔数(4B) + version(4B) + 对象数(4B)，落进真正的压缩对象数据区。
  local min_offset=$((pack_offset + 12))

  local fs_sh
  fs_sh="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fs.sh"
  # shellcheck source=./fs.sh
  . "${fs_sh}"
  fs_flip_bytes "${bundle_path}" "${byte_count}" "${min_offset}"
  _faults_ok "corrupt-bundle：${bundle_path} 在 PACK 数据区（偏移 >= ${min_offset}）翻转了 ${byte_count} 字节"
}

# expectedKind：deep（默认，corrupt-bundle 产出的应该是这类）| shallow | any。
# 不只判断"clone 失败了"，还判断"是不是按预期原因失败的"——否则光修好
# corrupt-bundle 的偏移量，没有办法证明修对了（新旧两个版本"verify 失败"
# 这个表面现象是一样的，唯一能区分的是失败原因）。
git_verify_bundle_invalid() {
  local bundle_path="${1:?usage: git verify-bundle-invalid <bundlePath> [expectedKind=deep]}"
  local expected_kind="${2:-deep}"

  local tmp_clone
  tmp_clone="$(mktemp -d)"
  local err
  if err="$(git clone -q "${bundle_path}" "${tmp_clone}/repo" 2>&1)"; then
    rm -rf "${tmp_clone}"
    _faults_die "期望 ${bundle_path} 是损坏的 bundle，但 git clone 成功了"
  fi
  rm -rf "${tmp_clone}"

  local kind
  if echo "${err}" | grep -qiE 'inflate|index-pack died|bad object'; then
    kind="deep"
  elif echo "${err}" | grep -qiE 'does not look like|invalid gitfile format|not a bundle'; then
    kind="shallow"
  else
    kind="unknown"
  fi

  if [ "${expected_kind}" != "any" ] && [ "${kind}" != "${expected_kind}" ]; then
    _faults_die "verify-bundle-invalid：期望损坏类型=${expected_kind}，实际检测到=${kind}（git 报错：$(echo "${err}" | head -1)）"
  fi
  _faults_ok "verify-bundle-invalid：${bundle_path} 确认损坏，分类=${kind}（git clone 报错：$(echo "${err}" | head -1)）"
}

# --- F27：force-push 历史分叉 -------------------------------------------------
# 在同一个仓库目录上制造两条独立的、没有公共祖先的历史，第二条用 --force
# 更新到 main——模拟 client 本地历史被 rebase/force-push 重写、与 runner
# git-base 缓存里的旧 tip 完全不共享祖先的场景。
git_diverge_history() {
  local work_dir="${1:?usage: git diverge-history <workDir>}"
  [ -d "${work_dir}/.git" ] || _faults_die "不是 git 仓库：${work_dir}（先 git make-bundle 或自己 init）"
  local old_head
  old_head="$(git -C "${work_dir}" rev-parse main)"

  # orphan 分支：完全独立的历史，没有共同祖先。
  git -C "${work_dir}" checkout --orphan forge-fault-orphan -q
  git -C "${work_dir}" rm -rf --cached . >/dev/null 2>&1 || true
  echo "diverged history $(date +%s 2>/dev/null || echo static)" > "${work_dir}/DIVERGED.md"
  git -C "${work_dir}" add DIVERGED.md
  git -C "${work_dir}" commit -q -m "diverged root"
  local new_head
  new_head="$(git -C "${work_dir}" rev-parse forge-fault-orphan)"

  git -C "${work_dir}" branch -f main forge-fault-orphan
  git -C "${work_dir}" checkout main -q
  git -C "${work_dir}" branch -D forge-fault-orphan -q

  if git -C "${work_dir}" merge-base "${old_head}" "${new_head}" >/dev/null 2>&1; then
    _faults_die "期望新旧历史没有公共祖先，但 merge-base 找到了一个：$(git -C "${work_dir}" merge-base "${old_head}" "${new_head}")"
  fi
  _faults_ok "diverge-history：${work_dir} 的 main 从 ${old_head:0:12} 被强制改写到 ${new_head:0:12}（无公共祖先，已用 merge-base 验证）"
}

git_dispatch() {
  local action="${1:?usage: inject.sh git <action> ...}"
  shift
  case "${action}" in
    make-bundle)              git_make_bundle "$@" ;;
    corrupt-bundle)           git_corrupt_bundle "$@" ;;
    verify-bundle-invalid)    git_verify_bundle_invalid "$@" ;;
    diverge-history)          git_diverge_history "$@" ;;
    *) _faults_die "未知 git action: ${action}（可选：make-bundle/corrupt-bundle/verify-bundle-invalid/diverge-history）" ;;
  esac
}
