#!/usr/bin/env bash
# 原语类别 4：文件系统。
# 覆盖 F21（mode 丢失）、F22~F25（磁盘写满，各粒度）、workspace 内容篡改/
# 删除类场景（F23/F28 的"制造异常再看恢复"部分）。
#
# 重要边界：这里只做"注入"，即制造 mode 错误 / 制造 ENOSPC 这些物理现象，
# 不做"runner 收到 507 DISK_FULL 之后该怎么办"这类业务断言——那部分要等
# runner 的磁盘水位/507 逻辑落地才能测，现在只保证故障现象本身能被精确、
# 可逆地制造出来。
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# --- mode 丢失 / 恢复（F21）--------------------------------------------------
fs_mode_set() {
  local path="${1:?usage: fs mode-set <path> <mode>}"
  local mode="${2:?usage: fs mode-set <path> <mode>}"
  [ -e "${path}" ] || _faults_die "路径不存在：${path}"
  chmod "${mode}" "${path}"
  _faults_ok "chmod ${mode} ${path}"
}

# --- workspace 内容篡改 / 删除（用于"制造异常后验证恢复"类场景）------------
fs_delete_path() {
  local path="${1:?usage: fs delete-path <path>}"
  [ -e "${path}" ] || _faults_die "路径不存在：${path}"
  if command -v trash >/dev/null 2>&1; then
    trash "${path}"
  else
    rm -rf "${path}"
  fi
  _faults_ok "删除 ${path}"
}

# 随机翻转文件里的若干字节（不改变文件长度），用于制造"内容损坏但结构还在"
# 这类场景（git bundle 损坏——见 git.sh——就是复用这个原语）。
#
# minOffset：翻转范围下限（默认 0，全文件均匀随机）。review 发现的真实 bug：
# git.sh 的 corrupt-bundle 曾经不传这个参数，注释写着"跳过头部只翻尾部"，
# 但实现是全文件均匀随机——一个几百字节的小 bundle，头部（bundle signature +
# ref 行）能占到文件的 1/4，默认 byteCount=16 时"16 次全部避开头部"的概率
# 只有约 1%，等于 99% 的调用都在测"bundle 格式本身识别失败"这种浅层错误，
# 不是文档要的"结构完整、内容损坏"。调用方必须显式算出安全下限传进来，
# 不能指望这个函数自己"聪明地"跳过什么——它就是无脑均匀随机，minOffset
# 才是唯一的下限控制。
fs_flip_bytes() {
  local path="${1:?usage: fs flip-bytes <path> [count=8] [minOffset=0]}"
  local count="${2:-8}"
  local min_offset="${3:-0}"
  [ -f "${path}" ] || _faults_die "文件不存在：${path}"
  local size
  size="$(wc -c < "${path}" | tr -d ' ')"
  [ "${size}" -gt 0 ] || _faults_die "文件是空的，没有字节可翻转：${path}"
  [ "${min_offset}" -lt "${size}" ] || _faults_die "minOffset=${min_offset} >= 文件长度=${size}，没有可翻转的范围"
  local range=$((size - min_offset))
  local i=1
  while [ "${i}" -le "${count}" ]; do
    local offset=$((min_offset + RANDOM % range))
    # 用 python3 做单字节 XOR 翻转：可移植（macOS 的 dd/printf 组合处理二进制原地写很麻烦），
    # 且不依赖 sed -i 的 macOS/GNU 差异。
    python3 - "${path}" "${offset}" <<'PYEOF'
import sys
path, offset = sys.argv[1], int(sys.argv[2])
with open(path, "r+b") as f:
    f.seek(offset)
    b = f.read(1)
    f.seek(offset)
    f.write(bytes([b[0] ^ 0xFF]))
PYEOF
    i=$((i + 1))
  done
  _faults_ok "flip-bytes ${path}：翻转了 ${count} 个随机字节（文件长度不变）"
}

