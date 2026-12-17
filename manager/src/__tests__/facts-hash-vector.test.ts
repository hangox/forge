// manager/src/__tests__/facts-hash-vector.test.ts
//
// Rust↔TS factsHash 跨语言对拍：两侧各自实现 canonical factsHash（Rust 在
// crates/forge-runner/src/native/facts.rs，TS 在 src/lib/native.ts），必须消费同一份固定
// 向量 fixtures/facts-hash-vector.json（inputFacts + canonicalJson + expectedHash）
// 并断言结果一致。
//
// 为什么这条必须存在（gpt-sol 2026-08-30 指出）：native-v2.test.ts 里的 facts() 是运行时调
// nativeFactsHash 自算，不能发现 TS 算法自身漂移；runner-fact-snapshot.json 里的 factsHash
// 是 "aaaa…" 占位，不是真摘要。没有固定 expectedHash 对拍，TS 侧改坏 stableJson 时两边会静默
// 分叉——RunnerFactSnapshot 被 manager 以 INVALID_BODY 拒收，但没有任何本地测试红。

import { readFileSync } from 'node:fs'
import { describe, expect, test } from 'vitest'
import { createHash } from 'node:crypto'
import { nativeFactsHash } from '../lib/native.ts'

function sharedVector(): { inputFacts: unknown; canonicalJson: string; expectedHash: string } {
  const raw = readFileSync(new URL('../../../fixtures/facts-hash-vector.json', import.meta.url), 'utf-8')
  return JSON.parse(raw)
}

describe('factsHash 跨语言固定向量', () => {
  test('nativeFactsHash(inputFacts) 与共享 expectedHash 一致', () => {
    const { inputFacts, expectedHash } = sharedVector()
    expect(nativeFactsHash(inputFacts as never)).toBe(expectedHash)
  })

  test('canonicalJson 与 expectedHash 自洽（sha256(canonicalJson) == expectedHash）', () => {
    const { canonicalJson, expectedHash } = sharedVector()
    const recomputed = `sha256:${createHash('sha256').update(canonicalJson).digest('hex')}`
    expect(recomputed).toBe(expectedHash)
  })
})
