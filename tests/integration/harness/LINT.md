# tests/integration/ 的静态检查

一句话：`./harness/lint.sh`，跑两类检查（**shellcheck（含 SC2250 强制变量花括号）**
+ 全角标点扫描），当前 14 个脚本全部 0 告警。这篇写现状评估过程、为什么这么配置、
以及做这件事本身撞上的坑（是的，写 lint 工具的过程里又撞了一次同类问题）。

> **这只是仓库级别检查的一部分。** 提交前请跑仓库根的 `scripts/lint.sh`——
> 它是总入口，除了委托调用这里的 shellcheck/SC2250/全角标点检查，还加了
> 全仓 NUL 字节扫描（起因见 `scripts/LINT.md`：`manager/` 那边真实撞过一次
> "NUL 混进源码、416 个测试全绿、git 把文件当二进制"）。这份文件只讲
> shell 脚本这部分的方法论，全仓那部分的方法论在 `scripts/LINT.md`。

**这份文件存在的理由**：`faults/*.sh`、`inject.sh`、`lint.sh` 这些较晚写的脚本
本身就是 `${VAR}` 花括号风格、SC2250 一条都不用改——是被同一个 bash 3.2 坑
逼出来的习惯。但 `env.sh`/`check-marker.sh` 这些更早写的脚本里还留着 111 处
裸 `$VAR`（见下）。**踩坑确实会改变之后写的代码，但只对之后有效；已经写出来的
存量代码不会因为"我现在更小心了"而自己变安全，必须靠工具去扫、去改**。
"以后我会注意"从来不是一个可靠的方案，这正是这份 lint 工具（以及这篇文档）
存在的理由。

**主要防护是 SC2250，不是正则扫描**——见下面「SC2250：从根上消除前提」一节。
最初的方案是写一段正则扫全角标点紧跟裸 `$VAR` 的模式，这是"事后检测症状"；
reviewer 指出 `shellcheck --enable=require-variable-braces`（SC2250）能强制
所有变量引用带花括号，让"裸 `$VAR`"这个前提本身在这批脚本里不存在，bug 的
触发条件从根上被消除，比正则扫描更彻底。全角标点扫描没有删——它防的是 SC2250
管不到的角落（变量在字符串/注释里而不是直接引用），两层不冗余，但 SC2250 才是
主防线。

## 怎么用

```bash
cd tests/integration
./harness/lint.sh
```

没装 `shellcheck` 会跳过那一步但仍然跑全角标点扫描并给出安装提示（macOS:
`brew install shellcheck`），不会因为工具缺失就让整个 lint 静默通过。

## 现状评估（方法论，不只是结论）

裸调用 `shellcheck tests/integration/**/*.sh`（不带任何参数）会刷出一堆
`SC1091`/`SC1090`（"can't follow source"）——本仓库的脚本大量用
`. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"` 这种运行期拼出来
的相对路径互相 source（`inject.sh` → `faults/*.sh` → `faults/common.sh`），
shellcheck 默认不会跟着这种非字面量路径走，所以第一次跑出来是一堆"噪音"。

**第一直觉是把这些当噪音记录下来"为何可接受"，但没有先试过 `-x -P` 就下这个结论
是偷懒**——shellcheck 提供了 `-x`（follow source）+ `-P`（给出候选搜索路径）
两个参数正是为了这种场景设计的。实际加上：

```bash
shellcheck -x -P ".:harness:harness/faults" $(find . -name '*.sh')
```

结果：**20 条 SC1091/SC1090 噪音里，19 条直接消失**（shellcheck 真的能跟进去
分析了），只剩 1 条 `SC1090`（`git.sh` 里 `. "${fs_sh}"`，`fs_sh` 是运行期算出
来的变量而不是字面量路径，`-P` 帮不了这种情况，改用
`# shellcheck source=./fs.sh` 指令直接告诉它去哪找）。

**教训**：噪音先怀疑是配置问题，不是先认命当"可接受的噪音"记下来——大部分
"shellcheck 对我们的代码风格不友好"的第一印象，其实是没找对参数。

