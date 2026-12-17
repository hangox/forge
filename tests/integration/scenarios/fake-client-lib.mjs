// forge-runner 入站 HTTP 面（client→runner，docs/runner/02）的最小假 client 脚手架。
//
// 目标：能发带 device_token/job_secret 的请求、能构造 changeset/full 要用的
// multipart+tar 二进制体、能独立核验落盘结果——不依赖任何 npm 包，跟
// e2e-fixture-build.mjs 一路的风格（标准 fetch + Buffer + node:crypto）。
//
// 【现状，2026-08-18 更新】`workspace-init`/`manifest/version`/`manifest`/
// `changeset` 四个同步端点已经上线（`aa4d9f2`），`auth/verify` 也已实现——
// `sync-edge-cases.mjs`/`sync-failure-cases.mjs` 已经用这份脚手架真实跑
// 通过完整场景（见 scratchpad 的"真实通过基线"记录）。仍未实现的是
// `reserve`/`full`/`git-*`/`workspaces/report`，涉及这些的核验函数
// （`verifyReservationOnDisk`/`verifyGitRefOnDisk`）形状已就绪但还没有
// 端点可以端到端跑通。
//
// 【接入形态】runner 的 7979 端口没有映射到宿主机（跟 manager 的 7878 不
// 一样），也不打算加映射——这不是遗漏，是刻意的：真实拓扑里 client 只通过
// data 网络碰 runner（docs/testing/05 §2.2），从宿主机开一个端口映射能让
// 脚本"打得通"，但打的不是真实路径，会在网络故障注入类场景里失真（比如
// 分区 data 网络时，走宿主机映射的脚本仍然连得上，测出来的就是假阳性）。
// 所以这份脚手架假定调用方是一个 `docker run --network <dataNet>` 起的
// 容器（`node:22-slim` 已经够用，不需要单独建镜像），已经用这个形态验证过
// 能连通：
//
//   docker run --rm --network "${COMPOSE_PROJECT_NAME}_data" node:22-slim \
//     node -e "fetch('http://runner-data:7979/healthz').then(r=>r.text()).then(console.log)"

import { createHash } from 'node:crypto'

/**
 * workspace 内某个相对路径在宿主机上的真实位置——`${root}/ws/${deviceId}/
 * ${project}/src/${relPath}`。**2026-08-18 reviewer 扫出来的坑，抽这个
 * 函数就是为了堵它**：这个模板之前在 `fake-client-verify.mjs`/
 * `sync-edge-cases.mjs`/`sync-failure-cases.mjs` 里被独立手写了 8 遍，
 * 8 处字面完全一致但没有共享来源。风险不是重复本身，是**这 8 处大多数是
 * "断言不存在"**（旧文件真的消失、被拒绝的内容没落盘）——如果以后加新
 * 场景时手写第 9 遍抄错一个字（比如 deviceId/project 顺序颠倒、忘了
 * `src/`），断言检查的会是一个本来就不存在任何东西的路径，"不存在"
 * 恰好符合预期，测试照样绿，没有任何东西会报警。抽成共享函数之后，
 * 这些调用点从"各自拼对"变成"要么全对要么全错"——全错会立刻被
 * happy path 那些"断言存在"的场景抓住（比如 `verifyKnownFilesOnDisk`），
 * 不会再悄悄放过。
 */
// 【2026-08-29 M7 刷新】身份维度：deviceId 退场（docs/design/16），workspace 键是
// (runnerId, projectId, workspaceTag)。HTTP 数据面 workspace_tag 为空时 shard 退化成
// project 名（manager lib/workspace-path.ts，runner sync/mod.rs 同款）——所以默认
// shard=project，与 fake-client（HTTP 直连 runner）路径逐段一致。
export function srcPathFor(runnerWorkspaceRoot, projectId, project, relPath, shard = project) {
  return `${runnerWorkspaceRoot}/ws/${projectId}/${project}/${shard}/src/${relPath}`
}

// ── 基础请求：bearer token（历史参数名 device_token）/ job_secret / rules_hash / testRunId ──
// `deviceToken` 参数名是 device 时代的历史遗留——它发的只是 `Authorization: Bearer <token>`，
// 现在 token 值一律是 project token（kind=project）。保留旧参数名是为了不一次性扰动
// 所有调用点；新增代码请用 `token`，两者等价。
export async function req(baseUrl, method, path, opts = {}) {
  const headers = { ...(opts.headers ?? {}) }
  if (opts.token ?? opts.deviceToken) headers.Authorization = `Bearer ${opts.token ?? opts.deviceToken}`
  if (opts.jobSecret) headers['X-Forge-Job-Secret'] = opts.jobSecret
  if (opts.rulesHash) headers['X-Forge-Rules-Hash'] = opts.rulesHash
  if (opts.testRunId) headers['X-Forge-Test-Run-Id'] = opts.testRunId
  if (opts.contentType) headers['Content-Type'] = opts.contentType
  return fetch(`${baseUrl}${path}`, { method, headers, body: opts.body })
}

