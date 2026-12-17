// manager/web/src/lib/build-info.ts
//
// web 容器自己的版本自报（2026-09-17）——manager 有 `GET /healthz` 报 `version`/`commit`
// （见 `use-manager-version.ts`），而 web 是**静态前端容器**，没有任何运行时端点可以问它
// "你是哪个 commit 编的"；唯一的机会窗口是**构建期**：CI 打 tag 时把 `VITE_FORGE_WEB_VERSION`
// / `VITE_FORGE_WEB_COMMIT` 两个环境变量传给 `vite build`，Vite 原生把 `VITE_` 前缀的变量
// 静态替换进 `import.meta.env`，值就此烤死在 bundle 里。
//
// 【为什么要有这个文件，而不是各处直接读 `import.meta.env.VITE_FORGE_WEB_VERSION`】
// 两处需要它：运行期页面组件（走 `import.meta.env`）、构建期 `vite.config.ts` 的
// `generateBundle` 钩子（走 `process.env`，因为它跑在 Node，`import.meta.env` 那套静态替换
// 还没发生）。两处的"缺失时怎么办"必须是同一套判定——写两份的话，`dist/build-info.json`
// 里的值与页面上实际显示的值就可能不一致，而这个不一致不会有任何东西报错（本仓库 §91 那一族）。
// `readBuildInfo` 是这两处共用的**唯一**判定逻辑，参数类型故意写成 `Record<string, unknown>`
// 而不是 `ImportMetaEnv`，两边都能直接传自己手头的那个 env 对象。
//
// 【`dev · local` 什么时候是正常状态】只在**本地构建**（没有 `vite.config.ts` 那段构建期守卫
// 介入的场合）。发布构建（`CI_COMMIT_TAG` 存在）会被那段守卫拦住——缺任一变量就直接构建失败，
// 不会产出一个"看起来正常、其实是兜底值"的发布产物。**这条兜底是否安全，前提在
// `vite.config.ts` 那段守卫身上**：谁把那段守卫放宽了，这里的 `dev` 就不再唯一地意味着
// "这是本地构建"，回到本仓库反复踩过的"看起来正常、其实是假的"那类坑。
//
// 【构建期值 vs 运行期值】manager 半边（`use-manager-version.ts`）是**运行期**读的——同一个
// 镜像，`docker run -e FORGE_MANAGER_VERSION=...` 能改它显示什么。`readBuildInfo` 算出来的
// 是**构建期**值，烤死在这份 JS 里，`docker run -e` 之类的运行期手段完全改不动它。它回答的
// 问题也不一样："这个容器现在配的是什么" vs "**这份 JS 是谁编的**"——后者正是"管理页是不是
// 新版本"想知道的答案。但代价是：如果有人 re-tag 镜像、或手工拼一份 `dist/`，这份值与镜像
// tag 不一致的可能性是存在的，而这件事不会响。
//
// 【e2e 里这行永远是 `dev · local`】`manager/web/e2e/fixtures/stack.ts` 起的是 `vite` 的
// dev server（`command === 'serve'`），没有走构建期注入这条路。e2e 里看到 `dev · local`
// 是**预期行为**，不要当成"注入在 dev 模式下失效了"去查。
//
// 【这个文件本身不碰 `import.meta.env`，2026-09-17 reviewer 复核后收紧】`WEB_BUILD_INFO`
// （`readBuildInfo(import.meta.env)` 的运行期求值结果）单独放在 `web-build-info.ts`，不在
// 这里——因为 `vite.config.ts` 要 import 本文件里的 `readBuildInfo`（同一份判定逻辑，产出
// `dist/build-info.json`），而它是被 Node 原生 ESM 直接加载的，`tsc -b` 按文件做类型检查时
// 会把整个文件拽进 `tsconfig.node.json` 那个没有声明 `vite/client` 类型的项目图；这个文件里
// 一旦出现 `import.meta.env` 引用，那个项目图就会报 `Property 'env' does not exist on type
// 'ImportMeta'`。⇒ 保持本文件**零 `import.meta` 引用**，运行期页面组件改从 `web-build-info.ts`
// 取 `WEB_BUILD_INFO`（那个文件不会被 `vite.config.ts` 引用，不会被拽进 node 项目图）。

/** 单个组件（manager 或 web）的版本信息。`commit` 允许 `null`——见各消费点各自的成因说明。 */
export interface ComponentVersion {
  version: string
  commit: string | null
}

/**
 * 构建期版本信息缺失时的兜底值。**与 `manager/src/lib/config.ts` 的 `BUILD_INFO_FALLBACK`
 * 同值**——两边都是"这次没有构建期注入"这同一件事的展示，用不同的词会让人以为是两种不同状态。
 */
export const WEB_BUILD_INFO_FALLBACK: ComponentVersion = { version: 'dev', commit: 'local' }

/** 非字符串、空串、纯空白都按"没注入"处理，返回 `null` 交给调用方套用兜底值。 */
function normalize(raw: unknown): string | null {
  if (typeof raw !== 'string') return null
  const trimmed = raw.trim()
  return trimmed.length > 0 ? trimmed : null
}

/**
 * 纯函数：从一份 env 对象（`import.meta.env` 或 `process.env`，字段名相同）推出 web 的构建信息。
 * `version`/`commit` **各自独立**判定——只有其中一个缺失时，另一个仍然用真实注入的值，
 * 不会因为"半个没注入"就把两个都打回兜底值。
 */
export function readBuildInfo(env: Record<string, unknown>): ComponentVersion {
  return {
    version: normalize(env.VITE_FORGE_WEB_VERSION) ?? WEB_BUILD_INFO_FALLBACK.version,
    commit: normalize(env.VITE_FORGE_WEB_COMMIT) ?? WEB_BUILD_INFO_FALLBACK.commit,
  }
}

// `WEB_BUILD_INFO`（运行期常量，`readBuildInfo(import.meta.env)` 的求值结果）不在这个文件里
// ——见文件头那段"这个文件本身不碰 import.meta.env"，实际定义在 `./web-build-info.ts`。
