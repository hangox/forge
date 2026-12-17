// forge-runner 入站同步面的核验函数——team-lead 批准的方案落地
// （2026-08-18）。核心判据只有一条：
//
//   **核验用的基准，必须是被核验方（runner）不能单方面决定的东西。**
//
// 按这条判据，下面每个函数的"强/弱"标注是刻意的，不是装饰：
//   - 【强】：基准来自调用方自己持有的已知输入（我上传的内容、我选的
//     manifestVersion）、或者一个完全独立的组件（manager 的库、git 自己的
//     对象存储、磁盘上的日志文件）——runner 算错了也糊弄不了这一条。
//   - 【弱/自洽性检查】：基准来自 runner 自己写出来的另一份产物（比如
//     manifest.json 里记的 sha256）——能抓"响应体和它自己持久化的东西不一致"
//     这类 bug，但抓不出"runner 从一开始就算错了"这类 bug，因为两边都是
//     runner 说的话。写出来是为了多一层信号，不能替代【强】那条。
//
// 【现状，2026-08-18 更新】`verifyKnownFilesOnDisk`（含 changeset 四类边界
// 场景）已经用真实端点跑通过（见 scratchpad 的"真实通过基线"）。
// `verifyReservationOnManager`/`verifyReservationOnDisk`/`verifyGitRefOnDisk`
// 涉及的 `reserve`/`git-*` 仍未实现，形状已就绪但还没端点可跑；
// `verifyArtifactSha256`/`verifyLogFileOnDisk` 涉及的产物下载/日志 SSE
// 同样未实现。
//
// 【安全边界，不要含糊带过】下面读 manifest.json / 日志文件走的是宿主机
// 直接 `fs.readFileSync`，不是 `docker exec`——这是刻意的，不是疏漏：
// manager 的 SQLite 库不能被宿主机连接直读，是因为 WAL 模式靠 `-shm` 的
// mmap 做跨连接协调，这套协调在 bind mount 上不可靠（见 `docs/testing/04`
// 十三节的完整事故记录）。runner 的 workspace 元数据（manifest.json、日志
// 文件）是**纯文件**，没有这套协调机制——`docs/runner/01` 明确把"JSON 文件
// 而非 SQLite"列成设计决策，写入用的是"临时文件 + rename"这种 POSIX 原子
// 操作，不是多连接共享内存协议。所以宿主机通过 bind mount 直接读这些文件
// 是安全的，这条不需要套用"只在容器内读"那条禁令——两者是不同的存储机制，
// 安全边界不一样。查 manager 的库依然必须走 `manager-db.mjs` 那套
// docker-exec-only-read 的方式，两套规则不要混用。