# --- 磁盘写满（F22~F25）------------------------------------------------------
# 两种手段，二选一，取决于平台：
#   macOS：hdiutil 建一个小的 APFS 稀疏镜像并挂载——不需要 sudo，已经用
#          "挂载 -> 写满 -> 确认 ENOSPC -> 卸载" 完整流程验证过。
#   Linux：docs/testing/04.4 给的 truncate + mkfs.ext4 + mount 方案——需要
#          root/mount 特权，本机（macOS）没有环境验证，按文档模板实现，
#          标记为"未本地验证，需 Linux CI 门禁"，不要假装它已经跑通过。
#
# 使用约定（review 发现的清理缺口）：mountpoint 建议放在 ${FORGE_TEST_ROOT}
# 下（比如 ${FORGE_TEST_ROOT}/fault-fs/<name>），这样 harness/env.sh down
# 会在整体删目录前先 sweep 一遍、卸载残留挂载点；放在 FORGE_TEST_ROOT 外面
# 的话，env.sh down 看不到它，只能靠自己手动 cleanup-small-disk。函数本身
# 不强制这个路径（mountpoint 是调用方给的任意参数），但强烈建议遵守。
# 镜像已存在时不再直接拒绝——见下面 fs_make_small_disk 内部的自愈逻辑。
fs_make_small_disk() {
  local mountpoint="${1:?usage: fs make-small-disk <mountpoint> <sizeMB>}"
  local size_mb="${2:?usage: fs make-small-disk <mountpoint> <sizeMB>}"
  local os
  os="$(uname -s)"
  mkdir -p "${mountpoint}"

  local image
  if [ "${os}" = "Darwin" ]; then
    image="${mountpoint}.dmg"
  else
    image="${mountpoint}.img"
  fi

  # review 发现的真实问题：旧版镜像已存在时直接 _faults_die 拒绝重建——
  # 一次没清理干净（上次调用崩溃、忘了 cleanup-small-disk）就会把这个
  # 挂载点**永久卡死**，谁都不会主动发现，直到有人手动排查。这违反了
  # 05 篇「故障必须可撤销」的原则：注入原语本身不该因为自己上次的残留
  # 而拒绝服务。现在改成检测到残留就先自动清理（卸载 + 删镜像）再重建，
  # 不再要求调用方先手动跑一遍 cleanup-small-disk。
  if [ -f "${image}" ] || mount | grep -qF " ${mountpoint} "; then
    _faults_log "检测到 ${mountpoint} 已有残留镜像/挂载（大概率是上次没清理干净），自动清理后重建"
    fs_cleanup_small_disk "${mountpoint}"
    mkdir -p "${mountpoint}"
  fi

  if [ "${os}" = "Darwin" ]; then
    hdiutil create -size "${size_mb}m" -fs APFS -volname "forge-fault-$(basename "${mountpoint}")" "${image}" >/dev/null
    hdiutil attach "${image}" -mountpoint "${mountpoint}" >/dev/null
    _faults_ok "make-small-disk（macOS/hdiutil）：${mountpoint}（${size_mb}MB，APFS 稀疏镜像）"
  else
    # Linux 路径：与 docs/testing/04-集成测试.md §4.4 的模板一致，未在本机验证。
    truncate -s "${size_mb}M" "${image}"
    mkfs.ext4 -F "${image}" >/dev/null
    mount -o loop "${image}" "${mountpoint}"
    _faults_ok "make-small-disk（Linux/loopback，未本地验证）：${mountpoint}（${size_mb}MB ext4）"
  fi
}

