import { describe, expect, it } from 'vitest'
import { translateRequired } from '@/i18n'
import {
  FAILURE_COPY,
  PRECHECK_FAILURE_COPY,
  failureKindOf,
  formatReportBytes,
  isTerminalPhase,
  parseReportPreview,
  parseReportTaskState,
  precheckFailureFrom,
  precheckFailureKindOf,
  type ReportFailureKind,
} from './report'

/**
 * 「上报诊断报告」的展示层模型（T6，2026-09-15）。
 *
 * 【这份测试要钉住什么】
 * ① **五种失败分型各自独立**——它们下一步动作完全不同（换网络重试 / 改成小包 / 等维护者
 *    清盘 / 等 manager 起来 / 让维护者发 token）。**只断言"每一档都有文案"是没有判别力的**
 *    （把五档全填同一句"上传失败"照样过），所以这里断言的是**互不相同**。
 * ② **未知码落到 `unknown`，不映射到最近的已知项**——那会让一个没见过的拒绝显示成
 *    "服务端存储满了"，用户照着清盘等了半天还是失败。
 * ③ **`unknown` 档不显示码 chip**（`code: null`），只显示服务端原话——不是编一个"看起来
 *    像码"的东西。
 * ④ 每个 i18n key 都**登记过**（`translateRequired` 在 en-US 下未登记会当场抛）。
 *
 * ⚠️ 这份文件与 Rust 侧 `report/upload.rs` 的 `UploadFailure::code()` 是一对：
 * 那边加了第六个稳定码而这里没跟，**不会有任何东西报错**（`failureKindOf` 会把它归到
 * `unknown`，而那恰好是"版本对不上"的正确兜底）——所以第 ②③ 条要用"故意换个码"的
 * 用例把那件事**显式表达出来**，而不是指望两边自动对齐。
 */

/** 七种稳定码（设计稿点名的五种 + `rejected` / `local` 两个兜底）。 */
const KNOWN: ReportFailureKind[] = ['network', '413', '507', '503', 'no-token', 'rejected', 'local']

describe('失败分型', () => {
  it('🔴 五种分型（外加两个兜底）的标题 / 说明 / 下一步**两两不同**', () => {
    // 这一条是这一整块的核心：**判据是"互不相同"，不是"都有"**。
    // 把五档填成同一句"上传失败"，下面三条 distinct 断言会各红一条。
    for (const field of ['title', 'desc', 'next'] as const) {
      const values = Object.values(FAILURE_COPY).map((c) => c[field])
      expect(new Set(values).size, `${field} 有重复：${values.join(' / ')}`).toBe(values.length)
    }
    // 设计稿点名的五种，各自的下一步动作必须能被分辨出来（抽查两条最容易被合并的）。
    expect(FAILURE_COPY['413'].next).not.toBe(FAILURE_COPY['507'].next)
    expect(FAILURE_COPY['503'].next).not.toBe(FAILURE_COPY['network'].next)
  })

  it('每一档的三件文案都是**登记过的** i18n key（未登记时 en-US 会当场抛）', () => {
    for (const [kind, copy] of Object.entries(FAILURE_COPY)) {
      for (const field of ['title', 'desc', 'next'] as const) {
        expect(() => translateRequired(copy[field], 'en-US'), `${kind}.${field}`).not.toThrow()
      }
      // 码是**稳定机器标识**（贴给别人看的），不是 i18n key：有码的必须是已知那几个之一，
      // `unknown` 档必须是 null（界面上不显示 chip，而不是编一个）。
      if (copy.code == null) expect(kind, '只有 unknown 档允许没有码').toBe('unknown')
      else expect(KNOWN as string[]).toContain(copy.code)
    }
  })

  it('已知码原样归位（不做任何映射/归一化）', () => {
    for (const code of KNOWN) expect(failureKindOf(code)).toBe(code)
  })

  it('🔴 没见过的码 → unknown（**不是最近的已知项**），缺失码也是 unknown', () => {
    // 新增的第八个码：这里必须落 unknown，界面上显示服务端原话。
    expect(failureKindOf('502')).toBe('unknown')
    expect(failureKindOf('storage-full')).toBe('unknown')
    expect(failureKindOf(undefined)).toBe('unknown')
    expect(failureKindOf('')).toBe('unknown')
    // 反证：**不能**把它归给任何一档已知的（那样用户会照着错的指引做）。
    expect(failureKindOf('502')).not.toBe('507')
  })

  it('大小写不放过：码是区分大小写的稳定串，`Network` 不是 `network`', () => {
    // 后端产出的永远是规范形态；这一条钉的是"别顺手做 normalize"——归一化之后
    // "服务端给了个我没见过的形态"这件事就静默消失了。
    expect(failureKindOf('Network')).toBe('unknown')
  })
})

