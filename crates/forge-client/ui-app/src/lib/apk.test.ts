import { describe, expect, it } from 'vitest'
import { isApk } from './apk'

describe('isApk', () => {
  it('以 .apk 结尾（不分大小写）⇒ 真', () => {
    expect(isApk('app-debug.apk')).toBe(true)
    expect(isApk('APP-RELEASE.APK')).toBe(true)
  })

  it('带前导/尾随空白也认（trim 之后再判）', () => {
    expect(isApk('  app.apk  ')).toBe(true)
  })

  it('其它后缀 ⇒ 假', () => {
    expect(isApk('out.aab')).toBe(false)
    expect(isApk('build.log')).toBe(false)
    expect(isApk('apk')).toBe(false) // 没有点号，不算后缀
  })

  it('非字符串 / 空值 ⇒ 假（不抛）', () => {
    expect(isApk(undefined)).toBe(false)
    expect(isApk(null)).toBe(false)
    expect(isApk(42)).toBe(false)
    expect(isApk('')).toBe(false)
  })
})
