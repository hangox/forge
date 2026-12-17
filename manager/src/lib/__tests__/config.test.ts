// manager/src/lib/__tests__/config.test.ts
//
// loadConfig() 原来零测试覆盖（全仓库只有 index.ts 和定义本身引用它，manager/src/lib/
// 是唯一没有 __tests__ 目录的一层）。本次顺手建起来，核心动机是本次 WAL/幽灵事故排查中
// 发现的真问题：dbPath 原来缺省 fallback 到容器内路径，失败模式完全静默（服务照常启动，
// 数据却悄悄落进可写层，容器一重启就凭空消失）——改成跟 bootstrapKey 对称的"缺失即
// throw"之后，这条行为必须有测试钉住，不能再退回沉默 fallback。

import { describe, expect, test } from 'vitest'
import { BUILD_INFO_FALLBACK, loadConfig } from '../config.ts'

// loadConfig(env) 的签名本来就支持传自定义 env 对象（不是必须读真实 process.env），
// 测试全程用手造的 env，不碰 process.env，没有全局状态污染/环境隔离问题。
const BASE_ENV = { FORGE_DB_PATH: '/data/forge.db', FORGE_BOOTSTRAP_KEY: 'bootstrap-key-for-test' }

describe('loadConfig', () => {
  test('全部环境变量齐全时，按原样解析出 Config', () => {
    const config = loadConfig({ ...BASE_ENV, FORGE_PORT: '9000' })
    expect(config).toEqual({
      port: 9000,
      dbPath: '/data/forge.db',
      bootstrapKey: 'bootstrap-key-for-test',
      protocolCompatibility: 'observe',
      capabilityTtlSeconds: 600,
      workspaceCapabilityTtlSeconds: 300,
      capabilityClockSkewSeconds: 30,
      capabilityPreviousPublicKeysPath: null,
      relayUrls: [],
      allowHttpRelay: false,
      reportsAllowClear: false,
      endpointAddressTtlSeconds: 120,
      // 构建期注入（2026-09-15）：本用例的 env 里没有这两个变量 ⇒ 落在兜底值上。
      managerVersion: 'dev',
      managerCommit: 'local',
      // CLI 分发（docs/design/24 §5.5）：三处配置里**只有种子目录**有默认值——它是镜像内
      // 只读输入，不是持久化输出。存储目录与凭据都不该出现在这里（凭据已改到 tokens 表）。
      clientReleasesSeedDir: '/app/client-releases-seed',
    })
  })

  describe('CLI 分发配置（docs/design/24 §5.5）', () => {
    test('FORGE_CLIENT_RELEASES_DIR 未配置 → undefined（功能关闭，不 fallback 到任何路径）', () => {
      expect(loadConfig(BASE_ENV).clientReleasesDir).toBeUndefined()
    })

    test('🔴 FORGE_CLIENT_RELEASES_DIR 配成空字符串 → 同样算未配置', () => {
      // 这是 compose 里 `FORGE_CLIENT_RELEASES_DIR=` 的常见误配。把它当成"配了"会让字节
      // 落进 resolve(root,'objects/…') 得到的**当前工作目录**下——即容器可写层，
      // 正是 reportsDir 那条注释点名的静默数据丢失形态。
      expect(loadConfig({ ...BASE_ENV, FORGE_CLIENT_RELEASES_DIR: '' }).clientReleasesDir).toBeUndefined()
    })

    test('配了目录则原样返回；种子目录与插件目录可独立通过环境变量覆盖', () => {
      const c = loadConfig({
        ...BASE_ENV,
        FORGE_CLIENT_RELEASES_DIR: '/data/client-releases',
        FORGE_CLIENT_RELEASES_SEED_DIR: '/tmp/seed',
        FORGE_PLUGIN_RELEASES_DIR: '/data/plugin-releases',
      })
      expect(c.clientReleasesDir).toBe('/data/client-releases')
      expect(c.clientReleasesSeedDir).toBe('/tmp/seed')
      expect(c.pluginReleasesDir).toBe('/data/plugin-releases')
      expect(loadConfig({ ...BASE_ENV, FORGE_PLUGIN_RELEASES_DIR: '' }).pluginReleasesDir).toBeUndefined()
    })

    test('🔴 不再读 FORGE_RELEASE_KEY：设了它也不进 Config（§6.5 改稿，凭据在 tokens 表）', () => {
      const c = loadConfig({ ...BASE_ENV, FORGE_RELEASE_KEY: 'should-be-ignored' })
      expect('releaseKey' in c).toBe(false)
      // 断言"manager 里没有这个字段"而不是只断言"值没被读进去"：前者能挡住有人顺手把
      // env 读取加回来（那会同时造出两条鉴权路径，而 §10 要的正是只有一条）。
      expect(Object.keys(c).filter((k) => /release/i.test(k)).sort()).toEqual(
        ['clientReleasesDir', 'clientReleasesSeedDir', 'pluginReleasesDir'].filter((k) => k in c),
      )
    })
  })

  describe('构建期版本信息（2026-09-15，管理页 `manager <version> · <commit>`）', () => {
    test('两个变量都没配 → 兜底到 "dev"/"local"（本地 npm run dev 的正常形态，不是错误）', () => {
      const c = loadConfig(BASE_ENV)
      expect(c.managerVersion).toBe(BUILD_INFO_FALLBACK.version)
      expect(c.managerCommit).toBe(BUILD_INFO_FALLBACK.commit)
    })

    test('🔴 配成空字符串 → 同样算没配（compose 里 `FORGE_MANAGER_VERSION=` 的常见误配）', () => {
      // 把空串当成"配了"会让页面上显示一个空白的版本号——那既不是"不知道"也不是"某个版本"，
      // 而是第三种谁也解释不了的状态（同 clientReleasesDir 那条用例的判法）。
      const c = loadConfig({ ...BASE_ENV, FORGE_MANAGER_VERSION: '', FORGE_MANAGER_COMMIT: '' })
      expect(c.managerVersion).toBe(BUILD_INFO_FALLBACK.version)
      expect(c.managerCommit).toBe(BUILD_INFO_FALLBACK.commit)
    })

    test('CI 用 --build-arg 传进来时原样保留（这就是线上读到的那条路径）', () => {
      const c = loadConfig({ ...BASE_ENV, FORGE_MANAGER_VERSION: '0.14.1', FORGE_MANAGER_COMMIT: 'a1b2c3d' })
      expect(c.managerVersion).toBe('0.14.1')
      expect(c.managerCommit).toBe('a1b2c3d')
    })
  })

  test('capability TTL 默认 600/300/30，可显式覆盖', () => {
    const config = loadConfig({
      ...BASE_ENV,
      FORGE_CAPABILITY_TTL_SECONDS: '900',
      FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS: '450',
      FORGE_CAPABILITY_CLOCK_SKEW_SECONDS: '60',
    })
    expect(config.capabilityTtlSeconds).toBe(900)
    expect(config.workspaceCapabilityTtlSeconds).toBe(450)
    expect(config.capabilityClockSkewSeconds).toBe(60)
  })

  test('capability TTL 越界（<60 或 >3600）→ 拒绝启动', () => {
    expect(() => loadConfig({ ...BASE_ENV, FORGE_CAPABILITY_TTL_SECONDS: '59' })).toThrow(
      /FORGE_CAPABILITY_TTL_SECONDS 必须在 60～3600 秒之间/,
    )
    expect(() => loadConfig({ ...BASE_ENV, FORGE_CAPABILITY_TTL_SECONDS: '3601' })).toThrow(
      /FORGE_CAPABILITY_TTL_SECONDS 必须在 60～3600 秒之间/,
    )
    expect(() => loadConfig({ ...BASE_ENV, FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS: '59' })).toThrow(
      /FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS 必须在 60～3600 秒之间/,
    )
  })

  test('workspace TTL 大于 job TTL → 拒绝启动', () => {
    expect(() =>
      loadConfig({ ...BASE_ENV, FORGE_CAPABILITY_TTL_SECONDS: '300', FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS: '301' }),
    ).toThrow(/FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS.*不能大于.*FORGE_CAPABILITY_TTL_SECONDS/)
  })

  test('FORGE_PORT 未设置时，落回文档"已定"的默认值 7878', () => {
    const config = loadConfig({ ...BASE_ENV })
    expect(config.port).toBe(7878)
  })

  test('FORGE_PROTOCOL_COMPATIBILITY 缺省 observe，可显式切到 enforce，非法值立即拒绝启动', () => {
    expect(loadConfig({ ...BASE_ENV }).protocolCompatibility).toBe('observe')
    expect(loadConfig({ ...BASE_ENV, FORGE_PROTOCOL_COMPATIBILITY: 'enforce' }).protocolCompatibility).toBe('enforce')
    expect(() => loadConfig({ ...BASE_ENV, FORGE_PROTOCOL_COMPATIBILITY: 'strict' })).toThrow(
      /FORGE_PROTOCOL_COMPATIBILITY 只能是 observe 或 enforce/,
    )
  })

  test('FORGE_PORT 是非法端口号（0/负数/非数字）时，显式 throw', () => {
    expect(() => loadConfig({ ...BASE_ENV, FORGE_PORT: '0' })).toThrow(/FORGE_PORT 不是合法端口号/)
    expect(() => loadConfig({ ...BASE_ENV, FORGE_PORT: '-1' })).toThrow(/FORGE_PORT 不是合法端口号/)
    expect(() => loadConfig({ ...BASE_ENV, FORGE_PORT: 'not-a-number' })).toThrow(/FORGE_PORT 不是合法端口号/)
  })

  test('FORGE_DB_PATH 未设置（key 完全不存在）时，显式 throw，不再 fallback 到容器内路径', () => {
    const env = { FORGE_BOOTSTRAP_KEY: BASE_ENV.FORGE_BOOTSTRAP_KEY }
    expect(() => loadConfig(env)).toThrow(/FORGE_DB_PATH 环境变量未设置/)
  })

  test('FORGE_DB_PATH 是空字符串（key 存在但值为空）时，同样显式 throw', () => {
    // "没设"在实际部署里有两种形态：变量压根没出现 vs. 变量出现但值是空串
    // （比如 docker-compose environment 写了 key 没给 value）。两种都要挡住，
    // 不能只测其中一种就当覆盖完整。
    expect(() => loadConfig({ ...BASE_ENV, FORGE_DB_PATH: '' })).toThrow(/FORGE_DB_PATH 环境变量未设置/)
  })

  test('FORGE_BOOTSTRAP_KEY 未设置时，显式 throw（既有行为，顺手补上覆盖）', () => {
    const env = { FORGE_DB_PATH: BASE_ENV.FORGE_DB_PATH }
    expect(() => loadConfig(env)).toThrow(/FORGE_BOOTSTRAP_KEY 环境变量未设置/)
  })
})
