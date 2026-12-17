#!/usr/bin/env node
// iOS 目录产物回传与模拟器安装的真实 E2E 探针。
//
// 设计意图：`.app` 是目录，不能用“rsync 返回 0”或“目录存在”代替产物验收。
// 本脚本把目录保真、二次增量、架构匹配、模拟器安装和启动拆成可证伪的硬门；所有
// 判断同时打印原始事实与结论，避免一个看似成功的传输或 BUILD SUCCEEDED 掩盖无效产物。
//
// 不会调用 xcodebuild，不会修改远端 iOS 源码、Pods 或签名资产。它只从远端读取已有 .app，
// 将其同步到本机 --out 下，并在 simulator-e2e 模式操作本机指定的 Simulator。
//
// `sync-benchmark` 的语义严格限定为“已有 .app 的目录传输/增量基准”，不能证明这是本次
// execution 的产物。`simulator-e2e` 则必须消费 runner/control-plane 产出的 execution manifest：
// 它绑定 jobId、executionId、sourceDigest、execution-scoped staging 路径和 artifact hashes，
// 因此历史残留 app 不能被当作本次构建产物。
//
// 用法：
//   # 目录同步和二次增量基准（允许 x86_64 产物，只验证目录同步）
//   node tests/integration/scenarios/ios-artifact-e2e.mjs \
//     --mode sync-benchmark --remote 100.96.65.106 \
//     --remote-app /Users/forge-builder/ios-build/DerivedData/Build/Products/Debug-iphonesimulator/forge_ios.app \
//     --out /tmp/forge-ios-x86-app
//
//   # Apple Silicon 模拟器完整闭环（要求 arm64 .app，默认使用 booted device）
//   node tests/integration/scenarios/ios-artifact-e2e.mjs \
//     --mode simulator-e2e --remote 100.96.65.106 \
//     --remote-app /path/to/forge_ios.app --out /tmp/forge-ios-arm64-app
//
// 可选：--device <UDID>、--expected-arch arm64|x86_64、--hold-seconds 5。

import { existsSync, mkdirSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { execFile, spawn } from 'node:child_process'
import { promisify } from 'node:util'

const execFileAsync = promisify(execFile)

function usage(exitCode = 0) {
  const text = `
用法：node tests/integration/scenarios/ios-artifact-e2e.mjs --mode <sync-benchmark|simulator-e2e> --remote <ssh-host> --remote-app <absolute-app-path> --out <local-app-path> [选项]

必填参数：
  --mode           sync-benchmark 或 simulator-e2e
  --remote         SSH 主机（例如 100.96.65.106）
  --remote-app     远端 .app 的绝对路径
  --out            本机同步目标 .app 路径；开始时必须不存在（防止旧产物冒充本次回传）

simulator-e2e 额外必填：
  --job-id / --execution-id / --source-digest / --facts-hash
                        client submit / assignment 当前得到的 execution 身份；逐项与 manifest 和 staging 路径核对

可信认证来源：
  从当前工作目录向上发现的 <project-root>/.forge/config.toml 读取 manager_url 与 token。
  不接受 CLI 或环境变量重定向 manager origin / 提供另一份 token；请从同一目标工程目录运行本脚本。

可选参数：
  --device          simulator UDID；省略时要求恰有一个 booted device
  --expected-arch   仅作显式断言；必须是 arm64/x86_64，simulator-e2e 必须等于本机真实硬件架构（hw.optional.arm64）
  --hold-seconds    launch 后保持并探测同一 PID 的秒数，默认 5；simulator-e2e 必须为正整数
`
  console.log(text.trim())
  process.exit(exitCode)
}

function parseArgs(argv) {
  const known = new Set([
    'mode', 'remote', 'remote-app', 'out',
    'job-id', 'execution-id', 'source-digest', 'facts-hash', 'device', 'expected-arch', 'hold-seconds',
  ])
  const values = new Map()
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '--help' || arg === '-h') usage(0)
    if (!arg.startsWith('--')) throw new Error(`未知位置参数：${arg}`)
    const key = arg.slice(2)
    if (!known.has(key)) throw new Error(`未知参数：${arg}`)
    const value = argv[i + 1]
    if (!value || value.startsWith('--')) throw new Error(`参数 ${arg} 缺少值`)
    values.set(key, value)
    i += 1
  }
  const mode = values.get('mode')
  const remote = values.get('remote')
  const remoteApp = values.get('remote-app')
  const out = values.get('out')
  const jobId = values.get('job-id')
  const executionId = values.get('execution-id')
  const sourceDigest = values.get('source-digest')
  const factsHash = values.get('facts-hash')
  const expectedArch = values.get('expected-arch')
  if (mode !== 'sync-benchmark' && mode !== 'simulator-e2e') {
    throw new Error('--mode 必须是 sync-benchmark 或 simulator-e2e')
  }
  if (!remote || !remoteApp || !out) usage(64)
  if (!remoteApp.startsWith('/')) throw new Error('--remote-app 必须是绝对路径')
  assertRsyncCompatibleRemotePath(remoteApp, '--remote-app', true)
  if (expectedArch && expectedArch !== 'arm64' && expectedArch !== 'x86_64') {
    throw new Error('--expected-arch 只能是 arm64 或 x86_64')
  }
  if (mode === 'simulator-e2e' && (!jobId || !executionId || !sourceDigest || !factsHash)) {
    throw new Error('simulator-e2e 必须提供 --job-id、--execution-id、--source-digest、--facts-hash；manager 与 project token 只从当前项目 .forge/config.toml 读取，已有远端 app 不能证明属于本次 execution')
  }
  if (jobId && !/^job_[A-Za-z0-9_-]+$/.test(jobId)) throw new Error('--job-id 非法')
  if (executionId && !/^exe_[A-Za-z0-9_-]+$/.test(executionId)) throw new Error('--execution-id 非法')
  if (sourceDigest && !/^sha256:[a-f0-9]{64}$/.test(sourceDigest)) throw new Error('--source-digest 非法')
  if (factsHash && !/^sha256:[a-f0-9]{64}$/.test(factsHash)) throw new Error('--facts-hash 非法')
  return {
    mode,
    remote,
    remoteApp,
    out: resolve(out),
    jobId,
    executionId,
    sourceDigest,
    factsHash,
    device: values.get('device'),
    expectedArch,
    holdSeconds: Number(values.get('hold-seconds') ?? '5'),
  }
}

