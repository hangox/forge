// manager/web/src/components/client-info-section.tsx —— job 详情页「客户端信息」折叠区
// （任务 4 / 迁移 0032，2026-09-16）。
//
// 【先讲意图】回答一个问题：**"构建挂了，是不是他那台开发机环境的问题？"**
// 在此之前，job 详情页只能说"这台机器（hostname）提交的"，出了问题时排障的人只能从
// "构建失败"这四个字开始猜。这个区块把提交方那台机器的现场直接摆出来：client 是不是三天前
// 的版本、跑在什么平台/系统上、**本机代码有没有未提交改动**、这次是谁发起的、走的哪条网络。
//
// 【🔴 措辞纪律：全部是"客户端自报"，UI 必须说出来】这七个字段里除了 `transport` 都是
// 客户端自己上报的值（`X-Forge-Client-*` 那一路），可伪造、可改名。本仓库已经为同一件事
// 定过做法——`pages/reports.tsx` 的列头挂了「（客户端自报）」并写明理由："不写清楚，读的人
// 会当它是可信的"。⇒ 这里在**区块副标题**上挂一个「客户端自报」，并在底部用一句话讲清
// 它是诊断线索而不是审计证据。不靠 tooltip 承担这件事（hover 才有 = 大多数人看不到）。
//
// 【为什么默认收起】跟 `sync-files-section.tsx` 同一个理由：这份信息大多数时候用户不需要
// 每次看，**出问题排查时才用**，默认展开等于给详情页常态增加七行噪音。
// ⚠️ **不要跟 `allocation-section.tsx` 对齐**——那一区 2026-09-15 按用户要求改成了
// `defaultOpen`（理由：它的疑问是随手一瞥时产生的）。本次收到的要求里没有"客户端信息默认
// 展开"，而它的使用场景恰恰是"特地去查"，正是 allocation 那条理由的反面。
//
// 【缺失是主路径，不是异常】这七列是后加的（迁移 0032），**旧 job 全是 NULL 且不回填**
// （那一刻的环境信息没人记下来，事后补的是编的）。所以"一条都没上报"是很常见的情况，
// 组件对它单独走一句话的分支，而不是渲染七行"未上报"——七行空话比一句有信息量的话更糟，
// 而且会让页面看起来像坏了。跟 `allocation-section.tsx` 的"旧数据未记录"是同一种哲学。
//
// 【逻辑不在这里】三态判定、sha 截断、缺失降级都在 `lib/client-info.ts` 里，本文件只做
// token → 文案/颜色的映射。这不是洁癖：`manager/vitest.config.ts` 的 include 收不到
// `.tsx`（没有 jsdom 基建），逻辑写在这里就**结构性测不到**。

import { ChevronDown } from 'lucide-react'
import { Localized, useLocale } from '@/lib/i18n'
import {
  describeClientEnv,
  isClientEnvEmpty,
  type ClientEnvSource,
  type DeclaredTransport,
  type WorktreeCopy,
  type WorktreeTone,
} from '@/lib/client-info'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible'

/** 传输模式的展示名。**注意措辞**：这是 client 提交时**声明**的模式，不是实测的通道。 */
const TRANSPORT_LABEL: Record<DeclaredTransport, { zh: string; en: string }> = {
  iroh: { zh: 'iroh（P2P 优先）', en: 'iroh (prefer P2P)' },
  http: { zh: 'http（直连）', en: 'http (direct)' },
}

const TRANSPORT_TITLE = {
  zh:
    '⚠️ 这是客户端提交时【声明】的网络模式，不是实测"这次实际走了哪条通道"：' +
    '默认的 prefer-iroh 会声明成 iroh，即使随后打洞失败回退了 HTTP，这个值仍然是 iroh。' +
    '要判断实际通道，看「产物拉取」区里的网络路径样本。',
  en:
    '⚠️ This is the network mode the client DECLARED at submission time, not a measurement of the ' +
    'channel actually used: the default prefer-iroh declares "iroh" even if hole punching later ' +
    'fails and it falls back to HTTP. To see the actual path, look at the network path samples ' +
    'under artifact pulls.',
}

