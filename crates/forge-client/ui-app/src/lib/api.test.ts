import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  eventsUrl,
  fetchAdbDevices,
  fetchHistoryUsage,
  fetchInstallPrefs,
  fetchJobs,
  fetchPresets,
  logUrl,
  postAttach,
  postBuild,
  postInstall,
  failureReasonFrom,
  postCancel,
  writeFailureText,
  postCleanup,
  postRerun,
  postReveal,
  putInstallPrefs,
} from './api'

/**
 * 与 daemon 的接口约定。
 *
 * 🔴 写端点的两条 CSRF 闸里，`Sec-Fetch-Site` 由浏览器自动带、前端管不了；
 * **`X-Forge-UI` 头是前端唯一能弄错的那一半**——它一旦被删，跨站请求就能打到
 * `/rerun`（本机 HTTP 服务接受任意命令 = 本地 RCE 的入口）。所以这条断言必须有：
 * 「POST + X-Forge-UI 头」。来源是 `page_group_build_picks_newest_with_command_and_sends_csrf`
 * 里对同一行为的断言（期望值未改）。
 */
afterEach(() => {
  vi.unstubAllGlobals()
})

describe('postRerun', () => {
  it('必须是 POST 且带 X-Forge-UI 头（跨站请求带不了自定义头）', async () => {
    const fetchMock = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    await postRerun('job_x')
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/jobs/job_x/rerun')
    expect(init.method).toBe('POST')
    expect((init.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
  })

  it('jobId 必须编码（runId 可能含特殊字符）', async () => {
    const fetchMock = vi.fn(async () => new Response('', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    await postRerun('sess a/b')
    expect((fetchMock.mock.calls[0] as unknown as [string])[0]).toBe('/api/jobs/sess%20a%2Fb/rerun')
  })
})

describe('SSE URL 形状', () => {
  it('概览流带 exclude=log（长构建的事件流 99% 是 log 行）', () => {
    expect(eventsUrl('job_x')).toBe('/api/jobs/job_x/events?exclude=log')
  })

  it('诊断页尾随用 ?after=N —— **不带 exclude**（重复与 log 必须原样可见）', () => {
    expect(eventsUrl('job_x', 42)).toBe('/api/jobs/job_x/events?after=42')
  })

  it('日志流用 ?offset=N（字节偏移续传）', () => {
    expect(logUrl('job_x', 0)).toBe('/api/jobs/job_x/log?offset=0')
    expect(logUrl('job_x', 12345)).toBe('/api/jobs/job_x/log?offset=12345')
  })
})

describe('fetchJobs', () => {
  it('解开 {jobs:[...]} 外壳', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ jobs: [{ id: 'a' }] }), { status: 200 })))
    expect(await fetchJobs()).toEqual([{ id: 'a' }])
  })

  it('缺 jobs 字段 → 空数组（不是 undefined 往下传）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{}', { status: 200 })))
    expect(await fetchJobs()).toEqual([])
  })

  it('非 2xx 抛错（调用方靠它区分"没数据"和"没请求成功"）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('nope', { status: 401 })))
    await expect(fetchJobs()).rejects.toThrow(/401/)
  })
})

/**
 * 阶段 2B 写端点的封装（阶段 3 用）。
 *
 * 🔴 这一组里最要紧的是**两种失败体形状都要吃**：
 * 服务端的 spawn 层回 `{ok:false,error}`，校验层回**纯文本**。
 * 只按 JSON 解析的话，409「先在终端里对这个工程跑一次 `forge run`」会被吞成"未知错误"，
 * 而那句话是用户唯一能照做的指引。
 */