function printRaw(label, text) {
  console.log(`\n--- 原始事实：${label} ---`)
  process.stdout.write(text.endsWith('\n') ? text : `${text}\n`)
}

function assertRsyncCompatibleRemotePath(remotePath, label, requireAppDirectory) {
  // 2026-08-30 实测：本机 rsync 3.4.2 → runner openrsync protocol 29 可以直接传递
  // `/Library/Application Support/Forge/...` 这类含空格的正式 staging 路径；手工反斜杠
  // 转义反而失败，`-s/--secluded-args` 也不被远端支持。这里不把“无空格”错当安全前提。
  // 但 shell 元字符/换行仍不能交给远端 pathname 解析：完整 simulator E2E 最终应走 runner
  // 侧 dirfd/O_NOFOLLOW 的稳定 artifact snapshot 数据面，本脚本不会把普通 rsync 视为该边界。
  const segments = remotePath.split('/').slice(1)
  assert(segments.length > 0 && (!requireAppDirectory || remotePath.endsWith('.app')) && segments.every((segment) =>
    /^[A-Za-z0-9 ._@:+-]+$/.test(segment) && segment !== '.' && segment !== '..'),
  `${label} 必须是${requireAppDirectory ? '以 .app 结尾、' : ''}无空段或 . / .. 段的绝对 staging 路径；可含空格，但不能含引号、反引号、$、分号、换行或其它 shell 元字符`)
}

function shellQuote(value) {
  assert(!value.includes('\n') && !value.includes('\r'), '远端路径不能包含换行符')
  return `'${value.replaceAll("'", "'\\\"'\\\"'")}'`
}

function sameStringSet(actual, expected) {
  return actual.length === expected.length && actual.every((value, index) => value === expected[index])
}

function normalizedArchitectures(raw) {
  const values = raw.trim().split(/\s+/).filter(Boolean).sort()
  assert(values.length > 0 && values.every((value) => value === 'arm64' || value === 'x86_64'),
    `lipo -archs 输出包含不支持或为空的架构：${raw.trim()}`)
  assert(new Set(values).size === values.length, `lipo -archs 输出有重复架构：${raw.trim()}`)
  return values
}

function decodeQuotedTomlString(raw, label) {
  try {
    return JSON.parse(`"${raw}"`)
  } catch {
    fail(`${label} 不是可解析的双引号 TOML 字符串`)
  }
}

function discoverProjectAuth() {
  let current = resolve(process.cwd())
  for (;;) {
    const configPath = join(current, '.forge', 'config.toml')
    if (existsSync(configPath)) {
      const fields = new Map()
      let section = ''
      for (const line of readFileSync(configPath, 'utf8').split(/\r?\n/)) {
        const sectionMatch = line.match(/^\s*\[([^\]]+)]\s*(?:#.*)?$/)
        if (sectionMatch) {
          section = sectionMatch[1].trim()
          continue
        }
        // ProjectConfig 的 manager_url/token 都是 TOML 根字段；绝不从 images/relay 等子表
        // 借一个同名字段，避免“配置里确有 token，但不是项目认证 token”的静默误取。
        if (section !== '') continue
        const match = line.match(/^\s*(manager_url|token)\s*=\s*"((?:[^"\\]|\\.)*)"\s*(?:#.*)?$/)
        if (!match) continue
        const [, key, raw] = match
        assert(!fields.has(key), `${configPath} 中 ${key} 重复，拒绝猜测使用哪一项`)
        fields.set(key, decodeQuotedTomlString(raw, `${configPath} 的 ${key}`))
      }
      const managerUrl = fields.get('manager_url')
      const token = fields.get('token')
      assert(typeof managerUrl === 'string' && managerUrl.trim().length > 0, `${configPath} 缺少 manager_url`)
      assert(typeof token === 'string' && token.length > 0, `${configPath} 缺少 token`)
      let manager
      try {
        manager = new URL(managerUrl)
        if (manager.protocol !== 'https:') throw new Error('非 HTTPS')
      } catch {
        fail(`${configPath} 的 manager_url 必须是 HTTPS URL`)
      }
      printRaw('当前工程可信 forge 配置', JSON.stringify({ projectRoot: current, configPath, managerOrigin: manager.origin, tokenSource: 'project-config' }))
      return { managerUrl: manager.toString(), token }
    }
    const parent = dirname(current)
    if (parent === current) break
    current = parent
  }
  fail('当前目录向上未找到 .forge/config.toml；simulator-e2e 必须从目标 forge 工程内运行，不能用 CLI 覆盖 manager/token')
}

function executionManifestUrl(options, projectAuth) {
  assert(options.jobId && options.executionId, 'simulator-e2e 缺少 execution 身份')
  const manager = new URL(projectAuth.managerUrl)
  manager.pathname = `${manager.pathname.replace(/\/$/, '')}/v2/native-builds/${options.jobId}/executions/${options.executionId}/artifact-manifest`
  manager.search = ''
  manager.hash = ''
  return manager.toString()
}