fs_cleanup_small_disk() {
  local mountpoint="${1:?usage: fs cleanup-small-disk <mountpoint>}"
  local os
  os="$(uname -s)"
  if [ "${os}" = "Darwin" ]; then
    hdiutil detach "${mountpoint}" >/dev/null 2>&1 || true
    local image="${mountpoint}.dmg"
  else
    umount "${mountpoint}" >/dev/null 2>&1 || true
    local image="${mountpoint}.img"
  fi
  if command -v trash >/dev/null 2>&1; then
    trash "${image}" 2>/dev/null || true
  else
    rm -f "${image}"
  fi
  rmdir "${mountpoint}" 2>/dev/null || true
  _faults_ok "cleanup-small-disk：${mountpoint} 已卸载并清理镜像"
}

# 持续写入直到 ENOSPC（或达到 maxFiles 上限，防止极端情况下死循环）。
# 输出实际写入的文件数到 stdout；调用方可用它跟"预期至少能写 N 个"做比对。
#
# review 发现的真实问题：旧版把 dd 的 stderr 丢进 /dev/null，只看退出码非零
# 就当"ENOSPC 触发成功"报告——如果失败原因其实是权限问题、`bs=1m` 在某些
# 平台的大小写解析差异、或者瞬时 I/O 错误，这个函数会把它们全部误判成
# "符合预期的 ENOSPC"。手动跑一次时顺手拿 `df` 核对过一次没问题，不等于
# 函数每次调用都会自证——现在把这条核对写进函数本身：
#   1. 接住失败那次 dd 的 stderr，必须能匹配到 "No space left on device"
#      这类系统级 ENOSPC 错误文本，匹配不到就是别的原因失败，直接报错
#      退出，不当成功上报；
#   2. 再用 `df -k` 交叉核对一次挂载点剩余空间，把数字打进日志里，供人眼
#      复核（不是只信 dd 的错误文本）。
fs_fill_until_enospc() {
  local mountpoint="${1:?usage: fs fill-until-enospc <mountpoint> [blockMB=1] [maxFiles=4096]}"
  local block_mb="${2:-1}"
  local max_files="${3:-4096}"
  [ -d "${mountpoint}" ] || _faults_die "挂载点不存在：${mountpoint}"
  local i=0
  local last_err=""
  while true; do
    if last_err="$(dd if=/dev/zero "of=${mountpoint}/fill_${i}" "bs=1m" "count=${block_mb}" 2>&1 1>/dev/null)"; then
      i=$((i + 1))
      if [ "${i}" -ge "${max_files}" ]; then
        _faults_die "写了 ${max_files} 个文件还没 ENOSPC，挂载点可能比预期大，检查 sizeMB 参数"
      fi
    else
      break
    fi
  done
  [ "${i}" -gt 0 ] || _faults_die "第一次写入就失败，挂载点可能已经是满的或不可写：${mountpoint}（错误：${last_err}）"

  echo "${last_err}" | grep -qiE 'no space left on device|enospc' \
    || _faults_die "写第 $((i + 1)) 个文件失败，但错误信息不是 ENOSPC，可能是别的原因（权限/瞬时 I/O 错误）：${last_err}"

  local avail_kb
  avail_kb="$(df -k "${mountpoint}" 2>/dev/null | tail -1 | awk '{print $4}')"
  _faults_ok "fill-until-enospc：${mountpoint} 写入 ${i} 个 ${block_mb}MB 文件后触发 ENOSPC（dd 报错='${last_err}'，df 剩余=${avail_kb}KB）"
  echo "${i}"
}

fs_dispatch() {
  local action="${1:?usage: inject.sh fs <action> ...}"
  shift
  case "${action}" in
    mode-set)               fs_mode_set "$@" ;;
    delete-path)            fs_delete_path "$@" ;;
    flip-bytes)              fs_flip_bytes "$@" ;;
    make-small-disk)         fs_make_small_disk "$@" ;;
    cleanup-small-disk)      fs_cleanup_small_disk "$@" ;;
    fill-until-enospc)       fs_fill_until_enospc "$@" ;;
    *) _faults_die "未知 fs action: ${action}（可选：mode-set/delete-path/flip-bytes/make-small-disk/cleanup-small-disk/fill-until-enospc）" ;;
  esac
}