describe('写端点：两种失败体形状', () => {
  const stub = (body: string, status: number) => {
    const fetchMock = vi.fn(async () => new Response(body, { status }))
    vi.stubGlobal('fetch', fetchMock)
    return fetchMock
  }

  it('成功：{ok:true, runId, spawnedPid} ⇒ ok=true 且带上 runId', async () => {
    stub(JSON.stringify({ ok: true, runId: 'run_abc', spawnedPid: 4242 }), 200)
    const r = await postBuild({ cwd: '/ws/a', command: ['./gradlew', 'help'] })
    expect(r.ok).toBe(true)
    if (r.ok) expect(r.data.runId).toBe('run_abc')
  })

  it('🔴 spawn 层失败：{ok:false,error} ⇒ error 取 JSON 里的那句话', async () => {
    stub(JSON.stringify({ ok: false, error: 'forge 进程启动后立刻退出（退出码 1），这次运行没有开始' }), 500)
    const r = await postBuild({ cwd: '/ws/a', command: ['true'] })
    expect(r.ok).toBe(false)
    if (!r.ok) {
      expect(r.status).toBe(500)
      expect(r.error).toContain('立刻退出')
    }
  })

  it('🔴 校验层失败：**纯文本体** ⇒ error 就是那段文本，不能被吞成"未知错误"', async () => {
    stub('该目录不在本机构建历史里——先在终端里对这个工程跑一次 `forge run`，之后再从这里发起', 409)
    const r = await postBuild({ cwd: '/ws/a', command: ['true'] })
    expect(r.ok).toBe(false)
    if (!r.ok) {
      expect(r.status).toBe(409)
      expect(r.error).toContain('先在终端里')
      expect(r.error).not.toContain('未知')
    }
  })

  it('空体 + 5xx ⇒ 退化成一个仍然可读的原因（不是空字符串）', async () => {
    stub('', 500)
    const r = await postBuild({ cwd: '/ws/a', command: ['true'] })
    if (!r.ok) expect(r.error).toBe('HTTP 500')
  })

  it('200 但体不是 {ok:true} ⇒ 不算成功（不能把"无法确认"当成功）', async () => {
    stub(JSON.stringify({ ok: false, error: 'nope' }), 200)
    const r = await postBuild({ cwd: '/ws/a', command: ['true'] })
    expect(r.ok).toBe(false)
  })

  it('POST 带 X-Forge-UI 头；**空体的请求不带 Content-Type**', async () => {
    const f = stub('{"ok":true,"runId":"r","spawnedPid":1}', 200)
    await postBuild({ cwd: '/ws/a', command: ['true'] })
    const [, withBody] = f.mock.calls[0] as unknown as [string, RequestInit]
    expect((withBody.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
    expect((withBody.headers as Record<string, string>)['Content-Type']).toBe('application/json')

    await postCancel('job_x')
    const [url2, noBody] = f.mock.calls[1] as unknown as [string, RequestInit]
    expect(url2).toBe('/api/jobs/job_x/cancel')
    expect(noBody.method).toBe('POST')
    expect((noBody.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
    expect((noBody.headers as Record<string, string>)['Content-Type']).toBeUndefined()
    expect(noBody.body).toBeUndefined()
  })

  it('三个按 id 的端点都编码路径段（runId 可能含特殊字符）', async () => {
    const f = stub('{"ok":true,"runId":"r","spawnedPid":1}', 200)
    await postCancel('sess a/b')
    await postAttach('sess a/b')
    await postReveal('sess a/b', 3)
    const urls = f.mock.calls.map((c) => (c as unknown as [string])[0])
    expect(urls).toEqual([
      '/api/jobs/sess%20a%2Fb/cancel',
      '/api/jobs/sess%20a%2Fb/attach',
      '/api/jobs/sess%20a%2Fb/artifacts/3/reveal',
    ])
  })
})

describe('failureReasonFrom：两种失败体形态（JSON / 纯文本）取同一句话', () => {
  it('JSON 体 ⇒ 取 `error` 字段（不是原始 JSON）', () => {
    const t = failureReasonFrom(409, JSON.stringify({ ok: false, error: '工作目录不存在或不是一个目录：/ws/gone', exitCode: 1 }))
    expect(t).toContain('工作目录不存在')
    expect(t, '不许把包装一起给出去').not.toContain('{"ok"')
  })

  it('纯文本体 ⇒ 原样当理由（校验层与 rerun 的两档就是这么回的）', () => {
    expect(failureReasonFrom(409, 'meta 里没有可重跑的命令（既没有 forgeArgv 也没有 command）')).toContain('没有可重跑的命令')
  })

  it('空体 ⇒ 退化成 `HTTP <状态码>`，**不是空串**（空串会让 toast 看起来"没反应"）', () => {
    expect(failureReasonFrom(500, '')).toBe('HTTP 500')
    expect(failureReasonFrom(502, '   ')).toBe('HTTP 502')
  })
})

describe('写端点：exitCode 区分「命令跑了但它自己失败」与「没送到 daemon」', () => {
  const stub = (body: string, status: number) => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(body, { status })))
  }

  it('🔴 失败体带 exitCode/stderr ⇒ 两个都要被带出来（不是只剩一句 error）', async () => {
    stub(
      JSON.stringify({ ok: false, error: '这个构建已经是终态了', exitCode: 1, stderr: 'ALREADY_TERMINAL' }),
      409,
    )
    const r = await postCancel('job_x')
    expect(r.ok).toBe(false)
    if (!r.ok) {
      expect(r.error).toContain('终态')
      expect(r.exitCode).toBe(1)
      expect(r.stderr).toBe('ALREADY_TERMINAL')
    }
  })

  it('没有 exitCode 的那种失败 ⇒ 字段保持 undefined（**不许**默认成 0：0 是"成功"的退出码）', async () => {
    stub(JSON.stringify({ ok: false, error: '缺少写端点要求的同源凭据' }), 403)
    const r = await postCancel('job_x')
    if (!r.ok) expect(r.exitCode).toBeUndefined()
  })

  it('🔴 文案分两种：有 exitCode ⇒ 「命令跑到了，是它自己拒绝了这个操作」', () => {
    const t = writeFailureText({ error: '这个构建已经是终态了', exitCode: 1 }, '取消')
    expect(t).toContain('取消')
    expect(t).toContain('这个构建已经是终态了')
    expect(t).toContain('退出码 1')
    expect(t).toContain('命令跑到了')
  })

  it('🔴 `exitCode === 0` 是**另一档**：干净退出、什么都没做成 —— 不许说"它自己拒绝了这个操作"', () => {
    // 服务端契约允这一档（dev-client 2026-09-12：这一档只在"跑起来了但在成功信号之前退出"
    // 时出现，而 exitCode 可能是 0）。说成"它拒绝了"会把人引到错的排查方向。
    const t = writeFailureText({ error: '没落出 pending 记录', exitCode: 0 }, '发起')
    expect(t).toContain('没落出 pending 记录')
    expect(t, '说明是干净退出').toContain('退出码 0')
    expect(t, '不许说成"它自己拒绝了"').not.toContain('它自己拒绝')
    expect(t).not.toContain('命令跑到了，是它自己拒绝')
  })

  it('🔴 `exitCode === 4`（NotReady）是**中间态**：要说"稍后再试"，不许说成"它拒绝了这个操作"', () => {
    // 判据引 `crates/forge-client/src/cli/mod.rs` 的 `ExitCode::NotReady`：
    // 「请求合法但目标此刻不在，**稍后用同样的输入重试会成功**」——与 Usage(2) 的
    // "确定性否决、重试必定再败"是两件事，文案混了会把用户的下一步动作引错。
    const t = writeFailureText({ error: '目标资源此刻还不存在', exitCode: 4 }, '接上')
    expect(t, '动作名要在').toContain('接上')
    expect(t, '要说清重试会成功').toContain('稍后')
    expect(t, '这是中间态，不许说成终局').not.toContain('它自己拒绝')
    // 对照：2（确定性否决）仍走"它自己拒绝"那一档 —— 两档的界线就是"重试会不会变好"。
    expect(writeFailureText({ error: 'x', exitCode: 2 }, '取消')).toContain('它自己拒绝')
  })

  it('🔴 没有 exitCode ⇒ 说"没送到/入口被拒"，**不许**说成"命令跑了"', () => {
    const t = writeFailureText({ error: 'daemon 不可达' }, '接上')
    expect(t).toContain('接上')
    expect(t).toContain('daemon 不可达')
    expect(t, '没有 exitCode 就不能说命令跑到了').not.toContain('命令跑到了')
    expect(t).not.toContain('退出码')
  })
})

describe('presets / usage（GET，非 2xx 抛纯文本原因）', () => {
  it('presets 正常解开 {cwd, tasks}', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify({ cwd: '/ws/a', tasks: [{ name: 'build' }] }), { status: 200 })),
    )
    const p = await fetchPresets('/ws/a')
    expect(p.cwd).toBe('/ws/a')
    expect(p.tasks[0].name).toBe('build')
  })

  it('🔴 presets 409 ⇒ **抛服务端那句话**（调用方要靠它告诉用户"这里没有 config.toml"）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('/ws/x 里没有 .forge/config.toml——这里不是一个接入过 forge 的工程目录', { status: 409 })))
    await expect(fetchPresets('/ws/x')).rejects.toThrow(/没有 \.forge\/config\.toml/)
  })

  it('cwd 要编码后进 query', async () => {
    const f = vi.fn(async () => new Response('{"cwd":"/ws/a","tasks":[]}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    await fetchPresets('/ws/a b')
    expect((f.mock.calls[0] as unknown as [string])[0]).toBe('/api/workspaces/presets?cwd=%2Fws%2Fa%20b')
  })

  it('usage 解开 camelCase 的七个字段', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify({ totalBytes: 10, logBytes: 4, jobCount: 3, pendingCount: 1, limitBytes: 100, limitJobs: 50, limitDays: 7 }),
          { status: 200 },
        ),
      ),
    )
    const u = await fetchHistoryUsage()
    expect(u).toEqual({ totalBytes: 10, logBytes: 4, jobCount: 3, pendingCount: 1, limitBytes: 100, limitJobs: 50, limitDays: 7 })
  })

  it('cleanup 回报删了几条、释放多少、跳过几条', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ok: true, removedLogs: 21, freedBytes: 812, skippedActive: 2 }), { status: 200 })))
    const r = await postCleanup()
    expect(r.ok).toBe(true)
    if (r.ok) {
      expect(r.data.removedLogs).toBe(21)
      expect(r.data.skippedActive).toBe(2)
    }
  })
})

