// manager/src/lib/http-response-parser.ts —— 解析一条通过隧道（#54）拿到的原始 HTTP/1.1
// 响应字节流。
//
// 【为什么需要这个】隧道协议（`relay-protocol.ts`）搬运的是原始字节，不是"一个 HTTP
// 响应对象"——runner 那头真正的目标是它自己的 axum 服务器，manager 通过隧道拿到的就是
// 这台服务器原封不动吐出来的 HTTP/1.1 报文（状态行 + 头部 + body），跟直接拿浏览器连一台
// 真实 HTTP 服务器收到的字节完全一样，只是传输路径换成了隧道，不是走真实 TCP。
//
// 【为什么不直接把隧道字节接到 `http.request` 的自定义 socket 上，让 Node 自己的 HTTP
// 解析器去处理】认真考虑过——理论上更省事。但 `http.Agent`/`http.ClientRequest` 内部有
// 多处直接调用 `net.Socket` 专有的方法（`setNoDelay`/`setKeepAlive`/读 `remoteAddress`
// 等，具体调用点随 Node 版本变化），一个只是"看起来像 socket"但不是真 `net.Socket` 实例
// 的自定义 Duplex，很容易在 Node 内部实现细节变化、或者触发某条我们没预料到的代码路径时
// 悄悄坏掉——这类坏法通常没有清晰的报错，只是某个边界场景下行为不对，排查成本很高。这里
// 自己写解析器，代码量不小，但复杂度是我们自己完全掌控、能写穷举测试覆盖的，风险边界
// 更清楚。
//
// 【范围】只覆盖 runner 侧 `crates/forge-runner/src/api/logs.rs` 实际会产出的两种响应
// 形状：`Transfer-Encoding: chunked`（axum 对没有预先知道长度的流式 body——SSE 和
// `?raw=1` 走 `ReaderStream` 都是这种——默认套的编码）、`Content-Length: N`（万一 axum
// 未来某个响应真的能算出确定长度）。**不支持** `Transfer-Encoding` 之外的编码
// （`gzip`/`deflate` 等内容编码——这条链路上我们自己的服务器不会用，不是遗漏）、多个
// `Transfer-Encoding` 叠加、trailer 头部里的具体字段（trailer 部分整体读掉丢弃，不解析
// 内容——目前没有消费方需要它）。没有 `Content-Length` 也没有 `chunked` 时按"读到连接
// 关闭为止"处理（HTTP/1.0 语义遗留，标准允许），不是当成错误。

export class HttpResponseParseError extends Error {}

export interface ParsedHttpResponse {
  statusCode: number
  statusText: string
  headers: Map<string, string> // 全部小写 key；重复头部后者覆盖前者（Set-Cookie 这类需要保留多值的头部这条链路不会出现）
  body: AsyncGenerator<Buffer>
}

/** 从一个"字节按到达顺序逐块产出"的异步生成器里做增量解析用的最小缓冲区——跟
 * `crates/forge-runner/src/relay/proxy.rs::read_proxy_request` 面对的是同一类问题
 * （"先读到某个边界为止，之后原样透传剩下的字节，不能丢、不能重复"），这里是 TS 版本。 */
class ByteBuffer {
  private chunks: Buffer[] = []
  private sourceDone = false

  constructor(private readonly source: AsyncGenerator<Buffer>) {}

  private buffered(): Buffer {
    if (this.chunks.length !== 1) {
      const merged = Buffer.concat(this.chunks)
      this.chunks = [merged]
    }
    return this.chunks[0] ?? Buffer.alloc(0)
  }

  private async pull(): Promise<boolean> {
    if (this.sourceDone) return false
    const { value, done } = await this.source.next()
    if (done) {
      this.sourceDone = true
      return false
    }
    this.chunks.push(value)
    return true
  }

  /** 读到 `needle` 第一次出现为止，返回 `needle` 之前的部分（不含 `needle` 本身）；
   * needle 之后的剩余字节留在缓冲区里，供后续调用继续读。流在找到之前就结束了返回
   * `null`——调用方按"响应在这里被截断"处理，不是当成"没有更多内容"。 */
  async readUntil(needle: Buffer): Promise<Buffer | null> {
    for (;;) {
      const buf = this.buffered()
      const idx = buf.indexOf(needle)
      if (idx !== -1) {
        const before = buf.subarray(0, idx)
        this.chunks = [buf.subarray(idx + needle.length)]
        return before
      }
      if (!(await this.pull())) return null
    }
  }

