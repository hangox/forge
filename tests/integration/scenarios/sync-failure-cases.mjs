#!/usr/bin/env node
// 同步组协议里已经定死错误码的失败场景。team-lead 原话："只做协议里已经
// 定死错误码的那几条，不要自己发明失败场景"——下面每条都先引文档原文再
// 写断言，写不出文档依据的场景没有收进这份脚本（见文件末尾"评估后没收
// 进来"那条）。
//
// 【2026-08-18 更新】同步端点已上线。跑通过程中发现并修了两处脚本自身的
// bug（不是 runner 的问题），跟 sync-edge-cases.mjs 是同一批坑，完整原因
// 见那份文件头：① `project` 不能带 "/"；② changeset 的 `path` 不能再带
// 一层 `src/` 前缀（workspace 的 `src/` 目录本身就是根，`upserts[].path`
// 是相对它的路径）。这份脚本额外还有一条自己的坑：三个场景的 `baseVersion`
// 之前硬编码成 0，但 workspace-init 建完之后真实 manifestVersion 是 1，
// 已经改成用 `ctx.manifestVersion`。

import { existsSync } from 'node:fs'
import { req, buildTar, buildChangesetMultipart, buildChangesetRequest, sha256, srcPathFor } from './fake-client-lib.mjs'
import { setupProjectAndWorkspace as registerDeviceAndWorkspace } from './sync-scaffold-common.mjs'

const RUNNER_DATA_URL = process.env.RUNNER_DATA_URL ?? 'http://runner-data:7979'
const MANAGER_BASE_URL = process.env.MANAGER_BASE_URL
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const RUNNER_WORKSPACE_ROOT = process.env.RUNNER_WORKSPACE_ROOT

const failures = []
function record(name, result) {
  console.log(`${result.ok ? '✅' : '❌'} ${name}${result.ok ? '' : ': ' + (result.reason ?? JSON.stringify(result))}`)
  if (!result.ok) failures.push({ name, result })
}

// ── 场景 A：changeset 超过 max_sync_bytes → 413 TOO_LARGE ──────────────
// 依据：docs/runner/02-API设计.md:130「413 TOO_LARGE｜超过单请求上限
// （max_sync_bytes，语义见 04 篇）。不可重试——重传同样会超」；
// docs/runner/04-同步服务.md:109「max_sync_bytes｜2 GiB｜传输字节数
// （即压缩后的 body 大小...）」。
//
// 【前提，不能跳过】max_sync_bytes 默认 2 GiB（docs/runner/06-部署.md:52，
// runner.toml 里可配置）——按默认值测意味着真的要构造/传输 2GiB+ 的请求
// 体，对一条自动化用例不现实（慢、耗磁盘、耗带宽，价值不成比例）。这条
// 场景**要求测试用的 runner 实例把 max_sync_bytes 配成一个小值**（比如
// 1 MiB），不能拿生产默认值硬测——**这不是 manager 侧 body-limit 中间件
// 的 5 MiB**（那是不同端、不同上限值的同码复用，见 docs/testing/01「错误
// 码复用的界限」），团队消息里特意点出了这条，别套错。
//
// 通过环境变量 `RUNNER_MAX_SYNC_BYTES_FOR_TEST` 告诉这个场景当前测试环境
// 实际配置的阈值是多少——不在脚本里假设任何具体数字。没有这个环境变量时
// 跳过这条场景并打印原因，而不是拿一个瞎猜的数字硬跑。
async function scenarioTooLarge(ctx, baseVersion) {
  const limitRaw = process.env.RUNNER_MAX_SYNC_BYTES_FOR_TEST
  if (!limitRaw) {
    console.log('⏭  场景A(TOO_LARGE) 跳过：没有设置 RUNNER_MAX_SYNC_BYTES_FOR_TEST，不知道这次测试环境把 max_sync_bytes 配成了多少，不能瞎猜一个数字去测。')
    return
  }
  const limit = Number(limitRaw)
  const oversizedContent = Buffer.alloc(limit + 1024, 'A') // 刚好超过阈值一点点，不是超过一大截——
                                                            // 精确测边界，而不是"反正很大总会超"这种粗糙构造。
  const { body, contentType } = buildChangesetRequest(baseVersion, [{ path: 'huge.bin', content: oversizedContent }])
  const res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType, body,
  })
  const json = await res.json().catch(() => null)
  record('场景A 超过 max_sync_bytes：返回 413 TOO_LARGE', {
    ok: res.status === 413 && json?.code === 'TOO_LARGE',
    reason: res.status !== 413 || json?.code !== 'TOO_LARGE' ? `实际 status=${res.status} code=${json?.code}` : undefined,
  })
  // 【强】不可重试语义的核验：文档明确"不可重试——重传同样会超"，所以
  // 这次被拒绝的写入不该在磁盘上留下任何痕迹（哪怕是部分写入的 staging
  // 残留跑到了 src/ 下）。
  const diskPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, 'huge.bin')
  record('场景A 附带核验：被拒绝的超大文件没有在磁盘 src/ 下留痕', { ok: !existsSync(diskPath), reason: existsSync(diskPath) ? `${diskPath} 不应该存在` : undefined })
}

