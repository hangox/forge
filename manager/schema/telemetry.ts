// manager/schema/telemetry.ts
//
// runner-telemetry-v1：runner 资源遥测的**独立 optional capability** 契约（docs/design/32 §四）。
// 设计意图一句话：**把「这台机器现在多忙」变成可核验的数据，而不是靠给心跳加字段**。
//
// 【为什么独立、不进心跳】HeartbeatRequest/Response 是 baseline 控制合同，动一个字段就动
// baseline digest。遥测是可选能力（老 runner 不实现 ⇒ 整条通道缺席，不影响心跳），独立成
// capability 后它的演进不必协调基础控制协议的发布节奏，出问题也只降级自己（32 号 §4.1
// 的选择 A：独立 optional capability，采用）。
//
// 【核心判据——加一种新信号，本文件一个字都不用改】
// 封套里是一个**通用的样本数组**：每条样本只描述「哪个实例、什么状态、什么值、多久前、
// 什么口径」，**不给 CPU / 内存 / 磁盘各开具名字段**。definition 的具体形状由 manager 内部
// registry 校验，绝不内联进通道 schema。⇒ 新增信号 = 改 registry 数据 + 计划里的 instances，
// 不是改协议；只有**封套本身破坏性变化**时才升 runner-telemetry-v2。
//
// 【四态是 wire 上的独立判别字段】status 与 value 是两个字段，不是把状态编码进值域
// （不用 0 / -1 / null 表示「没测到」）：
//   status=ok              ⇒ value 必须存在（0 与 false 是合法真实值）
//   已知非 ok（failed/unsupported/stale） ⇒ value 必须缺席
//   未知状态               ⇒ 放行（前向兼容），由消费侧隔离该项，**不使整个通道硬失败**
// ⚠️ status 故意是**有界字符串**而不是封闭 enum：未来 runner 报一个 manager 还不认识的状态
// 时，用 enum 会让整批样本 400（32 号 §3.2「未知状态为前向兼容保留为不可解释输入」）。
// 这与 common.ts 的 `runnerPhaseInput` 是同一条既有惯例——值域校验挪到消费侧。
//
// 【🔴 分层：wire 宽松、入口严格——不要只看这一层就以为内部也是宽的】
// 本文件定义的是 **wire** 契约，它有意宽松；**规范化之后必须立刻收成封闭的四态判别联合**
// （T5 的 normalizeObservation 那一步）：
//     wire（本文件）   有界字符串 status + 交叉校验 ⇒ 未知状态只隔离该项，不让整批 400
//     规范化之后（T5）  封闭判别联合 ok/failed/unsupported/stale ⇒ 内部「忘了处理某一态」
//                      应当**编译期报错**，而不是落进 `_ => 0` / `?? 100` 这类兜底
// ⚠️ 只在 wire 层宽松、把宽松一路透传进 picker/UI，**才是四态设计真正会失效的地方**——
// 32 号 §3.2 原文：「原始 wire 需要开放解析，**内部必须立刻转成封闭类型**；不是把松散的
// `Option<f64>+bool` 一路传进 picker」。判别联合的落点是规范化之后的类型与组件 prop，
// 不是这里。
//
// 【为什么没有绝对采样时刻】样本带的是**单调 ageMs**（相对本次发送的年龄），不是墙钟时间戳：
// manager 用「接收时间 − ageMs」重建观察区间，不依赖两台机器时钟同步（32 号 §321）。

import { z } from 'zod'

// ─────────────────────────────────────────────
// 有界字符串与数值（32 号 §4.2：name/status/scope/aggregation 都是有界字符串）
//
// 刻意不用 regex 前缀约束：这些是 registry 里人配的名字（`host-cpu`、`cpu.busy_ratio`），
// 形状由 manager 侧的配置校验保证，wire 只锁「有界」，不把命名风格变成协议。
// ─────────────────────────────────────────────

