// manager/src/lib/tags.ts
//
// docs/design/26 准则 3（2026-09-06 用户拍板）：tag 表示「这台机器归谁用」，不表示
// 「这台机器能干什么」。manager 只做集合运算——不检测、不验证机器是否真的具备对应能力，
// 那是配机器的人的责任。这个文件只有两个纯函数：从 job config 里取出 tags、判断一个
// runner 的 tags 是否满足 job 要求。**不要在这里加任何"这个 tag 是不是合法/这台机器是否
// 真的有这个能力"之类的校验**——准则 3 明确禁止系统发现/验证能力，加了就是方案错了。
//
// 【为什么单独一个文件，不塞进 lib/capabilities.ts】那个文件是 #74 的协议能力协商
// （runner 自己上报"我支持什么"，当前唯一实例是 relay 隧道）——跟 tags（人配置的归属声明，
// runner 不能自己声称拥有它没被配置的 tag）是完全不同的维度和不同的信任模型。两个概念长得
// 很像（都是"job 声明需要什么 / runner 声明具备什么，picker 做子集匹配"），混进同一个文件
// 会让读代码的人以为它们是同一件事——设计文档专门用一整节把它们分开，代码也不该合流。

import type { JobConfig } from '../../schema/entities.ts'

/**
 * 从 job 配置取出这次构建声明的 tags。
 *
 * 【为什么不单独落库】跟 requiredCapabilities 同一个理由（见 lib/capabilities.ts 文件头）：
 * tags 已经是 `jobs.config`（JSON 列）里的一部分，不需要额外一列去维护同步。
 *
 * 🔴 【不变量，2026-09-06 由 `?? []` 改成直接读取——原因见下】**`jobs` 表每一行的
 * `config` JSON 都带 `tags` 键**，这里可以放心直接 `config.tags`，不需要 `??` 兜底。
 *
 * 这个不变量靠两层保障：
 * ① **唯一写入点**（`db/model-bridge.ts` 的 job 落库路径）写入的 `config` 来自经 zod 校验
 *    的请求体，而 `jobConfig.tags` 是 `z.array(z.string()).default([])`——任何新提交的行
 *    必然带这个键（哪怕是空数组）。
 * ② **历史行由一次性数据迁移补齐**：部署时执行
 *    `UPDATE jobs SET config = json_set(config, '$.tags', json('[]')) WHERE json_extract(config, '$.tags') IS NULL`
 *    （幂等，可重复执行），把 `tags` 字段加进这条改动之前落库的所有历史行。
 *
 * 🔴 **这个不变量什么时候会破**：谁加了第二条写入 `jobs.config` 的路径、绕过了①的 zod
 *    校验（比如一次手工 SQL 修数据、或者未来新增一个不经过 `createBuild` schema 的写入
 *    口子）。SQLite 的 JSON 列**没有 schema 约束**，数据库本身无法强制这一点，只能靠
 *    "写入点收口"这一条纪律——**这里没有 `??` 不代表"不可能出现 undefined"，代表"如果
 *    出现了，说明有别处违反了不变量，应该让它在这里抛错、暴露出来，而不是被兜住掩盖掉"**。
 *
 * 【为什么这次改成直接读、不再兜底】用户拍板的准则 7（`docs/design/26`）：现在使用量很低，
 * 趁现在把"一次性数据迁移"的成本花掉，换掉"每个读取点都要记得写 `?? []`"这个长期负担——
 * 前者是一次性力气，后者是每加一个新读取点就要重复付一次的维护成本，方向选错了代价更大。
 *
 * 🔴 **2026-09-08 补充（`4e31056` 复核时，ab-reviewer + team-lead 一致要求把隐含前提显式化，
 * 不能只靠上面 ① ② 两段读者自己拼）**：
 *
 * ① **生产当前是安全的，这是实测过的，不是"理论上应该"**：全量扫描生产 `jobs` 表
 *    （不是抽样，是全部行）——477 行，`config.tags` 缺失/`null`/非数组 = 0，全部是合法数组。
 *    `0025_job_tags_backfill.sql`（对应上面②说的那条迁移）在 drizzle 迁移目录里排在
 *    `parent`，由 `openDb()` → `migrate()` 在 `serve()` 启动 HTTP 服务**之前**执行——不只是
 *    "迁移脚本存在"，是"服务对外可访问的那一刻，迁移必然已经跑完"，这一点决定了①的安全性
 *    不依赖"有没有人记得手动跑一次迁移"。
 * ② **这句安全声明依赖迁移，不是这段代码自己健壮**：`jobTagsFromConfig` 本身没有任何运行时
 *    校验——它是不是安全，**完全由迁移是否已应用决定**，不是由这几行代码本身的写法决定。
 *    这个区别很重要：下次有人往 `jobs.config` 加新的写入路径（见上面④"这个不变量什么时候
 *    会破"），这段代码不会替他挡住任何东西，也不该指望它挡。
 * ③ **依赖一旦失效，表现是 `TypeError` → 500，不是优雅降级**：如果哪一行历史数据真的绕过了
 *    迁移和 zod 校验、`config.tags` 是 `undefined`，`jobTagsFromConfig` 原样把 `undefined`
 *    交出去，下游 `jobTags.length`/`jobTags.every(...)` 会直接抛 `TypeError`，请求以 500
 *    收场——响亮，但**这是故意的**，不是"忘了处理"。
 *
 * ⚠️ **为什么"故意让它炸"比补一个 `?? []` 更安全，必须写下来，否则会被"好心"改掉**：
 * ```
 * 加 ?? []   数据坏了 → 静默当成空 tags 处理 → 用户看到"未声明 tags，无匹配目标"
 *            ⇒ 用户去检查自己的工程配置，而真因是【数据库里那一行数据本身坏了】
 *            ⇒ CLAUDE.md §㉞：说了但说错了，把排查者引向一个查不出问题的方向
 * 不加        数据坏了 → 500，响亮、字面意思不直白，但【不会指错方向】——不会有任何文本
 *            暗示"是你的配置问题"，排查者至少知道该往"数据/代码哪里坏了"这个方向去查
 * ```
 * "故意让它炸"和"忘了处理边界情况"在代码里长得一模一样（都是没有 `?? []`）——不写这段
 * 理由，下一个看到生产 500 日志的人会理所当然地加回 `?? []` 把它修"好"，而那正是要防的
 * 那个更糟的结局。
 */
