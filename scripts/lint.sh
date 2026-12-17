#!/usr/bin/env bash
# 仓库级别的提交前检查入口。
#
# 起因：manager/src/db/model-bridge.ts 曾经混进一个字面 NUL 字节（不是转义
# `\0`，是真的 0x00），功能全绿（416 个测试都过），但这个文件从此被 git 当
# 二进制处理——`git diff` 只会显示 "Binary files ... differ"，逐行 code
# review 直接失效。这条和 tests/integration/harness/LINT.md 记录的
# "全角标点混进变量名，bash 静默换了变量" 是同一族问题：**不可见字符/字节
# 混进源码，逃过所有功能测试，只在人眼看不出来的地方（git 的二进制探测、
# bash 的变量名解析）出问题**。见 scripts/LINT.md 的完整记录。
#
# 用法：
#   scripts/lint.sh
#
# 跑八类检查：
#   1. 全仓 NUL 字节扫描（本文件的主要新增部分）
#   2. tests/integration/ 下 shell 脚本的检查（shellcheck + SC2250 + 全角
#      标点扫描）——委托给 tests/integration/harness/lint.sh，逻辑不重复。
#   3. cargo clippy --all-targets（2026-08-18 补，起因见下）
#   4. forge skill 的 flag 白名单守卫（2026-09-02 补，起因见 scripts/check-skill-flags.sh
#      文件头与 docs/design/18 §8.5.5）——同样是「能移进脚本的规则，不要留在人的记忆里」。
#   5. tests/ 下测试脚本的「固定 FORGE_HOME」守卫（2026-09-16 补，见
#      scripts/check-test-fixed-forge-home.sh 文件头与 docs/design/38 §7.2）。
#      🔴 **补它的理由本身就是那条纪律的实例**：那个守卫的文件头写着「修法不能是『下次注意』，
#      得是一个会响的东西——就是这个脚本」，**而它当时没有任何地方调用它**
#      （全仓引用只有 tests/ci-smoke/README.md 与 38 号文档）⇒ 它自己就是一句"人记得就跑"。
#   6. 前端 dist 新鲜度（2026-09-12 补，起因见下）——`ui-app/dist/` 是**入库**的，
#      改了前端源码不重建它，二进制里嵌的就还是旧页面。
#   7. 多端 Agent 配置与 Skills 一致性守卫（2026-11-24 补）——委托给
#      `scripts/check-agent-configs.ts`，校验 `AGENTS.md` / `CLAUDE.md` 入口壳、
#      `.claude/skills/` 与 `.agents/skills/` 1:1 单跳映射与 `SKILL.md` YAML frontmatter。
#   8. Antigravity 插件（forge-agy-plugin）类型、打包、MCP 集成测试与 dist 新鲜度（2026-11-24 补）。
#
# 【3 的起因】clippy 原来完全不在这个脚本里，靠每个人自己记得手动跑，还要记得
# 带 --all-targets——本次 WAL/幽灵事故排查里，开发者两次手动跑 `cargo clippy
# --no-deps`（不带 --all-targets）都显示干净，第三次顺手加上 --all-targets 才
# 发现 `#[cfg(test)]` 测试代码里一直有两条真实警告没被扫到（clippy 不加这个参数
# 默认不检查 test target）。这跟当天另一件事同一类："能移进脚本的规则，不要留在
# 人的记忆里"——所以直接收口进这里，不再要求每个人自己记得那个参数。
# -D warnings：让警告直接判失败，否则加了也只是多打几行没人看的字。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HERE}/.." && pwd)"

FAIL=0

echo "=== 1/8 全仓 NUL 字节扫描 ==="
echo "[lint] 扫描范围见 scripts/LINT.md「排除范围」一节；不依赖 file/git 各自的"
echo "[lint] 检测窗口（git 是前 8000 字节，file 的窗口不固定且和 git 不一致，"
echo "[lint] 已实测验证），直接读整个文件内容找 NUL——两者检测窗口的严格超集。"

# 扩展名白名单 + 几个无扩展名的关键文件名（Dockerfile / Cargo.lock / gradlew）。
# 只检查当前工作树：根目录下 .claude/worktrees 是其它分支副本，不属于本次改动；
# 精确排除该目录，不能排除整个 .claude（skills 内的源码/脚本仍必须受检查）。
NUL_FILES=()
while IFS= read -r -d '' f; do
  NUL_FILES+=("${f}")
done < <(find "${REPO_ROOT}" -type f \( \
    -name '*.ts' -o -name '*.tsx' -o -name '*.rs' -o -name '*.sh' \
    -o -name '*.json' -o -name '*.toml' -o -name '*.md' \
    -o -name '*.yaml' -o -name '*.yml' -o -name '*.drawio' \
    -o -name '*.sql' -o -name '*.mjs' -o -name '*.cjs' -o -name '*.js' \
    -o -name 'Dockerfile' -o -name 'Cargo.lock' -o -name 'gradlew' \
  \) \
  -not -path '*/node_modules/*' \
  -not -path '*/.git/*' \
  -not -path "${REPO_ROOT}/.claude/worktrees/*" \
  -not -path '*/target/*' \
  -not -path "${REPO_ROOT}/acme_android/*" \
  -not -path "${REPO_ROOT}/acme_iOS/*" \
  -not -path '*/.vuepress/dist/*' \
  -not -path '*/.vuepress/.cache/*' \
  -not -path '*/.vuepress/.temp/*' \
  -not -path '*/.idea/*' \
  -not -path '*/smoke/runtime/*' \
  -not -path "${REPO_ROOT}/incremental-test-logs/*" \
  -not -path "${REPO_ROOT}/third_party/*" \
  -print0)