/** 一个"这个字段没上报"的占位。**不留空白**——空白跟"上报了一个空值"在页面上同形（§㉟）。 */
function NotReported() {
  return (
    <span className="text-zinc-400">
      <Localized zh="未上报" en="Not reported" />
    </span>
  )
}

/**
 * git 工作区三态的展示。
 *
 * 🔴 **两个 `Record<联合类型, …>` 查表，不是 `if/else` 链**（2026-09-16 reviewer 复核后改）：
 * 原来这里是三个 `if` 分支，`unknown` 被删掉合并进 `clean` **不会有任何东西变红**——
 * 渲染层结构性没有测试（`.tsx` 收不进 vitest 的 include），于是"这个目录不是 git 仓库"
 * 会静默显示成"代码是干净的"。
 * 改成查表之后：**`Record<WorktreeTone, …>` 与 `Record<WorktreeCopy, …>` 都要求键齐全，
 * 漏掉任何一个当场编译失败**——不依赖谁记得保留那个分支（§㊽：能结构上禁止就别靠提醒）。
 * 判定（哪种 state、哪种语气、哪个文案槽）全部下沉在 `lib/client-info.ts`，那里有测试钉着。
 *
 * `dirty` 用 amber 是刻意的：排查"构建结果跟预期不一致"时，"本机有未提交改动"往往就是答案，
 * 它值得比其它几行更显眼。措辞上写"客户端自报有未提交改动"而不是断言"有未提交改动"——
 * 这个值同样是自报的。
 */
const WORKTREE_CLASS: Record<WorktreeTone, string> = {
  warning: 'inline-flex items-center rounded bg-amber-50 px-1.5 py-0.5 text-xs text-amber-700',
  neutral: 'text-zinc-600',
  muted: 'text-zinc-400',
}

const WORKTREE_TEXT: Record<WorktreeCopy, { zh: string; en: string }> = {
  dirty: { zh: '客户端自报有未提交改动', en: 'Client reports uncommitted changes' },
  // ⚠️ 措辞里的"除 forge 自身的接入文件外"不是啰嗦，是**必须**（2026-09-16 team-lead 拍板的口径，见
  // `crates/forge-client/src/gitlocal/status.rs::has_uncommitted_changes`）：`.forge/.gitignore`
  // 是 forge 首次运行时自己写下的，用户一个字节都没碰，而它在 git 里**确实是未提交的**
  // ——所以只说"无未提交改动"字面上不成立。写"除…外"才是既准确又不多吓用户的那句话。
  clean: { zh: '干净（除 forge 自身的接入文件外，无未提交改动）', en: 'Clean (no uncommitted changes other than forge config files)' },
  // 与 `clean` 是**两条不同的话**：上报了 commit，但没测出脏不脏（不是 git 工程 / git 层不可用）。
  unknownNotGittish: {
    zh: '未测出（该目录不是 git 工程，或 git 层不可用）',
    en: 'Unknown (not a git worktree, or git unavailable)',
  },
  unknownNotReported: { zh: '未上报', en: 'Not reported' },
}

function WorktreeValue({ tone, copy }: { tone: WorktreeTone; copy: WorktreeCopy }) {
  const { locale } = useLocale()
  const text = WORKTREE_TEXT[copy]
  return <span className={WORKTREE_CLASS[tone]}>{locale === 'en-US' ? text.en : text.zh}</span>
}

