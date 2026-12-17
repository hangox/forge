// manager/src/lib/__tests__/webhook-formatters.test.ts
import { createHmac } from 'node:crypto'
import { describe, expect, test } from 'vitest'
import {
  computeDingTalkSign,
  computeFeishuSign,
  computeGenericSignature,
  computePopoSign,
  formatPopoAppCardBody,
  formatPopoAppMessageBody,
  formatPopoAppRichTextBody,
  formatPopoSubscriptionVerifyBody,
  formatWebhookRequest,
  isPopoGroupReceiver,
  isPopoTokenExpiredResponse,
  normalizePopoOpenApiBase,
  normalizeSubscriptionEmail,
  normalizeSubscriptionTarget,
  parsePopoAppReceivers,
  redactAppKey,
  redactUrlsInText,
  redactWebhookUrl,
  validateWebhookUrl,
  verifyWebhookResponse,
  type AlertEvent,
} from '../webhook-formatters.ts'

const SAMPLE_EVENT: AlertEvent = {
  deliveryId: 'whd_test12345678',
  event: 'runner.offline',
  severity: 'critical',
  occurredAt: 1_796_633_640_000,
  summary: 'Runner runner-mac-1-ios-host 心跳超时离线（65s）',
  runner: {
    id: 'run_abc123',
    name: 'runner-mac-1-ios-host',
    hostname: 'runner-mac-1.local',
    executorKind: 'native',
    tags: ['acme-app-ios'],
  },
  details: {
    silentSeconds: 65,
    thresholdSeconds: 60,
  },
  links: {
    runnerUrl: 'https://forge.internal/runners/run_abc123',
  },
}

describe('validateWebhookUrl & redactWebhookUrl', () => {
  test('允许内网主机与私有网段，拒绝非法协议/内嵌密码/云元数据地址', () => {
    expect(validateWebhookUrl('https://open.chat.example.com/open-apis/robots/v1/hook/abc')).toBe(
      'https://open.chat.example.com/open-apis/robots/v1/hook/abc',
    )
    expect(validateWebhookUrl('http://10.211.1.5:8080/hook')).toBe('http://10.211.1.5:8080/hook')
    expect(validateWebhookUrl('http://192.168.1.10/webhook')).toBe('http://192.168.1.10/webhook')
    expect(validateWebhookUrl('http://127.0.0.1:9000/hook')).toBe('http://127.0.0.1:9000/hook')

    expect(() => validateWebhookUrl('file:///etc/passwd')).toThrow(/不支持/)
    expect(() => validateWebhookUrl('ftp://example.com/a')).toThrow(/不支持/)
    expect(() => validateWebhookUrl('https://user:pass@example.com/hook')).toThrow(/账号或密码/)
    expect(() => validateWebhookUrl('http://169.254.169.254/latest/meta-data')).toThrow(/云元数据/)
    expect(() => validateWebhookUrl('http://metadata.google.internal/computeMetadata')).toThrow(/云元数据/)
  })

  test('redactWebhookUrl 与 redactUrlsInText 正确遮蔽路径 token 与 query', () => {
    expect(redactWebhookUrl('https://open.chat.example.com/open-apis/robots/v1/hook/SecretToken123')).toBe(
      'https://open.chat.example.com/open-apis/robots/v1/hook/***',
    )
    expect(redactWebhookUrl('https://oapi.dingtalk.com/robot/send?access_token=ding_secret&sign=xyz')).toBe(
      'https://oapi.dingtalk.com/robot/***?access_token=***&sign=***',
    )
    expect(
      redactUrlsInText('connect ECONNREFUSED https://oapi.dingtalk.com/robot/send?access_token=abc123 failed'),
    ).toBe('connect ECONNREFUSED https://oapi.dingtalk.com/robot/***?access_token=*** failed')
  })
})

