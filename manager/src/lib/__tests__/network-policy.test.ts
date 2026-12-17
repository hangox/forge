// manager/src/lib/__tests__/network-policy.test.ts
//
// D 档 T09 补丁（T20 实测发现）：sameRelaySetOrSubset 的 relay URL 规范化反证测试。

import { describe, expect, it } from 'vitest'
import { sameRelaySetOrSubset } from '../network-policy.ts'

describe('sameRelaySetOrSubset', () => {
  it('reported 是 allowed 子集时通过', () => {
    expect(sameRelaySetOrSubset(['https://relay-a.example.com'], ['https://relay-a.example.com', 'https://relay-b.example.com'])).toBe(true)
  })

  it('reported 有越界 URL 时失败', () => {
    expect(sameRelaySetOrSubset(['https://relay-c.example.com'], ['https://relay-a.example.com'])).toBe(false)
  })

  it('空 reported 恒通过（空集是任意集合的子集）', () => {
    expect(sameRelaySetOrSubset([], ['https://relay-a.example.com'])).toBe(true)
  })

  // 反证：iroh RelayUrl Display 会补尾部斜杠，manager env 原始字符串没有——不规范化就误判
  // INVALID_RELAY_URL。撤销 normalizeRelayUrl → reported 带斜杠 vs allowed 不带斜杠对不上、这里失败。
  it('尾部斜杠差异被 URL 规范化吸收（iroh RelayUrl Display 补斜杠）', () => {
    expect(sameRelaySetOrSubset(['http://iroh-relay-a:3340/'], ['http://iroh-relay-a:3340'])).toBe(true)
  })

  // 反证：非法 URL 不规范化（原样返回），不抛异常——这里只做集合比较，URL 合法性由别处校验。
  it('非法 URL 不抛异常，按原样比较', () => {
    expect(sameRelaySetOrSubset(['not a url'], ['not a url'])).toBe(true)
    expect(sameRelaySetOrSubset(['not a url'], ['https://relay-a.example.com'])).toBe(false)
  })
})
