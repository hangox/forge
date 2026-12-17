import { describe, expect, it } from 'vitest'
import { fmtAgo, fmtBytes, fmtDayTime, fmtDuration, fmtEffectiveSpeed, fmtForgeCommand, fmtRemoteCommand, fmtTime } from './format'

/**
 * 时间/体积格式化的边界断言。
 *
 * 🔴 **逐条从 `crates/forge-client/src/ui/mod.rs` 的 `page_time_format_boundaries`
 * 搬过来的，期望值一字未改**——那条测试原本靠「从 index.html 里正则抠出这几个函数、
 * 拼成一段 JS 喂给 node」来跑，前端工程化之后 index.html 没了，改用 vitest 跑同一批断言。
 *
 * ⚠️ **搬运本身是"改测试语义"**：如果这里的期望值被悄悄放宽（比如把 59999 那条删掉），
 * 表面上 CI 照样全绿，但那条被 reviewer 打穿过的进位抖动就没人守了。改这里的任何期望值
 * 都必须说明"原来的判据为什么不成立"，不能只说"这样更好过"。
 */
describe('fmtAgo', () => {
  it('分档边界', () => {
    expect(fmtAgo(59)).toBe('59 秒前')
    expect(fmtAgo(60)).toBe('1 分钟前')
    expect(fmtAgo(3599)).toBe('59 分钟前')
    expect(fmtAgo(3600)).toBe('1 小时前')
    expect(fmtAgo(86399)).toBe('23 小时前')
    expect(fmtAgo(86400)).toBe('1 天前')
    expect(fmtAgo(7 * 86400 - 1)).toBe('6 天前')
    expect(fmtAgo(7 * 86400)).toContain('月')
  })

  it('NaN/负数/缺失一律 —（isFinite 双保险）', () => {
    expect(fmtAgo(NaN)).toBe('—')
    expect(fmtAgo(-1)).toBe('—')
    expect(fmtAgo(null)).toBe('—')
    expect(fmtAgo(undefined)).toBe('—')
  })
})

describe('fmtDuration', () => {
  it('分档与进位', () => {
    expect(fmtDuration(12300)).toBe('12.3s')
    expect(fmtDuration(60000)).toBe('1 分 0 秒')
    expect(fmtDuration(200000)).toBe('3 分 20 秒')
    expect(fmtDuration(4320000)).toBe('1 小时 12 分')
    expect(fmtDuration(59949)).toBe('59.9s')
  })

  it('60 秒进位抖动（reviewer 打穿的区间）', () => {
    expect(fmtDuration(59999)).toBe('1 分 0 秒')
  })

  it('超 48 小时补「天」档', () => {
    expect(fmtDuration(48 * 3600000)).toBe('2 天 0 小时')
    expect(fmtDuration(30 * 3600000)).toBe('30 小时 0 分')
  })

  it('NaN/Infinity 一律 —', () => {
    expect(fmtDuration(NaN)).toBe('—')
    expect(fmtDuration(Infinity)).toBe('—')
    expect(fmtDuration(null)).toBe('—')
  })
})

describe('fmtTime', () => {
  it('跨年必须带年份（不带会被读成今年）', () => {
    const lastYear = new Date()
    lastYear.setFullYear(lastYear.getFullYear() - 1)
    expect(fmtTime(lastYear.getTime()).startsWith(String(lastYear.getFullYear()))).toBe(true)
  })

  it('0/缺失 → —', () => {
    expect(fmtTime(0)).toBe('—')
    expect(fmtTime(null)).toBe('—')
  })
})

describe('fmtBytes', () => {
  it('进位修正（qa：1048575B 曾显示 1024KB）', () => {
    expect(fmtBytes(1048575)).toBe('1.0MB')
    expect(fmtBytes(8388608)).toBe('8.0MB')
    expect(fmtBytes(1073741824)).toBe('1.0GB')
    expect(fmtBytes(1073741823)).toBe('1.0GB')
  })

  it('缺失 → -（与时间函数的 — 不同：这是"没有这个值"，不是"非法值"）', () => {
    expect(fmtBytes(null)).toBe('-')
    expect(fmtBytes(0)).toBe('0B')
  })
})

describe('fmtEffectiveSpeed', () => {
  it('§20 口径：端到端有效速度，不是网络带宽', () => {
    expect(fmtEffectiveSpeed(1024 * 1024)).toBe('1.00 MiB/s')
    expect(fmtEffectiveSpeed(null)).toBe('—')
    expect(fmtEffectiveSpeed(-1)).toBe('—')
  })
})

/**
 * `fmtDayTime`：总览表「时间」列（56px 宽）。
 *
 * 为什么不能直接用 `fmtTime`：它只对**今天**省略日期，昨天的 21:12 会显示成
 * 「9/10 21:12」——总览页扫一眼分不清"几小时前"还是"快两天前"。
 *
 * 🔴 `nowMs` 是显式参数，所以这些断言是**确定的**：不依赖机器现在几点。
 */