/**
 * 控制字符：C0（0x00-0x1F）+ DEL（0x7F）+ C1（0x80-0x9F）。
 *
 * 🔴 T5 复核 E（次修）：这条校验**曾经**是防止 `telemetry-sample-store.ts` 的
 * `dedupKey`/`latestKey` 碰撞的**唯一**手段——旧版 key 靠 NUL 分隔符拼接字段，字段里能塞
 * 进分隔符字符就能伪造字段边界、构造出碰撞（reviewer 最初实测证明）。**现在不是了**：
 * `dedupKey`/`latestKey` 已经改成单射编码（`JSON.stringify` 数组，边界由 JSON 语法本身的
 * 引号转义保证，不依赖字段内容排除某个特定字符），承重结构在那一层。这里继续拒绝控制字符
 * 是**纵深防御**——真实动机是"manager 入口不该放行携带控制字符的畸形字符串"这条本身独立
 * 成立的判断，不再是"不这样做 key 就会碰撞"。⚠️ 不要因为这条校验存在就以为 key 的安全性
 * 靠字符集——那个证明现在完全在 `telemetry-sample-store.ts` 的单射编码文档里，这里的
 * refine 摘掉，key 依然不会碰撞（只是又能塞控制字符进畸形输入了，这本身仍然值得拒绝）。
 */
const CONTROL_CHAR_PATTERN = /[\x00-\x1F\x7F-\x9F]/

/**
 * 给一个 zod 字符串 schema 追加"拒绝控制字符"——四个平行的有界字符串定义
 * （`telemetryName`/`telemetryToken`/`telemetryRevision`/`telemetryCollectorEpoch`）本该
 * 共用这一个 helper，不是各自写一份 `.refine(...)`（§67：同一个动作有 N 个调用点时，先找
 * 有没有已经做对的那一个，照它改，不要发明第二种形态——上一批只把这条校验加在了
 * `telemetryName` 上，四个并排放在一起才看得出另外三个漏了同一条规则）。
 * ⚠️ `telemetryToken` **不接这个 helper——team-lead 2026-09-10 裁决维持现状**：它是唯一
 * 被用作 `z.record()` key 类型的成员，套上 `.refine()` 会让 `zodToJsonSchema` 丢失 record
 * 的 `propertyNames` 推导，代价是删掉一条所有 JSON Schema 消费方都执行的约束（详见
 * `telemetryToken` 定义处的完整说明），不是"改动最小"式的暂缓，是净亏本身不划算。
 *
 * 🔴 用 `.refine()` 而不是 `.regex()` 表达"拒绝控制字符"——这是本文件头「wire 宽松、入口
 * 严格」这条分层原则的直接应用：`.regex()` 会被 `zodToJsonSchema` 转成 JSON Schema 的
 * `pattern` 关键字，写进 `schema/*.json`，进而改变 `TelemetrySamplesRequest`/
 * `TelemetrySamplesResponse`/`TelemetryPlanResponse` 的内容 sha256，连带改变
 * `protocol.ts` 里 `runner-telemetry-v1` 这个 optional capability 的聚合 digest——而这层
 * 校验的意图是"manager 入口拒绝畸形/构造出来的恶意输入"，不是"协议契约本身收窄"（老 runner
 * 依然可以送任何符合 `type:string,minLength,maxLength` 的名字，只是携带控制字符的会在
 * manager 入口被拒，这条差异不该体现在跨语言 codegen 消费的 wire 契约里）。`.refine()`
 * 只参与 zod 自己的运行时校验，`zodToJsonSchema` 不会把任意谓词函数编码进输出 ⇒ JSON Schema
 * 与 digest 都不变——**但这条结论只对"作为普通属性使用"的情形成立**，`telemetryToken` 的
 * record-key 用法是反例，见上面那条 ⚠️（已实测核验二者的区别，见
 * `protocol-coverage.test.ts` 的 digest 常量守卫）。
 */
function rejectControlChars<T extends z.ZodString>(schema: T) {
  return schema.refine((value) => !CONTROL_CHAR_PATTERN.test(value), {
    message:
      '不能包含控制字符（0x00-0x1F、0x7F-0x9F）——manager 入口统一拒绝这类畸形输入（历史背景：曾是 dedupKey 碰撞防线，现为纵深防御，见 CONTROL_CHAR_PATTERN 的文档）',
  })
}