async function readExecutionManifest(options, projectAuth) {
  const url = executionManifestUrl(options, projectAuth)
  let response
  try {
    response = await fetch(url, {
      headers: { Authorization: `Bearer ${projectAuth.token}`, Accept: 'application/json' },
      redirect: 'error',
    })
  } catch (error) {
    fail(`读取认证 execution manifest 失败：${error instanceof Error ? error.message : String(error)}`)
  }
  const responseText = await response.text()
  const contentType = response.headers.get('content-type') ?? ''
  printRaw('认证 control-plane execution manifest 响应摘要', JSON.stringify({
    url,
    status: response.status,
    contentType: contentType || null,
    bodyBytes: Buffer.byteLength(responseText),
  }))
  assert(response.status === 200, `认证 control-plane execution manifest 必须返回 HTTP 200，实际=${response.status}`)
  assert(contentType.toLowerCase().includes('application/json'),
    `认证 control-plane execution manifest 必须返回 application/json，实际 content-type=${contentType || '缺失'}`)

  let value
  try {
    value = JSON.parse(responseText)
  } catch (error) {
    fail(`认证 execution manifest 响应不是合法 JSON：${error instanceof Error ? error.message : String(error)}`)
  }
  assert(value && typeof value === 'object' && !Array.isArray(value), '认证 execution manifest 必须是对象')
  const artifact = value.artifact
  assert(value.version === 1, `execution manifest version 必须是 1，实际=${String(value.version)}`)
  assert(typeof value.jobId === 'string' && /^job_[A-Za-z0-9_-]+$/.test(value.jobId), 'execution manifest 的 jobId 非法')
  assert(typeof value.executionId === 'string' && /^exe_[A-Za-z0-9_-]+$/.test(value.executionId), 'execution manifest 的 executionId 非法')
  assert(typeof value.sourceDigest === 'string' && /^sha256:[a-f0-9]{64}$/.test(value.sourceDigest), 'execution manifest 的 sourceDigest 非法')
  assert(typeof value.factsHash === 'string' && /^sha256:[a-f0-9]{64}$/.test(value.factsHash), 'execution manifest 的 factsHash 非法')
  assert(value.jobId === options.jobId, `execution manifest jobId 与 client 当前 execution 不一致：manifest=${value.jobId} cli=${options.jobId}`)
  assert(value.executionId === options.executionId, `execution manifest executionId 与 client 当前 execution 不一致：manifest=${value.executionId} cli=${options.executionId}`)
  assert(value.sourceDigest === options.sourceDigest, 'execution manifest sourceDigest 与 client 当前 sourceDigest 不一致')
  assert(value.factsHash === options.factsHash, 'execution manifest factsHash 与 client 当前 factsHash 不一致')
  assert(typeof value.stagingRoot === 'string', 'execution manifest 缺少 stagingRoot')
  assertRsyncCompatibleRemotePath(value.stagingRoot, 'execution manifest stagingRoot', false)
  assert(artifact && typeof artifact === 'object' && !Array.isArray(artifact), 'execution manifest 缺少 artifact 对象')
  assert(artifact.kind === 'ios.app', 'execution manifest artifact.kind 必须是 ios.app')
  assert(typeof artifact.remoteApp === 'string' && artifact.remoteApp === options.remoteApp,
    'execution manifest artifact.remoteApp 必须与 --remote-app 字节一致')
  assert(artifact.remoteApp.startsWith(`${value.stagingRoot}/`), 'artifact.remoteApp 必须位于 manifest stagingRoot 下')
  assert(typeof artifact.treeSha256 === 'string' && /^[a-f0-9]{64}$/.test(artifact.treeSha256), 'execution manifest artifact.treeSha256 非法')
  assert(typeof artifact.executableSha256 === 'string' && /^[a-f0-9]{64}$/.test(artifact.executableSha256), 'execution manifest artifact.executableSha256 非法')
  assert(typeof artifact.bundleId === 'string' && artifact.bundleId.length > 0, 'execution manifest artifact.bundleId 非法')
  assert(Array.isArray(artifact.architectures), 'execution manifest artifact.architectures 必须是数组')
  const architectures = normalizedArchitectures(artifact.architectures.join(' '))
  const expectedExecutionPrefix = `${value.stagingRoot.replace(/\/$/, '')}/${value.jobId}/${value.executionId}/`
  assert(artifact.remoteApp.startsWith(expectedExecutionPrefix),
    'execution manifest 的 remoteApp 必须位于连续 <stagingRoot>/<jobId>/<executionId>/... 的 execution-scoped staging 路径')
  printRaw('认证 execution manifest 允许字段', JSON.stringify({
    version: value.version,
    jobId: value.jobId,
    executionId: value.executionId,
    sourceDigest: value.sourceDigest,
    factsHash: value.factsHash,
    stagingRoot: value.stagingRoot,
    artifact: {
      kind: artifact.kind,
      remoteApp: artifact.remoteApp,
      treeSha256: artifact.treeSha256,
      executableSha256: artifact.executableSha256,
      bundleId: artifact.bundleId,
      architectures,
    },
  }, null, 2))
  return { ...value, artifact: { ...artifact, architectures } }
}

function pass(message) {
  console.log(`结论：✅ ${message}`)
}

function fail(message) {
  console.error(`结论：❌ ${message}`)
  process.exitCode = 1
  throw new Error(message)
}

function assert(condition, message) {
  if (!condition) fail(message)
}

async function command(file, args, opts = {}) {
  try {
    const result = await execFileAsync(file, args, {
      cwd: opts.cwd,
      env: opts.env ?? process.env,
      maxBuffer: 32 * 1024 * 1024,
      encoding: 'utf8',
    })
    return { code: 0, stdout: result.stdout, stderr: result.stderr }
  } catch (error) {
    return {
      code: typeof error.code === 'number' ? error.code : 1,
      stdout: error.stdout ?? '',
      stderr: error.stderr ?? String(error),
    }
  }
}

