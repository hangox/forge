#!/usr/bin/env bash
#
# forge skill 的 flag 白名单守卫。
#
# ── 为什么存在 ────────────────────────────────────────────────────────────────
# 这个 skill 的作用是让 AI **自己决定命令**。AI 决定命令的依据，就是它在 SKILL.md 里
# 看见的 flag 示例和 flag 表——**看得见就会顺手抄上**。所以「某个 flag 不该进日常构建」
# 这件事，靠在 SKILL.md 里写一句"不要用它"是防不住的：那句话本身就把用法教给了 AI。
# 唯一有效的形态是**让它在 skill 里根本不出现**。
#
# 但"不出现"是一种缺席，缺席不会报警：下一个人只要顺手把 CLI 新加的 flag 补进 skill
# 的 flag 表（`docs/design/18` §8.5.2 甚至明文要求"skill 必须与 CLI 同版本更新"，
# 补全是完全合理的动作），防线就没了，而且没有任何地方会响。
#
# 这个脚本就是那个"会响的东西"：SKILL.md 里出现了白名单以外的 flag ⇒ 当场失败，
# 并把该去读哪一节告诉他。**它不需要执行者事先知道这条规矩。**
#
# ── 当前明确被挡在外面的（不要把它们加进 ALLOWED） ────────────────────────────
#   --runner   per-job 把构建钉死到指定 runner。仅测试/排障用（新机验收、复现只在
#              某台机器上出现的失败、多机 A/B）。日常用会绕开调度器的选路与负载均衡。
#              背景与正当用法见 docs/design/18-iOS远程构建实施与验证计划.md §8.5.5。
#
# 真的需要放行一个新 flag 时：先读上面那一节，确认它属于「日常构建」而不是「运维/排障」，
# 再把它加进 ALLOWED —— 改这个数组这件事本身，就是那道人工闸。
#
# ── 为什么放在 scripts/ 而不是 forge-cc-plugin/ ──────────────────────────────
# `forge-cc-plugin/` 整个目录会被 rsync 到 `hangox/forge-plugins` 插件市场、装到每台开发机上。
# 本文件的注释里写着被禁 flag 的名字和用法——放进那个目录，等于把它随插件发给了所有人，
# 正好毁掉"让 AI 看不见它"这个唯一有效的形态。检查器留在仓库里，被检查的东西才发出去。
#
# 用法：bash scripts/check-skill-flags.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DIR="$(cd "${HERE}/../forge-cc-plugin" && pwd)"

# skill 里允许出现的 flag 字样全集（含反面示例：`--version` / `--artifact` 是"不要这么用"
# 的举例，`--no-daemon` 是 gradle 自己的参数，`--help` 出现在白名单规则的说明里，
# `--keepParent`/`--sequesterRsrc` 是 macOS `ditto` 自己的参数——iOS 产物打包成单文件归档时
# 用到，跟 `--no-daemon` 同一性质：不是 forge 的 flag，出现在示例命令里是给另一个工具的）。
ALLOWED=(
  --replace --no-pull --relay --no-relay --wait-timeout
  --no-daemon --artifact --version --help
  --keepParent --sequesterRsrc --no-open
)

# 3b 架构裁定（2026-11-25）：日常 SKILL.md 依然严禁出现 `--tag`，防止 AI 在常规构建里顺手
# 选机打散负载均衡；仅排障参考 `references/troubleshooting.md` 允许记录 `forge runners` 配合
# `--tag` 的定向机器测试与单机环境故障临时绕过用法。
TROUBLESHOOTING_ALLOWED=(--tag)
TROUBLESHOOTING_REF="${DIR}/skills/forge/references/troubleshooting.md"

# 【覆盖面：不写死文件清单】写死清单的话，将来有人往插件里加第二个 skill 或一份参考文档，
# 这里扫不到它却照样打印"✓ 通过"——"我扫的范围不完整"和"真的干净"在输出上一模一样。
# 所以枚举 forge-cc-plugin/ 下的**全部**文件，只排除 bin/（CI 塞进去的二进制与校验和，
# 是生成物、已 gitignore）。同时把扫描到的文件数打出来，范围塌了看得见。
FILES=()
while IFS= read -r -d '' f; do
  FILES+=("${f}")
