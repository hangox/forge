# forge 插件的测试（band 语义 + 类型门禁）

这个目录收编了两件事，它们原来是分开的、都**不在仓库里**：
`docs/todo/done/2026-10-08-band-语义在仓库里零自动化测试-改动可被机器检出-但检出的东西不在仓库.md`。

| 文件 | 干什么 |
|---|---|
| `smoke.mjs` | 把 `../../forge-cc-plugin/hooks/register.tsx` 编成 JS 塞进**假引擎**跑，用 `/api/progress` 的 mock 响应驱动，把 band 真正会画的文本拿来断言 |
| `tsconfig.json` | 类型门禁（`noEmit`）：`hooks/` + `types/` 对着引擎类型跑 `tsc` |
| `tsconfig.build.json` | smoke 用的编译配置（产出到 `build/`，不进版本控制） |
| `types-shim/claude-code/index.d.ts` | 引擎类型 shim 的**快照**（来源与漂移风险写在它的文件头） |

## 怎么跑

```bash
# 从仓库根跑（脚本自己定位同目录的文件，cwd 无关）
unset CLAUDECODE
npx --yes --package @anthropic-ai/claude-code@2.1.293 claude plugin validate forge-cc-plugin # 真引擎加载门禁
node tests/forge-cc-plugin/smoke.mjs            # 先真引擎 validate，再跑假宿主；失败不准跳过
node tests/forge-cc-plugin/smoke.mjs --mutation # 覆盖自检：**期望变红**，不红才退 1
npx --yes -p typescript@5.9.3 tsc -p tests/forge-cc-plugin/tsconfig.json   # 类型门禁
```

CI 里对应 check `test-forge-cc-plugin`（`scripts/ci/src/registry.ts`），跑的就是上面这几条。

smoke 自己会先编译（固定 `npx -p typescript@5.9.3`，与 CI 逐字同一条命令：不用仓库根的 tsc
是为了让本机与 CI 用**同一个版本**，否则会出现"本机绿、CI 红"），所以它单独跑得起来。

## 为什么这个目录在 `tests/` 下、**不在** `forge-cc-plugin/` 里

`forge-cc-plugin/` 整个目录会被 rsync 到插件市场仓库、装到每台开发机上。这套东西是
**开发期/CI 自检**，引擎不加载它（`hooks.json` 只注册 `./register.tsx`），而它带着一份
604KB 的**引擎类型快照**（`types-shim/`）——那不该随插件下发给每一个装插件的人。
代价只有一处：改**测试自己**也要让 CI 的那条 check 失效，所以 registry 的 `inputs`
同时列了 `forge-cc-plugin/**` 与 `tests/forge-cc-plugin/**`。

## 断言覆盖什么

分四组，前两组是**语义判据**（删掉对应实现必须变红）：

1. **band 显示口径**（2026-10-08 那轮 + 收编的既有场景）：无构建 ⇒ 空；`observing` ⇒ 进度卡；
   终态 ⇒「N 秒后收起」且 N 递减（**方向**是判据）；`unknown + missing` ⇒ 不画；
   `unknown + unsupported / unreadable` ⇒ **要画**（真故障）；`stopped` ⇒ 不画；
   表外 lifecycle／表外 stage ⇒ 可见报错；同步三态与「没有采样 ≠ 在准备同步」；排队位次；
   `legacy` / `stale` / `unknownStatus`；多构建取最新 + 别的条数；四类响应级故障
   （2026-10-15 起每类都成对：**有活动必须报 / 无活动必须静默**）。
2. **本轮（2026-10-09）新增**：会话作用域（不是本会话发起的不画／窗口内钉住／工程闸门／
   时间闸门／**热重载后仍认钉住的 job**）；
   版式（round 边框／`FORGE_BAND_NO_BORDER` 兜底）；深链（宽终端画 `Link`；**三种降级分开
   覆盖**——表面没有 `Link` 元素、没有 jobId 所以没有 href、窄终端空间不足，后两者都要求
   job id 文本仍在）；同步段 done 后读取专用 `syncFinal` 的最终速度（实时 `sync` 已清空）；
   产物 full 百分比 / delta 不伪造百分比 / `pull=null` 保留「无百分比」；日志行替换与回退。
