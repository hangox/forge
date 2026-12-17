// 日志浏览黑盒场景共享 fixture 工具。
//
// 这里不依赖 log-view 的请求/响应合同，只负责制造可复核的文件输入与记录原始事实。
// 特别是 1/50/512MiB 对照使用稀疏文件，避免为了验证尾部有界读取而真实生成两路
// stdout/stderr 的千兆字节输出；读者必须同时记录 stat 的总长度与尾部原文。

import { mkdirSync, openSync, closeSync, ftruncateSync, fsyncSync, renameSync, unlinkSync, writeFileSync, writeSync } from 'node:fs'
import { dirname } from 'node:path'

// 🔴 **11 字节 = `[HH:MM:SS] `**（2026-09-15 起 runner 的落盘格式，见
// `crates/forge-runner/src/exec/logs.rs::format_timestamp_prefix`）。09-15 之前是 9 字节的
// `[stdout] ` / `[stderr] `，那个标签已按用户要求去掉、换成时间戳 ⇒ 凡是按"真 runner 落盘
// 行长什么样"推算字节数的 fixture，都要用这个新宽度；拿旧值算出来的期望长度会**恰好差
// lineCount × 2 字节**，看起来只像一个普通的计数偏差。
//
// ⚠️ **当前全仓零消费者**：本文件内只有 `runnerLogBytesForFixtureBody`（同样零消费者）用它，
// 三个导入本文件的场景（`log-view-*.mjs` / `log-fixture-*-selfcheck.mjs`）都没有引用这条推算。
// ⇒ 这个数字**现在没有任何东西在替它把关**，它是靠人读对的。
// **接线时记得一起补一条跟真实 runner 落盘对照的断言**（拿一次真构建的 `logs/<jobId>.log`
// 量出行首前缀的真实字节数、与这里比对），否则它和"随手写了个 11"没有区别。
// 之所以现在**刻意不加**那条断言：零消费者 ⇒ 断言永远不会被执行（CI 不会跑它、场景不会引用它），
// 加出来的是一个假守卫——比没有更糟，因为它会让人以为这格已经被盯住了。
export const RUNNER_SOURCE_PREFIX_BYTES = 11 // `[HH:MM:SS] `
export const LOG_SEPARATOR_BYTES = 1 // JobLog.append 写入的 LF

/**
 * 解析集成场景的大小参数。接受裸字节或 KiB/MiB/GiB 后缀，使用二进制单位。
 * @param {string|number} raw
 */
export function parseByteSize(raw) {
  if (typeof raw === 'number') {
    if (!Number.isSafeInteger(raw) || raw < 0) throw new Error(`非法字节数: ${raw}`)
    return raw
  }
  const match = String(raw).trim().match(/^(\d+)(B|KiB|MiB|GiB)?$/i)
  if (!match) throw new Error(`非法大小 ${JSON.stringify(raw)}，示例：1048576、1MiB、512MiB`)
  const value = Number(match[1])
  const unit = (match[2] ?? 'B').toLowerCase()
  const multiplier = unit === 'kib' ? 2 ** 10 : unit === 'mib' ? 2 ** 20 : unit === 'gib' ? 2 ** 30 : 1
  const bytes = value * multiplier
  if (!Number.isSafeInteger(bytes)) throw new Error(`大小超出 JavaScript 安全整数范围: ${raw}`)
  return bytes
}

/**
 * 在 filePath 创建指定总长度的稀疏日志，尾部包含一个可辨认的 UTF-8 记录。
 * 中间空洞保持为 NUL；首个尾部页只应读取固定尾窗口，不应把空洞当作正文返回。
 *
 * @param {string} filePath
 * @param {number|string} totalSize
 * @param {string|Buffer} tailText
 * @param {{ finalNewline?: boolean }} [options]
 */
