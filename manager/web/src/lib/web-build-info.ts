// manager/web/src/lib/web-build-info.ts
//
// `WEB_BUILD_INFO` 的唯一求值点（2026-09-17，reviewer 复核后从 `build-info.ts` 拆出来）：
// `readBuildInfo(import.meta.env)`，供页面组件（`layout.tsx`/`job-detail.tsx`）在运行期
// 直接消费的常量。
//
// 【为什么单独拆一个文件，不留在 `build-info.ts` 里】`vite.config.ts` 要 import
// `build-info.ts` 里的 `readBuildInfo`（同一份判定逻辑，产出 `dist/build-info.json`，见那个
// 文件的说明），而它是被 Node 原生 ESM 直接加载的模块——不经过 Vite 的转换管线，也就不会有
// `import.meta.env` 那套静态替换。`tsc -b` 按文件做类型检查，`build-info.ts` 因为被
// `vite.config.ts` import 而被拽进 `tsconfig.node.json` 那个项目图；那个项目图没有声明
// `vite/client` 类型，`build-info.ts` 里一旦出现 `import.meta.env` 引用就会报
// `Property 'env' does not exist on type 'ImportMeta'`。
//
// ⇒ 让 `build-info.ts` 保持零 `import.meta` 引用（它只导出纯函数 `readBuildInfo` 和类型），
// 把"在运行期实际求值一次"这个动作挪到本文件——只有页面组件会 import 它，`vite.config.ts`
// 不会，所以它不会被拽进 node 项目图，`import.meta.env` 在这里可以正常使用 `vite/client`
// 提供的类型。

import { readBuildInfo, type ComponentVersion } from './build-info'

/** 运行期读一次即可——这些值在一次构建里是常量，不会在页面生命周期内变化。 */
export const WEB_BUILD_INFO: ComponentVersion = readBuildInfo(import.meta.env)
