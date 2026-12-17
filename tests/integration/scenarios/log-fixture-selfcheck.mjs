#!/usr/bin/env node
// fixture 字节级自检：防止场景把 `\n` 写成字面反斜杠，而不是 LF。
// 调用者传入一个临时输出路径；脚本不删除输入路径，便于保留原始证据。

import { readFileSync } from 'node:fs'
import { writeUtf8Lines } from './log-fixture-lib.mjs'

const filePath = process.argv[2]
const lineCount = Number(process.argv[3] ?? 1_500)
if (!filePath || !Number.isInteger(lineCount) || lineCount <= 0) {
  throw new Error('用法: node log-fixture-selfcheck.mjs <输出文件> [行数]')
}

const lines = Array.from({ length: lineCount }, (_, index) => `fixture-${String(index).padStart(4, '0')}-中文🙂`)
const expected = writeUtf8Lines(filePath, lines)
const bytes = readFileSync(filePath)
const text = bytes.toString('utf8')
const lfCount = [...bytes].filter((byte) => byte === 0x0a).length
const literalBackslashNCount = (text.match(/\\n/g) ?? []).length
const splitLineCount = text.split('\n').length - 1

if (lfCount !== lineCount || literalBackslashNCount !== 0 || splitLineCount !== lineCount) {
  throw new Error(JSON.stringify({ expected: lineCount, lfCount, literalBackslashNCount, splitLineCount }))
}

console.log(JSON.stringify({
  filePath,
  lineCount,
  resultBytes: expected.bytes,
  fileBytes: bytes.length,
  lfCount,
  literalBackslashNCount,
  splitLineCount,
  headHex: bytes.subarray(0, 24).toString('hex'),
  tailHex: bytes.subarray(-24).toString('hex'),
  tailText: text.slice(-64),
}))
