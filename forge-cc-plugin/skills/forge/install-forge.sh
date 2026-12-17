#!/usr/bin/env bash
# install-forge.sh —— skill 触发的 forge CLI 安装器（**联网向 manager 要二进制**）
#
# 【这一版推翻的东西，2026-09-04】原来这个脚本是"不联网、二进制随插件而来"：CI 在打 tag 时把
# 产物 gzip 进插件的 `bin/`，`bin/VERSION` 就是版本，`plugin.json` 的 version 与 CLI 版本锁死。
# 那套的代价写在 docs/client/06 里（三版演进）。现在按 docs/design/24 换成 manager 自分发：
#   - 插件不再携带任何二进制，不再需要 git-lfs，`plugin.json` 的版本与 CLI 版本**解耦**；
#   - manager 地址链：**环境变量 `FORGE_MANAGER_URL` → 当前工程的 `.forge/config.toml` 的
#     `manager_url`**（解析在下面 §3）。默认走第二环，这正是 skill 被触发时唯一确定的信息：
#     人是在某个具体工程里说"帮我构建一下"的，那个工程连哪台 manager，就该装哪台 manager 的
#     CLI。第一环是给 CI / 离线自测 / 临时指向另一台 manager 用的——只有它能覆盖工程配置，
#     因为工程配置是**提交进工程的文件**，为了换个地址去改它会影响所有共用这个工程的人。
#     ⚠️ 这条链与 ps1 侧**逐字同构**（那边还多两环：显式参数在环境变量之前、内置默认值在最后，
#        本文件没有参数、也不在 URL 里带任何常量）。2026-09-17 补第一环之前，sh 侧只有工程配置
#        ⇒ 同一件事在 Windows 上做得到、在 mac/Linux 上做不到（docs/design/26 准则 4）。
#   - 下载/校验/原子替换的**全部核心逻辑在 `install-core.sh` 里，与 web 上的 install.sh 共用
#     同一份实现**（那边构建期拼接、这边运行时 source）；本文件只做两件这里才有的事：
#     ① 地址解析（环境变量 → 项目发现拿到 manager_url），② 对 manager_url 做 scheme 校验。
#
# 【为什么 scheme 要卡这么死】这个脚本会把下载来的东西变成 PATH 上一个可执行文件，
# 而且 `forge update` 以后会沿着 `install-source.toml` 里记的同一个地址继续拿。明文 `http://`
# 意味着这条链路在中间一跳就可以被换成任意二进制，且**没有任何一处会报警**。所以：默认只收
# `https://`；`127.0.0.1`/`localhost` 是本地开发与自测的豁免（那台机器就是自己）；其余明文
# `http://` 一律响亮拒绝——包括内网地址，"反正是内网"不是加密的理由，恰恰是最容易被忽略的一跳。

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./install-core.sh
. "$SCRIPT_DIR/install-core.sh"

PREFIX_DIR="$HOME/.local"

# ── 0. 前置：HOME 必须可用 ───────────────────────────────────────────────
# Rust 侧 `discover_with_home` 在拿不到 home 时**不设边界**、继续往上走（它只是比较路径，
# 没有副作用）。这里不一样：安装器接下来要往 `$HOME/.local` 和 `$HOME/.forge` 写东西，
# HOME 为空会一路写到 `/usr/local` 之类的地方去。所以宁可停下来问，也不假装知道该写哪。
[ -n "${HOME:-}" ] || forge_die "环境变量 HOME 是空的——安装器要知道把二进制装到哪、把安装来源记到哪，都依赖它。确认 HOME 后重试。"
[ -d "$HOME" ] || forge_die "HOME 指向的目录不存在：$HOME"

