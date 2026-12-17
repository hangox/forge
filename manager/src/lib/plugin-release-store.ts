// manager/src/lib/plugin-release-store.ts
//
// 远端插件中心（docs/design/47 §3.2）的字节层：
//   ① 存储根目录解析：优先显式 `FORGE_PLUGIN_RELEASES_DIR`，未设但已设 `FORGE_CLIENT_RELEASES_DIR`
//      时默认落在 `<clientReleasesRoot>/plugins`；均未配时返回 null（503 关闭）。
//   ② 插件短名白名单：`^[a-z0-9][a-z0-9_-]{0,31}$`，严禁路径分隔符、`..` 或大写字符。
//   ③ 不可覆盖作用域路径：`objects/<name>/<version>/<platform>/<sha256>.gz`，直接复用
//      client-release-store.ts 的 stageIncomingAt / commitIncoming / openReleaseStream，
//      保证流式 gzip 校验、单包体积上限与 link+unlink 零覆盖语义完全同源。

import { join } from 'node:path'
import type { Config } from './config.ts'
import { ApiError } from './errors.ts'
import {
  clientReleaseLimits,
  clientReleasesRoot,
  commitIncoming,
  compareVersions,
  isClientReleasePlatform,
  KNOWN_CLIENT_RELEASE_PLATFORMS,
  openReleaseStream,
  releaseAbsPath,
  removeQuiet,
  requireCanonicalVersion,
  stageIncomingAt,
  type ClientReleasePlatform,
  type StageOutcome,
} from './client-release-store.ts'

export const PLUGIN_NAME_REGEX = /^[a-z0-9][a-z0-9_-]{0,31}$/

export function isValidPluginName(raw: string): boolean {
  return PLUGIN_NAME_REGEX.test(raw)
}

/** 唯一插件名校验入口：不合法立即回 400 INVALID_BODY，绝不进入磁盘路径拼接。 */
export function requireValidPluginName(raw: string | undefined): string {
  const name = raw ?? ''
  if (!isValidPluginName(name)) {
    throw new ApiError(
      'INVALID_BODY',
      `插件名必须匹配 ^[a-z0-9][a-z0-9_-]{0,31}$（不含 forge-plugin- 前缀），实际: ${raw ?? '(空)'}`,
    )
  }
  return name
}

/**
 * 解析插件对象存储根目录：
 *   1. 显式配置了 `FORGE_PLUGIN_RELEASES_DIR` -> 使用该目录；
 *   2. 否则若配置了 `FORGE_CLIENT_RELEASES_DIR` -> 默认 `<clientReleasesRoot>/plugins`；
 *   3. 两者均未配 -> null（所有读写端点明确 503 CLIENT_RELEASE_STORAGE_UNCONFIGURED）。
 */
export function pluginReleasesRoot(config: Config): string | null {
  if (config.pluginReleasesDir && config.pluginReleasesDir.length > 0) {
    return config.pluginReleasesDir
  }
  const clientRoot = clientReleasesRoot(config)
  if (clientRoot) {
    return join(clientRoot, 'plugins')
  }
  return null
}

/** 四元组作用域隔离路径：不同插件/版本/平台的冲突输家清理 orphan 时绝不误删在用文件。 */
export function pluginAssetRelPath(
  name: string,
  version: string,
  platform: ClientReleasePlatform,
  sha256: string,
): string {
  return `objects/${name}/${version}/${platform}/${sha256}.gz`
}

export async function stagePluginIncoming(
  root: string,
  name: string,
  version: string,
  platform: ClientReleasePlatform,
  body: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<StageOutcome> {
  return stageIncomingAt(
    root,
    `objects/${name}/${version}/${platform}`,
    (sha256) => pluginAssetRelPath(name, version, platform, sha256),
    body,
    maxBytes,
  )
}

export {
  clientReleaseLimits as pluginReleaseLimits,
  commitIncoming,
  compareVersions,
  isClientReleasePlatform,
  KNOWN_CLIENT_RELEASE_PLATFORMS,
  openReleaseStream,
  releaseAbsPath,
  removeQuiet,
  requireCanonicalVersion,
  type ClientReleasePlatform,
}