describe('formatWebhookRequest 5 种格式与加签', () => {
  test('generic：输出完整 AlertEvent 与 HMAC-SHA256 签名头', () => {
    const req = formatWebhookRequest('generic', 'http://127.0.0.1:8080/hook', 'sec_123', SAMPLE_EVENT, 1_700_000_000_000)
    expect(req.headers['X-Forge-Event']).toBe('runner.offline')
    expect(req.headers['X-Forge-Delivery']).toBe('whd_test12345678')
    expect(req.headers['X-Forge-Timestamp']).toBe('1700000000000')
    const expectedSig = computeGenericSignature('sec_123', 1_700_000_000_000, req.body)
    expect(req.headers['X-Forge-Signature-256']).toBe(expectedSig)
    expect(JSON.parse(req.body)).toEqual(SAMPLE_EVENT)
  })

  test('popo：按官方规范输出 message / timestamp / signData', () => {
    const ts = 1_704_368_223_658
    const secret = 'NEe9bmeJuidgFZT0h0ViDrTijYnFC5oRUw7TwIwNIF1BE9e0zZvLSvBHG2T1AJ2f'
    const req = formatWebhookRequest('popo', 'https://open.chat.example.com/open-apis/robots/v1/hook/abc', secret, SAMPLE_EVENT, ts)
    const parsed = JSON.parse(req.body) as { message: string; timestamp: string; signData: string }
    expect(parsed.message).toContain('runner-mac-1-ios-host')
    expect(parsed.message).toContain('https://forge.internal/runners/run_abc123')
    expect(parsed.timestamp).toBe(String(ts))
    const expected = createHmac('sha256', `${ts}\n${secret}`).update('').digest('base64')
    expect(parsed.signData).toBe(expected)
    expect(computePopoSign(secret, ts)).toBe(expected)

    const noSecret = formatWebhookRequest('popo', 'https://open.chat.example.com/open-apis/robots/v1/hook/abc', null, SAMPLE_EVENT, ts)
    expect(JSON.parse(noSecret.body)).not.toHaveProperty('signData')
    expect(JSON.parse(noSecret.body)).not.toHaveProperty('timestamp')
  })

  test('feishu：输出 interactive 卡片与秒级 timestamp + sign', () => {
    const ts = 1_700_000_000_500
    const req = formatWebhookRequest('feishu', 'https://open.feishu.cn/open-apis/bot/v2/hook/xxx', 'fs_sec', SAMPLE_EVENT, ts)
    const parsed = JSON.parse(req.body) as { msg_type: string; timestamp: string; sign: string; card: { header: { template: string } } }
    expect(parsed.msg_type).toBe('interactive')
    expect(parsed.card.header.template).toBe('red')
    expect(parsed.timestamp).toBe('1700000000')
    expect(parsed.sign).toBe(computeFeishuSign('fs_sec', 1_700_000_000))
  })

  test('dingtalk：输出 markdown 并将 timestamp/sign 写入 URL query', () => {
    const ts = 1_700_000_000_000
    const req = formatWebhookRequest('dingtalk', 'https://oapi.dingtalk.com/robot/send?access_token=tk', 'dt_sec', SAMPLE_EVENT, ts)
    const u = new URL(req.url)
    expect(u.searchParams.get('access_token')).toBe('tk')
    expect(u.searchParams.get('timestamp')).toBe(String(ts))
    expect(u.searchParams.get('sign')).toBe(computeDingTalkSign('dt_sec', ts))
    expect(JSON.parse(req.body)).toMatchObject({ msgtype: 'markdown' })
  })

  test('slack：输出 blocks 结构', () => {
    const req = formatWebhookRequest('slack', 'https://hooks.slack.com/services/T/B/X', null, SAMPLE_EVENT, 1_700_000_000_000)
    const parsed = JSON.parse(req.body) as { text: string; blocks: unknown[] }
    expect(parsed.text).toContain('runner-mac-1-ios-host')
    expect(parsed.blocks).toHaveLength(3)
  })
})

