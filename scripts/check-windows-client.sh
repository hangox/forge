#!/usr/bin/env bash
#
# Windows client 的**编译守卫**（docs/design/34 批次 1 的验收动作）。
#
# ── 为什么存在 ────────────────────────────────────────────────────────────────
# 批次 1 的目标是"删掉 Windows 编译路径里的无条件 Unix API"。这件事有一个很不讨喜的
# 性质：**它在 macOS/Linux 上永远是绿的**——`cfg(windows)` 那半边压根不参与编译，写错了、
# 漏改了、甚至整个模块引用了一个不存在的 API，本仓库现有 CI（Linux + macOS）**一次也发现
# 不了**。而它的失败形态恰好是最贵的那种：等到真机搭好 Windows 环境时才炸，那时"谁是坏的"
# 已经是一周前的代码。
#
# 所以本脚本做的是：在**非 Windows 宿主上**也把 `cfg(windows)` 编一遍（交叉检查），
# 让"Windows 编译路径坏了"这件事在提交时就响。
#
# ── 它能证明什么、不能证明什么（照 docs/design/34 §六 的诚实边界写）─────────────
# ✅ 能证明：`cfg(windows)` 的代码在**类型层**成立（API 名字/签名/借用都对得上）。
# ❌ 不能证明（**不要把它读成"Windows client 已支持"**）：
#    - 运行时语义：命名管道真的能建、ACL 真的挡得住别的用户、Job Object 真的回收孙进程；
#    - MSVC 链接（交叉检查只到 `cargo check`/`clippy`，不 link）；
#    - x86_64 目标上的 `cfg(target_arch)` 分支（这里用的是 windows-**gnu** 目标，
#      `cfg(windows)` 与 `cfg(target_os = "windows")` 都成立，所以 Windows 代码路径确实被编到了；
#      ABI 差异不影响类型检查）。
#    上面每一项的原生验收清单见 docs/design/34 §5.2。
#
# ── 为什么需要 zig ────────────────────────────────────────────────────────────
# 依赖树里有 `ring`（经 iroh 的 tls-ring feature），它的 build.rs 会用 C 编译器为目标平台
# 编一段 C。非 Windows 宿主上默认那个 `cc` 打不到 Windows SDK 头文件（`assert.h` 就找不到），
# 于是**依赖先崩、自己的代码一行都没编到**。zig 自带一套 Windows 头文件与 libc，把它当 CC
# 就能过这一关。容器/CI 上没装 zig 时的正解是换真 Windows 宿主（docs/design/34 §4.2），
# 不是在这里改写 C 依赖。
#
# 用法：
#   scripts/check-windows-client.sh              # check + clippy(-D warnings)
#   scripts/check-windows-client.sh --check-only # 只做 check（更快）
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

CHECK_ONLY=0
[ "${1:-}" = "--check-only" ] && CHECK_ONLY=1

TARGET="${FORGE_WINDOWS_TARGET:-x86_64-pc-windows-gnu}"
PKG="${FORGE_WINDOWS_PKG:-forge-client}"

# ── 目标 std 必须已安装（缺了会得到一句很难懂的 "can't find crate for `core`"）────
# 实测踩过：`rustup target add` 装到的是**默认工具链**，而本仓库被 `rust-toolchain.toml`
# 钉在 1.91 上 ⇒ 目标装到了，编译时仍然找不到 core，报错看起来像"工具链坏了"。
TOOLCHAIN_ARGS=()
if [ -f rust-toolchain.toml ]; then
  # 直接用 TOML 里那个 channel 值（`1.91`）——rustup 认这种"浮动到该线最新补丁"的写法，
  # 且跟本文件上面那句"三处解析到同一条线"的语义一致。**不要截成 `1`**：那不是一条工具链名。
  CHANNEL="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml | head -1)"
  [ -n "$CHANNEL" ] && TOOLCHAIN_ARGS=(--toolchain "$CHANNEL")
fi
if ! rustup target list --installed "${TOOLCHAIN_ARGS[@]}" 2>/dev/null | grep -qx "$TARGET"; then
  echo "✕ 目标 $TARGET 未安装。先装到**本仓库钉住的那条工具链**上：" >&2
  echo "    rustup target add $TARGET ${TOOLCHAIN_ARGS[*]}" >&2
  exit 1
fi

# ── 宿主是 Windows 时直接用默认 CC；否则要求 zig 并套一层 wrapper ────────────────
ENV_ARGS=()
WRAPPER=""
if [ "$(uname -s)" != "MINGW"* ] && [ "$(uname -s)" != "MSYS"* ] && [ "$(uname -s)" != "CYGWIN"* ]; then
  if ! command -v zig >/dev/null 2>&1; then
    echo "✕ 非 Windows 宿主上做交叉检查需要 zig（理由见本脚本文件头）。" >&2
    echo "  没有 zig 时，请在真实 Windows 宿主上跑同样的命令（docs/design/34 §4.2）。" >&2
    exit 1
  fi
  WRAPPER="$(mktemp -t forge-zigcc)"
  # cc-rs 认定 "zig cc" 是 gcc 家族，会补一个 GNU 风格的 `--target=<rust triple>`，
  # 而 zig 不认这个 target 名（报 UnknownOperatingSystem）⇒ 把它丢掉，改用 zig 自己的写法。
  cat > "$WRAPPER" <<'EOF'
#!/bin/bash
args=()
for a in "$@"; do
  case "$a" in
    --target=*) ;;
    *) args+=("$a") ;;
  esac
done
exec zig cc -target x86_64-windows-gnu "${args[@]}"
EOF
  chmod +x "$WRAPPER"
  trap 'rm -f "$WRAPPER"' EXIT
  ENV_ARGS=(
    "CC_x86_64_pc_windows_gnu=$WRAPPER"
    "AR_x86_64_pc_windows_gnu=zig ar"
  )
fi

run() {
  echo "+ $*"
  env "${ENV_ARGS[@]}" "$@"
}

echo "── cargo check（${TARGET}，含 --all-targets：lib + bin + 集成测试都编）──────────"
run cargo check --target "$TARGET" -p "$PKG" --all-targets --locked || exit 1

if [ "$CHECK_ONLY" -eq 0 ]; then
  echo "── cargo clippy -D warnings（同上范围）─────────────────────────────────────"
  run cargo clippy --target "$TARGET" -p "$PKG" --all-targets --no-deps --locked -- -D warnings || exit 1
fi

cat <<'NOTE'

✓ Windows 编译路径成立（类型层）。
  ⚠️ 这不等于「Windows client 已支持」：命名管道/ACL/Job Object 的**运行时**语义、
  MSVC 链接、真实 exe 更新都没验过——原生验收清单见 docs/design/34 §5.2。
  ⚠️ `cargo test -p forge-client` 在 Windows 上**现在会红**（大量用例依赖 `sh`/`ps`，
  本轮只保证编译通过）。加 Windows CI job 之前先做测试的跨平台化，清单见
  docs/design/34 的批次 2/3。
NOTE
