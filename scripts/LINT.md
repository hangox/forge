# 仓库级别的提交前检查

`scripts/lint.sh` 用于尽早暴露源码里的不可见字节、shell 解析陷阱、clippy 与 skill flag 问题。实际扫描范围与通过情况以每次原始输出和退出码为准；它未接入 CI，当前已知失败与分诊入口见 [forge-test §一](../.claude/skills/forge-test/SKILL.md)。

## 这份文件为什么存在

`manager/src/db/model-bridge.ts` 曾经混进一个字面 NUL 字节（`0x00`，不是转义
`\0`）。功能完全无害——416 个测试全绿，TypeScript 编译器根本不在乎字符串字面量
里有个 NUL。但这个文件从此被 `git` 判定为二进制：`git diff` 只显示
`Binary files ... differ`，逐行 code review 直接失效。**它躲过了一切自动化
功能检查**，是 reviewer 做 revert 验证时手写替换怎么都匹配不上，才用 python
按字节 repr 揪出来的（NUL 在终端渲染得跟空格一样，人眼看不出来）。

这和 `tests/integration/harness/LINT.md` 记录的"全角标点混进变量名，bash 静默
换了变量"是同一族问题：**不可见字符/字节混进源码，逃过所有功能测试，只在人眼
看不到的地方（git 的二进制探测、bash 的变量名解析）出问题**。两条独立踩坑，
同一个教训：这类问题必须靠工具扫，不能指望"以后更细心"——存量代码不会因为
写代码的人以后更小心而自己变干净。

## 关键实测：git 和 file 的 NUL 检测窗口不一致，且都不可靠

不能假设"用 `file` 命令查一遍"或者"照抄 git 的判断逻辑"就够了，两者的检测
窗口本身就不一样，而且都只看文件的一部分，不是整个文件。**实测（不是猜）**：

```
造一批 20000 字节的文件，NUL 字节分别放在偏移 100 / 4000 / 7999 / 8000 / 8001 / 9000 / 15000
git diff --cached --numstat：
  100    → 判二进制（- -）
  4000   → 判二进制（- -）
  7999   → 判二进制（- -）
  8000   → 判文本（1 0，正常 diff！）
  8001   → 判文本
  9000   → 判文本
  15000  → 判文本
```

**git 的二进制探测只看文件的前 8000 字节**（这是 git 源码里的常量
`FIRST_FEW_BYTES = 8000`，实测精确验证到了字节级别的分界点）。NUL 出现在
8000 字节之后，git 反而**不会**把文件当二进制——但文件里依然混着一个不该
存在的字节，只是这次侥幸没有触发 diff 失效这个具体后果，不代表它是干净的。

同一个 15000 字节偏移的文件，`file` 命令判定为 `data`（二进制）——**跟 git
的判定不一致**：这次是 `file` 更"敏感"，但不能反过来假设"`file` 说是文本就
真的没有 NUL"，`file` 的判据本身也是启发式的，具体窗口大小依赖 libmagic 版本
和实现，不是一个可以依赖的稳定常量。

**结论**：不追一个"到底该用哪个窗口大小"的正确答案，绕开这个问题——直接读
整个文件的完整字节内容找 NUL，不截断。这是 git 和 `file` 两者检测窗口的
严格超集：只要整个文件里没有任何 NUL，两者检测窗口里必然也没有，不需要精确
复刻任何一方的具体算法。

## 排除范围（判断依据）

| 排除 | 理由 |
|---|---|
| `node_modules/`（各处）、`target/` | 三方依赖/编译产物，不是我们的源码，且体积巨大扫描浪费时间；`.gitignore` 已经不追踪 |
| `.git/` | git 内部对象存储，本身就是二进制格式 |
| **仓库根的 `.claude/worktrees/`** | 其它检出分支的副本，不属于当前工作树；不能让本机额外开了几棵 worktree 改变本次失败集合。只排除此路径，`.claude/skills/` 仍参与扫描 |
| `acme_android/` | 独立 git 仓库的 worktree，`.gitignore` 已明确排除（"自己提交自己的；本仓库不追踪其内容"），不是这个仓库的源码 |
| `acme_iOS/` | 同上：独立业务 git checkout，根 `.gitignore` 已排除，本仓不追踪其内容；不得把业务仓里的问题混进 forge 的 lint，再顺手修改业务源码。扫描按路径/后缀而非 git 追踪状态选文件，本次整目录排除也挡住了该目录内落地的构建产物；以后产物若落到本仓其它未排除目录，仍可能被扫描 |
| `docs-site/docs/.vuepress/{dist,.cache,.temp}/` | VuePress 构建产物/缓存，`docs-site/.gitignore` 已排除，是生成物不是源码，坏了直接重新 build |
| `.idea/` | IDE 配置，不追踪 |
| `legacy-remote-build/smoke/runtime/` | 旧 smoke test 的运行时产物目录，`legacy-remote-build/.gitignore` 已排除 |
| `incremental-test-logs/` | 5 场景增量实测的原始日志（历史证据材料），不是会被逐行 code review 的源码，即使含糊数据也不影响这次要防的"diff 失效"问题 |
| `third_party/` | vendor 进本仓库的打了补丁的 iroh 源码（grbs iroh-multihome 第 3 步，2026-09-07，见根 `Cargo.toml` 的 `[patch.crates-io]` 注释）——**跟 `node_modules/`/`target/` 同一类**：三方代码、不是我们写的源码，即使这里的 lint 问题真实存在也不该我们去改上游文件（改了就跟 `experiments/patches/iroh-1.0.3-multihome.patch` 记录的差异脱节，`scripts/verify-vendored-iroh.sh` 会当场拦下）。跟 `acme_android/`/`acme_iOS/` 的区别：那两个是 `.gitignore` 排除、本仓不追踪；`third_party/` **是被追踪、要提交的**，只是内容不归我们审查——排除理由是"谁的代码"，不是"追不追踪"。2026-09-07 实测：加上这条排除后 NUL 扫描范围 1357→1278（-79），与 `third_party/` 下匹配后缀的文件数逐一核对一致 |