// ── 最小 USTAR tar writer（够用：单层文件名 <100 字节，不做长文件名扩展，
//    changeset/full 的测试用例目前不需要）──────────────────────────────
function tarHeader(name, size, mode) {
  const buf = Buffer.alloc(512)
  buf.write(name, 0, 100, 'utf-8')
  buf.write(mode.toString(8).padStart(6, '0') + ' \0', 100, 8)
  buf.write('0000000 \0', 108, 8) // uid
  buf.write('0000000 \0', 116, 8) // gid
  buf.write(size.toString(8).padStart(11, '0') + ' ', 124, 12)
  buf.write(Math.floor(Date.now() / 1000).toString(8).padStart(11, '0') + ' ', 136, 12)
  buf.write('        ', 148, 8) // checksum 占位，算完再回填
  buf.write('0', 156, 1) // typeflag：0 = 普通文件
  buf.write('ustar\0', 257, 6)
  buf.write('00', 263, 2)
  let sum = 0
  for (const b of buf) sum += b
  buf.write(sum.toString(8).padStart(6, '0') + '\0 ', 148, 8)
  return buf
}

/**
 * files: [{ path, content: Buffer|string, mode?: number }] → 单个 tar Buffer
 * （含结尾两个 512 字节零块）。已经用系统 `tar -xvf` 反向验证过产出的格式合法
 * （见 2026-08-18 的自测记录，内容和嵌套路径都能正常解出来）。
 */
export function buildTar(files) {
  const chunks = []
  for (const f of files) {
    const content = Buffer.isBuffer(f.content) ? f.content : Buffer.from(f.content, 'utf-8')
    chunks.push(tarHeader(f.path, content.length, f.mode ?? 0o644))
    chunks.push(content)
    const pad = (512 - (content.length % 512)) % 512
    if (pad > 0) chunks.push(Buffer.alloc(pad))
  }
  chunks.push(Buffer.alloc(1024)) // 两个零块结尾
  return Buffer.concat(chunks)
}

// ── changeset 的 multipart/form-data（meta JSON part + files tar part）──
// 手写 multipart，不用任何库——协议见 docs/runner/02「POST .../changeset」。
//
// 【协议硬约束，不是实现细节，2026-08-18 reviewer 读 docs/runner/04:49-81
// 发现】runner 应用 changeset 时是 `archive.entries()?.zip(&meta.upserts)`
// ——**按位置直接配对，没有按路径查找的容错**。tar 里第 N 个条目，就必须是
// `meta.upserts[N]` 描述的那个文件，两者顺序不一致会导致 runner 把内容
// 写进错误的路径，且不一定会被 sha256 校验挡住（如果两个文件恰好一样大、
// 内容也恰好相同，或者错位后依然凑巧通过校验）——**不要直接调用这个
// 函数**，除非你能保证 `meta.upserts` 和 tar 内容来自同一个有序数组、
// 用同一次遍历生成。调用方应该用下面的 `buildChangesetRequest()`：它从
// 一个数组同时派生两者，结构上不可能顺序不一致。这个函数保留是因为
// `full`（全量 tar）端点不需要 meta.upserts，只要 tar 本身。
export function buildChangesetMultipart(meta, filesBuffer) {
  const boundary = `----forgeFakeClient${Date.now()}`
  const metaJson = Buffer.from(JSON.stringify(meta), 'utf-8')
  const parts = [
    Buffer.from(`--${boundary}\r\nContent-Disposition: form-data; name="meta"\r\nContent-Type: application/json\r\n\r\n`, 'utf-8'),
    metaJson,
    Buffer.from(`\r\n--${boundary}\r\nContent-Disposition: form-data; name="files"\r\nContent-Type: application/x-tar\r\n\r\n`, 'utf-8'),
    filesBuffer,
    Buffer.from(`\r\n--${boundary}--\r\n`, 'utf-8'),
  ]
  return { body: Buffer.concat(parts), contentType: `multipart/form-data; boundary=${boundary}` }
}

