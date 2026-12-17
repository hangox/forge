// manager/src/lib/config.ts
//
// 启动配置：全部来自环境变量，不落库（docs/manager/01-数据模型.md「迁移与初始化」：
// FORGE_BOOTSTRAP_KEY 明确要求"不落库"；docs/manager/06-部署.md 的 docker-compose 例子里
// FORGE_DB_PATH/FORGE_BOOTSTRAP_KEY 都是 environment 注入）。
// 端口 7878 是 docs/manager/06 §运维要点"已定"的值，默认值给它，不强制环境变量必填。

export type ProtocolCompatibilityMode = 'observe' | 'enforce'

/**
 * 构建期版本信息缺失时的兜底值（2026-09-15）。**只在这里定义一份**：`loadConfig` 与读取方
 * （`app.ts` 的 `/healthz`）共用它。不写成两处字面量，是因为两处不一致时不会有任何东西报错，
 * 只会让页面上出现一个**从来没存在过的版本号**（本仓库 §91 那一族）。
 */
export const BUILD_INFO_FALLBACK = { version: 'dev', commit: 'local' } as const

export interface Config {
  port: number
  dbPath: string
  bootstrapKey: string
  /**
   * 构建期注入的镜像版本与 commit 短 sha（2026-09-15），管理页用它显示
   * `manager <version> · <commit>`。出口是 `GET /healthz` 的两个字段——那是"所有客户端都会
   * 探测"的端点，加两个恒定字段不改变任何既有探针的语义。
   *
   * 【为什么是可选（同 capabilityTtlSeconds/endpointAddressTtlSeconds 那一批的判法）】它跟
   * "有没有配 FORGE_REPORTS_DIR"不是一类问题：这两个值**永远有答案**，缺省就是"不知道是哪个
   * 构建"（见 `BUILD_INFO_FALLBACK`）。标成可选是为了让手搓 Config 的测试（全仓 25 处只关心
   * 自己那一个字段）不必为一行展示性小字补两个字段；`loadConfig` 一定会填上它们。
   * 读取方一律 `config.managerVersion ?? BUILD_INFO_FALLBACK.version`——**不要**各自写一个字面量。
   */
  managerVersion?: string
  managerCommit?: string
  /** observe 保持 #58 的纯诊断；enforce 只向 protocol=compatible 的 runner 分配新 job。 */
  protocolCompatibility: ProtocolCompatibilityMode
  // D 档 T08：capability 签发相关。全部可选——测试/未启用 Iroh 的场景不配这些字段，createApp
  // 里 capabilitySigner 会是 null（见 app.ts）；生产环境配了 privateKeyPath + activeKid 后，
  // CapabilitySigner.load 会读 key 文件（缺失/非 Ed25519 即启动失败）。
  capabilityPrivateKeyPath?: string
  capabilityActiveKid?: string
  capabilityPreviousPublicKeysPath?: string | null
  capabilityTtlSeconds?: number
  workspaceCapabilityTtlSeconds?: number
  capabilityClockSkewSeconds?: number
  // D 档 T09：Iroh Relay 与 Endpoint 地址相关。可选——未启用 Iroh 的场景（测试）不配。
  // relayUrls 自 2026-08-28（docs/manager/08 ①a）起只是 relays 表的**首次种子**，运行时
  // 真相源在 DB（lib/relay-list.ts）；allowHttpRelay 是种子与热更共用的 https 豁免开关。
  relayUrls?: string[]
  allowHttpRelay?: boolean
  relayAccessBearerToken?: string
  endpointAddressTtlSeconds?: number
  // 客户端日志上传（POST /v1/reports）：报告包的存储根目录，来自 FORGE_REPORTS_DIR。
  //
  // 【为什么可选、而不是像 dbPath 那样缺失即拒绝启动】dbPath 是 manager 的命脉，缺了整个
  // 服务没有意义；报告存储是一个附加的排障通道，为它把整个调度中心拦在启动线外不成比例。
  // 但**也不给默认值**——"缺省 fallback 到容器内某个路径"正是 dbPath 踩过的静默数据丢失
  // （上面那段注释），报告目录还多一层风险：它会持续写入到磁盘写满，落在容器可写层/系统盘
  // 上时炸的是整台机器。所以这里的行为是：不配 = 功能关闭，上传方收到 503
  // REPORT_STORAGE_UNCONFIGURED（明确说得出来的拒绝，不是静默丢弃），部署文档
  //（docs/manager/06-部署.md「客户端日志上传的存储目录」）要求它必须指向大盘。
  reportsDir?: string
  /** 一键清空（DELETE /api/reports）的 opt-in 开关（FORGE_REPORTS_ALLOW_CLEAR=true）。
   *  不开 = 路由根本不注册——"这个目录可以被整目录清空"是运维必须显式接受的语义，
   *  默认部署不该有这个端点（防 FORGE_REPORTS_DIR 误配成 /、$HOME 这类共享目录时
   *  清空接口扫掉无关文件；仿 FORGE_ALLOW_HTTP_RELAY 的豁免开关先例）。 */
  reportsAllowClear?: boolean
  // 三个限额（单份上限 / 总容量上限 / 保留期）——**只给测试注入用**。生产路径由
  // lib/constants.ts 的 REPORT_MAX_BYTES / REPORT_TOTAL_CAP_BYTES / REPORT_RETENTION_MS
  // 决定，loadConfig 不从环境变量填这三个字段（理由见 constants.ts 那段注释：这是产品决策
  // 不是环境事实）。测试要用 200MB/200GB 的真值造数据是不现实的，所以留这个注入口。
  reportMaxBytes?: number
  reportTotalCapBytes?: number
  reportRetentionMs?: number
  // ─── CLI 分发（docs/design/24 §5.5）───
  /**
   * forge CLI release 的存储根目录，来自 `FORGE_CLIENT_RELEASES_DIR`，**没有默认值**。
   *
   * 与 `reportsDir` 同一个道理、同一个先例（见上面 reportsDir 那一大段注释）：不配 = 功能
   * 关闭，所有 release 读写端点明确 503 `CLIENT_RELEASE_STORAGE_UNCONFIGURED`，
   * **绝不落到容器可写层**。release 目录还多一层理由——它是 `curl | bash` 的字节来源，
   * 落在容器可写层上等于"下次容器重建，全公司的开发机突然装不到 CLI 了"，
   * 而这件事在容器活着的时候完全无声。
   */
  clientReleasesDir?: string
  /**
   * 镜像内置种子的目录（24 §5.3）。默认值给的是 Dockerfile 里的固定路径
   * `/app/client-releases-seed`——⚠️ 这是三处 CLI 分发配置里**唯一**允许有默认值的一个，
   * 因为它是镜像内的**只读**输入，不是持久化输出：给默认值不会产生"数据静默写进容器可写层"
   * 那个失败模式，只会让"忘了配"退化成"这个镜像本来就没带种子"（→ 按 §5.3 响亮失败）。
   */
  clientReleasesSeedDir?: string
  /** 单份 asset 上限，只给测试注入用（同 reportMaxBytes 的口径，生产走 constants.ts）。 */
  clientReleaseMaxBytes?: number
  /**
   * 远端插件中心的存储根目录（docs/design/47 §3.2），来自 `FORGE_PLUGIN_RELEASES_DIR`。
   * 未显式设置但 `clientReleasesDir` 已配置时，默认落在 `<clientReleasesDir>/plugins`；
   * 两者均未配置时插件分发读写端点返回 503 `CLIENT_RELEASE_STORAGE_UNCONFIGURED`。
   */
  pluginReleasesDir?: string
}