  /** 精确读出 `n` 个字节，不够就继续从 source 拉，流提前结束了返回 `null`。 */
  async readExact(n: number): Promise<Buffer | null> {
    for (;;) {
      const buf = this.buffered()
      if (buf.length >= n) {
        this.chunks = [buf.subarray(n)]
        return buf.subarray(0, n)
      }
      if (!(await this.pull())) return null
    }
  }

  /** 缓冲区里剩下的字节（如果有）+ source 剩余部分，原样透传——body 是
   * content-length/close-delimited 框架时用这个，不需要再逐块解析。 */
  async *drainRest(): AsyncGenerator<Buffer> {
    const leftover = this.buffered()
    this.chunks = []
    if (leftover.length > 0) yield leftover
    for await (const chunk of this.source) yield chunk
  }
}

const CRLF = Buffer.from('\r\n')
const DOUBLE_CRLF = Buffer.from('\r\n\r\n')

function parseStatusLine(line: string): { statusCode: number; statusText: string } {
  // "HTTP/1.1 200 OK" —— 只取协议版本之后的状态码 + 原因短语，版本号本身这条链路不需要。
  const match = /^HTTP\/1\.[01]\s+(\d{3})\s*(.*)$/.exec(line)
  if (!match) {
    throw new HttpResponseParseError(`不是合法的 HTTP 状态行: ${JSON.stringify(line)}`)
  }
  return { statusCode: Number(match[1]), statusText: match[2] ?? '' }
}

function parseHeaderLines(lines: string[]): Map<string, string> {
  const headers = new Map<string, string>()
  for (const line of lines) {
    const idx = line.indexOf(':')
    if (idx === -1) {
      throw new HttpResponseParseError(`头部行缺少冒号: ${JSON.stringify(line)}`)
    }
    const key = line.slice(0, idx).trim().toLowerCase()
    const value = line.slice(idx + 1).trim()
    headers.set(key, value) // 后者覆盖前者，见类型定义注释
  }
  return headers
}

/** 把 chunked 编码的 body 还原成真实内容字节——每个 chunk 是 `<十六进制长度>\r\n<数据>\r\n`，
 * 长度为 0 的 chunk 标志结束，后面可能跟着若干 trailer 头部行，整体读掉丢弃（不解析内容，
 * 见文件头"范围"一节）。 */
async function* decodeChunkedBody(buffer: ByteBuffer): AsyncGenerator<Buffer> {
  for (;;) {
    const sizeLine = await buffer.readUntil(CRLF)
    if (sizeLine === null) {
      throw new HttpResponseParseError('chunked body 在读到 chunk 长度之前就截断了')
    }
    // chunk-size 后面理论上可能跟 `;extension`（这条链路的对端不会发，不支持，遇到了直接
    // 报错而不是静默按完整行去 parseInt 出一个可能错误的数字）。
    const sizeText = sizeLine.toString('latin1').trim()
    if (!/^[0-9a-fA-F]+$/.test(sizeText)) {
      throw new HttpResponseParseError(`chunk 长度不是合法十六进制数: ${JSON.stringify(sizeText)}`)
    }
    const size = Number.parseInt(sizeText, 16)
    if (size === 0) {
      // 最后一个 chunk——后面是 trailer 头部（0 到多行），逐行读到空行为止，整体丢弃
      // 内容（这条链路的对端不会真的发 trailer，只是按 HTTP/1.1 规范正确地把它们从流里
      // 消费掉，不能只读一次 `readUntil(CRLF)` 就假设一定是空行——万一真的有 trailer 行，
      // 那样会漏读，跟 `crates/forge-runner/relay/proxy.rs` 里
      // `discard_headers_until_blank_line` 同一个"逐行读到空行"的写法）。
      //
      // ⚠️ **这个循环本身没有能真正区分"对/错"的测试**——试过 revert-then-confirm-fail
      // （临时改成只读一次），单测照样全绿：`buffer` 在这个函数返回之后不会被复用（每次
      // `parseHttpResponse` 调用都是一次性的新实例，调用方也不会在拿到 `body` 之后再碰
      // `buffer`），所以 trailer 到底精确消费了几个字节，在当前架构下**没有任何外部可观察
      // 的效果**——这是如实记录，不是想当然写"有测试覆盖"。保留循环是因为它是标准写法、
      // 成本几乎为零、如果将来这个解析器被改造成支持 keep-alive/连接复用，这里就会从
      // "不影响正确性的洁癖"变成"真正必要"，先写对比事后再补更省事。
      for (;;) {
        const trailerLine = await buffer.readUntil(CRLF)
        if (trailerLine === null) {
          throw new HttpResponseParseError('chunked body 的结尾 trailer 部分在读完之前就截断了')
        }
        if (trailerLine.length === 0) break
      }
      return
    }
    const data = await buffer.readExact(size)
    if (data === null) {
      throw new HttpResponseParseError(`chunked body 声明这个 chunk 有 ${size} 字节，但流在读完之前就截断了`)
    }
    yield data
    const trailingCrlf = await buffer.readExact(2)
    if (trailingCrlf === null || !trailingCrlf.equals(CRLF)) {
      throw new HttpResponseParseError('chunk 数据之后应该紧跟一个 CRLF，实际没有')
    }
  }
}