async function commandOrFail(label, file, args, opts) {
  const result = await command(file, args, opts)
  printRaw(`${label}（exit=${result.code}）`, `${result.stdout}${result.stderr}`)
  assert(result.code === 0, `${label} 失败，exit=${result.code}`)
  return result.stdout
}

async function runStreaming(label, file, args, opts = {}) {
  console.log(`\n--- 原始事实：${label} ---`)
  const child = spawn(file, args, { cwd: opts.cwd, env: opts.env ?? process.env, stdio: ['ignore', 'pipe', 'pipe'] })
  let output = ''
  child.stdout.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stdout.write(text)
  })
  child.stderr.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stderr.write(text)
  })
  const code = await new Promise((resolveExit, reject) => {
    child.on('error', reject)
    child.on('close', resolveExit)
  })
  console.log(`命令退出码：${code}`)
  assert(code === 0, `${label} 失败，exit=${code}`)
  return output
}

function parseRsyncStats(output) {
  const files = output.match(/^Number of regular files transferred:\s*([\d,]+)/m)
  const bytes = output.match(/^Total transferred file size:\s*([\d,]+) bytes/m)
  assert(files, 'rsync --stats 输出缺少 “Number of regular files transferred”，不能判定增量结果')
  assert(bytes, 'rsync --stats 输出缺少 “Total transferred file size”，不能判定增量结果')
  return {
    regularFiles: Number(files[1].replaceAll(',', '')),
    fileBytes: Number(bytes[1].replaceAll(',', '')),
  }
}

// 远端和本地各用同一份 Python 3 标准库程序计算目录树 digest。目录、普通文件、符号链接和
// mode 都进入 digest；普通文件逐项 SHA-256。这样不会把“目录存在”或单个 executable 的 hash
// 误判成整包一致，也避免为校验额外 ditto 打包。
const TREE_DIGEST_PYTHON = String.raw`
import hashlib, json, os, stat, sys
root = os.path.abspath(sys.argv[1])
root_lstat = os.lstat(root)
if stat.S_ISLNK(root_lstat.st_mode):
    raise SystemExit("root app directory must not be a symlink: " + root)
if not stat.S_ISDIR(root_lstat.st_mode):
    raise SystemExit("not a real directory: " + root)
entries = []
for current, dirs, files in os.walk(root, topdown=True, followlinks=False):
    dirs.sort()
    files.sort()
    names = dirs + files
    if current == root:
        entries.append([".", "dir", oct(os.lstat(current).st_mode & 0o777)])
    for name in names:
        path = os.path.join(current, name)
        rel = os.path.relpath(path, root).replace(os.sep, "/")
        info = os.lstat(path)
        mode = oct(info.st_mode & 0o777)
        if stat.S_ISLNK(info.st_mode):
            entries.append([rel, "symlink", mode, os.readlink(path)])
            if os.path.isdir(path):
                dirs.remove(name)
        elif stat.S_ISDIR(info.st_mode):
            entries.append([rel, "dir", mode])
        elif stat.S_ISREG(info.st_mode):
            digest = hashlib.sha256()
            with open(path, "rb") as source:
                for block in iter(lambda: source.read(1024 * 1024), b""):
                    digest.update(block)
            entries.append([rel, "file", mode, info.st_size, digest.hexdigest()])
        else:
            raise SystemExit("unsupported filesystem entry: " + rel)
encoded = "".join(json.dumps(item, ensure_ascii=False, separators=(",", ":")) + "\n" for item in entries).encode("utf-8")
print(json.dumps({"entries": len(entries), "sha256": hashlib.sha256(encoded).hexdigest()}, separators=(",", ":")))
`

async function treeDigestLocal(appPath) {
  const result = await command('python3', ['-c', TREE_DIGEST_PYTHON, appPath])
  printRaw(`本机目录树 SHA-256（exit=${result.code}）`, `${result.stdout}${result.stderr}`)
  assert(result.code === 0, '本机目录树 SHA-256 计算失败（需要 python3）')
  return JSON.parse(result.stdout)
}

const REMOTE_NOFOLLOW_SCRIPT = String.raw`
set -eu
app="$1"
if [ $# -ge 2 ]; then
  anchor="$2"
else
  anchor=""
fi

# 只对 anchor（execution stagingRoot）及其之下的段强制 nofollow：macOS 系统级 symlink
# （/tmp→private/tmp、/var→private/var、/etc→private/etc）位于 anchor 之上，不属本次 execution
# 的逃逸面，不能因为 staging 落在 /tmp 下就 100% 误拒（arch-investigator 反例）。无 anchor 时
# （sync-benchmark，没有 execution manifest）先 realpath 规范化再逐段检查，消掉同样的系统
# symlink 误拒。
if [ -n "$anchor" ]; then
  case "$app" in
    "$anchor"|"$anchor"/*) ;;
    *) echo "ERROR: app 不在 stagingRoot 之下：$app" >&2; exit 44 ;;
  esac
else
  app="$(realpath "$app")"
fi

current=""
old_ifs="$IFS"
IFS='/'
for segment in $app; do
  [ -z "$segment" ] && continue
  current="$current/$segment"
  below=yes
  if [ -n "$anchor" ]; then
    case "$current" in
      "$anchor"|"$anchor"/*) below=yes ;;
      *) below=no ;;
    esac
  fi
  if [ "$below" = yes ] && [ -L "$current" ]; then
    echo "ERROR: execution staging path contains symlink: $current" >&2
    exit 39
  fi
  if [ ! -d "$current" ] && [ "$current" != "$app" ]; then
    echo "ERROR: execution staging ancestor is not a directory: $current" >&2
    exit 38
  fi
done
IFS="$old_ifs"
if [ ! -d "$app" ]; then
  echo "ERROR: app directory missing: $app" >&2
  exit 40
fi
printf 'NOFOLLOW_PATH=%s\n' "$1"
`