2c. **本轮（2026-10-15）新增：命令识别 + 活动闸**。分两半，各自都有正负对照：

   - **命令识别（执行 ≠ 文本引用）**：`echo "forge run"` / `echo forge run` / `grep 'forge run'` /
     `git log --grep='forge run'` / heredoc 正文 / `forge runner` / `ls # forge run` 七种**文本引用
     都不许开窗**（合取另一半：响应里确有那条记录 + `$.state.mine` 一个 id 都不许有）；
     正对照六种**真的在执行**的写法要认（`cd x && forge run`、`VAR=值 forge run`、`time forge run`、
     `echo hi; forge run`、`echo $(forge run)`、`forge run > 日志`）。
     ⚠ 旧实现是一条子串正则，上面七条**全都会开窗**（手改回旧正则 ⇒ 14 条断言变红，实测）。
   - **活动闸（所有故障卡只由「此刻有没有在跑 / 有没有未决的认领」决定）**：
     判活 = 窗口**此刻仍开着** ∨ **未决观察账本**（`forge.observations.pending`）非空。
     🔴 2026-10-15 起活动证据**不再**是 `mine.observing`（它与归属挤在同格，`mine` 一读坏
     活动证据跟着没），而是一格**独立的、跨热重载存活的**账本；**撤销只认可靠结束**
     （明确终态，或**权威缺席**），**失败次数/时长都不是结束证据**。
     - 只有历史归属（`jobIds` 非空、账本空）+ 断连 ⇒ **静默**（用户报的那类噪声）
     - 订阅已结束（钉住的 job 不再出现在响应里）+ 断连 ⇒ **静默**
     - 窗口已过期（命令早已返回、未钉住）+ 断连 ⇒ **静默**（「过期后不再弹卡」）
     - 构建结束时清空账本，此后断连静默；**可靠终态之后热重载也不会把旧的认领复活**
       （用例：终态 ⇒ 清账本 ⇒ reload ⇒ 断连 ⇒ 空）
     - 正对照：响应里那条仍在 `observing` + 断连 ⇒ 报错卡；窗口还开着 + 断连 ⇒ 报错卡
     - **热重载**丢掉窗口后，靠**账本**仍能报（模块变量全丢，活动不丢）
     - **首连失败**（窗口开着、第一次轮询就 ECONNREFUSED）⇒ 报错卡（旧实现因「从未通信过」静默）
     - **并行工具**：两条 `forge run` 同时在跑、先开的那条先结束，它的 `finally` **不许**把后开
       那条的窗口一起关掉（窗口带序号）；否则后开那条的构建从此漏认
     - 状态异常（`mine` 形状坏 / 账本读写失败 / 工程配置读不懂 / 写 `mine` 失败）⇒ 画**本会话
       维度**的故障卡，**不冒充整机最新那条**、也不静默空；**读坏本身不产生归属、也不产生
       资格** ⇒ 读坏 + 无窗口且账本为空必须静默（双向都覆盖）
     - **坏 `mine` 也要把这一帧读完**（tar-investigator 的 ③）：归属读不懂时**不**在网络前
       return —— 否则 API 给的**可靠终态 / 权威缺席**永远轮不到处理，一条**已经结束**的构建会
       一直以"无法确认"挂在 band 上。这一路**不新增认领**（不钉、不加 `live ∩ mine.ids`），
       只用这一帧对已有账本做撤销。用例直接断**状态**：坏 `mine` 期间可靠终态 ⇒
       `forge.observations.pending` 变空并落盘，且 reload 后不复活。
     - **账本写失败保留 dirty**（tar-investigator 的 ④）：写失败时内存镜像要停在**本轮观察结果**
       上并标 dirty —— 下一拍读回来的**旧持久值**不许把它盖回去（也就不会"写失败一次就丢掉本轮
       观察"）。**有效的空值同样有权威性**（观察到结束却没写进去时同样标 dirty，免得从旧持久值
       里把已结束的构建复活）。三条用例把这个接缝的两侧都钉住：
       ① 连续两拍都仍要出声（写一直被场景打断、账本从没落盘）；
       ② **撤销**写失败后下一拍旧持久值不许**复活**已结束的观察（reviewer 的 B2，不 reload 也
          一样；装置用 `observationsWriteBrokenFrom` 让"先成功落盘一次、撤销那次才失败"）；
       ③ 撤销写失败 + 下一拍账本读也失败 + 断连 ⇒ **静默**（reviewer 的 B3，这是**正确**的一侧：
          我们已经亲眼看到它结束了，把它当成"还有未决构建"去弹断连卡才是错的）。
       反向的正对照：**新增类**观察写失败时，下一拍断连**仍要出声**（本轮证据不许被旧值盖回）。
       🔴 **四条对称轨迹 + 迁移（含 40 拍与 reload 边界）+ 恢复**都常驻（tar-investigator 的收口要求，
       用例名以「账本轨迹 ·」开头）：
       新增写失败 + 后续 get 读**旧空值** ⇒ 仍报；新增写失败 + 后续 get **也失败** ⇒ 仍报；
       撤销写失败 + 后续 get 读**旧非空值** ⇒ 静默（不复活）；撤销写失败 + 后续 get **也失败**
       ⇒ 仍按空语义静默；**首次迁移**写失败 ⇒ 镜像也停在播出来的值上（随后旧 `mine` 坏掉，**40 拍后
       照样出声**；这一路同样没有失败计数/时长上限）；恢复写成功 ⇒ **确认最新值已刷进去** ⇒
       reload 后结果一致。
       状态转移的**四向**（迁移 / 新增 / 撤销 / 有效空）在矩阵里都是同一规则：
       `set` 抛时先落镜像+标 dirty（**空值同样是有效语义值**，不是"未初始化"），dirty 期间旧持久值
       无权覆盖；`get` 抛也照样用镜像。「有效空」（语义值没变）不触发写入，两侧都无活动 ⇒ 记录即可。
       ⚠ 语义状态只有**一个提交入口** `commitLedger`（迁移 / 新增 / 撤销 / 有效空都走它）：
       它先更新镜像+标 dirty（所以语义结果不因 `set` 失败回滚），再尝试持久化、**成功才清 dirty**。
       各自复制 try/catch 会漏掉其中一条 —— 实测「把迁移那条退回 `writeLedger`」打红 **1 条**。
     - **连续取数失败 ≠ 结束**（reviewer 的 PC1）：真 observing 之后把 `mine` 弄坏、且**收不到
       任何终态/权威缺席帧**，**40 拍之后照样**是那张「**本会话已认领构建的当前状态无法确认**」
       ——不声称任务仍在跑，也不因"错了 40 次"判它结束（旧实现在第 31 拍静默）
     - **账本跨热重载（reviewer 的 PC2）**：同一场景中途 reload，卡**仍在**（账本落 `$.state`，
       不是 30 拍 TTL 的内存副本）
     - **迁移只做一次**：老状态只有 `jobIds`（无 `observing`）⇒ 播种出**空**账本并落盘
       （`{pending: []}`，与"从没写过"分开），历史归属**不授活动资格**（断连静默）
     - **观测失败 ≠ 可靠结束**：`unreadable` 的一帧**不许**撤销已确认的认领（只有
       `completed`/`failed`/`stopped` 或**权威缺席**才撤销）；否则后面那拍会因 inactive
       把「连不上 daemon」这条真故障吞掉 —— 单独一条用例钉住这个方向
     - pending 记录（`startedAtMs == null`）在窗口内**无条件钉**（时间闸门对它不适用）
     - **并行工具**：两条重叠窗口期间出现的 job **都要被钉住**（窗口共享归属）
     - **热重载**两条：① 已钉住的订阅跨热重载仍画；② `forge run` **已开窗、未钉 job** 就热重载
       ⇒ 靠 `$.state.launch` 的**有界票据**恢复（配超时反例：越过上界后不再算活动）
   - **命令识别语料补充**：正例加 `forge  run`（多空格）、`{ forge run; }`（命令组，会执行）、
     `forge --output ndjson run printf ok`（flag 的值是独立 token，别当成子命令）、
     `forge --replace run …` / `forge --no-pull run …`（**无值 flag 写在 run 前**，SKILL.md 的真写法）、
     `forge run > 日志 <<EOF …`（heredoc 开在 forge 那一行，命令行本身是真的）、
     `forge run -- sh -lc …` / `forge run -- ./gradlew … --help`（🔴 **`--` 分隔符边界**：`--` 只终止
     **forge 自己**的 flag 解析，它之后的 token 全是**远端 argv**，一律不许当成 forge 的 flag）；
     负例加 `echo '; forge run'`（引号里的分隔符不是分隔符）、`f() { forge run; }`
     （**定义函数不执行函数体**）、`forge --output run`（`run` 是那个 flag 的值，真实 CLI 会拒绝）、
     `forge --help run` / `forge --version run` / `forge run --help`（`--help`/`--version` 是 clap 自己
     短路的 flag：写在 `run` **前**是 forge 的子命令 help，紧跟 `run` **后**是 run 子命令的 help，
     两种都不是一次构建；只有出现在**远端命令之后**的 `--help` 才属于远端 argv ⇒ 仍是构建）
   - **flag arity 按 skill 的 flag 表**（`BOOLEAN_FLAGS`）：已知无值的 flag 后面那个词才是子命令；
     **其余（含未知 flag）保守假设它吃掉一个值** ⇒ 未知 flag + `run` 不认（方向朝"少认"）
   - **并发窗口用多槽**：两条 `forge run` 同时在跑时，先开那条的 job（`startedAtMs` 早于后者开
     窗时刻）也必须被钉住 —— 单槽会把它整个漏掉；配「前者 job 迟到 + 后者先结束」的时序用例
   - **`mine` 读坏不许抹掉活动**：先真实 observing、再把 state 弄坏 ⇒ 仍要出声。活动证据来自
     **未决观察账本**（`forge.observations`，落 `$.state` ⇒ 跨热重载；**没有**失败计数/TTL 阈值）；
     另配「干净会话读坏 + 无窗口 ⇒ 静默」
   - **本会话诊断卡都过活动闸、且都不靠失败计数撤销**（2026-10-15 reviewer 实证的 major 后统一）：
     探测失败卡只在**有独立活动证据**时画（真实 `forge run` 的开窗时钟失败 ⇒ 窗口开着 ⇒ 报），
     非发起态的异常抛错（如写 `mine` 失败）在无窗口且账本为空时**静默**；窗口过去即静默。
     有未决账本证据时文案是「**本会话已认领构建的当前状态无法确认**」（有凭据，但不声称仍在跑）。
     读不到时钟的窗口由 `UNTIMED_WINDOW_POLLS` 轮询拍数封顶。


