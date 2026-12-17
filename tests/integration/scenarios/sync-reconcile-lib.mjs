// 统一源码对账 QA 专用：完整树 oracle（独立判定器）。
//
// 【判据】expected 只能来自夹具预先写死的字节/路径/属性，或调用方自己上传的
// 已知输入；禁止用产品 planner / runner manifest 反推 expected。
// 【检查位置】目标是「铺底/同步/物化完成后、构建读取前」的最终 src。
// 当前 core 脚本在 forgeRun 结束后读 src（只读 fixture 下与目标等价）；
// S12 等写源码场景必须另补构建读取前/构建内证据，不能拿事后快照消项。
// 【双向】missing（expected 有、磁盘无）+ ghost（磁盘有、expected 无）+
// stale/mismatch（两边都有但类型/原始 bytes/必要 mode/链接目标不同）。
// 不比较 mtime（mtime 不是内容身份）；不只比文件数。

import { readdirSync, readFileSync, lstatSync, existsSync, mkdirSync, writeFileSync, rmSync, symlinkSync, chmodSync, utimesSync, readlinkSync } from 'node:fs'
import { join } from 'node:path'
import { createHash } from 'node:crypto'

/** @typedef {{ type: 'file'|'dir'|'symlink', content?: Buffer|string, mode?: number, linkTarget?: string }} ExpectedEntry */

export function sha256Hex(buf) {
  return createHash('sha256').update(buf).digest('hex')
}

/**
 * 独立 walk 实际 src：返回 relPath → { type, sha256?, size, mode, linkTarget? }。
 * 目录本身也入表（type:dir），便于类型转换（file↔dir）与幽灵空目录检测。
 * 跳过 `.git/`（受管源码不含 VCS 元数据；exclude 语义由产品负责，oracle 不替它删）。
 */
export function walkActualTree(srcRoot, { skipPrefixes = ['.git'] } = {}) {
  if (!existsSync(srcRoot)) {
    return { ok: false, error: `srcRoot 不存在: ${srcRoot}`, entries: new Map() }
  }
  /** @type {Map<string, any>} */
  const entries = new Map()
  const walk = (abs, rel) => {
    for (const name of readdirSync(abs).sort()) {
      const childRel = rel ? `${rel}/${name}` : name
      if (skipPrefixes.some((p) => childRel === p || childRel.startsWith(`${p}/`))) continue
      const childAbs = join(abs, name)
      const st = lstatSync(childAbs)
      if (st.isDirectory()) {
        entries.set(childRel, { type: 'dir', mode: st.mode & 0o7777 })
        walk(childAbs, childRel)
      } else if (st.isSymbolicLink()) {
        // readlink 而不是 readFileSync（后者会跟随链接读到目标内容）
        entries.set(childRel, { type: 'symlink', mode: st.mode & 0o7777, linkTarget: readlinkSync(childAbs) })
      } else if (st.isFile()) {
        const buf = readFileSync(childAbs)
        entries.set(childRel, {
          type: 'file',
          mode: st.mode & 0o7777,
          size: st.size,
          sha256: sha256Hex(buf),
          raw: buf,
        })
      } else {
        entries.set(childRel, { type: 'other', mode: st.mode & 0o7777 })
      }
    }
  }
  walk(srcRoot, '')
  return { ok: true, entries }
}

/**
 * 规格化 expected：允许 content 为 string|Buffer；dir 可省略 content。
 * @param {Record<string, ExpectedEntry>} spec
 */