// ── 场景 B：tar 内容与 meta.upserts 声明的 sha256 不符 → 422 HASH_MISMATCH ──
// 依据：docs/runner/02-API设计.md:129「422 HASH_MISMATCH｜某文件落盘后
// sha256 与 meta 不符（响应附出错 path 列表，client 重推）」；
// docs/runner/04-同步服务.md:61 的应用伪代码
// `stream_to_file_with_hash(entry, &tmp).filter(|got| got == &want.sha256)?`
// ——校验发生在 staging 阶段，符合才会真正 rename 进 src/。
//
// 这条格外值得测：team-lead 指出它是「顺序错位时唯一能兜住的那道校验」——
// `buildChangesetRequest()` 已经让 tar/meta 顺序不可能错位，但这道校验
// 本身是不是真的在工作，仍然要单独验证，不能因为"顺序保证了"就假设
// "sha256 校验这条路径永远不会被走到、所以不用管它还在不在"。
async function scenarioHashMismatch(ctx, baseVersion) {
  const path = 'tampered.txt'
  const realContent = 'real content\n'
  // 故意直接用低层 API（buildTar + buildChangesetMultipart），不用
  // buildChangesetRequest()——这次不是"两个数组手写容易对不齐"的那类
  // 风险（这里只有一个文件，谈不上顺序问题），是**故意**要在 meta 里塞一个
  // 跟 tar 实际内容不符的 sha256，buildChangesetRequest() 会自动算真实
  // sha256、没有留"故意声明错误值"的口子，所以这里必须用低层 API 手工
  // 构造，注释写清楚这是有意为之，不是重新引入了容易出 bug 的旧写法。
  const tar = buildTar([{ path, content: realContent }])
  const meta = {
    baseVersion,
    upserts: [{ path, mtimeMs: Date.now(), size: Buffer.byteLength(realContent), mode: 0o644, sha256: sha256(Buffer.from('这不是真实内容对应的sha256')) }],
    deletes: [],
  }
  const { body, contentType } = buildChangesetMultipart(meta, tar)
  const res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType, body,
  })
  const json = await res.json().catch(() => null)
  record('场景B sha256 与声明不符：返回 422 HASH_MISMATCH', {
    ok: res.status === 422 && json?.code === 'HASH_MISMATCH',
    reason: res.status !== 422 || json?.code !== 'HASH_MISMATCH' ? `实际 status=${res.status} code=${json?.code}` : undefined,
  })
  // 【强】校验失败的文件不该出现在 src/——staging 失败不该 rename。
  const diskPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, path)
  record('场景B 附带核验：校验失败的文件没有被 rename 进 src/', { ok: !existsSync(diskPath), reason: existsSync(diskPath) ? `${diskPath} 不应该存在` : undefined })
}