2b. **独立复核（reviewer-gpt）用只读探针复现的四条**，逐条变成断言（每人一条，**都带判别力
   自证**：把对应 bug 打回去会分别打红 1 / 1 / 4 / 1 条）：
   - ① 合法写法漏匹配：`--x 90`（空格分隔的值）与 `--x=90` 两种写法都要能开窗；
     并加**负对照**「非 run 的 forge 命令不开窗」（否则把正则放宽成 `/forge\s+/` 也会全绿）。
   - ② `mine` 被污染（`jobIds` 是数字）时**必须走兜底并标注**，不许静默返回空集合
     （那会静默空 band）。
   - ③ 开窗那一步抛错时**`next(e)` 恰好被调用 1 次**、异常不许外抛 —— `tool.call` 不调
     `next` 等于把用户这条 Bash 拦下（探针实测旧实现是 0 次 + 异常外抛）。
   - ④ 时间闸门：**早于开窗时刻的同工程他人构建不钉**（探针复现里它被钉进 `mine` 并常驻），
     并加正对照（同工程、开窗之后开始的照常画）。

   🔴 **`band 应空` 是合取断言**（envkeeper 真机核出）：真机上「空」有两个同形原因——该不画、
   或被会话作用域挡了。所以每条「应空」场景**同时**断两半：① 响应体里**确有**那条记录
   （`response: N`）② 渲染结果为空。只断 ② 会在作用域逻辑坏掉时假绿。