# 兼容性：用 `!` 而不是 `-not`、不接 `sort -z`——这个脚本也在 CI 的 alpine 镜像里跑，
# 那里的 find/sort 是 busybox 版，`-not` 与 `sort -z` 的支持度不如 `!` 稳。
# 代价只是输出顺序变成文件系统顺序（不影响判定，判定只看有没有越界 flag）。
done < <(find "$DIR" -type f ! -path "$DIR/bin/*" -print0)

# 另一半：清单不写死，但**必须存在**的几个文件要单独断言——否则 SKILL.md 被改名/删掉时，
# "0 个文件里没有违规 flag" 同样会打印通过。
MUST_EXIST=(
  "$DIR/skills/forge/SKILL.md"
  "$DIR/.claude-plugin/plugin.json"
  "$DIR/.codex-plugin/plugin.json"
)

fail=0
for f in "${MUST_EXIST[@]}"; do
  if [ ! -f "$f" ]; then
    echo "✕ 必须存在的待检文件不见了：${f} —— 检查覆盖面变了，这不是「通过」" >&2
    fail=1
  fi
done
if [ "${#FILES[@]}" -eq 0 ]; then
  echo "✕ 在 ${DIR} 下没扫到任何文件 —— 探针坏了，不是「通过」" >&2
  fail=1
fi
echo "扫描范围：${DIR} （排除 bin/），共 ${#FILES[@]} 个文件"
echo
for f in "${FILES[@]}"; do
  # 原始事实先打出来：探针坏掉时，"扫到 0 个 flag"和"真的干净"长得一模一样。
  # 🔴 2026-09-08 修：字符类原来只认小写（`--[a-z]...`），会把 camelCase 的第三方工具 flag
  # （比如 macOS `ditto` 的 `--keepParent`/`--sequesterRsrc`）从大写字母处截断成 `--keep`/
  # `--sequester`——白名单外检查照样能拦下这类被截断的字样，但拦下的名字是假的，
  # 会让人往 ALLOWED 里加一个不存在的 flag 名字。改成大小写都认，抓到的就是真实的完整 flag。
  found="$(grep -oE -- '--[a-zA-Z][a-zA-Z0-9-]*' "$f" | sort -u)"
  echo "── $f"
  if [ -z "$found" ]; then
    echo "   （未出现任何 flag 字样）"
  else
    echo "$found" | sed 's/^/   /'
  fi
  while IFS= read -r flag; do
    [ -n "$flag" ] || continue
    ok=0
    for a in "${ALLOWED[@]}"; do
      [ "$flag" = "$a" ] && ok=1 && break
    done
    if [ "$ok" -eq 0 ] && [ "$f" = "$TROUBLESHOOTING_REF" ]; then
      for a in "${TROUBLESHOOTING_ALLOWED[@]}"; do
        [ "$flag" = "$a" ] && ok=1 && break
      done
    fi
    if [ "$ok" -eq 0 ]; then
      echo "✕ ${f} 出现了白名单以外的 flag：${flag}" >&2
      fail=1
    fi
  done <<< "$found"
done