/** 实例/定义标识：`host-cpu`、`cpu.busy_ratio` 这类人配名字。 */
const telemetryName = rejectControlChars(z.string().min(1).max(64))
/**
 * 口径枚举位（scope / aggregation / consumers / collector）：值域由 registry 管，wire 只锁长度。
 *
 * 🔴 T5 复核 E（次修）：**team-lead 2026-09-10 裁决——这一个不套 `rejectControlChars`，
 * 维持现状**。这不是"改动最小"那种权宜之计，是套上去**净损失**：这是唯一一个被用作
 * `z.record()` **key 类型**的成员（`telemetrySamples.req.collectors: z.record(telemetryToken,
 * ...)`）——`zodToJsonSchema` 对 record 的 key 走的是 `propertyNames` 这条特殊路径，而不是
 * 普通属性的路径；给 key schema 包一层 `.refine()`（→ `ZodEffects`）之后，`zodToJsonSchema`
 * 就不能再从里面反着取出 `minLength`/`maxLength` 来生成 `propertyNames`，实测输出直接
 * **丢掉整个 `propertyNames` 块**（不是变成别的形状，是消失）——**真正的代价是
 * `schema/TelemetrySamplesRequest.json` 里 `collectors.propertyNames: {minLength:1,
 * maxLength:32}` 这条【所有 JSON Schema 消费方都会执行的约束】（含跨语言 codegen 生成的
 * Rust 类型）被整个删掉，换来一个【只在 TS 运行时生效】的控制字符检查**——这是拿一条更强
 * 的约束换一条更弱的，不是"两条都在、只是形态不同"。**"改变 digest"只是这个删除动作的
 * 一个可观察副作用，不是危害本身**——即使 digest 机制不存在，这个删除照样是净亏。
 *
 * ⚠️ **一个附带更正（team-lead 指出）**：digest 的计算读的是每个 schema 文件的**内容**
 * 并对内容取哈希（`protocol-coverage.test.ts` 的 `computeDigest`：`JSON.stringify(JSON.parse(
 * readFileSync(...)))` 再 `sha256`），**不是只对 schema 名字集合取哈希**——名字集合只决定
 * "覆盖到哪些文件"，真正进哈希的是文件内容本身。上一批"套 telemetryName/telemetryRevision/
 * telemetryCollectorEpoch 的 refine 不动 digest"这个结论是**对的**，但当时给出的机制理由
 * （"digest 只由扁平化后的 schema 集合派生"）不完整——那次不动 digest，是因为
 * `.refine()` 加在**普通属性**上时 `zodToJsonSchema` 的输出逐字节不变（内容没变，因此
 * 内容的哈希也没变），不是因为 digest 本身不看内容。**不要从"上次改了逻辑、digest 没变"
 * 反推出"digest 只看名字集合"——那个反推方向是错的，会在下一次真正改变了内容的场景里
 * 放行一次不该被放行的协议变更。**
 *
 * `telemetryToken` 不在 `dedupKey`/`latestKey` 的字段列表里，主修的单射编码（见
 * `telemetry-sample-store.ts`）已经把碰撞防护建立在编码方式本身、不依赖任何字段的字符集
 * 限制——所以维持现状对安全性没有任何影响，纯粹是"值不值得为它单独加一层用不上的纵深防御"
 * 的问题。
 */
const telemetryToken = z.string().min(1).max(32)
/** 计划 revision（collectionRevision）：不透明字符串，变化即触发 runner 重拉计划。 */
const telemetryRevision = rejectControlChars(z.string().min(1).max(64))

