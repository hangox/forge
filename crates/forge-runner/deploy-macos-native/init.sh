#!/bin/bash
# macOS native runner 一键初始化：重建 ~/forge-native 目录结构 + 部署 wrapper catalog + 校验前置条件。
# 设计意图：这台上所有"只活在文件系统、不在 git 里"的部署物，都收敛到本脚本，避免换机器时静默丢失。
# 用法：在目标机器上，以 runner 运行用户（非 root）执行 `bash init.sh`。
# 幂等：重复执行安全（目录已存在不报错，wrapper 会被覆盖为 git 模板版本）。
set -euo pipefail

FORGE_HOME="${FORGE_HOME:-$HOME/forge-native}"
echo "==> 使用 FORGE_HOME=$FORGE_HOME"

# 1. 目录结构（与 runner.toml 的 workspace_root / [native].catalog_dir 对应）
mkdir -p "$FORGE_HOME/bin" "$FORGE_HOME/catalog" "$FORGE_HOME/logs" "$FORGE_HOME/ws"
echo "==> 目录结构就绪：bin/ catalog/ logs/ ws/"

# 2. wrapper catalog（模板在仓库 crates/forge-runner/catalog-templates/）
#    用通配而不是逐个点名：逐个列的话，每加一个 target 模板都要记得回来改这里——漏一次的后果是
#    "脚本已入库、机器上却没有"，而 runner 不注册它时什么也不报（catalog.rs 只 debug 一行），
#    看起来跟"这个 target 还没实现"完全一样。
#    chmod +x 同样不能省：模板在库里是 644，NativeCatalog::load 只看文件在不在，不看能不能执行，
#    所以漏 chmod 的机器会**照常注册、照常派活**，直到 spawn 时 EACCES 才失败。
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cp "$SCRIPT_DIR"/../catalog-templates/*.sh "$FORGE_HOME/catalog/"
chmod +x "$FORGE_HOME"/catalog/*.sh
deployed=""
for f in "$FORGE_HOME"/catalog/*.sh; do deployed="$deployed ${f##*/}"; done
echo "==> wrapper 脚本已部署（+x）到 $FORGE_HOME/catalog/：$deployed"

# 3. 手动启动脚本 start.sh——必须一并部署：App 与命令行是平权两条路，命令行这条路不能缺这个
#    脚本，否则"有人不装 App、只用 SSH 也能完成全部操作"不成立（2026-09-01 零登录实验后修的缺口：
#    此前 init.sh 只建目录+拷 wrapper，start.sh 从没落到机器上，手动拉起只能靠复刻它的 env）。
#    start.sh 里两个必设项（ruby 3.2.10 PATH 前置 + RUST_LOG=info）漏一个都会静默出问题，这里只
#    负责把它放到机器上，内容正确性由脚本自身保证。
cp "$SCRIPT_DIR/start.sh" "$FORGE_HOME/start.sh"
chmod +x "$FORGE_HOME/start.sh"
echo "==> start.sh 已部署到 $FORGE_HOME/"