/**
 * 解析一条完整的 HTTP/1.1 响应：先读状态行 + 头部（`readHead` 阶段，缓冲到内存——头部
 * 天然很小，不是流式处理的必要对象），再根据头部决定 body 怎么读（`chunked`/
 * `content-length`/连接关闭为止），body 部分是真正流式的，不会整体缓冲进内存（日志/
 * 产物都可能是几十 MB 甚至更大）。
 */
export async function parseHttpResponse(source: AsyncGenerator<Buffer>): Promise<ParsedHttpResponse> {
  const buffer = new ByteBuffer(source)
  const head = await buffer.readUntil(DOUBLE_CRLF)
  if (head === null) {
    throw new HttpResponseParseError('响应在读完状态行+头部之前就截断了（连状态行都没有可能意味着隧道那头压根没有真实 HTTP 响应）')
  }
  const lines = head.toString('latin1').split('\r\n')
  const statusLine = lines[0]
  if (statusLine === undefined) {
    throw new HttpResponseParseError('响应缺少状态行')
  }
  const { statusCode, statusText } = parseStatusLine(statusLine)
  const headers = parseHeaderLines(lines.slice(1))

  const transferEncoding = headers.get('transfer-encoding')
  const contentLengthHeader = headers.get('content-length')

  let body: AsyncGenerator<Buffer>
  if (transferEncoding && transferEncoding.toLowerCase().includes('chunked')) {
    body = decodeChunkedBody(buffer)
  } else if (contentLengthHeader !== undefined) {
    const contentLength = Number.parseInt(contentLengthHeader, 10)
    if (!Number.isFinite(contentLength) || contentLength < 0) {
      throw new HttpResponseParseError(`Content-Length 不是合法非负整数: ${JSON.stringify(contentLengthHeader)}`)
    }
    body = readExactLengthBody(buffer, contentLength)
  } else {
    // 既没有 chunked 也没有 Content-Length——按"读到流结束为止"处理（HTTP/1.0 遗留语义，
    // 标准允许，不是错误响应）。
    body = buffer.drainRest()
  }

  return { statusCode, statusText, headers, body }
}

async function* readExactLengthBody(buffer: ByteBuffer, length: number): AsyncGenerator<Buffer> {
  let remaining = length
  // 分块产出而不是一次性 readExact(length)——避免把整个 body（可能几十 MB 的日志/产物）
  // 一次性攒进一个 Buffer 再整体 yield 一次，跟隧道那头 16KB 一块的分片纪律保持一致
  // （见 forge-runner `tunnel/stream.rs` 的分片粒度）。
  const CHUNK = 16 * 1024
  while (remaining > 0) {
    const take = Math.min(CHUNK, remaining)
    const data = await buffer.readExact(take)
    if (data === null) {
      throw new HttpResponseParseError(`Content-Length 声明 ${length} 字节，但流在读到第 ${length - remaining} 字节时就截断了`)
    }
    remaining -= take
    yield data
  }
}