echo "[lint] 共 ${#NUL_FILES[@]} 个文件纳入 NUL 扫描"

# 单个 python3 进程批量处理全部文件，比每个文件起一个进程快得多；
# 直接读整个文件的二进制内容判断 b'\x00' 是否存在，不截断、不依赖
# file(1)/git 各自的检测窗口大小。
NUL_REPORT="$(printf '%s\0' "${NUL_FILES[@]}" | python3 -c '
import sys

paths = sys.stdin.buffer.read().split(b"\0")
offenders = []
for p in paths:
    if not p:
        continue
    path = p.decode("utf-8", "surrogateescape")
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError as e:
        print(f"[lint] 警告：读取失败，跳过 {path}: {e}", file=sys.stderr)
        continue
    idx = data.find(b"\x00")
    if idx >= 0:
        offenders.append((path, idx, len(data)))

for path, idx, size in offenders:
    print(f"{path}: 第 {idx} 字节是 NUL（文件共 {size} 字节）")

sys.exit(1 if offenders else 0)
')" || FAIL=1

if [ -n "${NUL_REPORT}" ]; then
  echo "[lint] 发现含 NUL 字节的文件：" >&2
  echo "${NUL_REPORT}" >&2
elif [ "${FAIL}" -eq 0 ]; then
  echo "[lint] 全仓 NUL 扫描：未发现"
fi

echo ""
echo "=== 2/8 tests/integration/ 下 shell 脚本检查（委托） ==="
if ! "${REPO_ROOT}/tests/integration/harness/lint.sh"; then
  FAIL=1
fi

echo ""
echo "=== 3/8 cargo clippy --all-targets ==="
if command -v cargo >/dev/null 2>&1; then
  if ! (cd "${REPO_ROOT}" && cargo clippy --workspace --all-targets --no-deps -- -D warnings); then
    FAIL=1
  fi
else
  echo "[lint] 警告：本机没有 cargo，跳过 clippy 检查（CI 环境不应该出现这种情况）" >&2
  FAIL=1
fi

echo ""
echo "=== 4/8 forge skill flag 白名单守卫（委托） ==="
# 为什么在这儿：skill 是给 AI 读的，它会照抄看见的每个 flag；运维/排障专用 flag 混进
# SKILL.md 之后没有任何地方会响，直到有人发现构建全堆在一台机器上。详见该脚本文件头。
# ⚠️ 这里是「早」的那道，不是最终闸门——最终闸门在 .gitlab-ci.yml 的 sync-forge-plugin
# （打 tag = 发布），因为 scripts/lint.sh 本身也不在 CI 里，只挡得住记得跑它的人。
if ! bash "${REPO_ROOT}/scripts/check-skill-flags.sh"; then
  FAIL=1
fi

echo ""
echo "=== 5/8 tests/ 下测试脚本的「固定 FORGE_HOME」守卫（委托） ==="
# 为什么在这儿：测试脚本的 FORGE_HOME 一旦带上 $PID / 时间戳 / 随机数，`endpoint-secret.key`
# 就会每跑一次重新生成 ⇒ 每次运行都算一台"新机器" ⇒ 管理页机器下拉里多一个 `winTestHost (xxx)`。
# **这个失效是静默的**（脚本全绿、构建成功、退出码 0），只有管理页上多出来的那一行看得见
# ⇒ 它必须有一个自动的落点，而"记得手动跑"正是它自己要防的东西。详见该脚本文件头。
# ⚠️ 与上面那条同一个分寸：scripts/lint.sh 自己也不在 CI 里，这里只是"早"的那道闸门。
if ! bash "${REPO_ROOT}/scripts/check-test-fixed-forge-home.sh"; then
  FAIL=1
fi