async function assertRemoteNoFollowPath(remote, appPath, phase, anchor) {
  console.log(`\n--- 原始事实：远端 execution staging no-follow（${phase}） ---`)
  // anchor = execution stagingRoot：逐段 lstat 只查其之下，跳过 macOS 系统级 symlink；无 anchor
  // 时脚本自行 realpath 规范化（sync-benchmark 场景）。
  const remoteCommand = anchor ? `bash -s -- ${shellQuote(appPath)} ${shellQuote(anchor)}` : `bash -s -- ${shellQuote(appPath)}`
  const child = spawn('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', remote, remoteCommand], {
    stdio: ['pipe', 'pipe', 'pipe'],
  })
  let output = ''
  child.stdout.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stdout.write(text)
  })
  child.stderr.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stderr.write(text)
  })
  child.stdin.end(REMOTE_NOFOLLOW_SCRIPT)
  const code = await new Promise((resolveExit, reject) => {
    child.on('error', reject)
    child.on('close', resolveExit)
  })
  console.log(`命令退出码：${code}`)
  assert(code === 0, `远端 execution staging no-follow 检查失败（${phase}），exit=${code}`)
  assert(output.includes(`NOFOLLOW_PATH=${appPath}`), `远端 execution staging no-follow 未回显预期路径（${phase}）`)
}

async function treeDigestRemote(remote, appPath) {
  console.log('\n--- 原始事实：远端目录树 SHA-256 ---')
  // 不把多行 Python 塞进 ssh 的远端 argv：OpenSSH 会把这些 argv 重新拼成 shell 命令，
  // 远端 shell 会在 Python 语句处先报语法错。脚本和路径分别经 stdin / positional parameter
  // 传入，消掉了“本机能执行、远端却被 shell 改写”的中间解释层。
  const remoteCommand = `python3 -c 'import sys; exec(sys.stdin.read())' ${shellQuote(appPath)}`
  const child = spawn('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', remote, remoteCommand], {
    stdio: ['pipe', 'pipe', 'pipe'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.on('data', (chunk) => {
    const text = String(chunk)
    stdout += text
    process.stdout.write(text)
  })
  child.stderr.on('data', (chunk) => {
    const text = String(chunk)
    stderr += text
    process.stderr.write(text)
  })
  child.stdin.end(TREE_DIGEST_PYTHON)
  const code = await new Promise((resolveExit, reject) => {
    child.on('error', reject)
    child.on('close', resolveExit)
  })
  console.log(`命令退出码：${code}`)
  assert(code === 0, '远端目录树 SHA-256 计算失败（需要远端 python3）')
  return JSON.parse(stdout)
}

const REMOTE_INSPECT_SCRIPT = String.raw`
set -eu
app="$1"
# 祖先逐段 nofollow 已由 assertRemoteNoFollowPath 在 inspect 之前单独把关（带 stagingRoot
# anchor，且无 anchor 时 realpath 规范化），这里不再重复——重复的从 / 起逐段 -L 会撞上
# macOS 系统 symlink（/tmp→private/tmp）把合法 staging 误拒（arch-investigator 复核反例）。
if [ ! -d "$app" ]; then
  echo "ERROR: app directory missing: $app" >&2
  exit 40
fi
if [ ! -f "$app/Info.plist" ]; then
  echo "ERROR: Info.plist missing: $app/Info.plist" >&2
  exit 41
fi
executable=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$app/Info.plist")
if [ ! -n "$executable" ] || [ ! -f "$app/$executable" ]; then
  echo "ERROR: CFBundleExecutable missing or not a regular file: $executable" >&2
  exit 42
fi
printf 'APP_PATH=%s\n' "$app"
printf 'EXECUTABLE=%s\n' "$executable"
printf 'BUNDLE_ID='; /usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist"
printf 'BUNDLE_VERSION='; /usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Info.plist"
printf 'FILE='; file "$app/$executable"
printf 'ARCHS='; lipo -archs "$app/$executable"
printf 'EXECUTABLE_SHA256='; shasum -a 256 "$app/$executable" | awk '{print $1}'
printf 'APP_DISK_USAGE='; du -sh "$app" | awk '{print $1}'
printf 'APP_FILE_COUNT='; find "$app" -type f | wc -l | tr -d ' '
printf 'APP_SYMLINK_COUNT='; find "$app" -type l | wc -l | tr -d ' '
# Xcode 26 起 arm64 模拟器产物即使传了 CODE_SIGNING_ALLOWED=NO，linker 也会自动打 adhoc
# 签名（Signature=adhoc），"完全未签名"不再是可达的合法状态。判据：未签名或 adhoc 均可，
# 只有出现真实开发者证书（codesign 成功且非 adhoc）才算异常。
if codesign_output=$(codesign -dvv "$app" 2>&1); then
  if printf '%s' "$codesign_output" | grep -q 'Signature=adhoc'; then
    printf 'CODESIGN=ADHOC\n'
  else
    printf 'CODESIGN=UNEXPECTED_IDENTITY\n'
    exit 43
  fi
else
  printf 'CODESIGN=UNSIGNED\n'
fi
`

function valueFromRaw(raw, key) {
  const line = raw.split('\n').find((item) => item.startsWith(`${key}=`))
  return line?.slice(key.length + 1)
}

async function inspectRemoteAppViaStdin(options) {
  console.log('\n--- 原始事实：远端 .app 完整性、bundle 和 Mach-O 检查 ---')
  // ssh 会把 remote command argv 拼回远端 shell 文本；路径必须在同一个、已 quote 的
  // command 字符串内传入，不能把它裸放在 ssh 的后续 argv 中。
  const remoteCommand = `bash -s -- ${shellQuote(options.remoteApp)}`
  const child = spawn('ssh', ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', options.remote, remoteCommand], {
    stdio: ['pipe', 'pipe', 'pipe'],
  })
  let output = ''
  child.stdout.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stdout.write(text)
  })
  child.stderr.on('data', (chunk) => {
    const text = String(chunk)
    output += text
    process.stderr.write(text)
  })
  child.stdin.end(REMOTE_INSPECT_SCRIPT)
  const code = await new Promise((resolveExit, reject) => {
    child.on('error', reject)
    child.on('close', resolveExit)
  })
  console.log(`命令退出码：${code}`)
  assert(code === 0, `远端 .app 完整性检查失败，exit=${code}`)
  const executable = valueFromRaw(output, 'EXECUTABLE')
  const bundleId = valueFromRaw(output, 'BUNDLE_ID')
  const architecturesRaw = valueFromRaw(output, 'ARCHS')
  const executableSha256 = valueFromRaw(output, 'EXECUTABLE_SHA256')
  const codesign = valueFromRaw(output, 'CODESIGN')
  assert(executable, '远端检查未打印 EXECUTABLE')
  assert(bundleId, '远端检查未打印 BUNDLE_ID')
  assert(architecturesRaw, '远端检查未打印 ARCHS')
  assert(executableSha256 && /^[a-f0-9]{64}$/.test(executableSha256), '远端检查未打印有效 EXECUTABLE_SHA256')
  assert(codesign === 'ADHOC' || codesign === 'UNSIGNED', `模拟器产物应是 adhoc 签名或未签名（不得是真实开发者证书），实际 CODESIGN=${codesign ?? '缺失'}`)
  return { executable, bundleId, architectures: normalizedArchitectures(architecturesRaw), executableSha256, raw: output }
}