function parsePositiveInt(raw: string | undefined, name: string): number | undefined {
  if (raw === undefined || raw.length === 0) return undefined
  const n = Number(raw)
  if (!Number.isInteger(n) || n <= 0) throw new Error(`${name} 不是合法正整数: ${raw}`)
  return n
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): Config {
  const port = env.FORGE_PORT ? Number(env.FORGE_PORT) : 7878
  if (!Number.isInteger(port) || port <= 0) {
    throw new Error(`FORGE_PORT 不是合法端口号: ${env.FORGE_PORT}`)
  }

  // 【本次 WAL/幽灵事故排查发现，reviewer 复审改法】原来这里缺省 fallback 到容器内
  // `manager/data/forge.db`——这个失败模式完全静默：部署时忘配 FORGE_DB_PATH，服务照常
  // 启动、所有请求正常响应，只是数据落进了容器可写层而不是宿主机挂载卷，容器一重启数据
  // 凭空消失。跟 bootstrapKey 对称，改成缺失即 throw：项目自己文档化的跑法
  // （scripts/smoke-main-path.ts 文件头示例）本来就要求显式设 FORGE_DB_PATH，"留个默认值
  // 方便零配置本地跑"这个初衷也早被 bootstrapKey 的必填检查废掉了（不设任何环境变量的
  // `npm run dev` 今天已经在 bootstrapKey 那关失败），这个 fallback 分支只有风险没有收益。
  const dbPath = env.FORGE_DB_PATH
  if (!dbPath || dbPath.length === 0) {
    throw new Error(
      'FORGE_DB_PATH 环境变量未设置——SQLite 持久化文件路径，必须显式指定并挂载到宿主卷' +
        '（docs/manager/06-部署.md），缺省不再 fallback 到容器内路径，避免数据静默丢失。',
    )
  }

  const bootstrapKey = env.FORGE_BOOTSTRAP_KEY
  if (!bootstrapKey || bootstrapKey.length === 0) {
    throw new Error(
      'FORGE_BOOTSTRAP_KEY 环境变量未设置——注册设备/runner 需要它（manager/01「迁移与初始化」）。',
    )
  }

  // 构建期注入的版本/commit（2026-09-15）：见 Config 里这两个字段的文档。
  // **不给"缺失就报错"**——它们只喂管理页一行小字，为它把调度中心拦在启动线外不成比例
  // （同 reportsDir 那条判据）。空字符串同样按"没配"处理：`FORGE_MANAGER_VERSION=` 是
  // compose 里最常见的"以为配了"写法（config.ts 里 clientReleasesDir 那两行同款判法）。
  const managerVersion =
    env.FORGE_MANAGER_VERSION && env.FORGE_MANAGER_VERSION.length > 0
      ? env.FORGE_MANAGER_VERSION
      : BUILD_INFO_FALLBACK.version
  const managerCommit =
    env.FORGE_MANAGER_COMMIT && env.FORGE_MANAGER_COMMIT.length > 0
      ? env.FORGE_MANAGER_COMMIT
      : BUILD_INFO_FALLBACK.commit

  const protocolCompatibility = env.FORGE_PROTOCOL_COMPATIBILITY ?? 'observe'
  if (protocolCompatibility !== 'observe' && protocolCompatibility !== 'enforce') {
    throw new Error(
      `FORGE_PROTOCOL_COMPATIBILITY 只能是 observe 或 enforce，实际: ${protocolCompatibility}`,
    )
  }

  // D 档 T08：capability 配置（13-02 §3.1）。TTL 有默认值；key 路径/activeKid 可选（缺了不在这
  // 里拦，CapabilitySigner.load 读到缺失 key 路径才抛「启动失败」）。relayUrls/relayAccessBearerToken/
  // endpointAddressTtlSeconds 是 T09 的字段，这里不加。
  const capabilityTtlSeconds = parsePositiveInt(env.FORGE_CAPABILITY_TTL_SECONDS, 'FORGE_CAPABILITY_TTL_SECONDS') ?? 600
  const workspaceCapabilityTtlSeconds =
    parsePositiveInt(env.FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS, 'FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS') ?? 300
  const capabilityClockSkewSeconds =
    parsePositiveInt(env.FORGE_CAPABILITY_CLOCK_SKEW_SECONDS, 'FORGE_CAPABILITY_CLOCK_SKEW_SECONDS') ?? 30

  // 13-02 §3.1 校验：TTL 60～3600 秒，且 workspace ≤ job（workspace 能力存活窗口不能比 job 长）。
  for (const [name, value] of [
    ['FORGE_CAPABILITY_TTL_SECONDS', capabilityTtlSeconds],
    ['FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS', workspaceCapabilityTtlSeconds],
  ] as const) {
    if (value < 60 || value > 3600) throw new Error(`${name} 必须在 60～3600 秒之间，实际: ${value}`)
  }
  if (workspaceCapabilityTtlSeconds > capabilityTtlSeconds) {
    throw new Error(
      `FORGE_WORKSPACE_CAPABILITY_TTL_SECONDS(${workspaceCapabilityTtlSeconds}) 不能大于 FORGE_CAPABILITY_TTL_SECONDS(${capabilityTtlSeconds})`,
    )
  }

  // D 档 T09：Relay URLs（逗号分隔）+ Endpoint 地址 TTL。Relay 是可选功能，不配则空数组；
  // 配了但非 https（且没开 FORGE_ALLOW_HTTP_RELAY=true，仅测试环境）→ 拒绝启动。
  const relayUrls = (env.FORGE_IROH_RELAY_URLS ?? '')
    .split(',')
    .map((s) => s.trim())
    .filter((s) => s.length > 0)
  const allowHttpRelay = env.FORGE_ALLOW_HTTP_RELAY === 'true'
  for (const url of relayUrls) {
    if (!url.startsWith('https://') && !allowHttpRelay) {
      throw new Error(`FORGE_IROH_RELAY_URLS 必须是 https（测试环境可设 FORGE_ALLOW_HTTP_RELAY=true），实际: ${url}`)
    }
  }
  const endpointAddressTtlSeconds =
    parsePositiveInt(env.FORGE_ENDPOINT_ADDRESS_TTL_SECONDS, 'FORGE_ENDPOINT_ADDRESS_TTL_SECONDS') ?? 120

  return {
    port,
    dbPath,
    bootstrapKey,
    managerVersion,
    managerCommit,
    protocolCompatibility,
    capabilityPrivateKeyPath: env.FORGE_CAPABILITY_PRIVATE_KEY_PATH,
    capabilityActiveKid: env.FORGE_CAPABILITY_ACTIVE_KID,
    capabilityPreviousPublicKeysPath: env.FORGE_CAPABILITY_PREVIOUS_KEYS_PATH ?? null,
    capabilityTtlSeconds,
    workspaceCapabilityTtlSeconds,
    capabilityClockSkewSeconds,
    relayUrls,
    allowHttpRelay,
    relayAccessBearerToken: env.FORGE_IROH_RELAY_ACCESS_TOKEN,
    endpointAddressTtlSeconds,
    // 缺失时保持 undefined（= 报告上传功能关闭并显式拒绝），不 fallback 到任何路径。
    reportsDir: env.FORGE_REPORTS_DIR && env.FORGE_REPORTS_DIR.length > 0 ? env.FORGE_REPORTS_DIR : undefined,
    reportsAllowClear: env.FORGE_REPORTS_ALLOW_CLEAR === 'true',
    // CLI 分发（docs/design/24 §5.5）。两个目录字段都遵循"空字符串等同于没配"这条既有判法
    // （reportsDir 那行同款）——`FORGE_CLIENT_RELEASES_DIR=` 在 compose 里是最常见的
    // "以为配了"写法，把它当成配了会把字节写进容器可写层。
    clientReleasesDir: env.FORGE_CLIENT_RELEASES_DIR && env.FORGE_CLIENT_RELEASES_DIR.length > 0 ? env.FORGE_CLIENT_RELEASES_DIR : undefined,
    clientReleasesSeedDir:
      env.FORGE_CLIENT_RELEASES_SEED_DIR && env.FORGE_CLIENT_RELEASES_SEED_DIR.length > 0
        ? env.FORGE_CLIENT_RELEASES_SEED_DIR
        : '/app/client-releases-seed',
    pluginReleasesDir:
      env.FORGE_PLUGIN_RELEASES_DIR && env.FORGE_PLUGIN_RELEASES_DIR.length > 0
        ? env.FORGE_PLUGIN_RELEASES_DIR
        : undefined,
    // ⚠️ 发布凭据**不在这里读**：docs/design/24 §6.5 改稿后它是一条 tokens 表里的
    // kind='release' 行（管理页创建/轮换/撤销），不再有 FORGE_RELEASE_KEY 这个环境变量。
    // GitLab CI 侧仍然有一个同名变量，但那是"存放从管理页建出来的 token 明文"的容器，
    // manager 自己不读它——所以这里连"未配置"这个状态都不存在，未创建 token 时
    // /v1/admin/client-releases/* 一律 401 BAD_RELEASE_KEY（查不到有效行）。
  }
}