# ── 1. 项目发现：向上找 `.forge/config.toml`，到 \$HOME 即停 ───────────────
# 边界语义镜像 crates/forge-client/src/config/project.rs 的 `ProjectConfig::discover_with_home`，
# 三条都要一致，差一条就会造成"Rust 侧认为这不是工程、shell 侧认为是"的分歧：
#   ① 起点与 HOME 都用**规范化后**的路径比较（`pwd -P`），因为 macOS 下 `/var → /private/var`
#      这类符号链接会让"字面相等"永远不成立；企业机器把 home 重定向到别的挂载点也是同一种坑。
#      Rust 侧那条注释记的就是这个：home 不 canonicalize，边界判断会整个失效，原 bug 原样复现。
#   ② 命中 HOME 时**先 break 再看候选**——所以 `$HOME/.forge/config.toml` 本身也不算项目配置，
#      不只是它的上级目录被排除。理由：全局配置 `~/.forge/config.toml` 与工程配置用的是同一个
#      相对路径、不同的根，混用会把全局配置当工程配置去解析。
#   ③ 到文件系统根（`/`）自然终止（`dirname /` 还是 `/`，不显式判会死循环）。
# 🔴 **调用点在下面 §3，而且只在"环境变量没给地址"那一支里**：地址由环境变量给时，人在不在
#    某个工程里与这次安装无关（他可能就是想装个 CLI），此时不做发现、也不报"没找到工程"。
discover_project_config() {
  local start="$1" home_canon dir candidate
  home_canon="$(cd "$HOME" 2>/dev/null && pwd -P)" || home_canon="$HOME"
  dir="$start"
  while :; do
    if [ "$dir" = "$home_canon" ]; then
      return 1 # 到 HOME 即停，HOME 本身不看
    fi
    candidate="$dir/.forge/config.toml"
    if [ -f "$candidate" ]; then
      FORGE_PROJECT_CONFIG="$candidate"
      FORGE_PROJECT_ROOT="$dir"
      return 0
    fi
    if [ "$dir" = "/" ]; then
      return 1
    fi
    dir="$(dirname "$dir")"
  done
}

