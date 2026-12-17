// manager/web/src/lib/format.test.ts —— formatRate 边界测试。
//
// 【为什么只测 formatRate】这是本仓库 web/ 第一个单测文件——web/ 目前没有 vitest/jsdom 基础
// 设施，也没有任何组件级测试。formatRate 是纯函数（不碰 DOM、无外部依赖），能直接复用 manager
// 根目录已有的 vitest 配置跑，不需要新引入任何测试框架依赖；组件测试需要 jsdom + Testing
// Library 这类新基建，不在本次改动范围内（团队规则：不顺手引入超出需求的基础设施）。

import { describe, expect, test } from 'vitest'
import { formatDateTime, formatEtaSeconds, formatNumber, formatRate, formatRelativeTime } from './format.ts'

describe('formatRate', () => {
  test('durationMs <= 0 时速率无定义，返回 "—"（不能悄悄显示成 0，那会被误读成"没有传输"）', () => {
    expect(formatRate(1000, 0)).toBe('—')
    expect(formatRate(1000, -1)).toBe('—')
    expect(formatRate(0, 0)).toBe('—')
  })

  test('bytes = 0 时速率为 0 B/s，不是 "—"（0 是真实测量值，不是缺失值）', () => {
    expect(formatRate(0, 5000)).toBe('0 B/s')
  })

  test('单位跨越 B/s → KB/s → MB/s，与 formatBytes 的进制/精度规则一致', () => {
    // 500 B / 1s = 500 B/s（< 1024，不进位）。
    expect(formatRate(500, 1000)).toBe('500 B/s')
    // 1024 B / 1s = 1 KB/s（临界点，正好进一位）。
    expect(formatRate(1024, 1000)).toBe('1.0 KB/s')
    // 114688 B / 1s = 112 KB/s（真实场景数量级：job 详情页报告过的口径）。
    expect(formatRate(114688, 1000)).toBe('112 KB/s')
    // 1024*1024 B / 1s = 1 MB/s（跨到第二级单位）。
    expect(formatRate(1024 * 1024, 1000)).toBe('1.0 MB/s')
  })

  test('极小值：亚字节速率不四舍五入成 0，如实显示小数（供排查用，不是面向普通用户的主展示）', () => {
    // 1 byte / 10s = 0.1 B/s。
    expect(formatRate(1, 10_000)).toBe('0.1 B/s')
  })

  test('极大值：GB/TB 级速率仍然落在正确的单位与精度', () => {
    // 10_000_000_000 B / 1s ≈ 9.3 GB/s。
    expect(formatRate(10_000_000_000, 1000)).toBe('9.3 GB/s')
  })

  test('浮点除法不产生长尾小数（如 0.30000000000000004 B/s 这类伪精度）', () => {
    // 3 bytes / 10s = 0.3 B/s——典型会暴露浮点余数的除法。
    expect(formatRate(3, 10_000)).toBe('0.3 B/s')
  })

  test('分子按调用方传入的字节数计算，不隐含"必须是原始大小"——差量场景下分子是实传字节', () => {
    // 54.7 MB 实传字节、8m09s（489000ms）——用户反馈原始场景的量级（报告里粗算"约 112 KB/s"，
    // 这里按 1024 进制精确计算得 115 KB/s，量级一致；差量口径（实传/耗时）与全量口径
    // （原始大小/耗时）用的是同一个函数，只是调用方传入的 bytes 不同）。
    const transferredBytes = Math.round(54.7 * 1024 * 1024)
    expect(formatRate(transferredBytes, 489_000)).toBe('115 KB/s')
  })
})

describe('locale-aware formatting', () => {
  test('高位数计数使用 locale 分组，身份字符串不应复用此格式化', () => {
    expect(formatNumber(12345, 'en-US')).toBe('12,345')
    expect(formatNumber(12345, 'zh-CN')).toBe('12,345')
  })
  test('相对时间和 ETA 随 locale 输出对应语言', () => {
    expect(formatRelativeTime(0, 60_000, 'zh-CN')).toBe('1 分钟前')
    expect(formatRelativeTime(0, 60_000, 'en-US')).toBe('1m ago')
    expect(formatEtaSeconds(90, 'zh-CN')).toBe('约 2 分钟')
    expect(formatEtaSeconds(90, 'en-US')).toBe('about 2m')
  })

  test('英文日期使用 Intl 的 en-US 格式，而中文保持中文日期语义', () => {
    const timestamp = new Date(2026, 0, 2, 3, 4, 5).getTime()
    expect(formatDateTime(timestamp, timestamp, 'en-US')).toContain('1/2/26')
    expect(formatDateTime(timestamp, timestamp, 'zh-CN')).toBe('03:04')
  })
})