echo
# ── 定向否定断言：单横线的 PowerShell 参数（2026-09-15 补，reviewer 发现的盲区）──────────
# 🔴 **上面那个闸只认双横线**（`grep -oE -- '--[a-zA-Z][a-zA-Z0-9-]*'`），而 PowerShell 的参数是
#    单横线。三组实测（2026-09-15）：正对照通过 ✅ / 往 SKILL.md 注入 `-Platform` **照样通过** 🔴 /
#    注入 `--platform` 正确报错 ✅ ⇒ 闸机制本身没坏，是单横线不在它的识别范围内。
#    而 `-Platform` 正是 `install-forge.ps1` 里明确标注「**仅供测试注入**、日常不要传」的那个参数
#    ——它一个字样都不该进 skill，连"不要用它"都不该写（那句话本身就是用法教学）。
#
# 🔴 **范围必须只圈 SKILL.md，不能扩到整个插件目录**：`install-forge.ps1` 自己合法地含有
#    `[string]$Platform` 与一整套关于它的注释，拍平产物也一样——扩大范围会当场假阳性。
#
# 为什么不把上面那个双横线正则改成"也认单横线"：那会命中 `-C` / `-q` / `-NoProfile` / `-c`
# 这类完全合法的参数，把闸变成一片假阳性，最后谁也懒得看它。
#
# ⚠️ 路径写全（`${DIR}` 是 `forge-cc-plugin`，SKILL.md 在它下面的 `skills/forge/`）：
#    第一版我写成 `${DIR}/SKILL.md`，于是每次跑都打「找不到 ⇒ 这条断言没跑」，而**退出码也是 1**
#    ——"探针坏了"和"真的有问题"在退出码上分不开，只能靠读那行消息（这正是本仓库反复点名的形状）。
SKILL_MD="${DIR}/skills/forge/SKILL.md"
MAX_SKILL_BODY_BYTES=24000
if [ -f "$SKILL_MD" ]; then
  if grep -q -- '-Platform' "$SKILL_MD"; then
    echo "✕ ${SKILL_MD} 出现了 -Platform —— 这是 install-forge.ps1 的【测试注入口】，" >&2
    echo "  skill 是给 AI 读的，写进去（哪怕写成「不要用它」）就等于教它用。删掉再提交。" >&2
    fail=1
  else
    echo "✓ 定向断言：SKILL.md 里没有 -Platform（单横线的测试注入口）"
  fi

  # ── Antigravity SKILL.md 24 KB 正文上限守卫（剥离 YAML frontmatter 后统计 UTF-8 字节）──
  # 说明：兼容 macOS 与 CI 的 alpine/busybox（只依赖 awk 与 wc -c，不依赖 python3/node）。
  frontmatter_closed="$(awk '
    { sub(/\r$/, "") }
    NR == 1 { if ($0 != "---") { print "no-start"; exit } next }
    $0 == "---" { print "ok"; exit }
  ' "$SKILL_MD")"
  if [ "$frontmatter_closed" != "ok" ]; then
    echo "✕ ${SKILL_MD} 缺少合法闭合的 YAML frontmatter（首行与结束行须为 ---）" >&2
    fail=1
  else
    skill_total_bytes="$(wc -c < "$SKILL_MD" | tr -dc '0-9')"
    skill_body_bytes="$(awk '
      BEGIN { fm = 0 }
      {
        raw = $0
        sub(/\r$/, "")
        if (NR == 1 && $0 == "---") { fm = 1; next }
        if (fm == 1 && $0 == "---") { fm = 2; next }
        if (fm == 2) { printf "%s\n", raw }
      }
    ' "$SKILL_MD" | wc -c | tr -dc '0-9')"
    if [ -z "$skill_body_bytes" ] || [ "$skill_body_bytes" -gt "$MAX_SKILL_BODY_BYTES" ]; then
      echo "✕ ${SKILL_MD} 正文体积为 ${skill_body_bytes:-unknown} 字节（全文 ${skill_total_bytes} 字节），" >&2
      echo "  超过 Antigravity 上限 ${MAX_SKILL_BODY_BYTES} 字节 —— 超出部分会被静默截断且 strict 校验失败。" >&2
      echo "  请把非运行时说明拆入 skills/forge/references/ 后再提交。" >&2
      fail=1
    else
      echo "✓ 体积门禁：SKILL.md 正文 ${skill_body_bytes} 字节 / 全文 ${skill_total_bytes} 字节（上限 ${MAX_SKILL_BODY_BYTES} 字节）"
    fi
  fi
else
  echo "✕ 找不到 ${SKILL_MD} —— 这条定向断言没跑，不能算「通过」" >&2
  fail=1
fi

echo
if [ "$fail" -ne 0 ]; then
  cat >&2 <<'MSG'
✕ 未通过。skill 是给 AI 读的：它看见的每个 flag 都可能被抄进日常构建命令。
  先读 docs/design/18-iOS远程构建实施与验证计划.md §8.5.5，确认这个 flag 属于
  「日常构建」而不是「运维/排障」；确属日常再把它加进本脚本的 ALLOWED 数组。
MSG
  exit 1
fi
echo "✓ 通过：以上文件里出现的 flag 全部在白名单内（白名单共 ${#ALLOWED[@]} 项）"
