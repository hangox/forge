---
name: forge-git
description: >-
  forge 仓库的 git 远端拓扑与操作规范。判断本地落后多少、推送到哪个远端、同步校准落后的 main、处理 non-fast-forward 推送失败、新建/清理 worktree、多 agent 协作下确认提交归属、大文件与生成物的入库判定（该 ignore 还是走 LFS）。当用户说"提交""推送""push""pull""同步分支""更新分支""落后多少""rebase""合并""冲突""worktree""推到哪""推送失败""这个大文件要不要提交""加 ignore""上 LFS""产物入库"时使用。
---

# forge 仓库的 Git 操作规范

## 统领意图

多工作树、多 Agent 协作下的 git 操作，最昂贵的错误往往不是命令语法写错，而是**问错了远端**、**误用假快进判据**，或**把未验证的新增文件/别人的改动一起推了上去**。动手前永远先核对 URL 与当前分支祖先关系。

---

## 一、远端核查：先看 URL，不凭名字猜测

```bash
git remote -v
```

- 确认 `origin` 指向预期的开源主仓（`https://github.com/hangox/forge.git` 或你的 fork）以及是否有多个 `pushurl`；如果存在 `upstream`，区分上游仓与个人 fork。
- 打发布 Tag（`vX.Y.Z`）前，务必再次执行 `git remote -v` 与 `git ls-remote origin main`，确认推送目标正是触发 GitHub Actions 发布流水线的仓库。

---

## 二、判断落后多少与能否快进的唯一正确姿势

```bash
# ① 只读探测远端最新位置
git ls-remote origin main

# ② 拉取更新并计算精确差距
git fetch origin
git rev-list --left-right --count origin/main...HEAD   # <落后> <领先>

# ③ 查看远端新增提交
git log --oneline HEAD..origin/main
```

### 能否快进的唯一判据：`git merge-base --is-ancestor`

```bash
git fetch origin
git merge-base --is-ancestor origin/main HEAD \
  && echo "✅ 可快进" \
  || echo "🔴 分叉了 —— 先 rebase 再核对提交，不要 --force 或盲目 merge"
```

不要只比较 `git ls-remote` 与本地 `origin/main` 的 SHA——那只证明本地远端引用未过期，不能证明你的 `HEAD` 包含远端提交。

---

## 三、提交与推送流程（共享树安全边界）

1. **禁止破坏性清理**：在共享工作树中严禁执行 `git reset --hard`、`git checkout <file>`、`git clean`、`git commit --amend`。
2. **精确暂存并核对 index**：
   - 使用 `git add <精确文件路径>`（新增未跟踪文件尤其注意核对 `git status` 与 `git diff --cached --name-status`）。
   - 若只需要撤销自己的某处修改，先对比 `git diff` 手工还原自己的改动，不要整文件覆盖。
3. **推送前核对全部待推提交**：
   ```bash
   git log --oneline origin/main..HEAD
   git push origin HEAD:main
   git ls-remote origin main   # 核对远端已推进
   ```

---

## 四、Git Worktree 生命周期

- 新建 worktree 默认统一放在项目根目录 `.worktrees/<名称>`（确认 `.worktrees/` 已在 `.gitignore` 中忽略）：
  ```bash
  git worktree add .worktrees/<name> -b <branch-name> origin/main
  ```
- 若当前 worktree 需要运行 Rust 编译，先协调 `CARGO_TARGET_DIR` 复用或隔离策略（见 `forge-test` skill）。
- 任务完成且提交合并后及时清理：
  ```bash
  git worktree remove .worktrees/<name>
  git worktree prune
  ```

---

## 五、大文件与生成物入库判定

- 编译产物（`target/`、`dist/`、`node_modules/`、`*.apk`、`*.ipa`）、本地运行状态（`.forge/outputs/`、`.forge/logs/`）与密钥材料一律加入 `.gitignore`，严禁入库。
- 普通文档与验收截图（单张通常 < 1 MB）直接入库；单文件超过 `10 MB` 时必须停下来核对是否确实需要入库或改为外部 Release 资产，不把二进制构建产物提交进 git 历史。
