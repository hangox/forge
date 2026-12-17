import { useCallback, useEffect, useMemo, useState } from 'react'
import { HandHelping, ShieldAlert } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { useCopy } from '@/components/useCopy'
import type { I18nKey } from '@/i18n'
import { useI18n } from '@/i18n-react'
import { debugSessionEventsUrl, endDebugSession, fetchDebugSession, fetchJobs, startDebugSession } from '@/lib/api'
import {
  commandResult,
  debugRows,
  historyGap,
  humanRemain,
  mergeEvents,
  needsRefetch,
  parseEvent,
  parseEventId,
  remainingMs,
  type DebugCurrent,
  type DebugEvent,
  type DebugSessionView,
} from '@/lib/debug-session'

/**
 * 「远程求助」（`docs/design/36` §9.4）——排障抽屉里的第三张卡。
 *
 * ## 这一屏最容易做错的两件事
 * ① **发起前那两句风险提示不能省、不能合成一句**：第一句说的是"这串码意味着什么"
 *    （能力范围），第二句说的是"该怎么发"（泄露渠道）。文案来自服务端
 *    （`debug_session/text.rs` 的 `risk_lines`），**前端一个字符都不重写**——
 *    两份文案里漏掉一句不会有任何东西报错。
 * ② **状态行必须把三种处境分开**（等待使用 / 已连接 / 已结束），并且"已结束"那一句要说清
 *    **是哪种结束**（§六那七种原因的下一步动作完全不同）。那句话也是服务端给的
 *    （`endReasonText`）——前端按 `endReason` 再分一次支 = 两个真相源。
 *
 * ## 会话是 daemon 的，不是这个页面的
 * 刷新、关页面、切到别的标签**都不结束求助**（§9.4）。所以这里的状态有**两个来源**：
 * 页面打开时从 `GET current` 读全量（接回一场已经在跑的会话），之后靠 SSE 推增量。
 * 命令列表**始终以 `GET current` 为准**（被拒的命令不发事件，只有快照里有它），
 * 收到命令相关事件就回读一次——见 `lib/debug-session.ts` 的 `needsRefetch`。
 */

/** 求助时长的可选项（§六：5 分钟 ~ 24 小时，默认 1 小时）。 */
const TTL_CHOICES: Array<{ seconds: number; label: I18nKey }> = [
  { seconds: 5 * 60, label: '5 分钟' },
  { seconds: 30 * 60, label: '30 分钟' },
  { seconds: 60 * 60, label: '1 小时' },
  { seconds: 4 * 60 * 60, label: '4 小时' },
  { seconds: 24 * 60 * 60, label: '24 小时' },
]

const DEFAULT_TTL_SECONDS = 60 * 60