## SC2250：从根上消除前提

`shellcheck --list-optional` 里的 `require-variable-braces`：标准 shellcheck
默认规则**不包含**"全角标点紧跟变量"这类检查——它不是通用 shell bug 模式，是
bash 3.2 一个具体版本的 parser 历史行为，指望默认规则拦住不现实。但 SC2250
管的是更上游的东西：强制所有变量引用写 `${VAR}`，不允许裸 `$VAR`。加上这条，
"未加花括号的变量"这个前提在这批脚本里就不存在了，不管后面跟的是全角括号、
全角逗号、还是任何别的字符，这类 bug 都没有触发条件——**这是从"检测症状"换成
"消除病因"**。

### 实测规模与风险评估

```bash
shellcheck -x -P ".:harness:harness/faults" --enable=require-variable-braces $(find . -name '*.sh')
```

**111 条**，全部集中在 4 个较早写的脚本（`env.sh` `check-marker.sh`
`build-images.sh` `images/fixture-executor/build-fixture.sh`）——这几个是
T2/T3 早期产出，当时还没意识到要统一花括号写法；`faults/*.sh`、`inject.sh`、
`lint.sh` 这些较晚写的脚本本身已经是 `${VAR}` 风格（被同一个 bash 3.2 坑逼出来
的习惯），跑 SC2250 是 0 条。

**风险点排查（位置参数 / 特殊变量）**：用 `shellcheck -f json` 精确拿到每条
diagnostic 的列范围，程序化核对每条被标记的原文文本——**111 条全部是普通具名
变量，0 条涉及 `$1`/`$@`/`$*`/`$?`/`$$`/`$0`/`$#`/`$!` 这类位置参数/特殊变量**
（例：`dc() { docker compose -f "$COMPOSE_FILE" "$@"; }` 这行，SC2250 只标了
`$COMPOSE_FILE`，`"$@"` 完全没被要求加花括号）。这不是巧合，是 SC2250 规则本身
对特殊变量的豁免——`${@}` 和 `$@` 语义等价但没人这么写，shellcheck 认这个。
风险评估结论：**111 条全部是机械、安全的变换，一次性改完，不留"启用就红"的
半吊子状态**。

### 怎么应用的：不是手写 sed，是用 shellcheck 自己生成的 diff

```bash
shellcheck -x -P ".:harness:harness/faults" --enable=require-variable-braces -f diff $(find . -name '*.sh') > /tmp/sc2250.patch
patch -p1 --dry-run < /tmp/sc2250.patch   # 先干跑确认能干净应用
patch -p1 < /tmp/sc2250.patch
```

用 shellcheck 自带的 `-f diff` 输出直接生成 patch，而不是自己写正则批量替换——
shellcheck 知道每个变量引用的精确列位置，不会有手写正则可能踩的边界坑（比如
`$foo_bar` 这种变量名本身含下划线、后面看着像字面文本其实是标识符一部分的
情况）。应用后 `bash -n` 全部语法通过，重新跑 SC2250 降到 0 条。

### 验证：机械替换没有改变行为

不是"改完看语法过了就完事"——用真实 docker 环境完整回归了一遍：

- `env.sh up` 正常起环境、构建两个测试镜像
- `check-marker.sh` 六步全过（被 patch 过的 `env.sh` 间接被验证——`up`/`down`
  的 trap 清理、`FORGE_TEST_ROOT` 拼接逻辑都在这条链路上）
- 被 patch 过的 `build-fixture.sh` 实际跑了两遍：一次验证 `--artifact` 参数
  正确写出自定义路径的产物，一次验证 `--fail 7` 真实以 exit code 7 退出
  （不是只看脚本内部打印的字符串，是拿到 docker run 的真实退出码核对）
- `env.sh down`：容器/网络/镜像/`/tmp/forge-test/<runId>` 目录全部零残留

## 最终现状：SC2250 之外，4 条真实告警，全部修了