/**
 * 采集器**实例**的 epoch（32 号 §177 的身份键之一：`(runnerId, instanceId,
 * definitionRevision, collectorEpoch, sampleSeq)`）。
 *
 * 🔴 **它与 batch 级的 `epoch` 是两个东西，必须都有**（team-lead 2026-09-10 裁决）：
 * ```
 * batch epoch       控制面已确认的 epoch —— 机器/注册层面，机器重启才变
 * collectorEpoch    采集器【实例】的 epoch —— 进程内 task 重启、计划变更时也要变
 * ```
 * 为什么缺了它不行：**采集器自身重启后 `sampleSeq` 若重置而 epoch 不变**，manager 会把新 seq
 * 当成旧 seq 的**重复**丢弃，或把旧重发当成新的——**两条路都静默**。机器重启会换控制面 epoch
 * 所以覆盖得了；**进程内 task 重启 / 计划变更覆盖不了**。
 *
 * 生成方式由 runner 决定（启动时间戳 / 递增计数 / uuid 都行），**只要求：采集器实例一重建就换新值**。
 * 这里用有界字符串而不是数字，就是为了不限制生成方式。
 */
const telemetryCollectorEpoch = rejectControlChars(z.string().min(1).max(64))

/**
 * 一批最多多少条样本。**暂定值，不是实测预算**（32 号 §4.2：具体上限实施中按序列化结果测定）。
 * ⚠️ 与下面的 `MAX_TELEMETRY_PLAN_INSTANCES` 是**两个独立的预算**：32 号 §4.2 要求
 * 「计划发布时检查实例数、每周期样本量/最大值字节预算」，窗口补传会让每条实例产生多条样本，
 * 只限实例数等于没限样本量。名字混用会让人以为是同一个预算。
 */
export const MAX_TELEMETRY_SAMPLES_PER_BATCH = 256
/** 一个计划最多多少条实例（与样本条数分开计）。**暂定值**，32 号 §4.2 举例提到过 32 实例。 */
export const MAX_TELEMETRY_PLAN_INSTANCES = 32
/**
 * ageMs 上限：超过 1 小时的「年龄」已无解释价值（32 号 §358）。
 *
 * 🔴 T5 复核 J-2（team-lead 2026-09-10 实测发现 + 裁决，方案 a）：这句注释原来写的是
 * "由消费侧逐条拒绝并计数"——**那是错的，指向一个不存在的机制**。当时的实现是
 * `ageMs: z.number()...max(MAX_TELEMETRY_AGE_MS)`，而 POST /samples 走
 * `zValidator('json', telemetrySamples.req, ...)` 对**整个请求体**一次性校验——`samples`
 * 是 `z.array(telemetrySample)`，zod 数组校验**全有全无**：一批里只要有一条 `ageMs` 越界，
 * **整批** 400，不是"这一条被拒、其它条正常通过"。这条从未被发现，是因为 `ageMs` 在 T5
 * 落地时 runner 侧恒发 `0`（另一个已独立修复的缺陷，见
 * `crates/forge-runner/src/telemetry/mod.rs::Sample::age_ms` 的文档）——恒为 0 就不可能
 * 越界，`.max()` 分支从未真正执行过。修好 age_ms 恒 0 的那一刻，这条路径第一次可达：
 * manager 长时间不可达导致本地缓冲积压超过 1 小时后，runner 会陷入
 * 「发送→整批 400→不清缓冲→下一轮原样重发同一批→再次 400」的死循环，且这条批次
 * **在 manager 恢复之后也不会自愈**（毒样本会一直卡在缓冲最前面，直到被
 * `SAMPLE_BUFFER_CAPACITY` 的溢出淘汰挤出去）。
 *
 * ⇒ **裁决（方案 a，非方案 b）**：**不**把上限判定从 wire schema 挪到 manager 的 ingest
 * 逻辑——那是方案 b，会让 `ageMs` 的 `.max()` 从 wire schema 上消失，构成一次有意的协议面
 * 变更（会改这个 capability 的 digest）。改用**runner 本地在转 wire 之前就丢弃过旧样本**
 * （`crates/forge-runner/src/telemetry/mod.rs::SampleBuffer::prune_too_old`）：runner 是
 * 唯一知道"这条样本已经躺了多久"的一方，在源头拦截既不动协议、也省带宽——一条会被拒绝的
 * 样本压根不该被发出去。**这个常量的消费者因此变成了 runner 侧**（经
 * `crates/forge-proto/build.rs` 从这份 wire schema 的 `ageMs.maximum` 现场生成对应的
 * Rust 常量，不是手写第二份字面量），wire schema 上的 `.max()` **原样保留**——理论上一个
 * 遵守协议的 runner 永远不会触发它，保留它是给"runner 版本落后于本地裁剪逻辑/被篡改/
 * 有 bug"这类情况的最后一道防线：触发时的失败形态是响亮的整批 400（会被 runner 的
 * 网络失败日志捕捉到），不是静默丢数据——**这是一个已知且接受的权衡**：纯 runner 侧方案
 * 不能像 manager 逐条拒绝那样把"防线触发"和"正常降级"区分开，一旦触发就是整批失败，
 * 但换来的是不动协议、且正常情况下（遵守协议的 runner）永远不会触发。
 *
 * （这条决策的完整背景，包括为什么"删掉 wire 约束"曾被判成两条互相矛盾的裁决、以及
 * Rust 生成类型在有无 `.max()` 时并没有真正的校验型差异，见 team-lead 与 developer
 * 的往来讨论，未沉淀进本文件是因为那些是过程性推理，结论已经收敛成这里写的这几句。）
 */