export function RemoteHelpPanel({
  open,
  defaultCwd,
  toast,
}: {
  open: boolean
  /** 预选的工作目录（排障抽屉已经拿着当前那条构建的 cwd）。可能为 `null`。 */
  defaultCwd: string | null
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { t, raw } = useI18n()
  const { flash, copy } = useCopy()

  const [cwds, setCwds] = useState<Array<{ cwd: string; project: string }>>([])
  const [cwd, setCwd] = useState('')
  const [ttlSeconds, setTtl] = useState(DEFAULT_TTL_SECONDS)
  /** 一句话"哪里不对"（可选）。**只进求助文本**，不参与任何校验（§9.6）。 */
  const [symptom, setSymptom] = useState('')
  const [view, setView] = useState<DebugSessionView | null>(null)
  const [riskLines, setRiskLines] = useState<string[]>([])
  const [events, setEvents] = useState<DebugEvent[]>([])
  const [generation, setGeneration] = useState(0)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [live, setLive] = useState(false)
  const [now, setNow] = useState(() => Date.now())

  /**
   * 读一次全量：会话视图 + 发起前那两句风险提示（两种形态下服务端都给）。
   *
   * 🔴 **它不清 `error`**：一次"发起失败/结束失败"的提示要留到用户下一次动作为止。
   * 失败之后我们还会回读一次（409 那一档的真实状态在服务端），如果回读顺手把错误清掉，
   * 用户看到的就只剩"我点了按钮，什么都没发生"——**而失败本来是这个界面唯一要说的东西**
   * （2026-09-16 实测：第一版就是这样，测试里 `#rh-error` 恒为空）。
   */
  const refresh = useCallback(async () => {
    try {
      const cur: DebugCurrent = await fetchDebugSession()
      setView(cur.view)
      if (cur.riskLines.length > 0) setRiskLines(cur.riskLines)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [])

  // 打开时接回：① 候选工程目录（本机构建历史）② 当前会话。
  useEffect(() => {
    if (!open) return
    let alive = true
    void (async () => {
      try {
        const jobs = await fetchJobs()
        if (!alive) return
        const seen = new Map<string, { cwd: string; project: string }>()
        for (const j of jobs) {
          const c = j.cwd || ''
          if (!c || seen.has(c)) continue
          seen.set(c, { cwd: c, project: j.project || '' })
        }
        setCwds([...seen.values()])
      } catch {
        // 列表拿不到不影响"接回当前会话"——cwd 选择器空着就是了（它下面有一句说明）。
      }
    })()
    setError(null)
    void refresh()
    return () => {
      alive = false
    }
  }, [open, refresh])

  // 候选出来之后给一个默认值：优先抽屉传进来的那个（当前那条构建的目录），否则最近一个。
  useEffect(() => {
    setCwd((cur) => cur || defaultCwd || cwds[0]?.cwd || '')
  }, [defaultCwd, cwds])

  // 剩余时间要会走。**只在真有会话时开这个定时器**——没会话时它没有任何东西可更新，
  // 而一个每秒一次的 setState 会让整张卡每秒重渲染一遍（在没有会话的常态下白烧）。
  useEffect(() => {
    if (!open || view == null) return
    setNow(Date.now())
    const id = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(id)
  }, [open, view])

  // 事件流。断线重连交给 `EventSource` 自己（它会带上 `Last-Event-ID`，服务端按它续传）。
  useEffect(() => {
    if (!open) return
    // jsdom 里没有 `EventSource`（组件测试自己 stub 一个）。没有它就只是"看不到实时增量"，
    // 而 `GET current` 已经把全量拿回来了——**不要因为拿不到实时流就什么都不显示**。
    if (typeof EventSource === 'undefined') return
    const es = new EventSource(debugSessionEventsUrl())
    es.addEventListener('message', (e: MessageEvent<string>) => {
      const evt = parseEvent(JSON.parse(e.data) as unknown)
      if (!evt) return
      const id = parseEventId(e.lastEventId)
      // 服务端每次连接都会把缓冲里的历史重放一遍 ⇒ 必须按 `seq` 去重（`mergeEvents`）。
      // 会话**换了代号**（上一场结束、又发起一场）时整段重来：新会话的 `seq` 从 1 开始，
      // 只按 seq 合并会让上一场的事件混在里面（`DebugSessionStatusView.generation`）。
      setEvents((prev) => {
        if (id && id.generation !== generation) {
          setGeneration(id.generation)
          return mergeEvents([], [evt])
        }
        return mergeEvents(prev, [evt])
      })
      setLive(true)
      if (needsRefetch([evt])) void refresh()
    })
    es.addEventListener('open', () => setLive(true))
    es.addEventListener('error', () => setLive(false))
    return () => es.close()
  }, [open, generation, refresh])

  const rows = useMemo(() => (view ? debugRows(view, events) : []), [view, events])
  const gap = useMemo(() => historyGap(events), [events])

  const phase = view?.session.phase ?? null
  const running = phase === 'waiting' || phase === 'active'
  const codeLeftMs = view ? remainingMs(view.session.codeExpiresAtMs, now) : null
  const sessionLeftMs = view ? remainingMs(view.session.sessionExpiresAtMs, now) : null

  async function onStart() {
    if (!cwd || busy) return
    setBusy(true)
    setError(null)
    // 空白等于没填（与 CLI 那条 `--symptom` 同一口径）——否则求助文本里会多一个空标题。
    const r = await startDebugSession({ cwd, ttlSeconds, symptom: symptom.trim() || undefined })
    setBusy(false)
    if (r.ok) {
      await refresh()
      return
    }
    // `r.error` 是 `lib/api.ts` 的 `readWriteResult` 拼好的那句话（JSON 体 / 纯文本体两种
    // 服务端形态它都处理过），这里**不要**再拼一遍——两处各拼一次迟早漂移。
    // 409 那一档（已经有一场在跑）会被下面的 `refresh()` 纠正成真实状态，所以这里只提示、不臆断。
    setError(r.error)
    await refresh()
  }

  async function onEnd() {
    if (busy) return
    setBusy(true)
    const r = await endDebugSession()
    setBusy(false)
    if (!r.ok) {
      setError(r.error)
      return
    }
    setError(null)
    toast(t('已请求结束求助，等对方那边的连接断开'), 'info')
    await refresh()
  }

  return (
    <section id="diag-card-remote-help" className="overflow-hidden rounded-xl bg-card ring-1 ring-foreground/10">
      <div className="flex items-center gap-2 border-b border-border px-3.5 py-2.5">
        <HandHelping className="size-4" />
        <b className="text-[13px]">{t('远程求助')}</b>
        <code className="ml-auto font-mono text-[11px] text-muted-foreground">forge debug connect</code>
      </div>

      <div className="flex flex-col gap-2.5 px-3.5 py-3 text-xs">
        {error ? (
          <div id="rh-error" className="rounded-lg border border-danger-bd bg-danger-bg px-2.5 py-2 leading-relaxed text-danger">
            {raw(error)}
          </div>
        ) : null}

        {view && running ? (
          <>
            <div id="rh-status" className="flex flex-wrap items-center gap-x-2 gap-y-1">
              <span className="inline-flex items-center gap-1.5 rounded-lg bg-muted px-2 py-1">
                <span className={`size-1.5 rounded-full ${phase === 'active' ? 'bg-ok' : 'bg-warn'}`} />
                <b>{phase === 'active' ? t('已连接') : t('等待使用')}</b>
              </span>
              {phase === 'waiting' && codeLeftMs != null ? (
                <span id="rh-code-left" className="text-muted-foreground">
                  {t('配对码')} <span className="font-mono">{raw(humanRemain(codeLeftMs))}</span> {t('后过期')}
                </span>
              ) : null}
              {phase === 'active' ? (
                <>
                  {/* ⚠️ 没有 `peerIp` 时**不显示这一格**（manager 拿不到对端地址时它是 null）。
                      兜底成"未知"会让"manager 没告诉我们"看起来像"来自某台机器"。 */}
                  {view.session.peerIp ? (
                    <span id="rh-peer-ip" className="text-muted-foreground">
                      {t('来自')} <span className="font-mono">{view.session.peerIp}</span>
                    </span>
                  ) : null}
                  {sessionLeftMs != null ? (
                    <span id="rh-session-left" className="text-muted-foreground">
                      {t('剩余')} <span className="font-mono">{raw(humanRemain(sessionLeftMs))}</span>
                    </span>
                  ) : null}
                </>
              ) : null}
              <span id="rh-live" className="ml-auto text-[11px] text-muted-foreground">
                {live ? t('实时') : t('事件流未连接，重连中')}
              </span>
            </div>

            <div className="flex flex-col gap-1.5">
              <span className="text-muted-foreground">{t('把下面整段发给同事')}</span>
              {/* 🔴 文本**原样**渲染（`whitespace-pre-wrap`）：它是要被复制去喂给另一个 AI 的，
                  任何"美化"（折行、转义、去空行）都会改变那几条命令的形态。 */}
              <pre
                id="rh-help-text"
                className="scroll-thin max-h-52 overflow-auto whitespace-pre-wrap rounded-lg bg-muted px-2.5 py-2 font-sans leading-relaxed"
              >
                {view.helpText}
              </pre>
              <div className="flex flex-wrap gap-1.5">
                <Button
                  id="rh-copy"
                  variant="outline"
                  size="sm"
                  onClick={() =>
                    void copy(view.helpText, { flash: 'rh-copy', ok: '已复制求助文本', fail: '复制失败' }, toast)
                  }
                >
                  {flash === 'rh-copy' ? t('已复制') : t('复制求助文本')}
                </Button>
                <Button id="rh-end" variant="outline" size="sm" disabled={busy} onClick={() => void onEnd()}>
                  {t('结束求助')}
                </Button>
                <span className="text-[11px] leading-relaxed text-muted-foreground">{t('刷新或关页面不会结束它')}</span>
              </div>
            </div>

            <div className="flex flex-col gap-1.5">
              <span className="text-muted-foreground">{t('对方执行过的命令')}</span>
              {rows.length === 0 ? (
                <div id="rh-empty" className="rounded-lg bg-muted px-2.5 py-2 text-muted-foreground">
                  {t('还没有执行过命令')}
                </div>
              ) : (
                <div id="rh-rows" className="scroll-thin flex max-h-56 flex-col gap-1 overflow-auto">
                  {rows.map((r) => (
                    <div
                      key={`${r.kind}-${r.seq}`}
                      id={`rh-row-${r.seq}`}
                      data-kind={r.kind}
                      className={`rounded-lg px-2.5 py-1.5 leading-relaxed ${
                        r.kind === 'command' ? 'bg-muted' : 'border border-warn-bd bg-warn-bg text-warn'
                      }`}
                    >
                      {r.kind === 'command' ? (
                        <>
                          <div className="flex items-baseline gap-2">
                            <span className="font-mono text-[11px] text-muted-foreground">{clock(r.atMs)}</span>
                            <code className="min-w-0 flex-1 break-all font-mono">{r.cmd.command}</code>
                          </div>
                          <div className="mt-0.5 text-[11px] text-muted-foreground">
                            {raw(commandResult(r.cmd))}
                            {r.cmd.rejected != null ? null : (
                              <span className="font-mono"> · {r.cmd.connId.slice(0, 8)}</span>
                            )}
                          </div>
                        </>
                      ) : r.kind === 'warning' ? (
                        <div className="flex items-start gap-1.5">
                          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" />
                          <span className="min-w-0 flex-1">
                            {r.atMs != null ? <span className="font-mono text-[11px]">{clock(r.atMs)} </span> : null}
                            {/* 服务端给的原文（`notice.message` 就是中文的），按"原始诊断"原样带出 */}
                            {raw(r.text)}
                          </span>
                        </div>
                      ) : (
                        <div className="flex items-start gap-1.5">
                          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" />
                          <span>
                            {t('收到一条本版本不认识的事件')}
                            <code className="ml-1 font-mono">{r.kindName}</code>
                          </span>
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
              {gap ? (
                <div id="rh-gap" className="text-[11px] leading-relaxed text-muted-foreground">
                  {t('更早的若干条事件已经不在缓冲区里了（命令列表仍然是全量，它来自会话快照）')}
                </div>
              ) : null}
              <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                <span>{t('审计日志')}</span>
                <code id="rh-audit" className="min-w-0 flex-1 truncate font-mono">
                  {view.session.auditPath}
                </code>
                <button
                  type="button"
                  id="rh-copy-audit"
                  className="shrink-0 cursor-pointer underline"
                  onClick={() =>
                    void copy(
                      view.session.auditPath,
                      { flash: 'rh-audit', ok: '已复制审计日志路径', fail: '复制失败' },
                      toast,
                    )
                  }
                >
                  {flash === 'rh-audit' ? t('已复制') : t('复制')}
                </button>
              </div>
            </div>
          </>
        ) : null}

        {view && phase === 'ended' ? (
          <div id="rh-ended" className="flex flex-col gap-1.5 rounded-lg bg-muted px-2.5 py-2 leading-relaxed">
            <div className="flex flex-wrap items-center gap-2">
              <span className="inline-flex items-center gap-1.5">
                <span className="size-1.5 rounded-full bg-muted-foreground" />
                <b>{t('已结束')}</b>
              </span>
              {/* 🔴 结束原因**用服务端给的那一句**（七种原因各一句）。前端只兜"服务端没给"这一档
                  ——那一档要说的是"我不知道为什么结束"，不是"你结束了这次求助"。 */}
              <span id="rh-end-reason">
                {view.endReasonText ??
                  (view.session.endReason ? `${t('求助已结束（服务端给的原因）')}：${view.session.endReason}` : t('求助已结束'))}
              </span>
            </div>
            {rows.length > 0 ? (
              <div id="rh-rows" className="scroll-thin flex max-h-56 flex-col gap-1 overflow-auto">
                {rows.map((r) => (
                  <div key={`${r.kind}-${r.seq}`} id={`rh-row-${r.seq}`} data-kind={r.kind} className="rounded-lg border border-border px-2.5 py-1.5">
                    {r.kind === 'command' ? (
                      <>
                        <div className="flex items-baseline gap-2">
                          <span className="font-mono text-[11px] text-muted-foreground">{clock(r.atMs)}</span>
                          <code className="min-w-0 flex-1 break-all font-mono">{r.cmd.command}</code>
                        </div>
                        <div className="mt-0.5 text-[11px] text-muted-foreground">{raw(commandResult(r.cmd))}</div>
                      </>
                    ) : (
                      <span>{raw(r.kind === 'warning' ? r.text : `${t('本版本不认识的事件')} ${r.kindName}`)}</span>
                    )}
                  </div>
                ))}
              </div>
            ) : null}
            <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
              <span>{t('审计日志')}</span>
              <code id="rh-audit" className="min-w-0 flex-1 truncate font-mono">
                {view.session.auditPath}
              </code>
            </div>
          </div>
        ) : null}

        {!running ? (
          <div className="flex flex-col gap-2 border-t border-border pt-2.5">
            <div className="flex flex-col gap-1.5">
              <span className="text-muted-foreground">{t('工程目录（从构建历史里选）')}</span>
              {cwds.length === 0 ? (
                <div id="rh-no-cwd" className="text-muted-foreground">
                  {t('本机还没有构建记录，先在工程目录里发起一次构建。')}
                </div>
              ) : (
                <div className="scroll-thin flex max-h-[104px] flex-wrap gap-1 overflow-y-auto" id="rh-cwds">
                  {cwds.map((c, i) => (
                    <button
                      key={c.cwd}
                      type="button"
                      // ⚠️ **id 用下标、cwd 放进 `data-cwd`**：cwd 是路径（含 `/`），
                      // 拼进 id 之后 `#rh-cwd-/ws/a` 不是一个合法的 CSS 选择器——
                      // 验收脚本用 `querySelector` 会**抛异常**，而"选择器写错了"与
                      // "这个元素没渲染"在脚本里长得一样（`docs/client/移动端稳定id约定.md`）。
                      id={`rh-cwd-${i}`}
                      data-cwd={c.cwd}
                      data-active={c.cwd === cwd}
                      title={c.cwd}
                      onClick={() => setCwd(c.cwd)}
                      className={`rounded-full border px-2.5 py-1 ${
                        c.cwd === cwd
                          ? 'border-foreground bg-foreground text-background'
                          : 'border-border bg-background'
                      }`}
                    >
                      {c.project || tail(c.cwd)}
                    </button>
                  ))}
                </div>
              )}
            </div>

            <div className="flex flex-col gap-1.5">
              <span className="text-muted-foreground">{t('求助时长')}</span>
              <div className="flex flex-wrap gap-1.5" id="rh-ttl">
                {TTL_CHOICES.map((choice) => (
                  <button
                    key={choice.seconds}
                    type="button"
                    id={`rh-ttl-${choice.seconds}`}
                    data-seconds={choice.seconds}
                    data-active={choice.seconds === ttlSeconds}
                    onClick={() => setTtl(choice.seconds)}
                    className={`rounded-full border px-2.5 py-1 ${
                      choice.seconds === ttlSeconds
                        ? 'border-foreground bg-foreground text-background'
                        : 'border-border bg-background'
                    }`}
                  >
                    {t(choice.label)}
                  </button>
                ))}
              </div>
            </div>

            {/* 🔴 发起前就必须看到这两句（§9.4"发起前：…两句风险提示"）。
                文案来自服务端（`text::risk_lines`），前端不重写——两处各一份的后果是
                其中一份漏掉某句关键约束，而漏掉的那份没有任何东西会报错。 */}
            <div id="rh-risk" className="flex flex-col gap-1 rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 leading-relaxed text-warn">
              {riskLines.map((line) => (
                <div key={line} className="flex items-start gap-1.5">
                  <ShieldAlert className="mt-0.5 size-3.5 shrink-0" />
                  <span className="min-w-0 flex-1">{line}</span>
                </div>
              ))}
            </div>

            {/* 症状是**可选**的。真机实测（2026-09-16，两轮）：协助方的 AI 只拿到"怎么连"
                时会**完全不动手**（0 条命令），它反问"对方没说坏在哪"；补一句人话开场之后
                才开始执行。所以这里留一个位置给"一句话说清哪里不对"——**不校验内容**，
                先补上"完全没有这个位置"这个更基础的缺口（§9.6）。 */}
            <label className="flex flex-col gap-1">
              <span className="text-[11px] leading-relaxed text-muted-foreground">
                {t('哪里不对（可选，一句话就够）')}
              </span>
              <Input
                id="rh-symptom"
                value={symptom}
                onChange={(e) => setSymptom(e.target.value)}
                placeholder={t('例：构建卡在 syncing 不动')}
                className="h-7 text-[12px]"
                disabled={busy}
              />
            </label>

            <div className="flex items-center gap-2">
              <Button id="rh-start" size="sm" disabled={!cwd || busy} onClick={() => void onStart()}>
                {busy ? t('正在发起…') : t('发起求助')}
              </Button>
              <span className="text-[11px] leading-relaxed text-muted-foreground">
                {t('发起之后把上面那段文本发给同事；结束求助会立刻断开对方。')}
              </span>
            </div>
          </div>
        ) : null}
      </div>
    </section>
  )
}

/** `HH:MM:SS`（会话内的时间戳都是本机时钟，与 CLI 横幅同一个口径）。 */
function clock(ms: number): string {
  return new Date(ms).toLocaleTimeString('zh-CN', { hour12: false })
}

function tail(cwd: string): string {
  return cwd.replace(/\/+$/, '').split('/').pop() || cwd
}