3. **不重叠 gate**：上一拍请求还没回来时不许再发。
4. **类型门禁**：不是断言，是 `tsc -p tests/forge-cc-plugin/tsconfig.json`（CI 单独一步）。

## 🔴 mutation 判据：覆盖**存不存在**，不是"跑没跑绿"

`node tests/forge-cc-plugin/smoke.mjs --mutation` 会把编译产物里的

```js
if (job.lifecycle === 'observing')
    live.push(job);
```

改成 `if (job.lifecycle != null)`（**只拆条件，保留 if/else 结构**——写成 `live.push(job);`
会让后面的 `else if` 悬空、直接语法错，那测的是「编译不过」而不是「断言抓到了」），
然后**跑同一套断言**：

- 有断言变红 ⇒ `✔ mutation 被检出`，退 **0**（说明「只有 observing 才进 band」这条判据真的有覆盖）；
- 一条都不红 ⇒ `✘ mutation 没被检出`，退 **1**（说明覆盖从来不存在，这条 check 是假的）。

当前这条 mutation 会打红 **10** 条（2026-10-15 起；此前是 4 条 → 6 条 → 7 条 → 8 条）：
`stopped` / `unknown+missing` / 越窗终态三条的「band 应当整条空掉」，多构建那条把已完成的
那条画了出来（`应包含 job_live`），以及活动闸里的两条：「构建结束后 `observing` 被清空」与紧随的
「结束后断连应当静默」（后一条是 2026-10-15 加活动闸后才存在的耦合：把终态也当
`observing` 用，`observing` 就永远清不掉）；第 7 条是**未决账本**那条反向用例
「有效终态清空账本 ⇒ 热重载后断连静默」（终态不清账本 ⇒ 重载后旧认领复活）；
第 8 条是「**撤销**写失败 ⇒ 下一拍旧持久值不许复活已结束的观察」（终态不清账本 ⇒ 重载后旧认领复活）；
第 9/10 条是账本轨迹里「**新增**写失败 + 旧空持久值」「**迁移**写失败 + 旧 mine 坏」那几条。
前三条的合取另一半仍然通过 ⇒ 红的原因确实是"画了不该画的"，不是"响应里本来就没有"。
**手改复现**：把 `hooks/register.tsx` 里
`if (job.lifecycle === 'observing')` 改成 `if (job.lifecycle != null)`，`node tests/forge-cc-plugin/smoke.mjs`
应当退 1；改回去再跑应当全绿。