| 文件:行 | 规则 | 问题 | 处理方式 |
|---|---|---|---|
| `git.sh:72` | SC1090 | 运行期拼出来的 source 路径，`-x -P` 帮不了 | 加 `# shellcheck source=./fs.sh` 指令，噪音消除且 shellcheck 能继续分析 `fs.sh` 内容 |
| `env.sh:50` | SC2015 | `command -v trash && trash ... \|\| rm -rf ...`——`A && B \|\| C` 不是真正的 if-then-else，B 失败时 C 也会跑 | **B 失败时确实想让 C 兜底**（清理逻辑，目标是"无论如何把目录删掉"），语义没错，但写法容易被下一个读者误判成"纯粹二选一"，改成显式 `if/else` |
| `env.sh:97` | SC2086 | `docker rm -f $leftover` 没加引号 | **不加引号是有意的**（`$leftover` 可能是多行容器 ID，就是想 word splitting 成多个参数），但加了引号反而是 bug（多行会被当成一个含换行符的参数，docker 报错）。改用 `while read` 读进数组，把"故意要拆分"这个意图写明白，比"裸展开 + 一句 disable 注释"更清楚 |
| `barrier.sh:80` | SC2005 | `echo "$(date ...)"` 是无意义的 echo | 直接 `date ...`，省一次子 shell，纯 style 优化，无害 |

**没有一条是"记录下来但不修"的噪音**——4 条要么是真 bug（语义模糊、容易误读），
要么是能用 shellcheck 指令消掉的假阳性，都处理了。

## 写这个 lint 工具本身又撞了一次同类问题

第一版 `lint.sh` 的全角标点扫描用了 `grep -P`（PCRE），本地手动测的时候一路
绿灯——**因为这次交互会话的 shell 把 `grep` 包装成了 ugrep（原生支持 `-P`）**。
直到用 `bash lint.sh` 真的当一个独立脚本文件执行（非交互式子进程，不会加载
那层 shell 包装，`grep` 落回系统自带的 `/usr/bin/grep`，BSD grep 不支持
`-P`）才报 `invalid option -- P`。

这正是 T7 本身要防的那类问题的一个现场版本：**"在我这个会话里手动试过没问题"
不等于"脚本本身在干净环境下真的能跑"**。修法：换成不依赖 `-P` 的三层管道
（`-oE` 截取 → `LC_ALL=C grep -E '[^ -~]$'` 按字节判断非 ASCII 结尾 → 不带
`LC_ALL=C` 的 `grep -vE` 按字符语义排除安全的 `${VAR}` 形式），只用 BSD grep
也支持的 ERE，不用 PCRE。已经用 `env -i PATH=... bash lint.sh` 这种剥离了
交互 shell 包装的干净环境重新验证过。

## 验证：lint.sh 真的能抓到问题，不是摆设

- **全角标点检测**：故意在 `barrier.sh` 里追加一行 `echo "...$FORGE_TEST_RUN_ID（危险写法）"`，`env -i` 干净环境下跑 `lint.sh`，`exit=1` 且精确报出那一行；改完立刻恢复原文件。
- **shellcheck 检测**：故意在 `proc.sh` 里加一个 `rm -rf $x`（未加引号），跑出 `SC2086` 且给出修改建议；改完立刻恢复原文件。

两次都是"注入真实问题 → 确认 lint 抓到 → 立刻撤销"，不是只测过"干净代码能通过"这一个方向——只测过一个方向的测试工具，另一半（"真的坏了会不会报错"）永远是猜的。

## 遗留 / 未做

- 没有接成 git pre-commit hook 或 CI 步骤——这次任务范围是"提供一键可跑的入口"，
  接入 CI/hook 是否需要、接在哪个仓库的哪个阶段，是团队流程决定，不在这次任务里
  替团队做主。
- `shellcheck` 依赖 Homebrew 安装，没有 vendor 一份到仓库里——这是常规工具链
  依赖管理方式（跟 `docker`、`git` 一样假设开发机已装），没有特殊处理。