/**
 * 预检（`GET /api/report/preview`）失败的分型。
 *
 * 【这一组要钉住什么】——2026-09-15 真机验收的缺陷就是"这一层没有分型"：
 * 预检失败的响应体被当成一句话直接摊在界面上。
 *
 * ① **两档已知成因的下一步动作不同**（先去跑一次构建 / 换成整机范围），所以判据仍然是
 *    "互不相同"，不是"都有文案"。
 * ② **两个阶段的码表不能互相认领**：`no-logs` 在上传那张表里必须落 `unknown`，
 *    `network` 在预检这张表里必须落 `other`。同名不代表同物——两张表各自的码是两个端点
 *    产出的，合并任何一张都会让另一边把"我不认识这个码"静默吃掉。
 * ③ 认不出的码**带 HTTP 状态**：那时用户手上只剩"服务端说了什么 + 它回了几号"。
 */
describe('预检失败分型', () => {
  it('🔴 两档已知成因的标题 / 说明 / 下一步**两两不同**（含 `other`）', () => {
    for (const field of ['title', 'desc', 'next'] as const) {
      const values = Object.values(PRECHECK_FAILURE_COPY).map((c) => c[field])
      expect(new Set(values).size, `${field} 有重复：${values.join(' / ')}`).toBe(values.length)
    }
    expect(PRECHECK_FAILURE_COPY['no-logs'].next).not.toBe(PRECHECK_FAILURE_COPY['job-log-missing'].next)
  })

  it('每一档的三件文案都是**登记过的** i18n key（未登记时 en-US 会当场抛）', () => {
    for (const [kind, copy] of Object.entries(PRECHECK_FAILURE_COPY)) {
      for (const field of ['title', 'desc', 'next'] as const) {
        expect(() => translateRequired(copy[field], 'en-US'), `${kind}.${field}`).not.toThrow()
      }
      // 码是稳定机器标识：有码的那两档必须**等于自己的 kind**（它就是服务端产出的那个串），
      // `other` 档必须是 null（不显示 chip，不编一个"看起来像码"的东西）。
      if (copy.code == null) expect(kind, '只有 other 档允许没有码').toBe('other')
      else expect(copy.code).toBe(kind)
    }
  })

  it('已知码原样归位；认不出的一律 `other`（**不是最近的已知项**）', () => {
    expect(precheckFailureKindOf('no-logs')).toBe('no-logs')
    expect(precheckFailureKindOf('job-log-missing')).toBe('job-log-missing')
    expect(precheckFailureKindOf('REQUEST_FAILED')).toBe('other')
    expect(precheckFailureKindOf(undefined)).toBe('other')
    expect(precheckFailureKindOf('')).toBe('other')
  })

  it('🔴 两张码表**互不认领**：`no-logs` 不是上传那档的码，`network` 不是预检那档的码', () => {
    // 这条是"两个阶段各自一套表"的守卫。哪天有人把两张表合一，或者顺手往
    // `KNOWN_FAILURE_CODES` 里补一个预检码，这里会红——而红的原因是具体的：
    // 合并之后，上传失败会显示预检那档"先去跑一次构建"的下一步，而用户明明已经传过了。
    expect(failureKindOf('no-logs'), '预检的码不属于上传那张表').toBe('unknown')
    expect(failureKindOf('job-log-missing')).toBe('unknown')
    expect(precheckFailureKindOf('network'), '上传的码不属于预检那张表').toBe('other')
    expect(precheckFailureKindOf('413')).toBe('other')
  })

  it('从一次 HTTP 失败里读出分型；`other` 档把 HTTP 状态带进原话', () => {
    const base = { status: 409, error: '请求被拒绝（HTTP 409）' }
    expect(precheckFailureFrom({ ...base, errorCode: 'no-logs', stderr: '/h/.forge/logs 下没有任何客户端日志可上传' })).toEqual({
      kind: 'no-logs',
      detail: '/h/.forge/logs 下没有任何客户端日志可上传',
    })
    expect(precheckFailureFrom({ ...base, errorCode: 'job-log-missing', stderr: '没找到 job job_a 的日志' }).kind).toBe('job-log-missing')
    // 认不出成因时：人话标题由 `other` 档给，原话里必须留着"服务端回的是几号"。
    expect(precheckFailureFrom({ status: 500, error: '服务端内部出错了' })).toEqual({
      kind: 'other',
      detail: 'HTTP 500 · 服务端内部出错了',
    })
    // 连理由都取不到时也不能交出一个空串（那会让"原话"那一行看起来像渲染丢了）。
    expect(precheckFailureFrom({ status: 503, error: '   ' })).toEqual({ kind: 'other', detail: 'HTTP 503' })
    expect(precheckFailureFrom({ status: 409, errorCode: 'no-logs', error: '' })).toEqual({
      kind: 'no-logs',
      detail: null,
    })
  })
})

