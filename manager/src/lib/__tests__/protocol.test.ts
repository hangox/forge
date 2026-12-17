// manager/src/lib/__tests__/protocol.test.ts —— D 档 T05：capability header 解析与观测状态

import { describe, expect, test } from 'vitest'
import {
  MANAGER_CONTROL_PROTOCOL,
  RUNNER_CAPABILITY_DIGESTS_HEADER,
  RUNNER_CAPABILITIES_HEADER,
  readRunnerCapabilities,
  readRunnerCapabilityDigests,
  runnerCapabilityStatus,
} from '../protocol.ts'

/** 构造一个 mock getHeader：从给定的 header 集合里取。 */
function getHeaderFrom(headers: Record<string, string | undefined>) {
  return (name: string) => headers[name]
}

describe('readRunnerCapabilities：能力名 + optional digest 解析', () => {
  test('无 header（旧 runner）→ names 空、digests 空', () => {
    expect(readRunnerCapabilities(getHeaderFrom({}))).toEqual({ names: [], digests: {} })
  })

  test('只有能力名、无 digest header → names 有、digests 空', () => {
    const caps = readRunnerCapabilities(
      getHeaderFrom({ [RUNNER_CAPABILITIES_HEADER]: 'job.relay.client.v1,iroh-data-v1' }),
    )
    expect(caps.names).toEqual(['job.relay.client.v1', 'iroh-data-v1'])
    expect(caps.digests).toEqual({})
  })

  test('能力名含空白 → trim 后解析', () => {
    const caps = readRunnerCapabilities(
      getHeaderFrom({ [RUNNER_CAPABILITIES_HEADER]: ' job.relay.client.v1 , iroh-data-v1 ' }),
    )
    expect(caps.names).toEqual(['job.relay.client.v1', 'iroh-data-v1'])
  })

  test('digest header 是 base64url(JSON) → 解析成 map', () => {
    const json = JSON.stringify({ 'iroh-data-v1': 'sha256:abc123' })
    const b64 = Buffer.from(json, 'utf8').toString('base64url')
    const caps = readRunnerCapabilities(
      getHeaderFrom({ [RUNNER_CAPABILITIES_HEADER]: 'iroh-data-v1', [RUNNER_CAPABILITY_DIGESTS_HEADER]: b64 }),
    )
    expect(caps.digests).toEqual({ 'iroh-data-v1': 'sha256:abc123' })
  })
})

describe('readRunnerCapabilityDigests：坏数据容忍', () => {
  test('非法 base64 → 空 map（不抛异常）', () => {
    expect(readRunnerCapabilityDigests(getHeaderFrom({ [RUNNER_CAPABILITY_DIGESTS_HEADER]: '@@@' }))).toEqual({})
  })

  test('合法 base64 但非 JSON → 空 map', () => {
    const b64 = Buffer.from('not-json', 'utf8').toString('base64url')
    expect(readRunnerCapabilityDigests(getHeaderFrom({ [RUNNER_CAPABILITY_DIGESTS_HEADER]: b64 }))).toEqual({})
  })

  test('JSON 是数组 → 空 map（只接受对象）', () => {
    const b64 = Buffer.from('[1,2]', 'utf8').toString('base64url')
    expect(readRunnerCapabilityDigests(getHeaderFrom({ [RUNNER_CAPABILITY_DIGESTS_HEADER]: b64 }))).toEqual({})
  })
})

describe('runnerCapabilityStatus：unknown/compatible/incompatible', () => {
  // 从 _protocol.json 读当前 optional digest（不硬编码——T07 填 contract 后 digest 会变，
  // 硬编码会像 T05→T07 那样漂移）。
  const MANAGER_DIGEST = (MANAGER_CONTROL_PROTOCOL.optionalCapabilities as Record<string, { digest: string }>)[
    'iroh-data-v1'
  ]!.digest

  test('没声明能力名 → unknown（旧 runner 正常，不标红）', () => {
    const status = runnerCapabilityStatus({ names: ['job.relay.client.v1'], digests: {} }, 'iroh-data-v1')
    expect(status).toBe('unknown')
  })

  test('声明了名字 + digest 匹配 → compatible', () => {
    const status = runnerCapabilityStatus(
      { names: ['iroh-data-v1'], digests: { 'iroh-data-v1': MANAGER_DIGEST } },
      'iroh-data-v1',
    )
    expect(status).toBe('compatible')
  })

  test('声明了名字但缺 digest → incompatible', () => {
    const status = runnerCapabilityStatus({ names: ['iroh-data-v1'], digests: {} }, 'iroh-data-v1')
    expect(status).toBe('incompatible')
  })

  test('声明了名字但 digest 不一致 → incompatible', () => {
    const status = runnerCapabilityStatus(
      { names: ['iroh-data-v1'], digests: { 'iroh-data-v1': 'sha256:wrong' } },
      'iroh-data-v1',
    )
    expect(status).toBe('incompatible')
  })
})