describe('APK 一键安装', () => {
  it('🔴 adb devices 是 GET，但一样要带 X-Forge-UI 头——会真的起一个本机子进程，见服务端注释', async () => {
    const f = vi.fn(async () => new Response(JSON.stringify({ ok: true, devices: [] }), { status: 200 }))
    vi.stubGlobal('fetch', f)
    await fetchAdbDevices()
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/adb/devices')
    expect((init.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
  })

  it('adb devices 把服务端的设备列表原样交给调用方', async () => {
    const devices = [{ serial: 'R58N', state: 'device', model: 'Pixel 6' }]
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ok: true, devices }), { status: 200 })))
    const r = await fetchAdbDevices()
    expect(r.ok).toBe(true)
    if (r.ok) expect(r.data.devices).toEqual(devices)
  })

  it('adb devices 失败时把服务端的稳定错误码交给调用方（不吞成一句"失败了"）', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify({ ok: false, error: '找不到 adb 可执行文件', errorCode: 'ADB_NOT_FOUND' }), { status: 503 })),
    )
    const r = await fetchAdbDevices()
    expect(r.ok).toBe(false)
    if (!r.ok) expect(r.errorCode).toBe('ADB_NOT_FOUND')
  })

  it('postInstall：POST 到正确的 index 路径，带 X-Forge-UI 头，body 是四个开关 + 序列号', async () => {
    const f = vi.fn(async () => new Response(JSON.stringify({ ok: true, installed: true, launch: null }), { status: 200 }))
    vi.stubGlobal('fetch', f)
    await postInstall('job_x', 2, { serial: 'R58N', reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: false })
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/jobs/job_x/artifacts/2/install')
    expect(init.method).toBe('POST')
    expect((init.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
    expect(JSON.parse(String(init.body))).toEqual({ serial: 'R58N', reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: false })
  })

  it('postInstall：jobId 必须编码', async () => {
    const f = vi.fn(async () => new Response('{"ok":true,"installed":true,"launch":null}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    await postInstall('sess a/b', 0, { serial: 'R58N', reinstall: false, allowDowngrade: false, grantPermissions: false, launchDebug: false })
    expect((f.mock.calls[0] as unknown as [string])[0]).toBe('/api/jobs/sess%20a%2Fb/artifacts/0/install')
  })

  it('fetchInstallPrefs：解开五个字段（含 version）', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify({ version: 1, reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: true, lastDeviceLabel: null }),
          { status: 200 },
        ),
      ),
    )
    const p = await fetchInstallPrefs()
    expect(p).toEqual({ version: 1, reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: true, lastDeviceLabel: null })
  })

  it('putInstallPrefs：PUT + X-Forge-UI 头，调用方不用传 version', async () => {
    const f = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    await putInstallPrefs({ reinstall: false, allowDowngrade: true, grantPermissions: false, launchDebug: false, lastDeviceLabel: 'Pixel 6 (R58N)' })
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/install-prefs')
    expect(init.method).toBe('PUT')
    expect((init.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
    const body = JSON.parse(String(init.body)) as Record<string, unknown>
    expect('version' in body).toBe(false)
  })
})