echo ""
echo "=== 6/8 前端 dist 新鲜度（crates/forge-client/ui-app/dist 是入库的）==="
# 🔴 起因（2026-09-12，qa 发现的阻断性问题）：阶段 1/2B/3 的一整串前端改动（60+ 提交）
#   **从未重建 `dist/`**，而 `cargo build` 出的 forge 二进制经 rust-embed 嵌的正是它
#   ⇒ 真实二进制里跑的还是三个 tab 的旧页面（新 UI 一行都没有）。
#
# **同一个检查 CI 里早就有**（`.gitlab-ci.yml` 的 `test-client-ui`），它本身没写错、
#   判别力也实测过——问题是它的触发条件是 `merge_request_event` / `main`
#   ⇒ **本地特性分支上从来没跑过**（那条战线 39 个改 `ui-app/src` 的提交一个都没进过 pipeline）。
#   这一节就是那层缺失的本地闸门：**不依赖推分支**，改完前端当场就响。
#
# ⚠️ 判据与 CI 那步**逐字相同**（`npm run build` 之后 porcelain 必须为空），改一处就一起改。
# ⚠️ **这一节会真的重建 dist**——判据就是「重建之后有没有差异」，不重建判不了。
#    所以它会修改工作区里的 `dist/`（这正是它要报告的东西）；CI 那步也是这么干的。
# ⚠️ 前提：dist **跨平台字节一致**（`.gitignore` 与 ui-app/scripts/verify-ci-job-locally.sh
#    里实测过：macOS 与 CI 的 linux/amd64 重建结果 sha256 相同）⇒ 在 mac 上跑不会假红。
#    本机实测空转重建无差异。
if command -v npm >/dev/null 2>&1; then
  NPM_LOG="$(mktemp "${TMPDIR:-/tmp}/forge-lint-npm.XXXXXX")"
  if ! (cd "${REPO_ROOT}/crates/forge-client/ui-app" && npm run build) >"${NPM_LOG}" 2>&1; then
    echo "[lint] 🔴 前端构建失败——这一节的结论不成立（依赖没装？cd crates/forge-client/ui-app && npm ci）。输出：" >&2
    cat "${NPM_LOG}" >&2
    FAIL=1
  elif ! DIST_OUT="$(git -C "${REPO_ROOT}" status --porcelain --untracked-files=all -- crates/forge-client/ui-app/dist/)"; then
    # ⚠️ `git status` 自己有非零退出时**不能当成"无漂移"**——那是"查不了"，不是"干净"
    #（ui-app/scripts/verify-ci-job-locally.sh 的文件头记过这个真实的假绿）。
    echo "[lint] 🔴 git status 自身失败（不是「没有漂移」，是「查不了」）——闸门无从判定，判失败。" >&2
    FAIL=1
  elif [ -n "${DIST_OUT}" ]; then
    echo "[lint] 🔴 crates/forge-client/ui-app/dist/ 与源码不同步——改完前端必须 npm run build" >&2
    echo "[lint]    并把 dist/ 一起提交。（防两件事：改了 src 忘重建、有人手改 dist 里的文件。）" >&2
    echo "[lint] 实际差异：" >&2
    echo "${DIST_OUT}" >&2
    FAIL=1
  else
    echo "[lint] dist/ 与本次重建一致"
  fi
  rm -f "${NPM_LOG}"
else
  echo "[lint] 警告：本机没有 npm，跳过前端 dist 新鲜度检查（CI 的 test-client-ui 会兜）" >&2
  FAIL=1
fi

echo ""
echo "=== 7/8 多端 Agent 配置与 Skills 一致性守卫（委托） ==="
if command -v node >/dev/null 2>&1; then
  if ! node "${REPO_ROOT}/scripts/check-agent-configs.ts" --root "${REPO_ROOT}"; then
    FAIL=1
  fi
else
  echo "[lint] 警告：本机没有 node，跳过多端 Agent 配置一致性检查" >&2
  FAIL=1
fi

echo ""
echo "=== 8/8 Antigravity 插件类型、测试与 dist 新鲜度 ==="
if command -v npm >/dev/null 2>&1; then
  AGY_LOG="$(mktemp "${TMPDIR:-/tmp}/forge-lint-agy.XXXXXX")"
  if ! (cd "${REPO_ROOT}/forge-agy-plugin" && npm run typecheck && npm run build && npm test) >"${AGY_LOG}" 2>&1; then
    echo "[lint] 🔴 forge-agy-plugin 检查失败（依赖没装？cd forge-agy-plugin && npm ci）。输出：" >&2
    cat "${AGY_LOG}" >&2
    FAIL=1
  elif ! AGY_DIST_OUT="$(git -C "${REPO_ROOT}" status --porcelain --untracked-files=all -- forge-agy-plugin/plugin/dist/)"; then
    echo "[lint] 🔴 git status 自身失败 —— 无法判定 forge-agy-plugin/plugin/dist/ 新鲜度，判失败。" >&2
    FAIL=1
  elif [ -n "${AGY_DIST_OUT}" ]; then
    echo "[lint] 🔴 forge-agy-plugin/plugin/dist/ 与源码不同步——改完插件源码必须 npm run build" >&2
    echo "[lint]    并把 plugin/dist/ 一起提交。" >&2
    echo "[lint] 实际差异：" >&2
    echo "${AGY_DIST_OUT}" >&2
    FAIL=1
  else
    echo "[lint] forge-agy-plugin 通过，plugin/dist/ 与本次构建一致"
  fi
  rm -f "${AGY_LOG}"
else
  echo "[lint] 警告：本机没有 npm，跳过 Antigravity 插件检查" >&2
  FAIL=1
fi

echo ""
if [ "${FAIL}" -eq 0 ]; then
  echo "[lint] ============================================"
  echo "[lint] 全部检查通过"
  echo "[lint] ============================================"
  exit 0
else
  echo "[lint] ============================================"
  echo "[lint] 存在需要处理的问题，见上方输出"
  echo "[lint] ============================================"
  exit 1
fi
