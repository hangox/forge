# ── 入口（web 版 install.sh）：默认地址由【部署这台 manager 的人配置的公开地址】填入 ──
#
# 这个文件是 `manager/web/public/install.sh` 的**后半段**，由
# `scripts/build-web-install-sh.sh` 在构建期拼到 install-core.sh 之后。
# 之所以要拼：人执行这份脚本时它是唯一存在于磁盘上的一个文件（`curl` 到 mktemp 再 `bash`），
# 没法像插件那份一样 source 一个兄弟文件。
#
# 因此本段只负责"这个入口怎么知道 manager 地址"和收尾文案，
# 下载/校验/原子替换/scheme 政策全部在上面那段核心里，两个入口共用同一份实现。
#
# 🔴 2026-09-17：默认地址**不再是构建期写死的常量**，而是产物里留的一个占位符——就在下面那行
#    `${FORGE_MANAGER_URL:-…}` 的默认值位置（常量名与替换逻辑见 `manager/web-server/server.mjs`
#    的 `MANAGER_URL_PLACEHOLDER`）；`server.mjs` 在响应 `/install.sh` 时把它换成**部署这台
#    manager 的人**通过环境变量 `FORGE_PUBLIC_URL` 配置的公开地址。两个理由：
#      ① 任何一台自建 manager 都能用同一行命令装对，而不是装到某台特定生产 manager 上；
#      ② 它同时保住了原来的初衷——"不把某个特定可信地址硬编码进一份会被管道执行的脚本文本"。
#
# 🔴 **这个值必须来自部署配置，不能来自请求。** 上一版实现读的是 `req.headers.host`
#    （"你从哪个域名下载的脚本，它就去哪台 manager"），2026-09-17 复核时被换掉：白名单只能
#    挡住"注入字符"，挡不住"**这个值本身来自请求**"这件事。判据见 `install-forge.ps1` 里
#    2026-09-14 那段定案——manager 地址的来源只能是人的一次显式动作或仓库/部署里的配置；
#    凡是随请求一起送达的东西都存在被中间层（反代配置错误、缓存投毒、Host 头攻击）操纵的空间。
#    ⚠️ **所以本文件里刻意不写字面占位符**：服务端的替换是全局 split/join，注释里写一份就会被
#       一起换成真实地址，那段注释随即变成在描述一个不再存在的形态。
#
# ⚠️ sh 侧的地址链（2026-09-17 核过，与 ps1 侧对齐着看）：**`FORGE_MANAGER_URL` → 内置默认值**。
#    没有"工程配置"那一环——**不是**被默认值遮掉的，是这一层**压根没有这笔逻辑**：工程发现写在
#    插件入口 `install-forge.sh` 里（它自己向上找到 `.forge/config.toml`，再把 `MANAGER_URL=…`
#    传下来）。ps1 侧不一样：`install-core.ps1` 把工程发现做进了 `Resolve-ForgeManagerUrl`，
#    所以那边的链是 **用户给的参数 → 环境变量 → 工程配置 → 内置默认值（兜底）**。
#    🔴 **两侧共同的红线：环境变量必须能覆盖内置默认值。** ps1 侧一度违反（默认值占了参数位 ⇒
#       环境变量被静默忽略，而文档承诺它能覆盖），2026-09-17 由 reviewer 抓到并修好；
#       那一侧的回归哨兵是 `scripts/test-forge-installer-ps1.sh` 的用例 8e。
#
# ⚠️ **替换失败必须响亮，不要加"回退到某个默认域名"的兜底**：占位符本身不是合法 URL，
#    `forge_validate_manager_url`（install-core.sh）会在那一步直接 die 并打印原文。
#    这是设计上"错了会响"的自然结果，不是碰巧。
#
# 🔴 **整段包进一个函数、文件最后一行才调用**——这是"单行 `curl … | bash`"的前提：
#    管道执行时，下载中途断开会让 bash 读到半截脚本。包在函数里之后两种情况都不会执行到一半：
#      · 截断落在函数体内 ⇒ 花括号没闭合 ⇒ **整份脚本语法错**，bash 一个语句都不执行；
#      · 函数闭合之后才截断 ⇒ 函数已定义，但**调用那一行没到达** ⇒ 什么都不做（而不是做一半）。
#    ⚠️ 别把 `set -euo pipefail` 挪到函数外面去"让它提前生效"：挪出去就等于在
#      可能不完整的下载文本上先执行了语句，正是这段结构要消灭的东西。
#    ⚠️ 函数体**刻意不缩进**：本段是从"一串顶层语句"变成"一个函数"，
#      不缩进可以让 diff 只落在首尾两行上——41 行的缩进变动会把真正的改动淹没在噪音里。

forge_web_install_entry() {
set -euo pipefail

# 默认值 = 服务端按部署配置（FORGE_PUBLIC_URL）替换进来的公开地址；环境变量仍可覆盖（CI / 离线自测用）。
MANAGER_URL="${FORGE_MANAGER_URL:-__FORGE_MANAGER_URL_DEFAULT__}"
# 允许带尾斜杠（有人会从浏览器地址栏抄），统一去掉，否则后面会拼出 `//v1/...`。
MANAGER_URL="${MANAGER_URL%/}"

forge_validate_manager_url "$MANAGER_URL" "环境变量 FORGE_MANAGER_URL（未设置时用你下载本脚本那个地址）"

forge_detect_platform || forge_die "本平台没有可用的 forge CLI 产物（上面已说明是'缺构建目标'还是'代码没移植'）"

TMP_GZ="$(mktemp)"
TMP_HDR="$(mktemp)"
cleanup_tmp() {
  rm -f "$TMP_GZ" "$TMP_HDR" 2>/dev/null || true
  forge_lock_release
}
trap cleanup_tmp EXIT

PREFIX_DIR="$HOME/.local"

forge_lock_acquire
forge_note "从 ${MANAGER_URL} 安装 forge"
forge_download_client "$MANAGER_URL" "$TMP_GZ" "$TMP_HDR"
forge_verify_gz "$TMP_GZ"
forge_install_gz_into_prefix "$TMP_GZ" "$PREFIX_DIR" "$FORGE_CLIENT_VERSION"
forge_write_install_source "$MANAGER_URL"

forge_note "✅ forge v$(forge_strip_version_prefix "$FORGE_CLIENT_VERSION") 装好了（来自 ${MANAGER_URL}）"
forge_path_hint "$PREFIX_DIR"
forge_note "   验证：forge status"
forge_note "   之后升级：forge update（地址记在 ~/.forge/install-source.toml）"
forge_note "   看装过哪些版本：ls $PREFIX_DIR/lib/forge"
}

forge_web_install_entry
