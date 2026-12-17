#!/usr/bin/env node
// 同 inode open(w)+ftruncate fixture 的字节级自检：必须写真实 LF，不能写字面量 `\\n`。
// 调用者传入临时输出路径；脚本不删除输入路径，便于保留原始证据。

import { readFileSync } from 'node:fs'
import { parseByteSize, seedSparseLogInPlace } from './log-fixture-lib.mjs'

const filePath = process.argv[2]
const totalSize = process.argv[3] ?? '16KiB'
const tailText = process.argv[4] ?? 'fixed-tail-中文🙂-inplace'
if (!filePath) throw new Error('用法: node log-fixture-inplace-selfcheck.mjs <输出文件> [大小] [尾串]')

const expected = seedSparseLogInPlace(filePath, totalSize, tailText, { finalNewline: false })
const bytes = readFileSync(filePath)
const text = bytes.toString('utf8')
const expectedBytes = parseByteSize(totalSize)
const tail = Buffer.from(tailText, 'utf8')
const lfCount = [...bytes].filter((byte) => byte === 0x0a).length
const literalBackslashNCount = (text.match(/\\n/g) ?? []).length
const separatorByte = bytes[expected.separatorOffset]
const actualTail = bytes.subarray(expected.separatorOffset + 1, expected.separatorOffset + 1 + tail.length)

if (
  bytes.length !== expectedBytes ||
  separatorByte !== 0x0a ||
  !actualTail.equals(tail) ||
  lfCount !== 1 ||
  literalBackslashNCount !== 0 ||
  !text.endsWith(tailText)
) {
  throw new Error(JSON.stringify({
    expected,
    fileBytes: bytes.length,
    separatorByte,
    lfCount,
    literalBackslashNCount,
    actualTail: actualTail.toString('utf8'),
    tailText,
  }))
}

console.log(JSON.stringify({
  filePath,
  totalBytes: bytes.length,
  separatorOffset: expected.separatorOffset,
  separatorByte,
  lfCount,
  literalBackslashNCount,
  tailOffset: expected.separatorOffset + 1,
  tailBytes: tail.length,
  tailText,
}))