async function localMachineArch() {
  // uname -m 在 Rosetta 2 翻译层下返回 x86_64，会把「安装端真实架构」骗过去（与 simctl
  // install 撞的坑同根同源）。hw.optional.arm64 是硬件真实能力：Apple Silicon=1、Intel=0。
  const arm64 = await command('sysctl', ['-n', 'hw.optional.arm64'])
  if (arm64.code === 0 && arm64.stdout.trim() === '1') return 'arm64'
  return 'x86_64'
}

async function resolveBootedDevice(explicitDevice) {
  if (explicitDevice) return explicitDevice
  const raw = await commandOrFail('本机 booted Simulator 列表', 'xcrun', ['simctl', 'list', '--json', 'devices'])
  const devicesByRuntime = JSON.parse(raw).devices
  const booted = Object.values(devicesByRuntime)
    .flat()
    .filter((device) => device.state === 'Booted' && device.isAvailable !== false)
  assert(booted.length === 1, `未指定 --device 时要求恰有一个 booted Simulator，实际 ${booted.length} 个`)
  console.log(`选用 booted Simulator：${booted[0].name} (${booted[0].udid})`)
  return booted[0].udid
}

function localExecutable(appPath, executable) {
  const infoPath = join(appPath, 'Info.plist')
  assert(existsSync(infoPath), `同步后缺少 Info.plist：${infoPath}`)
  const executablePath = join(appPath, executable)
  assert(existsSync(executablePath), `同步后缺少 executable：${executablePath}`)
  return executablePath
}

function verifyExecutionManifestFacts(manifest, facts, digest) {
  if (!manifest) return
  assert(manifest.artifact.treeSha256 === digest.sha256,
    `execution manifest treeSha256 与远端目录树不一致：manifest=${manifest.artifact.treeSha256}，remote=${digest.sha256}`)
  assert(manifest.artifact.executableSha256 === facts.executableSha256,
    `execution manifest executableSha256 与远端事实不一致：manifest=${manifest.artifact.executableSha256}，remote=${facts.executableSha256}`)
  assert(manifest.artifact.bundleId === facts.bundleId,
    `execution manifest bundleId 与远端事实不一致：manifest=${manifest.artifact.bundleId}，remote=${facts.bundleId}`)
  assert(sameStringSet(manifest.artifact.architectures, facts.architectures),
    `execution manifest architectures 与远端事实不一致：manifest=${manifest.artifact.architectures.join(',')}，remote=${facts.architectures.join(',')}`)
  pass('execution manifest 与远端 artifact 的路径、目录树、主 executable、bundle 和架构一致')
}

async function verifyTransferredExecutable(appPath, remoteFacts, manifest) {
  const executablePath = localExecutable(appPath, remoteFacts.executable)
  const hash = (await commandOrFail('本机 executable SHA-256', 'shasum', ['-a', '256', executablePath])).trim()
  const localExecutableSha256 = hash.split(/\s+/)[0]
  assert(localExecutableSha256 === remoteFacts.executableSha256,
    `同步后 executable SHA-256 不一致：本机=${localExecutableSha256}，远端=${remoteFacts.executableSha256}`)
  if (manifest) {
    assert(localExecutableSha256 === manifest.artifact.executableSha256,
      `同步后 executable SHA-256 与 execution manifest 不一致：本机=${localExecutableSha256}，manifest=${manifest.artifact.executableSha256}`)
  }
  pass('远端与本机主 executable SHA-256 一致')
  return { executablePath, hash }
}

