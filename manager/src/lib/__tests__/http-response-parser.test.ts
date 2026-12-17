// manager/src/lib/__tests__/http-response-parser.test.ts
import { describe, expect, test } from 'vitest'
import { HttpResponseParseError, parseHttpResponse } from '../http-response-parser.ts'

/** 把一整段原始字节切成很小的块（默认 3 字节）逐个产出——故意切得比任何一个协议 token
 * （状态行、头部行、chunk-size 行、CRLF 本身）都短，专门用来压测"结构边界恰好落在两个
 * 网络分片之间"这类场景，跟 forge-runner 侧那条"缓冲区里的字节不能因为换读取端而丢失"的
 * 测试同一个用意——如果解析器只在"一次性拿到完整一行"时才work，这里会第一时间抓到。 */
async function* toTinyChunks(buf: Buffer, chunkSize = 3): AsyncGenerator<Buffer> {
  for (let i = 0; i < buf.length; i += chunkSize) {
    yield buf.subarray(i, i + chunkSize)
  }
}

async function collect(gen: AsyncGenerator<Buffer>): Promise<Buffer> {
  const parts: Buffer[] = []
  for await (const chunk of gen) parts.push(chunk)
  return Buffer.concat(parts)
}

describe('parseHttpResponse', () => {
  test('Content-Length 框架的 body，即使按 3 字节一片喂进来也能正确还原', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 11\r\n\r\nhello world')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect(res.statusCode).toBe(200)
    expect(res.statusText).toBe('OK')
    expect(res.headers.get('content-type')).toBe('text/plain')
    expect((await collect(res.body)).toString()).toBe('hello world')
  })

  test('Transfer-Encoding: chunked 的 body 能正确解码出原始内容（多个 chunk + 结尾空 trailer）', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect(res.statusCode).toBe(200)
    expect((await collect(res.body)).toString()).toBe('hello world')
  })

  test('chunked body 的 trailer 部分真的带了头部行时，解析不会抛错/挂起（body 内容本身不受 trailer 精确消费与否影响）', async () => {
    // 【诚实说明】这条测试**不能**区分"trailer 只读一行就返回"和"逐行读到空行为止"这两种
    // 实现——试过 revert-then-confirm-fail，改成只读一行，这条测试照样通过（`body` 的
    // 内容在读到 trailer 之前就已经产出完了，`buffer` 在这次调用结束后也不会被复用，
    // trailer 精确消费与否没有任何外部可观察效果，见 `decodeChunkedBody` 实现里的同一条
    // 说明）。这条测试真正验证的是"body 内容不受影响" + "不会抛错/不会挂起"这两件事，
    // 不是在验证 trailer 循环本身的正确性——没有强行造一个假测试去掩盖这一点。
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Trailer: ignored\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect((await collect(res.body)).toString()).toBe('abc')
  })

  test('既没有 Content-Length 也没有 chunked 时按"读到流结束为止"处理，不是错误', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: hello\n\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect((await collect(res.body)).toString()).toBe('data: hello\n\n')
  })

  test('头部名大小写不敏感——读出来统一是小写 key', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Forge-Job-Secret: xyz\r\nContent-Length: 0\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect(res.headers.get('content-type')).toBe('text/plain')
    expect(res.headers.get('x-forge-job-secret')).toBe('xyz')
  })

  test('状态行不合法时抛 HttpResponseParseError', async () => {
    const raw = Buffer.from('NOT A STATUS LINE\r\n\r\n')
    await expect(parseHttpResponse(toTinyChunks(raw))).rejects.toThrow(HttpResponseParseError)
  })

  test('头部行缺少冒号时抛 HttpResponseParseError', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nThisHasNoColon\r\n\r\n')
    await expect(parseHttpResponse(toTinyChunks(raw))).rejects.toThrow(HttpResponseParseError)
  })

  test('响应在读完状态行+头部之前就截断时抛 HttpResponseParseError（不是挂起或返回半截结果）', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n') // 没有结尾空行
    await expect(parseHttpResponse(toTinyChunks(raw))).rejects.toThrow(HttpResponseParseError)
  })

  test('Content-Length 声明的字节数比实际拿到的多时，读 body 会抛错（不是无限等待）', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nonly a few bytes')
    const res = await parseHttpResponse(toTinyChunks(raw))
    await expect(collect(res.body)).rejects.toThrow(HttpResponseParseError)
  })

  test('chunk-size 不是合法十六进制时抛 HttpResponseParseError', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZZ\r\nabc\r\n0\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    await expect(collect(res.body)).rejects.toThrow(HttpResponseParseError)
  })

  test('chunk 数据后面没有紧跟 CRLF 时抛 HttpResponseParseError（协议格式不对，不是静默容忍）', async () => {
    const raw = Buffer.from('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX0\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    await expect(collect(res.body)).rejects.toThrow(HttpResponseParseError)
  })

  test('204/304 这类没有 body 的状态码，Content-Length: 0 时 body 是空的', async () => {
    const raw = Buffer.from('HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n')
    const res = await parseHttpResponse(toTinyChunks(raw))
    expect(res.statusCode).toBe(204)
    expect((await collect(res.body)).length).toBe(0)
  })

  test('大块 body（几十 KB）用真实的 16KB 分片大小也能正确还原，不是只在极端小分片下工作', async () => {
    const bodyContent = Buffer.alloc(40_000, 'x')
    const raw = Buffer.concat([Buffer.from(`HTTP/1.1 200 OK\r\nContent-Length: ${bodyContent.length}\r\n\r\n`), bodyContent])
    const res = await parseHttpResponse(toTinyChunks(raw, 16 * 1024))
    const collected = await collect(res.body)
    expect(collected.length).toBe(bodyContent.length)
    expect(collected.equals(bodyContent)).toBe(true)
  })
})