describe('任务状态解析', () => {
  const base = { ok: true, phase: 'uploading' }

  it('五个阶段都认（封闭集合）', () => {
    for (const phase of ['packing', 'uploading', 'done', 'failed', 'canceled']) {
      expect(parseReportTaskState({ ...base, phase })?.phase).toBe(phase)
    }
  })

  it('阶段不认识 ⇒ null（调用方照原样显示，不猜成某一档）', () => {
    expect(parseReportTaskState({ ...base, phase: 'retrying' })).toBeNull()
    expect(parseReportTaskState(null)).toBeNull()
    expect(parseReportTaskState([])).toBeNull()
    expect(parseReportTaskState({})).toBeNull()
  })

  it('🔴 uploading 的 `totalBytes: 0` 原样保留（语义是"还不知道"，不是"总共 0 字节"）', () => {
    const st = parseReportTaskState({ ...base, sentBytes: 0, totalBytes: 0 })
    expect(st?.totalBytes).toBe(0)
    expect(st?.sentBytes).toBe(0)
    // 界面据此不画百分比——把 0 换成 undefined 会让"不知道"和"没这个字段"混成一件事。
    expect(st?.totalBytes).not.toBeUndefined()
  })

  it('done 档：reportId / viewCommand / jobId=null（orphan）都原样带出来', () => {
    const st = parseReportTaskState({
      ok: true,
      phase: 'done',
      reportId: 'rep_abc',
      jobId: null,
      orphan: true,
      bytes: 1234,
      truncated: true,
      inProgress: false,
      viewCommand: 'forge logs --report rep_abc',
      localPath: '/x/.forge/logs/a.log',
    })
    expect(st?.reportId).toBe('rep_abc')
    expect(st?.jobId).toBeNull()
    expect(st?.orphan).toBe(true)
    expect(st?.truncated).toBe(true)
    expect(st?.viewCommand).toBe('forge logs --report rep_abc')
    // ⚠️ `jobId` 缺席（字段根本没有）与显式 `null`（服务端说不挂 jobId）是两件事：
    // 前者是 `undefined`，后者是 `null` —— 混起来会让"这条报告没挂构建"显示成"还不知道"。
    expect(st?.jobId).not.toBeUndefined()
  })

  it('failed 档：码与 detail 原样带出来（码为未知串时也不丢）', () => {
    const st = parseReportTaskState({ ok: true, phase: 'failed', code: '502', detail: '服务端原话' })
    expect(st?.code).toBe('502')
    expect(st?.detail).toBe('服务端原话')
  })

  it('终态判定：packing / uploading 不是终态，其余三个是', () => {
    expect(isTerminalPhase('packing')).toBe(false)
    expect(isTerminalPhase('uploading')).toBe(false)
    for (const p of ['done', 'failed', 'canceled'] as const) expect(isTerminalPhase(p)).toBe(true)
  })
})