describe('fmtDayTime（今天 / 昨天 / 更早）', () => {
  const now = new Date(2026, 8, 11, 15, 0, 0).getTime() // 2026-09-11 15:00 本地
  const at = (y: number, m: number, d: number, h: number, min: number) => new Date(y, m, d, h, min, 0).getTime()

  it('同一天 ⇒「今天 HH:MM」', () => {
    // 🔴 m12：这一列 56px，形态是设计稿的「14:31 / 昨天」——今天**只给时刻**。
    // （原先写「今天 21:12」，实测 62px 宽 ⇒ 挤进命令列。）
    expect(fmtDayTime(at(2026, 8, 11, 21, 12), now)).toBe('21:12')
    expect(fmtDayTime(at(2026, 8, 11, 0, 0), now), '当天 00:00 也算今天').toBe('00:00')
  })

  it('前一天 ⇒「昨天 HH:MM」（哪怕只差几小时）', () => {
    expect(fmtDayTime(at(2026, 8, 10, 23, 59), now), '昨天不带时刻（设计稿就一个「昨天」）').toBe('昨天')
  })

  it('更早的本年内 ⇒「M/D HH:MM」', () => {
    expect(fmtDayTime(at(2026, 8, 9, 8, 5), now), '更早给日期就够了').toBe('9/9')
  })

  it('跨年必须带年份（不带会被读成今年）', () => {
    expect(fmtDayTime(at(2025, 11, 31, 23, 0), now), '跨年带上两位年份').toBe('25/12/31')
  })

  it('空值/0 ⇒「—」（0 是"没有时间"，不是 1970 年）', () => {
    expect(fmtDayTime(null, now)).toBe('—')
    expect(fmtDayTime(undefined, now)).toBe('—')
    expect(fmtDayTime(0, now)).toBe('—')
  })

  it('「昨天」的边界：正好 24 小时前但**跨了自然日**算昨天，同一天的另一时刻算今天', () => {
    // 15:00 往前 15 小时 = 当天 00:00 ⇒ 今天；往前 16 小时 = 昨天 23:00 ⇒ 昨天
    expect(fmtDayTime(now - 15 * 3600_000, now)).toBe('00:00')
    expect(fmtDayTime(now - 16 * 3600_000, now)).toBe('昨天')
  })
})

/**
 * 命令的显示口径。
 *
 * 🔴 这一组是**为一个真实且已上线的显示缺陷**补的回归：
 * `meta.command` 从不含 `forge`（本机真实 meta：
 * `["./gradlew", ":main:assembleCommonDebug", "--no-daemon"]`），
 * 而侧栏与总览表当时写的是 `command.slice(1).join(' ')` ⇒ **每一条都少显示第一个词**。
 * 它能潜伏，是因为测试 fixture 用的是 `['forge','run','./gw','a']` 这个**真实数据里不存在的形状**。
 */
describe('fmtRemoteCommand / fmtForgeCommand', () => {
  // ⚠️ 这是**真实形状**（取自本机 ~/.forge/history 的一份 meta.json），不是编的
  const REAL = ['./gradlew', ':main:assembleCommonDebug', '--no-daemon']

  it('原样拼接，**不切掉第一个词**', () => {
    expect(fmtRemoteCommand(REAL)).toBe('./gradlew :main:assembleCommonDebug --no-daemon')
    // 反例：`slice(1)` 会给出 `:main:assembleCommonDebug --no-daemon`（少一个词，且看不出来）
    expect(fmtRemoteCommand(REAL)).not.toBe(':main:assembleCommonDebug --no-daemon')
  })

  it('空值 ⇒ 空串（调用方用 `|| id` 兜底，不在这里编一个）', () => {
    expect(fmtRemoteCommand(null)).toBe('')
    expect(fmtRemoteCommand(undefined)).toBe('')
    expect(fmtRemoteCommand([])).toBe('')
  })

  it('fmtForgeCommand 给远端命令补上 `forge run ` 前缀', () => {
    expect(fmtForgeCommand(REAL)).toBe('forge run ./gradlew :main:assembleCommonDebug --no-daemon')
  })

  it('🔴 已经以 forge 开头的（阶段 0 起 forgeArgv 的形状）**不重复补前缀**', () => {
    expect(fmtForgeCommand(['forge', 'run', './gradlew', 'help'])).toBe('forge run ./gradlew help')
    expect(fmtForgeCommand(['forge', 'run', '--task', 'export-ipa'])).toBe('forge run --task export-ipa')
  })

  it('空值 ⇒ 空串（详情头部靠它退回到 jobId）', () => {
    expect(fmtForgeCommand(null)).toBe('')
    expect(fmtForgeCommand([])).toBe('')
  })
})
