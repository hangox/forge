// manager/src/lib/__tests__/capabilities.test.ts —— #74 requiredCapabilities 派生逻辑单测

import { describe, expect, test } from 'vitest'
import { requiredCapabilities } from '../capabilities.ts'
import type { JobConfig } from '../../../schema/entities.ts'

const baseConfig: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'dockerfile', dockerfile: 'Dockerfile' },
  relay: { enabled: false, role: 'client' },
  tags: [],
}

describe('requiredCapabilities：job 所需能力由 config 派生', () => {
  test('relay 关闭 → 不需要任何能力（任何 runner 都能接）', () => {
    expect(requiredCapabilities(baseConfig)).toEqual([])
  })

  test('relay 开启 → 需要 job.relay.client.v1', () => {
    expect(requiredCapabilities({ ...baseConfig, relay: { enabled: true, role: 'client' } })).toEqual([
      'job.relay.client.v1',
    ])
  })

  test('#113：旧 job config 缺 relay 字段（#36 之前历史数据）不崩溃，视为不需要任何能力', () => {
    // #36 之前的 job 行，config JSON 里根本没有 relay 键——drizzle $type<JobConfig>() 不会补
    // zod 默认值，运行时 config.relay 就是 undefined，必须能安全当「不需要 relay」处理。
    const oldConfig = { ...baseConfig } as Record<string, unknown>
    delete oldConfig.relay
    expect(requiredCapabilities(oldConfig as unknown as JobConfig)).toEqual([])
  })
})
