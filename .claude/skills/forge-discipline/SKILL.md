---
name: forge-discipline
description: >-
  此 skill 用于 forge 的排障、事故分析、验收、mutation、探针、测试语义、共享 worktree、Git 产物、证据主张或多 agent 协作。它按任务转入最小纪律 reference，并在需要操作 runbook 时路由到 forge-test、forge-git、forge-deploy、iroh-relay-deploy 或 forge-admin。
---

# forge 排错与验收纪律

## 目标

把本仓库反复出现的“错了但什么都不响”转成可判定、可复查的动作。这里保存跨领域判据与历史证据；具体测试、Git、部署、relay、管理操作分别由既有 skill 负责，禁止复制或替代其 runbook。

## 先执行的四项硬门

1. 遇到排障、验收、测试语义、错误守卫、探针、共享树或产物操作，先按下表读取对应 reference。
2. 报告结论时同时给出搜索范围与原始事实；下否定结论前先证明探针在正确对象上合法。
3. 修改测试语义、错误守卫或 lint 放行时，必须由另一人以“是否把测试改弱以换绿”为命题独立复核；CI 通过不替代复核。
4. 在共享树中禁止执行 `reset --hard`、`git checkout <file>`、`git clean`、`git commit --amend`。提交采用“精确 `git add` → 核对 index → commit”；推送前先 `git fetch`，再逐条查看待推提交的内容。

## 按任务加载 reference

| 场景 | 先读 | 同时转入的操作 skill |
|---|---|---|
| 否定结论、探针、网络/命令失败、实验或采样 | `references/debugging-and-probes.md` | relay 进入 `iroh-relay-deploy`；部署进入 `forge-deploy` |
| 测试设计、验收、mutation、契约、跨阶段/E2E | `references/testing-and-acceptance.md` | 具体命令和环境生命周期进入 `forge-test` |
| worktree、提交、push、产物、构建复现、patch | `references/git-and-artifacts.md` | Git 操作进入 `forge-git` |
| 证据、归因、文档、基准 commit、编号 | `references/evidence-and-docs.md` | docs/todo 操作进入 `forge-docs` |
| 多 agent 前提变更、归属、异步消息 | `references/collaboration.md` | 需要协调时先同步全部受影响者 |

只读取当前任务命中的 reference；跨类问题再追加读取。不要因 reference 存在就跳过现有专项 skill：部署/发布用 `forge-deploy`，生产管理用 `forge-admin`，真实测试用 `forge-test`，Git 变更用 `forge-git`。

## 读取与报告方式

- 引用条目时保留 `§` 编号、日期与适用边界；编号取号、设计文档与待办规则另按 `forge-docs` 执行。
- 面对“没有、失败、不可用、存量、已经完成”等结论，先输出被查对象、命令或查询、原始返回，再给解释。
- 让探针覆盖成功与失败两侧；对全称结论使用终值、累积量或结构性证据，不把轮询采样夸大成全程证明。
- 在真实生产操作前，先按目标转入专项 skill；本 skill 不提供部署、管理写入或凭据命令。

## Reference 索引

- `references/debugging-and-probes.md`：§㉟、§㊵、§㊺、§㊻–§㊽、§71–§79、§91、§104–§105、§108–§110、§113、§116–§117、§120、§134、§137、§139。
- `references/testing-and-acceptance.md`：§㊱、§㉞、§㊷–§㊸、§㊾–§㊿、§107、§90、§114–§115、§118–§119、§136、§140。
- `references/git-and-artifacts.md`：§㊶、§121、§51–§54、§111–§112、§131–§135。
- `references/evidence-and-docs.md`：编号纪律、§㊹、§65、§67–§69、§80–§82、§106。
- `references/collaboration.md`：§83。
- `references/source-map.md`：原 `CLAUDE.md` 纪律段的逐段唯一归属。