describe('verifyWebhookResponse 业务码校验（A10）', () => {
  test('POPO / 飞书 / 钉钉 HTTP 200 但业务码非 0 必须判为 failed', () => {
    expect(verifyWebhookResponse('popo', 200, JSON.stringify({ data: { msgId: '1' }, errcode: 0, errmsg: 'ok' })).ok).toBe(true)
    const popoBadSign = verifyWebhookResponse('popo', 200, JSON.stringify({ errcode: 462, errmsg: 'sign invalid' }))
    expect(popoBadSign.ok).toBe(false)
    expect(popoBadSign.retryable).toBe(false)

    const popoRate = verifyWebhookResponse('popo', 200, JSON.stringify({ errcode: 416, errmsg: 'too frequent' }))
    expect(popoRate.ok).toBe(false)
    expect(popoRate.retryable).toBe(true)

    expect(verifyWebhookResponse('feishu', 200, JSON.stringify({ code: 0 })).ok).toBe(true)
    expect(verifyWebhookResponse('feishu', 200, JSON.stringify({ StatusCode: 0 })).ok).toBe(true)
    const feishuFail = verifyWebhookResponse('feishu', 200, JSON.stringify({ code: 19021, msg: 'sign match fail' }))
    expect(feishuFail.ok).toBe(false)
    expect(feishuFail.retryable).toBe(false)

    expect(verifyWebhookResponse('dingtalk', 200, JSON.stringify({ errcode: 0, errmsg: 'ok' })).ok).toBe(true)
    const dingFail = verifyWebhookResponse('dingtalk', 200, JSON.stringify({ errcode: 310000, errmsg: 'keywords not in content' }))
    expect(dingFail.ok).toBe(false)
    expect(dingFail.retryable).toBe(false)
  })

  test('Slack 接受纯文本 ok 与 JSON', () => {
    expect(verifyWebhookResponse('slack', 200, 'ok').ok).toBe(true)
    expect(verifyWebhookResponse('slack', 200, JSON.stringify({ ok: false, error: 'invalid_payload' })).ok).toBe(false)
  })

  test('popo_app：消息截断、appKey 脱敏、baseUrl 规范化与 42001 识别', () => {
    expect(redactAppKey('DEMO9abc123456')).toBe('DEMO***')
    expect(redactAppKey('abc')).toBe('***')
    expect(redactAppKey(null)).toBeNull()
    expect(normalizePopoOpenApiBase('')).toBe('https://open.chat.example.com')
    expect(normalizePopoOpenApiBase('http://127.0.0.1:9000///')).toBe('http://127.0.0.1:9000')

    const longSummaryEvent: AlertEvent = {
      ...SAMPLE_EVENT,
      summary: 'A'.repeat(4200),
    }
    const richBody = formatPopoAppRichTextBody(longSummaryEvent, '1234567')
    expect(richBody.receiver).toBe('1234567')
    expect(richBody.msgType).toBe('rich_text')
    expect(richBody.message.content.length).toBeGreaterThanOrEqual(3)

    const cardBody = formatPopoAppCardBody(SAMPLE_EVENT, '1234567', 'series_demo_card')
    expect(cardBody.msgType).toBe('card')
    expect(cardBody.message.templateUuid).toBe('series_demo_card')
    expect(cardBody.message.publicVariableMap).toMatchObject({
      headerType: 4,
      headerTitle: 'Forge 严重告警',
      hasRunner: true,
      runnerTitle: 'runner-mac-1-ios-host',
      hasLink: true,
      linkUrl: 'https://forge.internal/runners/run_abc123',
    })
    expect((formatPopoAppMessageBody(SAMPLE_EVENT, '1234567') as { msgType: string }).msgType).toBe('rich_text')
    expect((formatPopoAppMessageBody(SAMPLE_EVENT, '1234567', 'series_demo_card') as { msgType: string }).msgType).toBe('card')

    expect(isPopoTokenExpiredResponse(JSON.stringify({ errcode: 42001, errmsg: 'token expired' }))).toBe(true)
    expect(isPopoTokenExpiredResponse(JSON.stringify({ errcode: 0 }))).toBe(false)
    expect(verifyWebhookResponse('popo_app', 200, JSON.stringify({ errcode: 0, errmsg: 'ok', data: { msgInfo: { '1234567': 'm1' } } })).ok).toBe(true)
    expect(verifyWebhookResponse('popo_app', 200, JSON.stringify({ errcode: 65614, errmsg: 'robot not online' }))).toEqual({
      ok: false,
      retryable: false,
      errorMessage: 'POPO 业务错误 errcode=65614 (robot not online)',
    })
  })

  test('parsePopoAppReceivers、normalizeSubscriptionEmail 与订阅验证卡片构造', () => {
    expect(parsePopoAppReceivers(null)).toEqual([])
    expect(parsePopoAppReceivers('  ')).toEqual([])
    expect(parsePopoAppReceivers('1234567, alice@corp.example-org.com\nbob@corp.example-org.com;alice@corp.example-org.com')).toEqual([
      '1234567',
      'alice@corp.example-org.com',
      'bob@corp.example-org.com',
    ])

    expect(normalizeSubscriptionEmail('  Alice@Corp.example-org.COM ')).toBe('alice@corp.example-org.com')
    expect(normalizeSubscriptionEmail('bob@example.org')).toBe('bob@example.org')
    expect(() => normalizeSubscriptionEmail('1234567')).toThrow(/邮箱/)
    expect(() => normalizeSubscriptionEmail('invalid email@test.com')).toThrow(/邮箱/)

    expect(isPopoGroupReceiver('8800123')).toBe(true)
    expect(isPopoGroupReceiver('alice@company.com')).toBe(false)
    expect(normalizeSubscriptionTarget(' 8800123 ')).toEqual({ target: '8800123', kind: 'group' })
    expect(normalizeSubscriptionTarget('  Bob@Company.Com ')).toEqual({ target: 'bob@company.com', kind: 'email' })
    expect(() => normalizeSubscriptionTarget('abc')).toThrow(/群 ID/)

    const eventWithManage: AlertEvent = {
      ...SAMPLE_EVENT,
      links: {
        runnerUrl: 'https://forge.internal/runners/run_abc123',
        manageUrl: 'https://forge.internal/subscribe',
      },
    }
    const cardWithManage = formatPopoAppCardBody(eventWithManage, 'alice@corp.example-org.com', 'series_demo_card')
    expect(cardWithManage.message.publicVariableMap).toMatchObject({
      hasManageLink: true,
      manageLabel: '管理订阅',
      manageUrl: 'https://forge.internal/subscribe',
    })

    const verifyCard = formatPopoSubscriptionVerifyBody({
      receiver: 'alice@corp.example-org.com',
      templateUuid: 'series_demo_card',
      manageUrl: 'https://forge.internal/subscribe?token=subt_secret',
      expiresMinutes: 30,
      deliveryId: 'whd_verify1',
    }) as { msgType: string; message: { publicVariableMap: Record<string, unknown> } }
    expect(verifyCard.msgType).toBe('card')
    expect(verifyCard.message.publicVariableMap).toMatchObject({
      headerType: 1,
      headerTitle: 'Forge 告警订阅验证',
      hasLink: true,
      linkLabel: '打开订阅管理 ↗',
      linkUrl: 'https://forge.internal/subscribe?token=subt_secret',
      hasManageLink: false,
    })

    const verifyRich = formatPopoSubscriptionVerifyBody({
      receiver: 'alice@corp.example-org.com',
      templateUuid: null,
      manageUrl: 'https://forge.internal/subscribe?token=subt_secret',
      expiresMinutes: 30,
      deliveryId: 'whd_verify2',
    }) as { msgType: string; message: { content: Array<Record<string, unknown>> } }
    expect(verifyRich.msgType).toBe('rich_text')
    expect(JSON.stringify(verifyRich.message.content)).toContain('https://forge.internal/subscribe?token=subt_secret')
  })

  test('lastHeartbeatAt/recoveredAt/maintenanceExpiredAt/gracefulShutdownExpiredAt 格式化为中文标签与 +08:00 时间，downtimeMs 格式化为秒', () => {
    const offlineEvent: AlertEvent = {
      ...SAMPLE_EVENT,
      details: {
        lastHeartbeatAt: 1_797_437_112_024,
        maintenanceReason: '升级 v0.30.5',
        maintenanceExpiredAt: 1_797_437_412_024,
        gracefulShutdownExpiredAt: 1_797_437_292_024,
        silentSeconds: 65,
        thresholdSeconds: 60,
      },
    }
    const card = formatPopoAppCardBody(offlineEvent, '1234567', 'series_demo_card')
    const vars = card.message.publicVariableMap as { fields: Array<{ label: string; val: string }> }
    const fieldMap = Object.fromEntries(vars.fields.map((f) => [f.label, f.val]))
    expect(fieldMap['最后心跳']).toMatch(/\+08:00$/)
    expect(fieldMap['最后心跳']).not.toContain('1797437112024')
    expect(fieldMap['维护原因']).toBe('升级 v0.30.5')
    expect(fieldMap['维护截止']).toMatch(/\+08:00$/)
    expect(fieldMap['宽限截止']).toMatch(/\+08:00$/)
    expect(JSON.stringify(vars.fields)).not.toContain('lastHeartbeatAt')

    const recoveredEvent: AlertEvent = {
      ...SAMPLE_EVENT,
      event: 'runner.recovered',
      severity: 'info',
      summary: 'Runner runner-mac-1-ios-host 已恢复在线',
      details: {
        recoveredAt: 1_797_437_200_000,
        downtimeMs: 65_400,
      },
    }
    const rich = formatPopoAppRichTextBody(recoveredEvent, '1234567')
    const serialized = JSON.stringify(rich)
    expect(serialized).toContain('恢复时间')
    expect(serialized).toContain('+08:00')
    expect(serialized).toContain('中断时长')
    expect(serialized).toContain('65s')
    expect(serialized).not.toContain('65400')
  })
})