⚠ 注意区分：**「测试全绿」和「测试有判别力」是两件事**。上面那条自检存在的唯一理由是，
这个仓库已经吃过一次「判据在跑、但判据赖以成立的东西不在仓库里」的亏。

### 🔴 2026-10-15 那轮**手动**做过的判别力自证（都不是常驻 check）

常驻的只有上面那三种 `--mutation*`。命令识别、活动闸、状态读坏、票据这四块是用
**临时手改 + 跑一遍 + 改回**自证的，逐条记在这里，将来改动可用同样的方法复核：

| 手改回旧行为 | 预期失效集合 | 实测 |
|---|---|---|
| `isForgeRunCommand(cmd)` → 旧的子串正则（去掉命令位置判定） | 七条「文本引用不算发起」负例 | **14 条** |
| flag arity → 「先试无值 flag」 | 一条 `forge --<名带值> run` 负例 | **2 条** |
| 判活 → `mine.ids.size > 0`（历史归属） | 三条「有历史无订阅 ⇒ 静默」 | **3 条** |
| 判活 → `launchWindow != null`（窗口对象非 null，即旧口径） | 一条「窗口已过期 ⇒ 静默」 | **1 条** |
| 吞掉探测失败（`catch { // 什么也不做 }`） | 写 `mine` 失败 + 四条 TOML | **6 条** |
| `readMine` 失败 → 静默当空集合 | 一条「mine 被污染 ⇒ 本会话维度的故障卡」 | **2 条** |
| 撤销判据 →「只认 `observing`」（unreadable 也撤销） | 一条「观测失败 ⇒ 订阅保留、随后断连仍报」 | **2 条** |
| 状态读坏 → **无条件**画卡（不看活动闸） | 一条「读坏 + 无窗口 ⇒ 静默」 | **1 条** |
| 票据 deadline 恒在过去（恢复永不生效） | 一条「热重载「已开窗未钉 job」⇒ 票据给有界活动」 | **1 条** |
| **并发窗口退回单槽** | 一条「先开那条的 job 迟到、后开那条先结束」 | **1 条** |
| **探测失败卡退回「无条件画」** | 一条「写 mine 失败但本会话无活动 ⇒ 静默」 | **1 条** |
| **账本退回模块变量**（`readLedger` 不读 `$.state`） | 「账本被污染仍报」+「reload 后仍报」 | **2 条** |
| **活动证据退回 `mine.observing` 单一格子**（旧模型） | 「读坏不抹活动 / 40 拍 / reload / 迁移静默 / 账本污染」 | **6 条** |
| **坏 `mine` 又退回「在网络之前 return」**（诊断卡搬回入口处） | 「坏 mine 期间终态照样撤销账本」+「被污染 ⇒ 画卡」+ 四条活动闸正对照 | **6 条** |
| **不认账本 dirty**（下一拍直接用旧的持久值） | 「撤销写失败不许复活」+「新增观察写失败仍报」+「dirty 保留」 | **4 条** |
| **写失败时不清 dirty、不更新镜像**（退回旧写法） | 同上 | **4 条** |

「先真实 observing 再弄坏 state ⇒ 断连仍报」那一行 2026-10-15 改过口径：活动证据从
"30 拍 TTL 的内存副本"换成**未决观察账本**、且坏 `mine` 不再在网络前 return（**否则 API 给的
可靠终态永远轮不到处理，一条已结束的构建会一直以"无法确认"挂着**），这条手改的形态也随之
变成下面三条。

🔴 **顺带修掉一个测试装置本身的假绿**：`beatLatest` 取的是 `engine.timers` 里**最后**那个
ticker，而 ticker 是「band 第一次被画」时才装的（`register.tsx` 的 `ui.render`）。所以
`await ctx.reload()` 之后**必须先 `await ctx.draw()`**，否则 `beatLatest` 会落回**上一个模块**
的 ticker —— 测的是旧模块，reload 类用例会整片假绿（本轮实测：把 `readLedger` 改成不读
`$.state` 时，PC2 原本照样绿，加上 `draw()` 后才正确地变红）。