export function ClientInfoSection({ snapshot }: { snapshot: ClientEnvSource }) {
  const { locale } = useLocale()
  const env = describeClientEnv(snapshot)
  // 完整 sha 只用来当 `title`——展示层截短是给人看的，完整值仍然要能拿到
  // （排障时可能要拿它去对 commit）。manager 侧原样透传完整值，不在这里丢。
  const fullCommit = snapshot.clientGitCommit ?? null
  const empty = isClientEnvEmpty(env)

  return (
    <Collapsible className="rounded-lg border border-zinc-200 bg-white">
      <CollapsibleTrigger className="group flex w-full items-center justify-between gap-6 px-5 py-4 text-left">
        <div className="flex items-center gap-2">
          <ChevronDown className="size-4 text-zinc-400 transition-transform group-data-[state=closed]:-rotate-90" aria-hidden="true" />
          <h2 className="font-medium"><Localized zh="客户端信息" en="Client info" /></h2>
        </div>
        {/* 「客户端自报」挂在**副标题**上，不靠 tooltip——见文件头那段措辞纪律。 */}
        <p className="text-xs text-zinc-500">
          <Localized zh="提交方那台机器的环境（客户端自报）" en="Environment of the submitting machine (reported by client)" />
        </p>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="border-t border-zinc-200 px-5 py-4">
          {empty ? (
            <p className="text-sm text-zinc-500">
              <Localized
                zh="这条 job 没有客户端环境记录（早于该功能，或提交方不是 CLI）。"
                en="This job has no client environment record (it predates this feature, or the submitter was not the CLI)."
              />
            </p>
          ) : (
            <>
              <dl className="grid grid-cols-[max-content_1fr] items-baseline gap-x-6 gap-y-2 text-sm">
                <dt className="text-zinc-500"><Localized zh="client 版本" en="Client version" /></dt>
                <dd className="font-mono text-zinc-800">{env.clientVersion ?? <NotReported />}</dd>

                <dt className="text-zinc-500"><Localized zh="平台" en="Platform" /></dt>
                <dd className="font-mono text-zinc-800">{env.clientPlatform ?? <NotReported />}</dd>

                <dt className="text-zinc-500"><Localized zh="系统版本" en="OS version" /></dt>
                <dd className="text-zinc-800">{env.clientOsVersion ?? <NotReported />}</dd>

                <dt className="text-zinc-500"><Localized zh="本地代码" en="Local code" /></dt>
                <dd className="flex flex-wrap items-center gap-2 text-zinc-800">
                  {/* commit 缺失时**通常**补一个"未上报"占位——但 `showCommitPlaceholder` 为假时
                      不补：那种情况下 worktree 那侧已经会说"未上报"，两个都渲染会紧挨着出现两句
                      一模一样的话。判定在 `lib/client-info.ts`，那里有测试钉着（含"两者真的会
                      重复"与"占位是唯一信息源"两种情形）。 */}
                  {env.clientGitCommit === null ? (
                    env.showCommitPlaceholder ? <NotReported /> : null
                  ) : (
                    <span className="font-mono" title={fullCommit ?? undefined}>
                      {env.clientGitCommit}
                    </span>
                  )}
                  <WorktreeValue tone={env.worktreeTone} copy={env.worktreeCopy} />
                </dd>

                <dt className="text-zinc-500"><Localized zh="发起方式" en="Invoked via" /></dt>
                {/* 自由字符串，**不写死 'cli' 这一个分支**：协议里它是 `z.string()` 不是枚举，
                    将来出现别的调用方时不该掉进"未上报"（那会把"有新值"显示成"没有值"）。 */}
                <dd className="font-mono text-zinc-800">{env.clientInvokedVia ?? <NotReported />}</dd>

                <dt className="text-zinc-500"><Localized zh="声明的传输方式" en="Declared transport" /></dt>
                <dd className="text-zinc-800">
                  {env.transport === null ? (
                    <NotReported />
                  ) : (
                    <span title={locale === 'en-US' ? TRANSPORT_TITLE.en : TRANSPORT_TITLE.zh}>
                      {locale === 'en-US' ? TRANSPORT_LABEL[env.transport].en : TRANSPORT_LABEL[env.transport].zh}
                    </span>
                  )}
                </dd>
              </dl>

              {/* 这一句承担两件事：① 说明这些字段为什么不能当事实用；② 解释"未上报"是什么意思。
                  写在区块底部而不是每行重复一遍——五行重复的长句没人会读第二遍。 */}
              <p className="mt-4 text-xs text-zinc-400">
                <Localized
                  zh="以上均由客户端自报，可伪造 —— 是排查线索，不是审计证据。「未上报」表示这次提交的 client 没带该字段（旧版本 client，或调用方不是 CLI）。"
                  en="All values are reported by the client and can be forged — they are diagnostic clues, not audit evidence. “Not reported” means this client did not send the field (older client, or the submitter was not the CLI)."
                />
              </p>
            </>
          )}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}