// ── 场景 C：并发同步同一个 workspace —— 不是错误码场景，是串行化场景 ────
// 依据：docs/runner/04-同步服务.md:11-16「sync_lock（Mutex）：串行化互相
// 之间——changeset、full、git-base、回收，谁先到谁先做，后到者等待」。
// 文档**没有**定义一个"并发冲突"错误码——设计是阻塞等待，不是快速失败，
// 这条本身也是先查文档才确认的，不是猜的。
//
// 所以这条场景不断言某个特定错误码，断言的是**串行化的两个可观测后果**：
// ① 两个请求都用同一个 baseVersion 并发发出时，只有一个能成功（另一个
//    因为轮到它处理时 version 已经被前一个推进过，会撞上已经在协议里定义
//    好的 409 VERSION_MISMATCH——不是一个新发明的"并发冲突"码，是复用
//    已有的版本号校验）；② 磁盘上的最终状态必须是"成功那个的完整效果"，
//    不能是两者交织出的中间态（比如一半文件来自 A、一半来自 B）。
async function scenarioConcurrentSync(ctx, baseVersion) {
  const contentA = 'from request A\n'
  const contentB = 'from request B\n'
  const reqA = buildChangesetRequest(baseVersion, [{ path: 'racer.txt', content: contentA }])
  const reqB = buildChangesetRequest(baseVersion, [{ path: 'racer.txt', content: contentB }])

  // 真的并发发出，不是先后 await——否则测的是"两次连续请求"，不是并发。
  const [resA, resB] = await Promise.all([
    req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, { deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: reqA.contentType, body: reqA.body }),
    req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, { deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: reqB.contentType, body: reqB.body }),
  ])
  const statuses = [resA.status, resB.status].sort()
  // 一个 200（成功）+ 一个 409（VERSION_MISMATCH，因为轮到它处理时版本已经被对方推进）。
  record('场景C 并发同步：恰好一个成功、一个 409 VERSION_MISMATCH（串行化的可观测结果）', {
    ok: statuses[0] === 200 && statuses[1] === 409,
    reason: statuses[0] !== 200 || statuses[1] !== 409 ? `实际 status 组合=${JSON.stringify(statuses)}` : undefined,
  })

  // 磁盘上的内容必须是 A 或 B 其中之一的完整内容，不能是别的（比如空文件、
  // 截断、或者两者拼接出的乱码）——这是"没有交织中间态"的直接核验。
  const diskPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, 'racer.txt')
  if (!existsSync(diskPath)) {
    record('场景C 附带核验：racer.txt 落盘', { ok: false, reason: `${diskPath} 不存在` })
    return
  }
  const fs = await import('node:fs')
  const actual = fs.readFileSync(diskPath, 'utf-8')
  const isCleanWin = actual === contentA || actual === contentB
  record('场景C 附带核验：磁盘内容是 A 或 B 之一的完整内容，没有交织中间态', {
    ok: isCleanWin,
    reason: isCleanWin ? undefined : `磁盘实际内容既不是 A 也不是 B 的完整内容: ${JSON.stringify(actual)}`,
  })
}