🔴 **反向变异已升成常驻的第四种模式 `--mutation-silent`**（2026-10-15，team-lead 批准）：
把**所有故障卡**恒置 `null`（即"一律静默"）⇒ 预期失效集合（`smoke.mjs` 的 `SILENT_EXPECTED`）
里的**正对照**必须整排变红，实测 **32 条**。前三种变异只证明"该报的没被漏"，
这一种才证明"该报的真的报了"——没有它，「把故障卡一律删掉」这种退步也能全绿。
⚠ 锚点取的是 `bad` 这个**包装器**（不是某一次调用）：2026-10-15 新增的两张**本会话诊断卡**走
`return bad(...)`、不经过 `fault(...)`，锚在包装器上才盖得住全部出点（此前锚在 `fault` 上，
那两张卡不在反向覆盖里）。
它附带改了 `scripts/ci/src/registry.ts` 的 job 步骤清单（**一条**），`scripts/ci/test` 全绿
（`test-forge-cc-plugin` 本就在黄金文件的 `_not-in-golden` 里，故无需动黄金文件）。

#### `--mutation-scope` 的判据按「预期失效集合」绑，不绑单条测试名

去掉 `isMine` 过滤之后，判据要求**下面每一类**都至少有一条断言变红（`smoke.mjs` 的
`SCOPE_EXPECTED`）——少一类就是那一类的覆盖消失，**不看红的条数**：

1. 无归属（串会话）：`作用域 · observing 响应有 1 条但本会话无开窗且无钉住`
2. 工程闸门：`作用域 · 工程闸门`
3. 时间闸门：`作用域 · 时间闸门：早于开窗时刻`
4. 命令识别负例（它的"空"同样依赖过滤）：`命令识别 · 文本引用不算发起（"grep`

任何一类没变红 ⇒ 打印缺哪一类并退 1（不是"红够数量就行"）。实测该变异打红 **18 条**。


## skill/插件修改后必跑

修改 `forge-cc-plugin/` 或 `tests/forge-cc-plugin/` 任一文件后，必须依次执行并通过以下命令；
任何一步非零都停止，不用后一步绿色掩盖前一步。mutation 的成功是指定断言变红而自检退出 0。

```bash
node tests/forge-cc-plugin/smoke.mjs
node tests/forge-cc-plugin/smoke.mjs --mutation
node tests/forge-cc-plugin/smoke.mjs --mutation-toml
node tests/forge-cc-plugin/smoke.mjs --mutation-scope
node tests/forge-cc-plugin/smoke.mjs --mutation-silent
npx --yes -p typescript@5.9.3 tsc -p tests/forge-cc-plugin/tsconfig.json
unset CLAUDECODE
npx --yes --package @anthropic-ai/claude-code@2.1.293 claude plugin validate forge-cc-plugin
npm --prefix scripts/ci test
bash scripts/check-skill-flags.sh
```

| 门禁 | 挡什么 |
|---|---|
| smoke 与四种 mutation | 显示语义、TOML 解码、串会话作用域过滤、**「一律静默」**被删却仍假绿 |
| 插件 tsc | hooks 与引擎类型合同不一致 |
| 真引擎 validate，exit 0 且 0 error | v0.24.11 这种加载期拒绝、整个模块 0 hooks |
| scripts/ci 全测 | job 脚本漏接门禁、发布闸或凭证复用规则漂移 |
| check-skill-flags | 分发 skill 引入白名单之外的 flag |

发布前还必须执行下节的**市场/缓存副本校验 + tmux 真会话加载 + 串会话矩阵**；
tmux 挡“假引擎全绿但真引擎不加载”，串会话矩阵挡“他人 observing 构建跑进本会话 band”。
固定真引擎版本与 `types-shim/claude-code/index.d.ts` 快照、smoke 的 `ENGINE_VERSION` 一起升级。

## 发布前真引擎门禁

**假引擎 smoke 与 tsc 测不到加载期静态规则。** 2026-10-09，v0.24.11 的市场/缓存副本出现
**0 hooks + 1 error**：调用 `$.env.get(NO_BORDER_ENV)` 的首参不是字符串字面量，整模块被拒；
修完这条后，真引擎又检出诊断字符串读取 `MINE.plugin/key`，状态引用不再满足静态引用规则。
两处都必须修到 `Validation passed`。假宿主运行期能正常执行，不意味着真引擎会加载。

仓库/CI 校验固定使用 `@anthropic-ai/claude-code@2.1.293`，smoke 自带同一门禁；
CI 的 `test-forge-cc-plugin` 还显式在 smoke 前执行。缺 CLI、校验非零或未出现成功标记都失败，
不能跳过或拿类型通过顶替。以下是**发布前必做步骤，不是已经完成的真机会话验收**：

1. **校验用户实际加载的市场/缓存副本**。将 `PLUGIN_CACHE` 设为本次版本的实际插件目录，
   核版本/源码后执行；必须 exit 0、0 error、列出预期两条 hooks。仓库副本不够：市场同步、
   安装缓存可能与仓库不同，缓存副本才是用户加载的那份。也要用目标会话实际 CLI 做一次校验。

   ```bash
   unset CLAUDECODE
   claude plugin validate "$PLUGIN_CACHE"
   ```

