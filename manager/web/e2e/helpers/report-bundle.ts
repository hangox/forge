// manager/web/e2e/helpers/report-bundle.ts —— 造一份与 `forge report` **布局同构**的报告包
//
// 【为什么要手写 tar】manager 的 `report-store.ts::extractMetaJson` 把上传的包当 **tar** 流式
// 解析、找 `meta.json` 条目。所以"包里有没有那个字段"这件事，只能在**真的是一份 tar.gz** 的
// 输入上验——喂一段 JSON 加个 gzip 壳，解析器会安静地返回 null，用例反而测不到东西。
//
// 条目名与顺序照 `crates/forge-client/src/report/bundle.rs` 的 `append_file()` 调用序：
// `client.log` 在前、`meta.json` 在后、条目名就是根级 `meta.json`。
//
// 【自证】调用方应当在上传后**断言 manager 解出来的 `networkDiagnosis` 等于喂进去的字符串**
// （见 `client-reports-network-diagnosis*.spec.ts`）：手写的 tar 只要偏移量错一处，
// `extractMetaJson` 就解不出来、那条断言当场变红——**格式错了用例会响，而不是测了个寂寞
// 仍然全绿**。
//
// ⚠️ 这份布局知识现在有两处副本（这里，以及 `client-reports-network-diagnosis.spec.ts` 里的
// 内联版本——那份写在需求确认之前）。后续谁再动：优先把那边也换成 import 本模块，别复制第三份。

import { gzipSync } from 'node:zlib'

const TAR_BLOCK = 512

/** 写一个 ustar 头。字段偏移量与 `report-store.ts::tarEntryName/tarEntrySize` 读的一致
 * （name 0..100、size 124..136 八进制）。manager 侧不校验 checksum，但仍按规范算对——
 * 一份不合规的 tar 只会在别处（比如手工 `tar -xzf` 排查时）咬人。 */
function ustarHeader(name: string, size: number): Buffer {
  const h = Buffer.alloc(TAR_BLOCK)
  h.write(name, 0, 'utf8')
  h.write('0000644\0', 100, 'ascii')
  h.write('0000000\0', 108, 'ascii')
  h.write('0000000\0', 116, 'ascii')
  h.write(`${size.toString(8).padStart(11, '0')}\0`, 124, 'ascii')
  h.write(`${Math.floor(Date.now() / 1000).toString(8).padStart(11, '0')}\0`, 136, 'ascii')
  h.write('        ', 148, 'ascii') // 校验和字段先填空格再算
  h.write('0', 156, 'ascii') // typeflag：普通文件
  h.write('ustar\0', 257, 'ascii')
  h.write('00', 263, 'ascii')
  let sum = 0
  for (const b of h) sum += b
  h.write(`${sum.toString(8).padStart(6, '0')}\0 `, 148, 'ascii')
  return h
}

function tarEntry(name: string, content: Buffer): Buffer[] {
  const padded = Buffer.alloc(Math.ceil(content.length / TAR_BLOCK) * TAR_BLOCK)
  content.copy(padded)
  return [ustarHeader(name, content.length), padded]
}

/**
 * `gzip(tar(client.log, meta.json))`。
 *
 * `networkDiagnosis` 传 `null` = 模拟**更早版本的 CLI**（包里没有这个字段，不是空串）——
 * 这是"旧报告"那一档的真实成因。
 */
export function makeReportBundle(networkDiagnosis: string | null): Buffer {
  const meta: Record<string, unknown> = {
    // 客户端写的是 pretty JSON（bundle.rs 用 serde_json::to_vec_pretty）。
    invocations: [],
    in_progress: false,
    generated_at_ms: Date.now(),
  }
  if (networkDiagnosis !== null) meta.network_diagnosis = networkDiagnosis

  const parts = [
    ...tarEntry('client.log', Buffer.from('qa e2e client log\n', 'utf8')),
    ...tarEntry('meta.json', Buffer.from(JSON.stringify(meta, null, 2), 'utf8')),
  ]
  parts.push(Buffer.alloc(TAR_BLOCK * 2)) // 两个全零块 = 归档结束
  return gzipSync(Buffer.concat(parts))
}