describe('预检解析', () => {
  const ok = {
    ok: true,
    scope: { kind: 'job', jobId: 'job_a', logPath: '/x/.forge/logs/a.log', logName: 'a.log' },
    hasToken: true,
    tokenOrigin: '/x/.forge/config.toml',
    blockedReason: null,
    files: [{ name: 'client.log', note: '本机 client 日志' }],
    bytes: 2048,
    limitBytes: 200 * 1024 * 1024,
  }

  it('正常形态：三个关键事实都在（读哪个日志 / 有没有 token / 上限）', () => {
    const p = parseReportPreview(ok)
    expect(p?.scope.kind).toBe('job')
    expect(p?.scope.logPath).toBe('/x/.forge/logs/a.log')
    expect(p?.hasToken).toBe(true)
    expect(p?.blockedReason).toBeNull()
    expect(p?.limitBytes).toBe(200 * 1024 * 1024)
  })

  it('🔴 `blockedReason` 是**阻断的权威**，原样保留（界面据此禁用按钮）', () => {
    const p = parseReportPreview({ ...ok, hasToken: false, blockedReason: 'no-token' })
    expect(p?.blockedReason).toBe('no-token')
    // 没见过的阻断原因也要原样带出来（不归一到 no-token 的文案上）。
    expect(parseReportPreview({ ...ok, hasToken: true, blockedReason: 'no-log-file' })?.blockedReason).toBe('no-log-file')
  })

  it('认不出来的形状 ⇒ null（不是"空预检"，也不是抛）', () => {
    expect(parseReportPreview(null)).toBeNull()
    expect(parseReportPreview({ ...ok, scope: undefined })).toBeNull()
    expect(parseReportPreview({ ...ok, scope: { kind: 'machine' } })).toBeNull() // 没有 logPath
    expect(parseReportPreview({ ...ok, scope: { kind: 'whole-machine', logPath: '/a' } })).toBeNull()
    expect(parseReportPreview({ ...ok, hasToken: 'yes' })).toBeNull()
    expect(parseReportPreview({ ...ok, files: undefined })).toBeNull()
  })

  it('machine 档：jobId 为 null 也认（整机范围本来就没有构建）', () => {
    const p = parseReportPreview({ ...ok, scope: { kind: 'machine', jobId: null, logPath: '/x/.forge/logs/a.log', logName: 'a.log' } })
    expect(p?.scope.kind).toBe('machine')
    expect(p?.scope.jobId).toBeNull()
  })
})

describe('字节数展示', () => {
  it('量级与两位小数（同一个数不会在两处显示成两种样子）', () => {
    expect(formatReportBytes(0)).toBe('0 B')
    expect(formatReportBytes(512)).toBe('512 B')
    expect(formatReportBytes(2048)).toBe('2.0 KB')
    expect(formatReportBytes(20 * 1024)).toBe('20 KB')
    expect(formatReportBytes(1.8 * 1024 * 1024)).toBe('1.8 MB')
  })

  it('拿不到就没有数字（**不写 0**——0 会被读成"这份报告是空的"）', () => {
    expect(formatReportBytes(undefined)).toBe('—')
    expect(formatReportBytes(Number.NaN)).toBe('—')
    expect(formatReportBytes(-1)).toBe('—')
  })
})