**保留扫描**：`docs-site/docs/*.md`（真实文档源码）、`docs-site/diagrams/*.drawio`
（draw.io 源文件，XML 文本格式，混进 NUL 同样会破坏 diff）——这两处是手写源码，
不是生成物，团队消息里特别问过要不要扫，答案是要。

## 扩展名 / 文件名白名单

`*.ts` `*.tsx` `*.rs` `*.sh` `*.json` `*.toml` `*.md` `*.yaml` `*.yml`
`*.drawio` `*.sql` `*.mjs` `*.cjs` `*.js`，外加三个无扩展名但明确要管的
文件名：`Dockerfile`、`Cargo.lock`（TOML 格式但没有 `.toml` 后缀）、
`gradlew`（shell 脚本但没有 `.sh` 后缀）。这份清单基于对当前仓库实际存在的
文件扩展名做了一次全量统计（`find | sed extension | sort | uniq -c`），不是
凭印象列的。

图片/二进制产物（`.apk` `.jar` `.svg`（除 draw.io 目录外的）等）本来就不在
白名单里，天然不扫——它们该是二进制，不是"防止意外变成二进制"的对象。

## 初建时的验证记录（不是当前通过状态）

- **当时的正常情况**：339 个文件全扫，0 秒级完成（约 4 秒），全部通过
- **正向注入**：手工造一个含字面 NUL 字节的 `.md` 文件放进扫描范围，`lint.sh`
  精确报出"第 N 字节是 NUL"（N 与注入位置完全吻合），`exit=1`；改完立刻
  `trash` 删除，确认恢复干净
- **边界注入（对抗 git/file 的检测窗口）**：造一个 20000 字节文件，NUL 放在
  偏移 15000（超出 git 的 8000 字节窗口）——`git diff --numstat` 显示这个
  文件是"文本"（不当二进制！），`file` 判定"data"，**两个工具的结论互相矛盾**；
  `lint.sh` 依然精确报出"第 15000 字节是 NUL"，不受任一工具检测窗口的影响
- **剥离交互 shell 包装**：全程再用 `env -i PATH=... HOME=... bash
  scripts/lint.sh` 跑一遍（正常 + 正向注入两种场景），确认不依赖这次交互
  会话本身的任何 shell 包装（`grep`/`file` 等命令都用的是 PATH 里的真实
  二进制，不是被 alias/function 包装过的版本）——这是本仓库自己在写
  `tests/integration/harness/lint.sh` 时撞过的坑（`grep -P` 在交互会话里
  被 ugrep 包装了，脚本单独跑就报 `invalid option`），这次专门验证过
  没有重蹈覆辙。

## 和 `tests/integration/harness/lint.sh` 的关系

`scripts/lint.sh` 是仓库级别的总入口，内部委托调用
`tests/integration/harness/lint.sh` 做 shell 脚本的专属检查（shellcheck 的
`-P` 搜索路径是针对 `tests/integration/harness/faults` 硬编码的，没必要把
这部分逻辑挪出来重写一遍）。两份 `LINT.md` 分工：这份讲全仓 NUL 扫描，
`tests/integration/harness/LINT.md` 讲 shell 脚本那部分（SC2250、全角标点
扫描的方法论）。以后要跑"提交前检查"，跑仓库根这个 `scripts/lint.sh` 就够，
不用分别跑两个入口。

## 遗留 / 未做

- 没有接成 git pre-commit hook——跟 `tests/integration/harness/LINT.md` 里
  同一条判断：接入 CI/hook 是团队流程决定，这次任务范围是"提供一键可跑的
  入口"。
- 没有扫描 `.gradle`/`.kts` 之类的 Kotlin/Gradle 文件——统计过仓库里现存的
  这类文件全部在 `legacy-remote-build/smoke/template/`（固定 fixture 模板）
  或 `tests/integration/projects/gradle-minimal/`（这次任务自己生成的
  wrapper 项目），前者不是手写业务源码、后者内容已知干净；`android-studio-plugin/`
  目前只有设计文档、还没有代码。等真的出现要追踪的 `.kt`/`.gradle` 源码
  再加进白名单。