export const MAX_TELEMETRY_AGE_MS = 3_600_000

// ─────────────────────────────────────────────
// 样本（wire 形态）
// ─────────────────────────────────────────────

/**
 * wire 上 status 的**已知**取值（冻结）。未知值不是错误，见文件头。
 *
 * ⚠️ 这里**故意不导出 zod enum**：wire 侧要放行未知状态（见文件头），任何把它当校验入口的
 * 用法都会把未来 runner 的新状态变成整批 400。封闭的判别联合属于**规范化之后**那一层（T5）。
 */
export const TELEMETRY_SAMPLE_STATES = ['ok', 'failed', 'unsupported', 'stale'] as const

/**
 * 「非 ok 必须缺席 value」的执法范围——**从上面那张冻结表派生，不手工维护第二份**。
 * 手工维护的第二份表会在新增第 5 个已知状态时被漏改，于是那条不变式对该状态**静默失效**。
 */
const KNOWN_NON_OK_STATES: readonly string[] = TELEMETRY_SAMPLE_STATES.filter((state) => state !== 'ok')

/**
 * 一条样本。字段的职责划分就是「加信号不改 schema」这条判据的落地：
 *   - 身份：instanceId / definitionId / definitionRevision / sampleSeq（去重与证据集合的键）
 *   - 口径：scope / aggregation / windowMs（「在哪儿、怎么算的、算多久」）
 *   - 时刻：ageMs（单调年龄，不是墙钟）
 *   - 状态与值：status / value / errorCode
 * 换一个信号、加一种聚合方式，都只是这些字段的取值变化，**不新增字段**。
 */