2. **tmux 真会话加载**。先确认会话名未占用，`EMPTY_DIR` 指向本轮空目录，不能覆盖既有会话。
   `ccscmh` 必须是待验宿主命令；加载目标缓存版本后再观察，不能只验仓库源码。

   ```bash
   tmux new-session -d -s plugin-verify -x 180 -y 40 -c "$EMPTY_DIR" 'zsh -ic "unset CLAUDECODE; ccscmh ds -m sonnet"'
   sleep 30
   tmux capture-pane -t plugin-verify -p -e
   ```

   判据：启动/加载输出无 `error during load`，且无构建时 band 空；再从该会话发起
   获准的极轻 forge 构建，确认 band 加框四行（标题/阶段/信息/日志）与作用域正确。
   空 band 本身不是加载成功证据，必须联合 hooks 校验与正向构建显现；仅截当前屏幕还会漏掉
   滚走的加载错误，要同时保留完整历史：`tmux capture-pane -t plugin-verify -p -e -S -`。
   留下目标版本、校验原文、启动/构建命令与捕获输出；验完仅关闭本轮 `plugin-verify` 会话。

### 真机串会话矩阵与回收

先为 A/B 准备两个空目录（`EMPTY_DIR` / `EMPTY_DIR_B`），`FORGE_PROJECT` 指向获准的真实
forge 工程。确认 `plugin-verify` 与 `plugin-verify-b` 都不存在，两个会话均已装同一候选插件。
A 沿用上节已启动的会话，B 新建；不得 kill 用户既有会话。以下命令是待执行步骤：

```bash
tmux new-session -d -s plugin-verify-b -x 180 -y 40 -c "$EMPTY_DIR_B" 'zsh -ic "unset CLAUDECODE; ccscmh ds -m sonnet"'
sleep 30
tmux capture-pane -t plugin-verify-b -p -e -S -
tmux send-keys -t plugin-verify -l "用 Bash 执行：cd '$FORGE_PROJECT' && forge run sh -lc 'sleep 20'；不要后台运行"
tmux send-keys -t plugin-verify C-m
# 在构建 observing 期间捕获 A/B；必须同时保存同一时刻 /api/progress 确有该 job 的响应。
tmux capture-pane -t plugin-verify -p -e -S -
tmux capture-pane -t plugin-verify-b -p -e -S -
# 完成矩阵并确认没有活跃构建后，仅回收本轮自建会话。
tmux kill-session -t plugin-verify
tmux kill-session -t plugin-verify-b
```

| 响应/会话条件 | 必须观察到 |
|---|---|
| A/B 启动，无构建 | 两边无加载错误，band 均空 |
| 响应含 observing job；A 发起，B 无开窗且无钉住 | A 加框四行；B 空，且响应确有该 job（合取） |
| A 曾钉住同一 job，发起窗口已关闭/热重载 | A 仍显示，不靠窗口延长撑过验收 |

只有 B 的空画面不能放行：模块加载失败同样空，必须联合 A 正对照、两边加载记录及真实响应。

## 诚实边界（这套东西**证明不了**的）

- **不验证引擎真把元素树画成什么样**。假引擎只做文本化：`Link` → `[文本](href)`、`Box.borderStyle`
  → 框线字符。`borderStyle` / `Link` 在 AbovePrompt band 里是否被引擎的树校验接受，
  类型与这套 smoke 都证明不了 —— 那要真机（见 `docs/design/41` 的诚实边界，
  以及 `register.tsx` 里的 `FORGE_BAND_NO_BORDER` 兜底版式）。
- **fixture 与 HTTP 契约的一致性不在这里证**。mock 响应的形状是手写的，与
  `manager/schema/client-progress.ts`（zod）是否一致由 **manager 侧**的契约测试兜
  （`manager/schema/__tests__/`）。这里刻意不 import 那份 zod：那会让这条 check 依赖
  `manager` 的 `npm ci`，把「插件有没有坏」和「manager 的依赖装没装上」搅在一起。
- **`types-shim/` 是快照，会随引擎版本漂移**。漂移时 `tsc` 那一关可能假绿或假红；
  行为层的漂移由 smoke 的断言兜（它不看类型、只看跑出来的文本）。