# 4. 前置条件校验（只报告，不静默失败）
#
# 【判据是"命令跑不跑得起来"，不比版本号】两侧都不比版本：manager 的 buildToolchainReady 只看
# facts 里的 ruby.ready / cocoaPods.ready，而 facts（src/native/facts.rs:310 / :327）就是
# `ruby --version` / `pod --version` 能不能跑。runner-mac-2 用系统 ruby 2.6.10 + pod 1.11.3 已经
# 真机跑通过 simulator-build。原来那两行按 ~/.rubies/ruby-3.2.10 硬编码判存在，会把**好的**机器
# 判成 [MISS] 并 exit 1（假红），也挡不住"版本对但 pod 起不来"（假绿）——两个方向都错。
#
# 【"能跑起来"必须在 runner 真正会用的那个 PATH 下验，且必须跑出返回值】实测三台机器，pod 的 binstub 是三种不同形态（`head -1` 量出来的，不是推测）：
#   example-org mac mini   ~/.rubies/ruby-3.2.10/bin/pod → #!/usr/bin/env ruby（env 形态：PATH 里 ruby 排错 → GemNotFoundException，本机踩过）
#   runner-mac-2         ~/.gem/ruby/2.6.0/bin/pod     → #!/System/Library/.../2.6/usr/bin/ruby（绝对路径：压根不看 PATH 里的 ruby）
#   dev-mbp-01      /opt/homebrew/bin/pod         → #!/bin/bash（Homebrew 包装脚本）
# ⇒ **既不能假设"pod 一定按 env 找 ruby"，也不能假设"哪个目录里一定有 pod"**。
#    唯一跨机器成立的判据是：在 job 真正会拿到的 PATH 下，把 `pod --version` 跑出**返回值**
#    （`command -v pod` 找得到不算数——上面三种形态里，前两种会 127/126，第三种还可能装错 gem env）。
# 所以这里判的是 `pod --version` 的 rc + stdout，不是版本号、也不是 `command -v pod`；
# 用版本号判同理判不到"pod 在但起不来"（GemNotFoundException / 126 都是 rc≠0）。
# 当前登录 shell 的 PATH 与 runner 进程的 PATH 是两回事（见 docs/machines/01-机器事实快照.md §9.0：查进程真实
# 环境要用 ps eww，不能用 which），所以这里从已部署的启动方式里取 PATH，取不到就判失败，
# 绝不退化成"按我的 shell 试一下，通了就算 OK"。
echo "==> 前置条件校验"
fail=0
check() {
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then
    echo "  [OK] $desc"
  else
    echo "  [MISS] $desc"
    fail=1
  fi
}
check "Xcode CLT 就绪" xcodebuild -version