async function validateLocalApp(appPath, remoteFacts, expectedArch, manifest) {
  const executable = await verifyTransferredExecutable(appPath, remoteFacts, manifest)
  const file = await commandOrFail('本机 executable file', 'file', [executable.executablePath])
  const architecturesRaw = await commandOrFail('本机 executable lipo -archs', 'lipo', ['-archs', executable.executablePath])
  const architectures = normalizedArchitectures(architecturesRaw)
  const bundleId = (await commandOrFail('本机 bundle identifier', '/usr/libexec/PlistBuddy', ['-c', 'Print :CFBundleIdentifier', join(appPath, 'Info.plist')])).trim()
  assert(bundleId === remoteFacts.bundleId, `同步后 bundle id 不一致：本机=${bundleId}，远端=${remoteFacts.bundleId}`)
  assert(sameStringSet(architectures, remoteFacts.architectures),
    `同步后 Mach-O 架构切片与远端不一致：本机=${architectures.join(',')}，远端=${remoteFacts.architectures.join(',')}`)
  assert(sameStringSet(architectures, [expectedArch]),
    `同步后 Mach-O 架构切片不等于安装端目标：期望=${expectedArch}，实际=${architectures.join(',')}`)
  return { executablePath: executable.executablePath, file: file.trim(), architectures, hash: executable.hash }
}

function rsyncRemoteSource(remote, remoteApp) {
  // `assertRsyncSafeRemotePath()` 已在解析阶段运行。这里只拼不含 shell 特殊字符的路径，
  // 让 openrsync protocol 29 的行为和 inspect/tree-digest 使用同一份输入合同。
  return `${remote}:${remoteApp.replace(/\/$/, '')}/`
}

async function syncApp(options) {
  assert(!existsSync(options.out), `--out 已存在：${options.out}；拒绝用旧本机产物验证本次回传`)
  mkdirSync(dirname(options.out), { recursive: true })
  const source = rsyncRemoteSource(options.remote, options.remoteApp)
  const destination = `${options.out.replace(/\/$/, '')}/`
  const rsyncArgs = ['-a', '--delete', '--stats', '-e', 'ssh -o BatchMode=yes -o ConnectTimeout=10', source, destination]

  const firstStartedAt = Date.now()
  const first = await runStreaming('第一次 rsync -a --delete --stats（目录产物完整回传）', 'rsync', rsyncArgs,
    { env: { ...process.env, LC_ALL: 'C' } })
  const firstElapsedMs = Date.now() - firstStartedAt
  const firstStats = parseRsyncStats(first)
  console.log(`第一次传输原始统计：elapsedMs=${firstElapsedMs} regularFiles=${firstStats.regularFiles} fileBytes=${firstStats.fileBytes}`)
  assert(firstStats.regularFiles > 0 && firstStats.fileBytes > 0, '第一次目录回传没有传输任何常规文件；拒绝把旧本机缓存当作本次回传成功')

  const secondStartedAt = Date.now()
  const second = await runStreaming('第二次 rsync -a --delete --stats（零改动增量验收）', 'rsync', rsyncArgs,
    { env: { ...process.env, LC_ALL: 'C' } })
  const secondElapsedMs = Date.now() - secondStartedAt
  const secondStats = parseRsyncStats(second)
  console.log(`第二次传输原始统计：elapsedMs=${secondElapsedMs} regularFiles=${secondStats.regularFiles} fileBytes=${secondStats.fileBytes}`)
  assert(secondStats.regularFiles === 0 && secondStats.fileBytes === 0,
    '二次目录同步不是零文件/零内容字节；不能宣称 .app 增量回传已验证')
  pass('目录产物二次 rsync 达到零常规文件、零内容字节')
  return { firstStats, firstElapsedMs, secondStats, secondElapsedMs }
}

async function installAndLaunch(options, facts, expectedArch, manifest) {
  const device = await resolveBootedDevice(options.device)
  const localFacts = await validateLocalApp(options.out, facts, expectedArch, manifest)
  await commandOrFail('simctl install', 'xcrun', ['simctl', 'install', device, options.out])
  const container = await commandOrFail('simctl get_app_container', 'xcrun', ['simctl', 'get_app_container', device, facts.bundleId, 'app'])
  assert(container.trim().length > 0, 'simctl get_app_container 未返回安装容器路径')

  const launch = await commandOrFail('simctl launch', 'xcrun', ['simctl', 'launch', '--terminate-running-process', device, facts.bundleId])
  // simctl 的标准成功输出是 `<bundle-id>: <pid>`，不是单独的数字；只接受尾部 PID，
  // 防止“launch 命令有任意文本输出”被误判为应用真正被拉起。
  const pidMatch = launch.trim().match(new RegExp(`^${facts.bundleId.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}:\\s*(\\d+)$`))
  assert(pidMatch, `simctl launch 未返回预期的 <bundle-id>: <pid>：${launch.trim()}`)
  const pid = pidMatch[1]
  await new Promise((resolveSleep) => setTimeout(resolveSleep, options.holdSeconds * 1000))

  // iOS Simulator runtime 不提供传统 /bin/ps；用 launchd 的 pid domain 验证 launch
  // 刚返回的**同一个 PID**仍在。不能退回全进程表按 executable 名模糊匹配，否则旧残留
  // 的同名进程会把一次启动后立即崩溃误报为存活。
  const processProbe = await command('xcrun', ['simctl', 'spawn', device, 'launchctl', 'print', `pid/${pid}`])
  printRaw(`simctl launchctl print pid/${pid}（exit=${processProbe.code}）`, `${processProbe.stdout}${processProbe.stderr}`)
  // `handle = <pid>` 必须按词边界锚定：`"handle = 123".includes("handle = 123")` 对 pid=1234
  // 的输出也为 true，会把相邻 PID 误判成同一进程存活（arch-investigator 反例）。前后都加 \b
  // 防 "subhandle = 123" 这类字段名误命中。
  const handlePattern = new RegExp(`\\bhandle\\s*=\\s*${pid}\\b`)
  assert(processProbe.code === 0 && handlePattern.test(processProbe.stdout) && !processProbe.stdout.includes('properties = slain'),
    `启动 ${options.holdSeconds}s 后 PID ${pid} 不再是存活的 Simulator 进程域；拒绝把“launch 返回 PID”或 launchctl 的 slain 占位记录当作持续运行`)

  pass(`模拟器安装、启动并在 ${options.holdSeconds}s 后确认同一 PID ${pid} 仍存活`)
  return { device, localFacts, pid, container: container.trim() }
}