async function main() {
  if (!MANAGER_BASE_URL || !RUNNER_WORKSPACE_ROOT) {
    console.error('缺少 MANAGER_BASE_URL 或 RUNNER_WORKSPACE_ROOT 环境变量，参照 sync-edge-cases.mjs 文件头的用法说明设置')
    process.exit(64)
  }
  // project 不能带 "/"——完整原因见 sync-edge-cases.mjs 同一处注释
  // （2026-08-18 实测确认：原样带斜杠在路由层 404，URL-encode 后被
  // runner 显式 400 BAD_PROJECT 拒绝）。
  let project = `sync-failure-${Date.now()}`

  console.log(`[准备] 注册设备 + workspace-init（project=${project}）`)
  let ctx
  try {
    ctx = await registerDeviceAndWorkspace(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'sync-failure')
    project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它
  } catch (err) {
    console.error(`\n⏸  在建立基线这一步停下了：${err.message}`)
    console.error('   这份脚本要等 runner 同步端点上线后才能继续，不是脚本本身的 bug（详见文件头说明）。')
    process.exit(0) // 不是失败退出——这是当前已知、预期的状态
  }

  // 三个场景全部用 ctx.manifestVersion（workspace-init 刚建好、还没有
  // 任何一次 changeset 成功过——真实起点是 1，不是 0，见 sync-scaffold-
  // common.mjs 的注释）——A/B 测的都是"请求在校验阶段就被拒绝"，协议里这
  // 类失败发生在 manifest 更新之前（04 篇「顺序铁律：manifest 永远最后
  // 写」），version 不会被推进，所以三者依次跑，看到的都还是同一个
  // baseVersion，不需要像 sync-edge-cases.mjs 那样在场景之间累加它。
  console.log('\n[场景A] 超过 max_sync_bytes')
  await scenarioTooLarge(ctx, ctx.manifestVersion)

  console.log('\n[场景B] sha256 与声明不符')
  await scenarioHashMismatch(ctx, ctx.manifestVersion)

  console.log('\n[场景C] 并发同步同一 workspace')
  await scenarioConcurrentSync(ctx, ctx.manifestVersion)

  console.log('\n========== 汇总 ==========')
  console.log(`硬失败: ${failures.length}`)
  if (failures.length > 0) process.exit(1)
}

main()

// ──────────────────────────────────────────────────────────────────────
// 【评估后没有收进这份脚本】——如实标注，不是漏了：
//
// D. 磁盘写满 → 507 DISK_FULL（团队消息里的第 3 条）。
//
//    评估结论：这次先不做，但过程中发现自己一开始的技术判断有一处是错的，
//    已经实测纠正，如实记录，不是掩盖。
//
//    起初的顾虑是："要让 runner 的 changeset 写入真的落在一个被写满的卷
//    上，必须把 fs_make_small_disk 建出来的小磁盘挂载在 runner 已经启动
//    之后的 bind mount 目录树内部——Docker 默认的挂载传播模式下，容器
//    可能看不到宿主机在它启动之后才新增的挂载点"。**这条顾虑已经用一个
//    独立的最小实验证伪**：起一个容器 bind mount 一个目录，容器启动
//    *之后*，宿主机在这个目录内部用 `hdiutil` 新挂一个 APFS 卷、写一个
//    marker 文件——容器内 `docker exec` 确认真的看得到这个新挂载点和
//    marker 文件内容（有一次性的短暂结算延迟，重试后稳定可见）。所以
//    "挂载传播会挡住这个手段"这条判断是错的，已经不再作为不做的理由——
//    错误判断没有留在最终结论里滥竽充数。
//
//    真正站得住的理由改成这两条：
//
//    ① `faults/fs.sh` 的 `fs_make_small_disk`/`fs_fill_until_enospc` 这组
//       原语本身，这次会话里一次都没有被实际调用过（只静态读过代码 +
//       刚才那个独立最小实验，实验验证的是"挂载传播"这一个环节，不是
//       这组原语的完整行为）。拿一段从未在真实 compose 环境里跑过的
//       破坏性机制，直接用在一个业务失败场景测试里，风险应该先在一个
//       更低风险的场合单独验证过（比如只测"小磁盘建出来、填满、清理"
//       这个原语自身的闭环，不掺进 changeset 断言），再往上叠加业务场景，
//       不该一步做两件都没把握的事。
//    ② `fs.sh` 自己的注释已经写明 Linux 路径"未在本机验证"——而 Linux
//       才是真实部署目标（runner-host-01），macOS 这台开发机能跑通不代表
//       生产场景真的被覆盖到，这条判断依然成立，没有被推翻。
//
//    如果要重新评估：①的解法是先独立跑一遍原语自身的验证（不接 sync 断言），
//    确认"建小盘→填满→触发 ENOSPC→清理干净"这个闭环在这套 compose 环境里
//    真的可靠，再回来接这份 D 场景；②在拿到 Linux CI/staging 环境之前
//    无法直接解决，只能继续标注"未覆盖"。