# 取某个启动器里 `export PATH="..."` 的值（~ 与 $HOME 展开成当前用户的家）。
# 不经管道取首行：pipefail 下 `| head -1` 会让 sed 吃到 SIGPIPE 而变成假失败。
path_of_launcher() { # file
  local raw
  [ -f "$1" ] || return 1
  raw="$(sed -n 's/.*export PATH="\([^"]*\)".*/\1/p' "$1")" || return 1
  raw="${raw%%$'\n'*}"
  [ -n "$raw" ] || return 1
  raw="${raw/#\~/$HOME}"
  printf '%s' "${raw//\$HOME/$HOME}"
}

PLIST="/Library/LaunchDaemons/com.forge.native-runner.plist"
plist_path="$(path_of_launcher "$PLIST")" || plist_path=""
start_path="$(path_of_launcher "$FORGE_HOME/start.sh")" || start_path=""

# 判据只认**一个**环境：生产上 runner 由谁拉起，就用谁的 PATH。plist 在优先（LaunchDaemon
# 是生产形态），否则退回 start.sh（手动启动那条路）。两个都取不到就判失败——不拿当前登录
# shell 的 PATH 兜底：那个环境跟 runner 进程无关，在它上面跑通等于什么都没验。
if [ -n "$plist_path" ]; then
  decisive_label="plist（生产 LaunchDaemon）"; decisive_src="$PLIST"; decisive_path="$plist_path"
elif [ -n "$start_path" ]; then
  decisive_label="start.sh（手动启动）"; decisive_src="$FORGE_HOME/start.sh"; decisive_path="$start_path"
else
  decisive_label=""
fi

# 在指定 PATH 下跑一条命令，**原样打印输出与退出码**再给结论（只打结论的探针，坏了也不会响）。
# stdout 与 stderr 分开取：实测 `pod --version` 在非 UTF-8 终端下第一行是
# `WARNING: CocoaPods requires your terminal to be using UTF-8 encoding`，两流一混，
# 打出来的"版本"就成了那句警告——看起来正常、实际把结论的原始依据换掉了。
probe_tmp_err="$(mktemp)"
trap 'rm -f "$probe_tmp_err"' EXIT   # 提前 exit 也要清（[MISS] 分支就是一条错误路径）
probe_in() { # path cmd
  local p="$1" cmd="$2" rc=0 out err first
  out="$(env -i PATH="$p" HOME="$HOME" USER="${USER:-$(id -un)}" "$cmd" --version 2>"$probe_tmp_err")" || rc=$?
  err="$(cat "$probe_tmp_err")"
  first="$(printf '%s\n' "$out" | sed '/[^ ]/!d' | sed -n '1p')"
  if [ "$rc" -eq 0 ] && [ -n "$first" ]; then
    printf '  [OK] %s --version → %s\n' "$cmd" "$first"
    if [ -n "$err" ]; then printf '       （stderr，不影响判定）%s\n' "$(printf '%s\n' "$err" | sed -n '1p')"; fi
    return 0
  fi
  printf '  [MISS] %s --version（退出码 %s）\n' "$cmd" "$rc" >&2
  printf 'stdout:\n%s\n' "$(printf '%s\n' "$out" | sed 's/^/         /')" >&2
  printf 'stderr:\n%s\n' "$(printf '%s\n' "$err" | sed 's/^/         /')" >&2
  return 1
}

plist_user=""
if [ -f "$PLIST" ]; then
  # 取 <key>UserName</key> 之后**第一个** <string> 的内容。用 awk 而不是 sed 的 `n`：
  # `n` 假设 string 一定在下一行，而 plist 里 key 与 string 也可能同行（实测被我从同行格式里
  # 抓到了后面 ProgramArguments 的 `-lc`，把一个参数名当成用户名报了出去）。
  plist_user="$(awk '
    /<key>UserName<\/key>/ { want = 1 }
    want && /<string>/ { sub(/.*<string>/, ""); sub(/<\/string>.*/, ""); print; exit }
  ' "$PLIST" 2>/dev/null)" || plist_user=""
  plist_user="${plist_user%%$'\n'*}"
fi

if [ -n "$decisive_label" ]; then
  printf '==> 工具链校验（判据环境：%s，PATH 取自 %s）\n' "$decisive_label" "$decisive_src"
  # HOME 必须一起打出来（verify-lead 指出）：PATH 是从 **runner 用户**的 plist 取的，而这里探测用的
  # HOME 是**跑 init.sh 这个人**的。ruby/pod 这两个命令里只有 ruby 保证不碰 HOME，pod 会——
  # CocoaPods 的配置/仓库目录默认在 ~/.cocoapods，rubygems 的 user-install 也在 ~ 下。
  # 两个用户不是同一个时，判定就只覆盖"PATH 解析得到 pod"这一半，不覆盖"那个用户的 HOME 下
  # 真的有它要写的 gem/CocoaPods"那一半。不声明这一点，这里可能长出一个假绿。
  printf '    PATH=%s\n    HOME=%s（当前用户 %s%s）\n' "$decisive_path" "$HOME" "$(id -un)" \
    "$([ -n "$plist_user" ] && printf '，plist 的 UserName=%s' "$plist_user")"
  if [ -n "$plist_user" ] && [ "$plist_user" != "$(id -un)" ]; then
    printf '    ⚠️ 不同用户：本次判定对 PATH 成立，对 HOME 派生物（~/.cocoapods、~/.gem 等）不成立。\n' >&2
    printf '       要完整等价，必须以 %s 身份跑本脚本；不这么做是因为把探测指进别人的家目录，\n' "$plist_user" >&2
    printf '       轻则因权限报假红、重则以当前身份在 %s 的家里留下 root/别人的文件。\n' "$plist_user" >&2
  fi
  probe_in "$decisive_path" ruby || fail=1
  probe_in "$decisive_path" pod || fail=1
  # 另一个环境只作原始事实列出，不参与判定：它不匹配生产形态，判它只会误导。
  if [ -n "$plist_path" ] && [ -n "$start_path" ] && [ "$plist_path" != "$start_path" ]; then
    printf '    （参考）另一条启动路径 %s 的 PATH 与判据不同，未判定：\n        %s\n' "$FORGE_HOME/start.sh" "$start_path"
    printf '    ⚠️ 两条启动器的 PATH 不一致，本身就是缺陷源——照哪条起，决定 pod 找不找得到。\n'
  fi
else
  echo "  [MISS] 取不到 runner 将使用的 PATH（既没有可读的 ${PLIST}，也没有 ${FORGE_HOME}/start.sh）" >&2
  echo "         刻意不降级用当前 shell 的 PATH 判 ruby/pod——那会给出一个与 runner 环境无关的绿灯。" >&2
  echo "         本脚本已部署 start.sh；配好它（或 plist）后重跑。" >&2
  fail=1
fi

if [ "$fail" -ne 0 ]; then
  echo "==> 前置条件不满足，详见上方 [MISS] 项；wrapper 与目录已就绪。"
  exit 1
fi
echo "==> 初始化完成。下一步：放 runner.toml 到 $FORGE_HOME/，再用 deploy-macos-native/runner.plist 或 start.sh 启动。"
