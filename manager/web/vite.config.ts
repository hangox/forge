import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { readBuildInfo } from './src/lib/build-info.ts'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

// 后端端口默认 7878（06 篇「部署」/ 04 篇「dev 代理」），可用 FORGE_MANAGER_PORT 覆盖——
// 本地偶尔需要在非默认端口起 manager（例如默认端口被占用）时不用手改这个文件。
const managerTarget = `http://localhost:${process.env.FORGE_MANAGER_PORT ?? 7878}`

/**
 * 产出 `dist/build-info.json`（2026-09-17，web 容器启动日志打版本用，见
 * `manager/web-server/server.mjs`）。**复用 `readBuildInfo`，不在这里自己再判一遍空串/兜底**
 * ——这个文件里的值必须与运行期 `WEB_BUILD_INFO`（`import.meta.env` 那条路）逐字一致，两套
 * 判定逻辑分叉的话，`dist/build-info.json` 里的值与页面上显示的值就可能对不上，而这件事
 * 不会有任何东西报错（见 `lib/build-info.ts` 文件头）。
 *
 * 这里读的是 `process.env`——`vite.config.ts` 跑在 Node，此刻 `import.meta.env` 那套静态替换
 * 还没发生（那是 `vite build` 打包各个模块时才做的事），`readBuildInfo` 的参数类型故意写成
 * `Record<string, unknown>` 就是为了让这两处都能直接传各自手头的 env 对象。
 */
function buildInfoPlugin(): Plugin {
  return {
    name: 'forge-web-build-info',
    generateBundle() {
      const info = readBuildInfo(process.env)
      this.emitFile({
        type: 'asset',
        fileName: 'build-info.json',
        source: `${JSON.stringify(info)}\n`,
      })
    },
  }
}

// https://vite.dev/config/
export default defineConfig(({ command }) => {
  // 🔴 触发条件必须是「tag 流水线」（`CI_COMMIT_TAG` 存在），绝不能写成 `CI`：`test-web`
  // 这个 MR/main 门禁跑的也是 `cd manager/web && npm ci && npm run build`
  // （`scripts/ci/src/registry.ts:363`，该 script 被 `scripts/ci/test/golden/job-scripts.json`
  // 逐字钉住）。写成 `CI` ⇒ 每次推 main 假红，而症状看起来像"守卫太严"，很容易被人用放宽
  // 条件的方式"修好"，从而把守卫废掉。空串与未定义同样判为缺失（同 `readBuildInfo` 的口径），
  // 因为 `${CI_COMMIT_TAG#v}` 在未定义时展开成空串，`VITE_FORGE_WEB_VERSION=""` 与"忘了写"
  // 在产物上一模一样。
  //
  // 🔴 **2026-09-17 v0.21.0 发布事故补的一条：单看 `CI_COMMIT_TAG` 不够。** tag 流水线上
  // **所有** job 都带着 `CI_COMMIT_TAG`（不止发布 job），包括 `test-web` 这个门禁——它在 tag
  // 上同样会跑一次**不带注入**的 `npm run build`（同一份 script，MR/main/tag 三种流水线复用），
  // 守卫因此在它身上触发、把整条发布链堵死。而这条路径**main 上验不出来**：main pipeline 的
  // `CI_COMMIT_TAG` 未定义，守卫根本不触发——是"只在 tag 上跑的代码，打了 tag 才知道对不对"
  // 的又一个实例。
  //
  // ⇒ 加一个 `CI_JOB_NAME` 排除，且用**反向排除（`test-` 前缀不触发）**，不用**正向白名单
  // （只有 `build-web-dist` 触发）**——两种写法的失效方向不同：
  //   反向排除：将来某个不叫 `test-*` 的 job 在 tag 流水线上跑了不带注入的 `npm run build`
  //             ⇒ 守卫仍会触发、**会红、会被发现**；
  //   正向白名单：将来新增一个真的需要注入的发布 job，但忘了把它的名字加进白名单
  //             ⇒ 守卫在它身上**静默不生效**——这正是本仓库最忌讳的那类失效（错了但什么都不响）。
  // ⇒ 选反向排除，代价是"漏排除"会显式报错（能改），比"漏白名单"静默放行（不会被发现）安全。
  const jobName = process.env.CI_JOB_NAME ?? ''
  if (command === 'build' && process.env.CI_COMMIT_TAG !== undefined && !jobName.startsWith('test-')) {
    for (const name of ['VITE_FORGE_WEB_VERSION', 'VITE_FORGE_WEB_COMMIT']) {
      const value = process.env[name]
      if (!value || value.trim().length === 0) {
        throw new Error(
          `[vite.config] 发布构建（CI_COMMIT_TAG=${process.env.CI_COMMIT_TAG}）缺少 ${name}，` +
            '这会让 web 容器的版本行静默退化成 dev · local（见 src/lib/build-info.ts 文件头）。',
        )
      }
    }
  }

  return {
    plugins: [react(), tailwindcss(), buildInfoPlugin()],
    resolve: {
      alias: {
        '@': path.resolve(__dirname, './src'),
        '@schema': path.resolve(__dirname, '../schema'),
      },
    },
    server: {
      proxy: {
        '/api': { target: managerTarget, changeOrigin: true },
        '/v1': { target: managerTarget, changeOrigin: true },
        // `/healthz` 也要转——它是管理页 `manager <version> · <commit>`（侧边栏底部、job 详情页
        // 头部）的数据源。不转的话 dev/e2e 下这个请求会被 Vite 的 SPA 回落接住、返回 index.html，
        // 前端拿到一坨 HTML 解析失败 ⇒ 版本行静默消失，而"代理没接住"和"manager 没给版本"
        // 在页面上长得完全一样（本仓库 §91 那一族）。生产是同源（web 与 manager 同一个域名），
        // 只有 dev/e2e 需要这一行。
        '/healthz': { target: managerTarget, changeOrigin: true },
      },
    },
  }
})