- **会话作用域/活动闸的已知缺口**（判据与代价同时写在 `hooks/register.tsx` 的文件头；
  ⚠ 本行此前写"都写进 `docs/design/41` §8"是**不准确的**——41 号全文没提会话作用域，
  该设计的唯一载体是 `register.tsx` 文件头与本文件）：

  🔴 **另有一处设计文档与代码的冲突要一并处理**：`docs/design/41-client进度查询API设计.md` §4
  （"响应级故障卡（连不上 / 404 / 401 / 契约不匹配）**不受本条影响**……不在『不构建就别出现』的范围内"）
  与 2026-10-15 的新口径**正好相反**：现在**所有**故障卡都过活动闸。用户的原话口径
  （"不构建的时候不该出现"）第一次就是冲着"连不上"那张卡报的，所以这里以新口径为准，
  41 号那一行需要补一次修订记录。

  · **少认（4 种，方向刻意朝少认）**：
    - **超过 30 秒才出现**：识别只发生在「发起窗口」内（命令执行期间 + 返回后 `LAUNCH_GRACE_MS`
      = 30 秒宽限）。background 且**超过 30 秒**才第一次出现在 `/api/progress` 里的构建会漏认
      （band 空）。不冲突于「不静默」——构建本身在 web 页与 CLI 输出里都看得见。
      （要不要把宽限调大/做成可配，属产品决定，未做。）
    - 双引号里的命令替换（`echo "$(forge run)"`）、`command` / `env` / `sudo` 前缀、
      动态求值（`CMD="forge run"; $CMD`）、alias/函数调用、未递归进 `-c` 的 `bash -c '…'`
      —— 判据要求 `argv[0]` 的 basename 就是 `forge`，这些一律不认（**语法边界**，不是"无法识别"）。
    - **无值但不在 skill flag 表白名单里的 flag + `run`**（arity 未知 ⇒ 保守当它吃一个值）。
      已知无值的那几个见 `BOOLEAN_FLAGS`。
    - `timeout 600 forge run` / `/abs/path/forge` 之外的路径包装。
    - 热重载恢复窗（**一次性、短**）：命令已返回 ⇒ 原先的 `closedAtMs + 30 秒`；结束事件回不来
      ⇒ **从现在起一个 `LAUNCH_GRACE_MS`**。越过之后那条在途窗口不再算活动（不是"再活两小时"）。
  · **误认（很窄的一扇窗）**：工程闸门读 `.forge/config.toml` 的 `name`，时间闸门只挡「早于
    开窗时刻」的记录。⇒ 别人的构建若**恰好在我开窗之后开始**、工程名与我相同、而那时我才
    第一次轮询，它会被当成我的。「晚于开窗」与「就是我起的」在客户端这一侧本来就不可分
    （插件只看得到命令字符串），所以这条**修不掉**，只能记下来。
  · **活动闸的代价**（2026-10-15 新增）：本会话**不活动**时，**所有**故障卡一律静默
    —— 包括 404 / 401 / 契约版本不符这类响应级故障。别的终端手跑、AS 插件发起、只开 web 页看的
    会话，band 上一句话都不说。这是用户定的口径（「不构建的时候不该出现」）；
    「不许静默」这条纪律保留在**本会话自己有活动**时（窗口开着，或**未决账本**里确有一条认领
    = 独立可信的活动证据），外加本会话状态读坏那几张（它们同样过闸，且不指向任何一条 job）。
  · **未决账本的两条已知边界**（都是刻意取舍，不是"忘了处理"）：
    - **账本一直写不进去**（`$.state.set` 持续失败）：这一轮仍按**内存镜像**照常判活动（写失败
      不等于没在跑），dirty 会一直挂着（每拍重试持久化），并且报本会话诊断。**同一进程内**，
      旧持久值不会被拿来盖回更新的镜像（B2/B3 那一类）；代价只剩**热重载**：dirty 与镜像都是
      模块变量，reload 后会从状态里读回旧账本，可能把一条已结束的构建重新算成未决（随后那张卡
      的文案是"当前状态无法确认"，**不会**声称它还在跑）。没有做写入回读校验——那是"假称已撤销"
      的另一种形态，不值得为它再加一轮 IO；判持久化只依据 `$.state.set` 的真实契约（写成功 vs
      抛错），正反两侧都有测试。
    - **全部权威观察证据都损坏、且热重载后无可恢复来源**（账本形状坏 + 内存镜像为空 + 无窗口）
      ⇒ **判不了活动 ⇒ 静默**，不编造归属。这是模型里的第 6 条：宁可少说，不许凭空认领。
      负例与正例都在（「账本形状被污染 + 无本轮观察来源 ⇒ 静默」与「…+ 本轮真 observing ⇒ 仍报」）。
  · **未决 ≠ 在跑**：账本里的一条只表示"还没收到结束证据"。所以由它单独撑起来的卡文案是
    「本会话已认领构建的当前状态**无法确认**」，**不声称**任务仍在运行——这与「不许静默」是
    两件事：既不说假话，也不装作看不见。