async function main() {
  const options = parseArgs(process.argv.slice(2))
  assert(Number.isFinite(options.holdSeconds) && Number.isInteger(options.holdSeconds) && options.holdSeconds >= 0,
    '--hold-seconds 必须是非负整数')
  console.log(`模式=${options.mode}`)
  console.log(`远端=${options.remote}`)
  console.log(`远端产物=${options.remoteApp}`)
  console.log(`本机产物=${options.out}`)

  // simulator-e2e 先从当前工程配置取得可信 manager/token，再读 execution-scoped manifest；
  // 没有这份绑定证据就只能运行 sync-benchmark，绝不可借一个历史 app 宣称本次构建通过。
  const projectAuth = options.mode === 'simulator-e2e' ? discoverProjectAuth() : undefined
  const executionManifest = options.mode === 'simulator-e2e' ? await readExecutionManifest(options, projectAuth) : undefined
  if (options.mode === 'simulator-e2e') {
    assert(options.holdSeconds > 0, 'simulator-e2e 的 --hold-seconds 必须大于 0，不能把持续存活降为即时探针')
  }

  // 在远端读取或传输之前固定安装端架构。否则调用者把 expected-arch 写成 x86_64
  // 会先浪费一次 Apple-Silicon 主机上的大目录回传，最后才暴露它不是可安装目标。
  const simulatorHostArch = options.mode === 'simulator-e2e' ? await localMachineArch() : undefined
  const expectedArch = options.expectedArch ?? simulatorHostArch
  if (options.mode === 'simulator-e2e') {
    console.log(`模拟器安装目标架构：host=${simulatorHostArch} expected=${expectedArch}`)
    assert(expectedArch === simulatorHostArch,
      `simulator-e2e 的 expectedArch 必须等于实际安装端架构：host=${simulatorHostArch} expected=${expectedArch}；不允许用调用参数绕过“架构跟随安装机”`)
  }

  await assertRemoteNoFollowPath(options.remote, options.remoteApp, '传输前', executionManifest?.stagingRoot)
  const facts = await inspectRemoteAppViaStdin(options)
  const remoteDigestBefore = await treeDigestRemote(options.remote, options.remoteApp)
  console.log(`远端传输前目录树摘要：entries=${remoteDigestBefore.entries} sha256=${remoteDigestBefore.sha256}`)
  verifyExecutionManifestFacts(executionManifest, facts, remoteDigestBefore)

  await syncApp(options)

  await assertRemoteNoFollowPath(options.remote, options.remoteApp, '传输后', executionManifest?.stagingRoot)
  const remoteDigestAfter = await treeDigestRemote(options.remote, options.remoteApp)
  console.log(`远端传输后目录树摘要：entries=${remoteDigestAfter.entries} sha256=${remoteDigestAfter.sha256}`)
  assert(remoteDigestBefore.entries === remoteDigestAfter.entries && remoteDigestBefore.sha256 === remoteDigestAfter.sha256,
    '远端 .app 在同步期间发生变化；拒绝把非稳定快照作为当前 execution 的产物')
  pass('远端 .app 在同步前后目录树摘要一致，传输源稳定')
  verifyExecutionManifestFacts(executionManifest, facts, remoteDigestAfter)

  const localDigest = await treeDigestLocal(options.out)
  console.log(`本机目录树摘要：entries=${localDigest.entries} sha256=${localDigest.sha256}`)
  assert(remoteDigestAfter.entries === localDigest.entries && remoteDigestAfter.sha256 === localDigest.sha256,
    '远端传输后目录树与本机 SHA-256 不一致；传输路径不可验收')
  if (executionManifest) {
    assert(localDigest.sha256 === executionManifest.artifact.treeSha256,
      `本机目录树 SHA-256 与 execution manifest 不一致：local=${localDigest.sha256}，manifest=${executionManifest.artifact.treeSha256}`)
  }
  pass('远端与本机目录树逐项 SHA-256、类型、权限和符号链接一致')
  await verifyTransferredExecutable(options.out, facts, executionManifest)

  if (options.mode === 'sync-benchmark') {
    console.log(`\n同步基准完成。远端 Mach-O 架构切片：${facts.architectures.join(',')}`)
    console.log('此模式只证明已有目录产物的回传与二次增量；没有 execution manifest，不得作为本次构建产物同源、架构匹配、simctl install 或 app 启动通过的依据。')
    return
  }

  assert(simulatorHostArch, 'simulator-e2e 缺少本机架构事实')
  assert(sameStringSet(facts.architectures, [simulatorHostArch]),
    `远端 .app 架构切片与安装端不匹配：期望=${simulatorHostArch}，实际=${facts.architectures.join(',')}。拒绝先传输再以 simctl 失败作为“E2E 通过”。`)
  await installAndLaunch(options, facts, simulatorHostArch, executionManifest)
  console.log('\n完整模拟器 E2E 通过：execution manifest 绑定本次 job/execution/source/facts/artifact → 远端有效 .app → 目录同步 → 树 SHA-256 一致 → 二次同步为零 → 架构匹配 → install → launch → 同 PID 存活。')
}

main().catch((error) => {
  console.error(`\nE2E 失败：${error instanceof Error ? error.message : String(error)}`)
  process.exit(1)
})