# ── 2. 只认**顶层、单行**的 manager_url ─────────────────────────────────
# TOML 的语法本身就规定顶层键值必须写在第一个表头之前，所以"顶层"这件事可以机械地实现成
# "扫到第一个 \`[\` 开头的行就停"。这样 `[images.x]` / `[sync]` 之类的表里如果也有人写了
# 一个叫 manager_url 的键，不会被误抓（宽松的全文 grep 一定会抓到它，而且抓到的往往是
# 一个根本不是 URL 的值）。多个匹配一律报错，不"取第一个"——取哪个都是猜。
extract_manager_url() {
  local file="$1" raw lines val
  raw="$(awk '
    /^[[:space:]]*#/ { next }                       # 整行注释
    /^[[:space:]]*\[/ { exit }                      # 第一个表头之后，一切都已在某个表里
    /^[[:space:]]*manager_url[[:space:]]*=/ {
      v = $0
      sub(/^[^=]*=[[:space:]]*/, "", v)
      print v
    }
  ' "$file")"
  if [ -z "$raw" ]; then
    forge_die "${file} 里没有顶层的 manager_url——这个工程的配置不完整，无法确定该连哪台 manager。
  加一行（写在文件最开头、任何 [表] 之前）：  manager_url = \"https://forge.example.com\""
  fi
  lines="$(printf '%s\n' "$raw" | sed '/^[[:space:]]*$/d' | wc -l | tr -d ' ')"
  if [ "$lines" -gt 1 ]; then
    forge_die "${file} 里顶层出现了 ${lines} 个 manager_url，无法判断该用哪个：
$(printf '%s\n' "$raw" | sed 's/^/    /')
  这是配置本身有歧义，删到只剩一条再重试。不替你挑一个。"
  fi

  val="$(printf '%s' "$raw" | sed -E -e 's/[[:space:]]+$//' -e 's/[[:space:]]+#.*$//')"
  case "$val" in
    \"*\") val="${val#\"}"; val="${val%\"}" ;;
    \'*\') val="${val#\'}"; val="${val%\'}" ;;
    *)
      forge_die "${file} 里的 manager_url 值必须是带引号的字符串，实际写的是：${val}
  TOML 的字符串要写引号： manager_url = \"https://...\""
      ;;
  esac
  if [ -z "$val" ]; then
    forge_die "${file} 里的 manager_url 是空字符串"
  fi
  printf '%s\n' "$val"
}

# ── 3. 地址解析：**环境变量 → 工程配置**（与 ps1 侧同一条链）──────────────
# 🔴 **为什么要补环境变量这一环**（2026-09-17 定案）：ps1 侧一直有它（`$env:FORGE_MANAGER_URL`），
#    只有 sh 这边缺 ⇒ 同一件事在 Windows 上做得到、在 mac/Linux 上做不到，属于
#    docs/design/26 准则 4（不为平台制造割裂）点名的形态。它解决的是一个真实场景：CI、离线自测、
#    临时指向另一台 manager 时，不该为了换个地址去改仓库里那份 `.forge/config.toml`——那个文件
#    是**提交进工程的**，改了会影响所有共用这个工程的人。
# ⚠️ 优先级顺序与 ps1 侧逐字一致（那边还多两环：显式参数排在环境变量**之前**、产物内置的默认
#    地址排在**最后**；本文件既没有参数、也不在 URL 里带任何常量，所以是这两环）。
# ⚠️ **环境变量那一支不做工程发现**：地址已经确定了，人在不在工程里与这次安装无关（他可能就是
#    想装个 CLI）；只有第二支才需要"这是个 forge 工程"这个前提。理由与代码形状见 §1 末尾那条。
# ⚠️ **"值从哪来"必须跟着实际来源走，不能写常量**：它会被拼进校验失败时的提示语。写错方向的
#    文案比不写更费时间——ps1 侧踩过一次同形的（把内置默认值归因成"用户传的 `-ManagerUrl`"，
#    让人去查一个他根本没传的参数），那条的回归哨兵是 ps1 套件的 8b；这边的两条是 6j①/6j②。
#
# ⚠️ 「没给」的判据是**空串**（`[ -n ]`）。ps1 侧用的是 `[string]::IsNullOrWhiteSpace`，纯空白在
#    那边也算没给、会继续往下走；这里纯空白会走到 scheme 校验并**响亮报错**（报的是"环境变量
#    FORGE_MANAGER_URL 里的 manager 地址不是一个 http(s) URL"）。**这是有意留的一格差异**，
#    方向是"更响"而不是"更静"：一个只含空白的环境变量几乎只可能是手误，把它当成"没给"会让失败
#    以"没找到工程配置"的形态出现，把人指去查配置——而真正的问题在他设的那个变量上。
CWD_CANON="$(pwd -P)"
if [ -n "${FORGE_MANAGER_URL:-}" ]; then
  MANAGER_URL="$FORGE_MANAGER_URL"
  MANAGER_URL_SOURCE='环境变量 FORGE_MANAGER_URL'
else
  if ! discover_project_config "$CWD_CANON"; then
    forge_die "从 ${CWD_CANON} 向上（不含 \$HOME 本身）都没找到 .forge/config.toml——这里不是一个 forge 工程。
  两种下一步，别混：
    ① 你确实站在某个工程里：先按 docs/design/15 的接入流程给这个工程建 .forge/config.toml
       （里面必须有顶层的 manager_url），再重试。
    ② 你只是想装一个 forge 命令行工具、不针对某个工程：显式把地址给进来（这条链 ps1 侧一直有，
       sh 侧 2026-09-17 才补上）：
         FORGE_MANAGER_URL=https://forge.example.com bash <本脚本>
       ——或者直接用 web 那份安装脚本，它带着一个由部署这台 manager 的人配好的默认地址
       （见 docs/design/24 §七）。
  不猜一个默认地址兜底：地址猜错的症状是'构建打到了另一台 manager 上'，比报错难查得多。"
  fi
  MANAGER_URL="$(extract_manager_url "$FORGE_PROJECT_CONFIG")"
  MANAGER_URL_SOURCE="工程配置 ${FORGE_PROJECT_CONFIG}"
fi
forge_validate_manager_url "$MANAGER_URL" "$MANAGER_URL_SOURCE"

# ── 4. 与 web 版 install.sh 共用的核心流程 ───────────────────────────────
forge_detect_platform || forge_die "本平台没有可用的 forge CLI 产物（上面已说明是'缺构建目标'还是'代码没移植'）"

TMP_GZ="$(mktemp)"
TMP_HDR="$(mktemp)"
cleanup_tmp() {
  rm -f "$TMP_GZ" "$TMP_HDR" 2>/dev/null || true
  forge_lock_release
}
trap cleanup_tmp EXIT

forge_lock_acquire
# 地址来源照实打出来（见 §3 那条：标签跟着实际来源走）。`${FORGE_PROJECT_ROOT:+…}` 只在
# 工程发现真的跑过时才追加那一句——环境变量那一支根本没有工程这个前提。
forge_note "从 ${MANAGER_URL} 安装 forge（地址来源：${MANAGER_URL_SOURCE}${FORGE_PROJECT_ROOT:+；当前工程 ${FORGE_PROJECT_ROOT}}）"
forge_download_client "$MANAGER_URL" "$TMP_GZ" "$TMP_HDR"
FORGE_RESOLVED_VERSION="$FORGE_CLIENT_VERSION"
forge_verify_gz "$TMP_GZ"
forge_install_gz_into_prefix "$TMP_GZ" "$PREFIX_DIR" "$FORGE_RESOLVED_VERSION"
forge_write_install_source "$MANAGER_URL"

forge_note "✅ forge v$(forge_strip_version_prefix "$FORGE_RESOLVED_VERSION") 装好了（来自 ${MANAGER_URL}）"
forge_path_hint "$PREFIX_DIR"
forge_note "   验证：forge status"
forge_note "   之后升级：forge update（地址记在 ~/.forge/install-source.toml）"
forge_note "   看装过哪些版本：ls $PREFIX_DIR/lib/forge"