export function normalizeExpected(spec) {
  /** @type {Map<string, any>} */
  const m = new Map()
  for (const [rel, e] of Object.entries(spec)) {
    const normRel = rel.replace(/^\.\//, '').replace(/\/+$/, '')
    if (e.type === 'file') {
      const buf = Buffer.isBuffer(e.content) ? e.content : Buffer.from(e.content ?? '', 'utf8')
      m.set(normRel, { type: 'file', mode: e.mode ?? 0o644, size: buf.length, sha256: sha256Hex(buf), raw: buf })
    } else if (e.type === 'dir') {
      m.set(normRel, { type: 'dir', mode: e.mode ?? 0o755 })
    } else if (e.type === 'symlink') {
      m.set(normRel, { type: 'symlink', mode: e.mode ?? 0o777, linkTarget: e.linkTarget })
    } else {
      throw new Error(`unknown expected type for ${rel}: ${e.type}`)
    }
  }
  // 父目录隐含期望：spec 只写叶子时，中间目录必须存在且为 dir，否则会被误判成 ghost。
  for (const rel of [...m.keys()]) {
    const parts = rel.split('/')
    for (let i = 1; i < parts.length; i++) {
      const parent = parts.slice(0, i).join('/')
      if (!m.has(parent)) m.set(parent, { type: 'dir', mode: 0o755, implicit: true })
    }
  }
  return m
}

/**
 * 完整树双向对账。
 * @param {string} srcRoot 最终受管 src 根
 * @param {Record<string, ExpectedEntry>} expectedSpec 夹具写死的期望树
 * @param {{ skipPrefixes?: string[], ignoreGhostPrefixes?: string[] }} opts
 *   ignoreGhostPrefixes：exclude/缓存哨兵等「远端允许存在、oracle 不判 ghost」的前缀，
 *   调用方必须显式列出已知哨兵，不能通配成「忽略全部额外文件」。
 */
export function reconcileTree(srcRoot, expectedSpec, opts = {}) {
  const expected = normalizeExpected(expectedSpec)
  const actual = walkActualTree(srcRoot, opts)
  const mismatches = []
  if (!actual.ok) {
    return { ok: false, mismatches: [{ reason: actual.error, path: '(srcRoot)' }], stats: { expected: expected.size, actual: 0 } }
  }

  for (const [rel, exp] of expected) {
    const act = actual.entries.get(rel)
    if (!act) {
      mismatches.push({ reason: 'missing', path: rel, expected: { type: exp.type, sha256: exp.sha256, linkTarget: exp.linkTarget, mode: exp.mode } })
      continue
    }
    if (act.type !== exp.type) {
      mismatches.push({ reason: 'type', path: rel, expected: exp.type, actual: act.type })
      continue
    }
    if (exp.type === 'file') {
      if (!act.raw) {
        mismatches.push({ reason: 'unreadable', path: rel })
        continue
      }
      if (!act.raw.equals(exp.raw)) {
        mismatches.push({
          reason: 'bytes',
          path: rel,
          expectedSha256: exp.sha256,
          actualSha256: act.sha256,
          expectedSize: exp.size,
          actualSize: act.size,
        })
      }
      if (exp.mode !== undefined && act.mode !== exp.mode) {
        mismatches.push({ reason: 'mode', path: rel, expectedMode: exp.mode.toString(8), actualMode: act.mode.toString(8) })
      }
    } else if (exp.type === 'symlink') {
      if (act.linkTarget !== exp.linkTarget) {
        mismatches.push({ reason: 'linkTarget', path: rel, expected: exp.linkTarget, actual: act.linkTarget })
      }
    } else if (exp.type === 'dir') {
      if (exp.mode !== undefined && act.mode !== exp.mode) {
        mismatches.push({ reason: 'mode', path: rel, expectedMode: exp.mode.toString(8), actualMode: act.mode.toString(8) })
      }
    }
  }

  const ignoreGhost = opts.ignoreGhostPrefixes ?? []
  for (const [rel, act] of actual.entries) {
    if (expected.has(rel)) continue
    if (ignoreGhost.some((p) => rel === p || rel.startsWith(`${p}/`))) continue
    mismatches.push({ reason: 'ghost', path: rel, actualType: act.type, sha256: act.sha256 })
  }

  return {
    ok: mismatches.length === 0,
    mismatches,
    stats: { expected: expected.size, actual: actual.entries.size, missing: mismatches.filter((m) => m.reason === 'missing').length, ghost: mismatches.filter((m) => m.reason === 'ghost').length },
  }
}

/** 从 expected spec 写出真实目录树（用于自红对照与夹具落地）。 */
export function materializeTree(root, spec, { freezeMtime } = {}) {
  rmSync(root, { recursive: true, force: true })
  mkdirSync(root, { recursive: true })
  const expected = normalizeExpected(spec)
  // 先建目录，再写文件/链接，保证父路径存在
  for (const [rel, e] of [...expected.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    const abs = join(root, ...rel.split('/'))
    if (e.type === 'dir') {
      mkdirSync(abs, { recursive: true })
      chmodSync(abs, e.mode)
    }
  }
  for (const [rel, e] of expected) {
    const abs = join(root, ...rel.split('/'))
    if (e.type === 'file') {
      mkdirSync(join(abs, '..'), { recursive: true })
      writeFileSync(abs, e.raw)
      chmodSync(abs, e.mode)
      if (freezeMtime) utimesSync(abs, freezeMtime, freezeMtime)
    } else if (e.type === 'symlink') {
      mkdirSync(join(abs, '..'), { recursive: true })
      symlinkSync(e.linkTarget, abs)
    }
  }
}

/**
 * 解析 fixture pre-read 清单行：`file <path> <size> <sha256>` / `dir <path>` / `symlink <path> -> <target>`。
 */
export function parsePreReadManifest(text) {
  /** @type {Map<string, {type:string, size?:number, sha256?:string, linkTarget?:string}>} */
  const m = new Map()
  const norm = (p) => p.replace(/^\.\//, '')
  for (const line of (text || '').split('\n')) {
    if (line.startsWith('file ')) {
      const parts = line.split(' ')
      if (parts.length >= 4) m.set(norm(parts[1]), { type: 'file', size: Number(parts[2]), sha256: parts[3] })
    } else if (line.startsWith('dir ')) {
      m.set(norm(line.slice(4).trim()), { type: 'dir' })
    } else if (line.startsWith('symlink ')) {
      const mm = line.match(/^symlink (.+) -> (.*)$/)
      if (mm) m.set(norm(mm[1]), { type: 'symlink', linkTarget: mm[2] })
    }
  }
  return m
}

/**
 * pre-read 与 expected 字节级比对（hash/size/type）。
 * 缺行、类型不符、size/sha 不等均进 mismatches——不能只收集 file 行。
 */
export function verifyPreRead(expectedSpec, preReadText, paths) {
  const pre = parsePreReadManifest(preReadText)
  const exp = normalizeExpected(expectedSpec)
  const mismatches = []
  for (const rel of paths) {
    const e = exp.get(rel)
    const p = pre.get(rel)
    if (!e) {
      mismatches.push({ reason: 'expected-missing', path: rel })
      continue
    }
    if (!p) {
      mismatches.push({ reason: 'pre-read-missing', path: rel })
      continue
    }
    if (p.type !== e.type) {
      mismatches.push({ reason: 'type', path: rel, expected: e.type, preRead: p.type })
      continue
    }
    if (e.type === 'file') {
      if (p.size !== e.size) mismatches.push({ reason: 'size', path: rel, expected: e.size, preRead: p.size })
      if (p.sha256 !== e.sha256) mismatches.push({ reason: 'sha256', path: rel, expected: e.sha256, preRead: p.sha256 })
    } else if (e.type === 'symlink' && p.linkTarget !== e.linkTarget) {
      mismatches.push({ reason: 'linkTarget', path: rel, expected: e.linkTarget, preRead: p.linkTarget })
    }
  }
  return { ok: mismatches.length === 0, mismatches, preReadCount: pre.size }
}

/** pre-read 比对自证：错 hash/错 size/缺行必须红，对值必须绿。 */
export function selfRedPreRead() {
  const spec = {
    'src/input.txt': { type: 'file', content: 'canary-A-HEAD\n', mode: 0o644 },
    'payload.bin': { type: 'file', content: 'P0-payload-v1\n', mode: 0o644 },
  }
  const good = [
    'phase=pre-read',
    `file src/input.txt 14 ${sha256Hex(Buffer.from('canary-A-HEAD\n'))}`,
    `file payload.bin 14 ${sha256Hex(Buffer.from('P0-payload-v1\n'))}`,
  ].join('\n')
  const cases = []
  cases.push({ name: 'good', ok: verifyPreRead(spec, good, ['src/input.txt', 'payload.bin']).ok })
  cases.push({ name: 'missing-line', ok: !verifyPreRead(spec, 'file src/input.txt 14 ' + 'a'.repeat(64), ['src/input.txt', 'payload.bin']).ok })
  cases.push({
    name: 'bad-sha',
    ok: !verifyPreRead(spec, good.replace(sha256Hex(Buffer.from('canary-A-HEAD\n')), 'b'.repeat(64)), ['src/input.txt']).ok,
  })
  cases.push({
    name: 'bad-size',
    ok: !verifyPreRead(spec, good.replace('file src/input.txt 14 ', 'file src/input.txt 15 '), ['src/input.txt']).ok,
  })
  return { ok: cases.every((c) => c.ok), cases }
}

/**
 * oracle 自红对照：在临时目录植入典型差异，断言 reconcileTree 会红。
 * 返回 { ok, cases }；ok=false 表示判定器本身不合格，禁止拿它去判产品。
 */
export function selfRedCheck(tmpBase) {
  const base = join(tmpBase, `oracle-selfred-${process.pid}`)
  const src = join(base, 'src')
  /** @type {Array<{name:string, ok:boolean, detail:string}>} */
  const cases = []
  const expectSpec = {
    'a.txt': { type: 'file', content: 'A-original\n', mode: 0o644 },
    'dir/b.txt': { type: 'file', content: 'B-original\n', mode: 0o644 },
    'dir': { type: 'dir', mode: 0o755 },
    'lnk': { type: 'symlink', linkTarget: 'a.txt' },
    'bin/x.sh': { type: 'file', content: '#!/bin/sh\necho x\n', mode: 0o755 },
  }

  // 干净树必须绿（正对照，防止 oracle 永远红）
  materializeTree(src, expectSpec)
  let r = reconcileTree(src, expectSpec)
  cases.push({ name: 'clean-green', ok: r.ok, detail: r.ok ? 'ok' : JSON.stringify(r.mismatches) })

  // 1) 内容 stale：同名文件改字节
  materializeTree(src, expectSpec)
  writeFileSync(join(src, 'a.txt'), 'A-DIRTY-B\n')
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'stale-bytes', ok: !r.ok && r.mismatches.some((m) => m.path === 'a.txt' && m.reason === 'bytes'), detail: JSON.stringify(r.mismatches) })

  // 2) missing：删掉 tracked 文件
  materializeTree(src, expectSpec)
  rmSync(join(src, 'dir/b.txt'))
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'missing', ok: !r.ok && r.mismatches.some((m) => m.path === 'dir/b.txt' && m.reason === 'missing'), detail: JSON.stringify(r.mismatches) })

  // 3) ghost：多出文件
  materializeTree(src, expectSpec)
  writeFileSync(join(src, 'ghost.txt'), 'should not be here\n')
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'ghost', ok: !r.ok && r.mismatches.some((m) => m.path === 'ghost.txt' && m.reason === 'ghost'), detail: JSON.stringify(r.mismatches) })

  // 4) 类型转换：文件变目录
  materializeTree(src, expectSpec)
  rmSync(join(src, 'a.txt'))
  mkdirSync(join(src, 'a.txt'))
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'type', ok: !r.ok && r.mismatches.some((m) => m.path === 'a.txt' && m.reason === 'type'), detail: JSON.stringify(r.mismatches) })

  // 5) mode：执行位丢失
  materializeTree(src, expectSpec)
  chmodSync(join(src, 'bin/x.sh'), 0o644)
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'mode', ok: !r.ok && r.mismatches.some((m) => m.path === 'bin/x.sh' && m.reason === 'mode'), detail: JSON.stringify(r.mismatches) })

  // 6) 链接目标变化
  materializeTree(src, expectSpec)
  rmSync(join(src, 'lnk'))
  symlinkSync('dir/b.txt', join(src, 'lnk'))
  r = reconcileTree(src, expectSpec)
  cases.push({ name: 'linkTarget', ok: !r.ok && r.mismatches.some((m) => m.path === 'lnk' && m.reason === 'linkTarget'), detail: JSON.stringify(r.mismatches) })

  // 7) 同长度改内容（S09）：长度相同、bytes 不同
  materializeTree(src, expectSpec)
  writeFileSync(join(src, 'a.txt'), 'A-XXXXXX-B\n') // 与 'A-original\n' 同长？不等长也要有；单独构造
  const sameLen = Buffer.alloc(11, 0x41)
  const sameLenMut = Buffer.from(sameLen)
  sameLenMut[5] = 0x42
  const sameLenSpec = { 'same.bin': { type: 'file', content: sameLen, mode: 0o644 } }
  materializeTree(src, sameLenSpec)
  writeFileSync(join(src, 'same.bin'), sameLenMut)
  r = reconcileTree(src, sameLenSpec)
  cases.push({
    name: 'same-size-different-bytes',
    ok: !r.ok && r.mismatches.some((m) => m.path === 'same.bin' && m.reason === 'bytes'),
    detail: JSON.stringify(r.mismatches),
  })

  rmSync(base, { recursive: true, force: true })
  const ok = cases.every((c) => c.ok)
  return { ok, cases, base }
}