export function seedSparseLog(filePath, totalSize, tailText, options = {}) {
  const totalBytes = parseByteSize(totalSize)
  const tail = Buffer.isBuffer(tailText) ? tailText : Buffer.from(tailText, 'utf8')
  const finalNewline = options.finalNewline ?? false
  const suffixBytes = tail.length + (finalNewline ? LOG_SEPARATOR_BYTES : 0)
  const separatorOffset = totalBytes - suffixBytes - LOG_SEPARATOR_BYTES
  if (separatorOffset < 0) {
    throw new Error(`稀疏日志总长度不足以放置分隔符和尾串: total=${totalBytes} tail=${tail.length}`)
  }

  mkdirSync(dirname(filePath), { recursive: true })
  // 同目录临时文件 + atomic rename：fixture 自己制造文件代际变化，避免在同 inode 上
  // ftruncate 造成与生产 append writer 不同的语义；这也是 generation/reset 的测试输入。
  const temporaryPath = `${filePath}.fixture-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.tmp`
  let fd
  try {
    fd = openSync(temporaryPath, 'w')
    ftruncateSync(fd, totalBytes)
    writeSync(fd, Buffer.from('\n'), 0, LOG_SEPARATOR_BYTES, separatorOffset)
    writeSync(fd, tail, 0, tail.length, separatorOffset + LOG_SEPARATOR_BYTES)
    if (finalNewline) {
      writeSync(fd, Buffer.from('\n'), 0, LOG_SEPARATOR_BYTES, totalBytes - LOG_SEPARATOR_BYTES)
    }
    fsyncSync(fd)
    closeSync(fd)
    fd = undefined
    renameSync(temporaryPath, filePath)
  } finally {
    if (fd !== undefined) closeSync(fd)
    try { unlinkSync(temporaryPath) } catch { /* rename 成功后临时名已不存在 */ }
  }

  return {
    filePath,
    replacedInode: true,
    totalBytes,
    tailBytes: tail.length,
    tailText: tail.toString('utf8'),
    finalNewline,
    separatorOffset,
  }
}

/** 终态同 inode 长度变化 fixture：模拟 open(w)+ftruncate+LF+tail，验证 runner 不沿用旧水位。 */
export function seedSparseLogInPlace(filePath, totalSize, tailText, options = {}) {
  const totalBytes = parseByteSize(totalSize)
  const tail = Buffer.isBuffer(tailText) ? tailText : Buffer.from(tailText, 'utf8')
  const finalNewline = options.finalNewline ?? false
  const suffixBytes = tail.length + (finalNewline ? LOG_SEPARATOR_BYTES : 0)
  const separatorOffset = totalBytes - suffixBytes - LOG_SEPARATOR_BYTES
  if (separatorOffset < 0) throw new Error(`稀疏日志总长度不足: total=${totalBytes} tail=${tail.length}`)
  mkdirSync(dirname(filePath), { recursive: true })
  const fd = openSync(filePath, 'w')
  try {
    ftruncateSync(fd, totalBytes)
    writeSync(fd, Buffer.from('\n'), 0, LOG_SEPARATOR_BYTES, separatorOffset)
    writeSync(fd, tail, 0, tail.length, separatorOffset + LOG_SEPARATOR_BYTES)
    if (finalNewline) writeSync(fd, Buffer.from('\n'), 0, LOG_SEPARATOR_BYTES, totalBytes - LOG_SEPARATOR_BYTES)
    fsyncSync(fd)
  } finally {
    closeSync(fd)
  }
  return { filePath, replacedInode: false, totalBytes, tailBytes: tail.length, tailText: tail.toString('utf8'), finalNewline, separatorOffset }
}

/** 用同一处实际写入 LF，避免场景各自拼接 `\\n` 时把字面反斜杠写进 fixture。 */
export function writeUtf8Lines(filePath, lines, options = {}) {
  const finalNewline = options.finalNewline ?? true
  const text = lines.join('\n') + (finalNewline ? '\n' : '')
  mkdirSync(dirname(filePath), { recursive: true })
  writeFileSync(filePath, text, 'utf8')
  return { filePath, lineCount: lines.length, bytes: Buffer.byteLength(text, 'utf8'), finalNewline }
}

/** 同目录写临时文件后 atomic rename，专门用于验证 generation/file replacement。 */
export function replaceUtf8Lines(filePath, lines, options = {}) {
  const finalNewline = options.finalNewline ?? true
  const text = lines.join('\n') + (finalNewline ? '\n' : '')
  mkdirSync(dirname(filePath), { recursive: true })
  const temporaryPath = `${filePath}.fixture-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.tmp`
  try {
    writeFileSync(temporaryPath, text, 'utf8')
    renameSync(temporaryPath, filePath)
  } finally {
    try { unlinkSync(temporaryPath) } catch { /* rename 成功后临时名已不存在 */ }
  }
  return { filePath, lineCount: lines.length, bytes: Buffer.byteLength(text, 'utf8'), finalNewline, replacedInode: true }
}

/** fixture-executor 的 line-bytes 是 payload；runner 落盘还会加**时间戳前缀**（2026-09-15 起
 *  是 `[HH:MM:SS] `，之前是 `[stdout] `）和一个 LF。 */
export function runnerLogBytesForFixtureBody(bodyBytes, lineCount = 1) {
  if (!Number.isSafeInteger(bodyBytes) || bodyBytes < 0) throw new Error(`非法 bodyBytes: ${bodyBytes}`)
  if (!Number.isSafeInteger(lineCount) || lineCount < 0) throw new Error(`非法 lineCount: ${lineCount}`)
  return lineCount * (RUNNER_SOURCE_PREFIX_BYTES + bodyBytes + LOG_SEPARATOR_BYTES)
}