import { readFileSync, existsSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { sha256, srcPathFor } from './fake-client-lib.mjs'
import { queryJobRow } from './manager-db.mjs'

/**
 * 【强】用调用方自己上传的已知内容，核对 manifest.json 记录的条目和磁盘上
 * `src/` 里的真实文件——两处都独立于 runner 的 HTTP 响应。
 *
 * @param {string} runnerWorkspaceRoot 例如 `${FORGE_TEST_ROOT}/runner`
 * @param {string} projectId
 * @param {string} project
 * @param {Array<{path: string, content: Buffer|string}>} knownFiles 调用方
 *   自己构造并上传过的文件——**不是**从 runner 响应里读回来的东西。
 * @returns {{ ok: boolean, mismatches: Array<object> }}
 */
export function verifyKnownFilesOnDisk(runnerWorkspaceRoot, projectId, project, knownFiles) {
  // M7 刷新（docs/design/16）：workspace 键改为 (runnerId, projectId, workspaceTag)，HTTP 数据面
  // tag 为空时 shard 退化为 project 名——wsDir 与 runner sync/mod.rs 的 dir_for 逐段一致。
  const wsDir = `${runnerWorkspaceRoot}/ws/${projectId}/${project}/${project}`
  const manifestPath = `${wsDir}/manifest.json`
  const mismatches = []

  if (!existsSync(manifestPath)) {
    return { ok: false, mismatches: [{ reason: 'manifest.json 不存在', path: manifestPath }] }
  }
  const manifest = JSON.parse(readFileSync(manifestPath, 'utf-8'))

  for (const f of knownFiles) {
    const knownContent = Buffer.isBuffer(f.content) ? f.content : Buffer.from(f.content, 'utf-8')
    const knownSha256 = sha256(knownContent) // 【强】基准：我自己算的，不依赖 runner

    // 强核验①：磁盘上 src/ 里的真实文件内容，直接读字节比对——这是最硬的一条，
    // 完全绕开 runner 的任何自述（响应体也好、manifest.json 也好）。
    const diskFilePath = srcPathFor(runnerWorkspaceRoot, projectId, project, f.path)
    if (!existsSync(diskFilePath)) {
      mismatches.push({ reason: '文件在磁盘上不存在', path: f.path })
      continue
    }
    const diskContent = readFileSync(diskFilePath)
    if (!diskContent.equals(knownContent)) {
      mismatches.push({ reason: '磁盘文件内容与已知输入不一致', path: f.path, knownSha256, diskSha256: sha256(diskContent) })
    }

    // 弱/自洽性核验②：manifest.json 里记的 sha256 是否等于我自己算的值——
    // 这条只能抓"manifest 没跟上真实写入"这类 bug，不能替代①。
    const entry = manifest.entries?.[f.path]
    if (!entry) {
      mismatches.push({ reason: 'manifest.json 里没有这个条目（弱核验）', path: f.path })
    } else if (entry.sha256 && entry.sha256 !== knownSha256) {
      mismatches.push({ reason: 'manifest.json 记的 sha256 与已知输入不一致（弱核验）', path: f.path, knownSha256, manifestSha256: entry.sha256 })
    }
  }

  return { ok: mismatches.length === 0, mismatches, manifestVersion: manifest.version }
}

/**
 * 【强/弱混合】reserve 的核验分两条，强度不一样，见各自注释。
 *
 * @param {string} managerContainerName
 * @param {string} jobId
 * @param {number} knownManifestVersion 调用方自己在 reserve 请求里传的
 *   manifestVersion——**不是**从 runner 响应里读回来的。
 * @param {string} claimedReservationId runner 响应里声称生成的 reservationId
 *   （这个值本身是 runner 决定的，不算强基准，但可以核验它有没有被正确
 *   传播到 manager，这是一次跨组件一致性检查）。
 */
export function verifyReservationOnManager(managerContainerName, jobId, knownManifestVersion, claimedReservationId) {
  const row = queryJobRow(managerContainerName, jobId, ['reservation_id', 'reserved_version'])
  if (!row) return { ok: false, reason: `manager 的 jobs 表里查不到 ${jobId}` }

  const mismatches = []
  // 【强】reserved_version 该等于我自己在请求里传的 manifestVersion——这是
  // 我自己的已知输入，runner 无法在这条上糊弄我（除非它真的把版本号存错）。
  if (row.reserved_version !== knownManifestVersion) {
    mismatches.push({ field: 'reserved_version', expected: knownManifestVersion, actual: row.reserved_version, strength: 'strong' })
  }
  // 【跨组件一致性】reservation_id 在 manager 那边是否等于 runner 响应里
  // 声称生成的那个——这条验证不了"runner 是不是选了个好的 id"，只验证
  // "runner 有没有把它正确同步给 manager"，但 manager 是另一个进程/另一份
  // 存储，仍然比"只信 runner 自己的响应"更硬。
  if (row.reservation_id !== claimedReservationId) {
    mismatches.push({ field: 'reservation_id', expected: claimedReservationId, actual: row.reservation_id, strength: 'cross-component' })
  }
  return { ok: mismatches.length === 0, mismatches }
}

/**
 * 【强，runner 侧磁盘核验，补 verifyReservationOnManager 的另一半】
 * `reservation` 落在哪个文件、什么结构，**已经由 developer 确认并回填文档
 * （2026-08-18，`f590b97`），不再是"待确认"**：独立文件 `workspace.json`
 * （跟 `manifest.json` 分开存），结构：
 *   `{ sync_rules_hash, exclude, reservation: { reservation_id, job_id, manifest_version, expires_at_ms } }`
 * **全部是 snake_case**——这条最初文档写的是 camelCase，是文档写错了，
 * 已经改文档改回真实落盘的样子（不是改实现去将就错文档）。由此定下一条
 * 通则：**on-disk 落盘文件统一 snake_case、wire 协议（HTTP 请求/响应体）
 * 统一 camelCase**——下次遇到新字段，先问它属于哪一层，不要照抄旁边字段
 * 的写法。（对照：`manifest.json` 的 `entries[].mtimeMs/size/mode/sha256`
 * 是历史遗留的驼峰，`workspace.json` 是新结构，直接落地成 snake_case。）
 *
 * `manager` 那份是"另一个进程的账本"，这份是"runner 自己落盘的账本"——
 * 两边都查、都要跟调用方自己的已知输入（`knownManifestVersion`、期望的
 * `jobId`）比对，才算完整核验，不能只信其中一份。
 *
 * 【现状，2026-08-18】`reserve` 端点本身还没实现（下一批），这个函数目前
 * 无法端到端跑通——workspace.json 里不会真的出现 reservation 字段，
 * 因为压根没有请求会写它。先把核验函数的形状定好，等 `reserve` 上线后
 * 直接用，不需要等到那时候才现想"该读哪个文件"。
 */
export function verifyReservationOnDisk(runnerWorkspaceRoot, projectId, project, knownJobId, knownManifestVersion) {
  const metaPath = `${runnerWorkspaceRoot}/ws/${projectId}/${project}/${project}/workspace.json`
  if (!existsSync(metaPath)) return { ok: false, reason: `workspace.json 不存在: ${metaPath}` }
  const meta = JSON.parse(readFileSync(metaPath, 'utf-8'))
  if (!meta.reservation) return { ok: false, reason: 'workspace.json 里没有 reservation 字段（reserve 还没调用过，或者已经被释放）' }

  const mismatches = []
  if (meta.reservation.job_id !== knownJobId) {
    mismatches.push({ field: 'reservation.job_id', expected: knownJobId, actual: meta.reservation.job_id, strength: 'strong' })
  }
  if (meta.reservation.manifest_version !== knownManifestVersion) {
    mismatches.push({ field: 'reservation.manifest_version', expected: knownManifestVersion, actual: meta.reservation.manifest_version, strength: 'strong' })
  }
  return { ok: mismatches.length === 0, mismatches, reservationId: meta.reservation.reservation_id }
}

/**
 * 【强】git-bundle/git-base 的核验：直接问 bare 仓库本身要 ref 指向的 commit，
 * 不信响应体里的 `tip` 字段。`expectedTip` 必须是调用方自己知道的值
 * （比如自己 `git rev-parse HEAD` 得到的、打进 bundle 之前的那个 commit）。
 *
 * 【路径已确认，2026-08-19】`git-refs`/`git-bundle`/`git-base` 落地
 * （`9029089`）之后核对过 `crates/forge-runner/src/gitbase/mod.rs::
 * GitRepoStore::dir_for`：`{workspace_root}/repos/{project}.git`，
 * 跟当初按 `docs/runner/01` 目录布局猜的一致，不用再改。project 名里带
 * `/` 的情况不会发生——`git/refs` 显式调用 `validate_project_name`
 * 拒绝路径分隔符，跟同步组端点是同一条规则（`api/git.rs` 头部注释也
 * 确认了这几个端点的鉴权/项目名校验跟同步组同源）。
 */
export function verifyGitRefOnDisk(runnerWorkspaceRoot, project, projectId, expectedTip) {
  const bareRepoPath = `${runnerWorkspaceRoot}/repos/${project}.git`
  if (!existsSync(bareRepoPath)) {
    return { ok: false, reason: `bare 仓库不存在: ${bareRepoPath}（路径规则待 developer 实现落地后确认）` }
  }
  let actualTip
  try {
    actualTip = execFileSync('git', ['--git-dir', bareRepoPath, 'rev-parse', `refs/forge/${projectId}`], { encoding: 'utf-8' }).trim()
  } catch (err) {
    return { ok: false, reason: `git rev-parse 失败: ${err.message}` }
  }
  return { ok: actualTip === expectedTip, expectedTip, actualTip }
}

/**
 * 【强】产物下载的核验：下载字节自己重新算一遍 sha256，跟 manager DB 里
 * `artifacts_result` 记录的 sha256 比对——两个完全不同的数据源（下载通道
 * vs manager 落库的记录），不信 `200` 状态码本身代表"内容对"。
 */
export function verifyArtifactSha256(managerContainerName, jobId, artifactRelativePath, downloadedBytes) {
  const row = queryJobRow(managerContainerName, jobId, ['artifacts_result'])
  if (!row?.artifacts_result) return { ok: false, reason: 'manager 记录里没有 artifacts_result' }
  const artifacts = JSON.parse(row.artifacts_result)
  const recorded = artifacts.find((a) => a.relativePath === artifactRelativePath)
  if (!recorded) return { ok: false, reason: `manager 记录里没有 ${artifactRelativePath} 这个产物` }

  const downloadedSha256 = sha256(downloadedBytes) // 【强】基准：我自己对下载字节算的
  return {
    ok: downloadedSha256 === recorded.sha256 && downloadedBytes.length === recorded.size,
    downloadedSha256,
    recordedSha256: recorded.sha256,
    downloadedSize: downloadedBytes.length,
    recordedSize: recorded.size,
  }
}

/**
 * 【强】日志的核验：SSE 收到的行，跟磁盘上 `logs/{jobId}.log` 的真实字节
 * 比对，不能只看"连接没报错"就当内容对。
 */
export function verifyLogFileOnDisk(runnerWorkspaceRoot, jobId, receivedLines) {
  const logPath = `${runnerWorkspaceRoot}/logs/${jobId}.log`
  if (!existsSync(logPath)) return { ok: false, reason: `日志文件不存在: ${logPath}` }
  const diskLines = readFileSync(logPath, 'utf-8').split('\n').filter((l) => l.length > 0)
  const receivedJoined = receivedLines.join('\n')
  const diskJoined = diskLines.join('\n')
  return { ok: receivedJoined === diskJoined, diskLineCount: diskLines.length, receivedLineCount: receivedLines.length }
}
