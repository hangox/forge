#!/bin/bash
# 手动启动 macOS native runner（非 launchd 方式），把"怎么启动"这一机器专属知识固化下来。
# 关键：ruby 3.2.10 排最前是为了 example-org mac mini 那台——它实测三台机器，pod 的 binstub 是三种不同形态（`head -1` 量出来的，不是推测）：
#   example-org mac mini   ~/.rubies/ruby-3.2.10/bin/pod → #!/usr/bin/env ruby（env 形态：PATH 里 ruby 排错 → GemNotFoundException，本机踩过）
#   runner-mac-2         ~/.gem/ruby/2.6.0/bin/pod     → #!/System/Library/.../2.6/usr/bin/ruby（绝对路径：压根不看 PATH 里的 ruby）
#   dev-mbp-01      /opt/homebrew/bin/pod         → #!/bin/bash（Homebrew 包装脚本）
# ⇒ **既不能假设"pod 一定按 env 找 ruby"，也不能假设"哪个目录里一定有 pod"**。
#    唯一跨机器成立的判据是：在 job 真正会拿到的 PATH 下，把 `pod --version` 跑出**返回值**
#    （`command -v pod` 找得到不算数——上面三种形态里，前两种会 127/126，第三种还可能装错 gem env）。
# 真正的不变量也不是"必须 ruby 3.2.10"：runner-mac-2 用系统 ruby 2.6.10 + pod 1.11.3
# （在 ~/.gem/ruby/2.6.0/bin）已经真机跑通过 simulator-build。
# 所以这里**两个 gem bin 目录都塞进去**、顺序决定命中谁，不做"探测哪个存在"的判断逻辑：
#  - 有 ruby-install 的机器（example-org mac mini）命中第一项；
#  - 只有系统 ruby + gem --user-install 的机器（runner-mac-2 那一类）命中第二项；
#  - 第三台（本机）pod 在 /opt/homebrew/bin，本来就在 PATH 里，两项都不命中也无害；
#  两项都不存在时 PATH 退化成 /usr/bin:...，pod 找不到 → 构建失败是响的，不是静默的。
# ⚠️ 第二项里的 2.6.0 是 Apple 自带 ruby 的 gem 目录版本，macOS 大版本升级若改动它，这里会失配；
#    失配的表现是 init.sh 的 pod 校验报 [MISS]（响亮），不是"看起来配好了其实没用"。
set -euo pipefail

FORGE_HOME="${FORGE_HOME:-$HOME/forge-native}"
export PATH="$HOME/.rubies/ruby-3.2.10/bin:$HOME/.gem/ruby/2.6.0/bin:/usr/bin:/bin:/usr/sbin:/sbin"
# 必须显式设 RUST_LOG：main.rs 用 EnvFilter::from_default_env()，RUST_LOG 未设时默认只输出
# ERROR——runner 会"活着但完全静默"，心跳/领活/注册日志全看不见（升级 v0.8.0 时实测撞过）。
export RUST_LOG="${RUST_LOG:-info}"

cd "$FORGE_HOME"
if [ ! -x bin/forge-runner ]; then
  echo "缺少 $FORGE_HOME/bin/forge-runner，请先构建并部署二进制（cargo build --release -p forge-runner）。" >&2
  exit 1
fi

# ⚠️ bash 3.2（macOS 自带）的坑：变量名后紧跟全角字符（如「，」）时，bash 3.2 会把全角字符的
# 首字节吞进变量名，导致 `$FORGE_HOME，` 被解析成不存在的变量 `FORGE_HOME�`，set -u 下直接
# "unbound variable"。必须用 `${FORGE_HOME}` 花括号切断边界（2026-09-01 真机首次执行 start.sh 撞出）。
echo "==> 启动 forge-runner（cwd=${FORGE_HOME}，PATH 首位 rubies/3.2.10，随后 ~/.gem/ruby/2.6.0/bin）"
# nohup 脱管：SSH 断开后进程不被 SIGHUP 杀掉。
# 注意：不能用 setsid——那是 Linux util-linux 的东西，macOS 上没有。而且它在这里跑在后台 job
# 里（`... &`），set -e 捕捉不到 command not found，脚本会照样打印"已后台启动"而 runner 根本没
# 起来，是静默失败。macOS 下 nohup 已足够。
nohup ./bin/forge-runner --config runner.toml >> runner.log 2>&1 &
echo "已后台启动，PID=$!，日志 tail -f $FORGE_HOME/runner.log"