/**
 * changeset 请求的唯一推荐构造入口——从**同一个** `upserts` 数组同时派生
 * tar 字节序列和 `meta.upserts`，两者的顺序因此结构上不可能不一致（不是
 * "调用方自己保证顺序对齐"，是"根本没有第二处需要对齐的地方"）。
 *
 * @param {number} baseVersion
 * @param {Array<{path: string, content: Buffer|string, mode?: number, mtimeMs?: number}>} upserts
 * @param {string[]} [deletes]
 */
export function buildChangesetRequest(baseVersion, upserts, deletes = []) {
  const tarFiles = upserts.map((u) => ({ path: u.path, content: u.content, mode: u.mode ?? 0o644 }))
  const filesBuffer = buildTar(tarFiles) // 同一次 .map() 产生的数组，下面 meta.upserts 用同一个 upserts 再 map 一次——
                                          // 两次 map 的输入是同一个 `upserts` 引用，遍历顺序在 JS 里对普通数组是
                                          // 语言保证的（Array.prototype.map 严格按索引升序），不依赖任何约定俗成。
  const meta = {
    baseVersion,
    upserts: upserts.map((u) => {
      const content = Buffer.isBuffer(u.content) ? u.content : Buffer.from(u.content, 'utf-8')
      return { path: u.path, mtimeMs: u.mtimeMs ?? Date.now(), size: content.length, mode: u.mode ?? 0o644, sha256: sha256(content) }
    }),
    deletes,
  }
  return buildChangesetMultipart(meta, filesBuffer)
}

/**
 * `workspace-init`/`X-Forge-Rules-Hash` 要用的 syncRulesHash——算法最初不是
 * 从文档来的（文档三份设计稿原来只写了"sha256(规范化后的规则 JSON)"，没给
 * 精确算法），是 2026-08-18 直接读 runner 侧 `compute_rules_hash()` 的
 * 实现、用真实请求交叉验证过之后回填进文档的（`docs/client/03`，`922ca02`）。
 * 现在文档是权威定义：`exclude` 数组按 **UTF-8 字节序**排序、序列化成
 * `{"exclude": [...]}` 这个包装对象（不是裸数组）、无多余空白的紧凑 JSON、
 * 取 sha256、加 `sha256:` 前缀。
 *
 * 【排序这一步的坑，2026-08-18 reviewer 指出、已修】JS 的默认 `Array.
 * prototype.sort()` 是 **UTF-16 码元序**，不是 UTF-8 字节序——两者对 ASCII
 * 输入结果相同，但对补充平面字符（比如 emoji）顺序可能相反（代理对
 * `U+D800-DFFF` 在 UTF-16 序里小于 BMP 高位区 `U+E000-FFFF`，导致部分
 * 补充平面字符在 UTF-16 序里排到本该在它后面的 BMP 字符前面）。文档现在
 * 明确写了"编码成 UTF-8 字节数组逐字节比较，不是调用默认字符串比较函数
 * 再假设它等价"——所以这里不用 `sort()` 默认比较器，显式按 UTF-8 字节
 * 比较。**这条改动对当前所有 ASCII 输入的行为没有任何变化**（已用改动
 * 前后对照验证过，见自测记录），只是补上了对非 ASCII 输入本该有的正确性，
 * 属于"改完之后现有测试行为完全不变，才是这类改动该有的验收标准"那一类。
 *
 * 【键序前瞻，还不影响当前实现】`canonical` 现在只有 `exclude` 一个键，
 * 谈不上键序问题；文档已经点出将来加第二个键时 `serde_json`（按键名序）
 * 和 `JSON.stringify`（按插入序）会分叉，到那时这里要显式定序，不能再靠
 * `JSON.stringify` 的默认行为——先记在这里，现在不用改。
 */
export function computeRulesHash(exclude) {
  const sorted = [...exclude].sort((a, b) => Buffer.compare(Buffer.from(a, 'utf8'), Buffer.from(b, 'utf8')))
  const canonical = JSON.stringify({ exclude: sorted })
  const hex = sha256(Buffer.from(canonical, 'utf-8'))
  return `sha256:${hex}`
}

// ── sha256：用于"独立核验"——不信 runner 响应体里的字段，自己对上传/下载
//    的字节重新算一遍，跟今天全部教训的核心原则一致（服务端说"收到了"和
//    数据真的落对地方，是两件事）。────────────────────────────────────
export function sha256(buf) {
  return createHash('sha256').update(buf).digest('hex')
}