export const telemetrySample = z
  .object({
    instanceId: telemetryName,
    definitionId: telemetryName,
    // 同一 definition 的口径变化靠抬 revision 表达；旧端不懂就明确不支持，不猜。
    definitionRevision: z.number().int().positive(),
    // 采集器实例的 epoch——与 batch 级 epoch 是两回事（见 telemetryCollectorEpoch 的注释）。
    // 身份键 = (runnerId, instanceId, definitionRevision, collectorEpoch, sampleSeq)（32 号 §177）。
    collectorEpoch: telemetryCollectorEpoch,
    // 每个采集实例自己的单调序号：同一身份键重发不增加证据计数、不延长 deadline；
    // 同 key 内容不同视为冲突（32 号 §177）。
    sampleSeq: z.number().int().nonnegative(),
    // 🔴 T5 复核 J-2（方案 a）：这个 `.max()` 原样保留——真正的防线是 runner 本地在转 wire
    // 之前就丢弃过旧样本（见 MAX_TELEMETRY_AGE_MS 的完整文档），一个遵守协议的 runner
    // 永远不会送来触发这条约束的样本。保留它是给非遵守协议 runner 的最后一道防线。
    ageMs: z.number().int().nonnegative().max(MAX_TELEMETRY_AGE_MS),
    windowMs: z.number().int().positive().max(MAX_TELEMETRY_AGE_MS),
    // `delta-ratio` / `min` / `single-fresh` …（值域由 definition registry 管）
    aggregation: telemetryToken,
    // `execution-host`：读的是哪个可见域（宿主 vs runner 自身 cgroup）——DooD 下两者不是一回事。
    scope: telemetryToken,
    status: z.string().min(1).max(32),
    // 通用 JSON：形状由 definition registry 校验，通道 schema 不认识它。
    // 非 ok 时必须**缺席**（不是 null、不是 0）——由下方 superRefine 强制。
    value: z.unknown().optional(),
    // failed/unsupported 的诊断码（如 READ_TIMEOUT）。纯诊断，不参与评分。
    errorCode: z.string().min(1).max(64).optional(),
  })
  .superRefine((sample, ctx) => {
    if (sample.status === 'ok') {
      if (sample.value === undefined) {
        ctx.addIssue({
          code: 'custom',
          path: ['value'],
          message: 'status=ok 时 value 必须存在（0 与 false 是合法真实值，但不能没有）',
        })
      } else if (sample.value === null) {
        // 🔴 `null` 不是「没测到」的合法表达，从 ok 这一侧漏过来时后果一样：它会被当成
        // 「测到了，值是空」。现实触发路径很具体——**Rust 的 `Option<T>` 未加
        // `skip_serializing_if` 时序列化出来就是 `"value": null`**，而 32 号 §3.2 只认
        // 「ok 必须有符合 definition 的值；0、false 是合法真实值」，`valueKind` 里也没有 null。
        ctx.addIssue({
          code: 'custom',
          path: ['value'],
          message: 'status=ok 时 value 不得为 null（null 不是「没测到」的合法表达，也不是合法值）',
        })
      }
      return
    }
    // 已知非 ok：值必须缺席。这是「未观测不是值域哨兵」这条不变式的 wire 侧落点——
    // 一旦允许用 0 表示「没测到」，四态设计在类型上就失效了（32 号 §2.3）。
    if (KNOWN_NON_OK_STATES.includes(sample.status) && sample.value !== undefined) {
      ctx.addIssue({
        code: 'custom',
        path: ['value'],
        message: `status=${sample.status} 时 value 必须缺席，不得用 0/-1/null 之类取值表示「没测到」`,
      })
    }
    // 未知 status：放行，不在这里拒绝——整批样本不该因为一个未来状态而 400。
  })
export type TelemetrySample = z.infer<typeof telemetrySample>

// ─────────────────────────────────────────────
// 采集计划（GET /v1/runners/me/telemetry/plan 的响应）
// ─────────────────────────────────────────────

/**
 * 计划里的一条实例。runner 拿它决定「采什么、多久采一次、攒多长窗口、什么时候算陈旧」。
 *
 * ⚠️ `consumers` 是**用途**（scheduling/display/alert），不是权限：它决定这条信号是否参与
 * 评分与证据门禁（32 号 §3.1）。纯展示信号不进 C、不降覆盖，但**仍要采集**。
 */
export const telemetryPlanInstance = z.object({
  instanceId: telemetryName,
  definitionId: telemetryName,
  definitionRevision: z.number().int().positive(),
  /** 实现这条定义的采集原语名（registry 的 collector 字段），runner 用它选 OS handler。 */
  collector: telemetryToken,
  consumers: z.array(telemetryToken).min(1),
  scope: telemetryToken,
  aggregation: telemetryToken,
  /** 采样间隔（32 号 §2.1 初值 2000）。 */
  intervalMs: z.number().int().positive(),
  /** 窗口长度（初值 10000）。 */
  windowMs: z.number().int().positive(),
  /** 保留多少个窗口（初值 4：留 4 不留 3 是为了让两机采样相位不同步时也能配齐连续 3 窗）。 */
  retainedWindows: z.number().int().positive(),
  /** 证据需要几个连续窗（初值 3）。 */
  evidenceWindows: z.number().int().positive(),
  /** 读数有效期（初值 30000）：超过即 stale，不再参与评分。 */
  staleAfterMs: z.number().int().positive(),
})
/** 「让计划第一次非空」这一步要用——`runner-telemetry.ts` 的 `CURRENT_PLAN_INSTANCES`
 * 需要一个真正的类型（不再是 `never[]`），不手写第二份跟这个 zod 定义平行的接口。 */