export function jobTagsFromConfig(config: JobConfig): string[] {
  return config.tags
}

/**
 * 这台 runner 能不能接一个声明了 `jobTags` 的构建——**子集包含**：job 要求的每一个 tag，
 * runner 都必须具备。
 *
 * 🔴 **2026-09-08 语义收紧（用户拍板，止血 runner-mac-1 那类"归属不该匹配"的洞）**：
 * 空 `jobTags` **不再**对"任何 runner"恒为 true——现在只匹配**同样声明了空 tags 的 runner**。
 * 原来的"空集是任何集合的子集"数学式没有错，但它带来一个真实后果：老 client（< v0.10.0，
 * 根本不认识 `tags` 字段、永远发送空数组）提交的 job，会被判定为"满足"任何声明了 tags 的
 * runner——包括那些**归属完全不同**的机器（比如只该接 iOS 活的 runner-mac-1）。这不是
 * "这台机器有没有能力"的问题（那是准则 3 明确禁止系统检测的维度），是"**这个 job 有没有
 * 声明归属**"的问题——没声明归属的 job，不该被派给一台已经声明了明确归属的机器，这仍然
 * 完全落在"归属"语义内，不违反准则 3。
 *
 * ⚠️ **这不是走向"系统检测能力"**：新语义仍然只做集合运算（`jobTags.length === 0 ⇒
 * 只匹配 runnerTags.length === 0` 也是一种集合关系，不是对 runner 能力的判断），
 * 不检查 tag 字符串本身的含义，不读取任何机器能力信息。
 *
 * 【历史行为保留说明】对**尚未被配置任何 tags 的 runner**（`runnerTags = []`，比如一台
 * 刚注册、还没人去 `runner.toml` 里配 tags 的机器），空 `jobTags` 依然满足它——旧规则
 * "历史 job 和历史 runner 都是空 tags，互相满足"这个自愈性质在"两边都没配"的场景下继续
 * 成立，只是不再延伸到"job 没配，但 runner 配了"这种不对称场景。
 */
export function runnerSatisfiesJobTags(jobTags: readonly string[], runnerTags: readonly string[]): boolean {
  if (jobTags.length === 0) {
    return runnerTags.length === 0
  }
  return jobTags.every((tag) => runnerTags.includes(tag))
}