export type TelemetryPlanInstance = z.infer<typeof telemetryPlanInstance>

export const telemetryPlan = {
  res: z.object({
    version: z.literal(1),
    /** 计划版本。POST 响应回带 desiredCollectionRevision，变化即重拉。 */
    revision: telemetryRevision,
    /** 计划轮询间隔（初值 30000，带抖动）。 */
    pollIntervalMs: z.number().int().positive(),
    /**
     * **空数组表示清空全部采集**；字段缺失不表示清空 ⇒ 必填（32 号 §226）。
     * 「缺字段」和「空数组」如果都能表达清空，一次序列化 bug 就会静默停掉采集。
     */
    instances: z.array(telemetryPlanInstance).max(MAX_TELEMETRY_PLAN_INSTANCES),
  }),
}

// ─────────────────────────────────────────────
// 样本上报（POST /v1/runners/me/telemetry/samples）
// ─────────────────────────────────────────────

/** 逐项 ack 的结论：受理 / 幂等重复 / 明确拒绝（同 key 内容不同视为冲突，不后写覆盖）。 */
export const TELEMETRY_ACK_OUTCOMES = ['accepted', 'duplicate', 'rejected'] as const
export const telemetryAckOutcome = z.enum(TELEMETRY_ACK_OUTCOMES)
export type TelemetryAckOutcome = z.infer<typeof telemetryAckOutcome>

export const telemetrySampleAck = z.object({
  instanceId: telemetryName,
  definitionId: telemetryName,
  definitionRevision: z.number().int().positive(),
  // ack 必须能对上请求的身份键，否则 manager 的逐项 ack 无法与请求一一对应。
  collectorEpoch: telemetryCollectorEpoch,
  sampleSeq: z.number().int().nonnegative(),
  outcome: telemetryAckOutcome,
  /** rejected 的原因（诊断用，如 conflicting-content / stale-beyond-retention）。 */
  reason: z.string().min(1).max(64).optional(),
})
export type TelemetrySampleAck = z.infer<typeof telemetrySampleAck>

export const telemetrySamples = {
  req: z.object({
    version: z.literal(1),
    /** runner 侧**控制面已确认的当前 epoch**：只接受当前 epoch，新 epoch 不能借遥测推进（32 号 §341）。 */
    epoch: z.number().int().nonnegative(),
    /** runner 已应用的计划 revision——manager 据此判断计划是否真的生效（plan-not-applied）。 */
    collectionRevision: telemetryRevision,
    /**
     * 本机**实际可用**的采集原语 → 版本号。能力是自报不是远程证明（32 号 §435），
     * 但「这台 runner 能采什么」只能由它自己说。
     */
    collectors: z.record(telemetryToken, z.number().int().positive()),
    samples: z.array(telemetrySample).max(MAX_TELEMETRY_SAMPLES_PER_BATCH),
  }),
  res: z.object({
    /** manager 当前想要的计划 revision；与请求里的 collectionRevision 不同即说明计划未生效。 */
    desiredCollectionRevision: telemetryRevision,
    results: z.array(telemetrySampleAck),
  }),
}

/**
 * 本 capability 的 schema 集合 —— **守卫遍历的就是这个对象**（T3 复核 ④）。
 *
 * 🔴 为什么导出集合而不是让守卫靠名字前缀 `Telemetry*`：**下一个人起个
 * `RunnerTelemetryFoo` 就漏了**；而"新增 schema 的地方"和"守卫的清单"若是两处，
 * 又回到"记得别忘"。⇒ 让两者是同一个对象，才不依赖人记得（§㊽）。
 */
export const telemetrySchemas = {
  TelemetryPlanResponse: telemetryPlan.res,
  TelemetrySamplesRequest: telemetrySamples.req,
  TelemetrySamplesResponse: telemetrySamples.res,
} as const
