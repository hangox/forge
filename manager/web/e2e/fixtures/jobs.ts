// manager/web/e2e/fixtures/jobs.ts —— 用真实 HTTP 端点把 job 推到某个可断言的状态
//
// 【为什么单独开这个文件】本仓库既有 spec 里 `apiReq`/`assertOk`/`registerRunner` 已经是
// `job-sync-stats.spec.ts` 与 `artifact-pull-observations.spec.ts` **各自一份**的本地副本
// （§67：同一个动作有 N 个调用点时，先看它们一不一样——它们不一样：一个用 `any`，一个
// 的 body 类型不同）。再加第三份只会让"下一个改的人不知道该照哪份"。新 spec 不重复造，
// 从这个文件取。**既有两个 spec 不迁移**（本次域内不动别人的用例），但记在这里作为后续
// 收口点：要合并时，把两处改成 import 本文件即可，语义等价。
//
// 【为什么这些路径全是真实端点、不塞 DB】沿用 19 §9.3：mock 掉就抓不到路由未注册 / 鉴权
// / schema 漂移。特别是「取消发起方」这三条路径（CLI token 取消 / 管理页取消 / replace 顶替）
// 各自走不同的鉴权中间件与不同的 actor 构造点，只有从**真入口**进才能证明 kind 真写对了。
// 唯一例外是"字段上线前的历史行"，那是没有对应 API 的历史状态，见 spec 里那条的注释。

import type { CreatedProject } from './manager'

export const BUILD_CONFIG = {
  mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

export interface ApiRes {
  status: number
  json: Record<string, unknown> | null
  text: string
}

/** 一个不抛错的请求原语：把 status/json/text 都带回来，让调用方自己决定怎么判。
 *
 *  ⚠️ 方法枚举 2026-09-18 加了 `PATCH`（原来是 GET/POST/PUT/DELETE）：`runners-tags-edit.spec.ts`
 *  要 `PATCH /api/runners/:id` 设 tags。加之前本仓库有**两处**各自实现的 PATCH 旁路
 *  ——`entity-deeplinks-qa.spec.ts:63` 的本地 `apiPatch`（它的注释写着"不改共享 fixture
 *  避免影响其它 spec"，那条顾虑对**改语义**成立、对**加一个方法**不成立）。
 *  ⇒ 新 spec 一律用本函数，不要再造第三份；既有那两处按它们自己的节奏收口，本次不动。 */
export async function apiReq(
  base: string,
  method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE',
  path: string,
  opts: { token?: string; cookie?: string; body?: unknown } = {},
): Promise<ApiRes> {
  const res = await fetch(base + path, {
    method,
    headers: {
      ...(opts.token ? { Authorization: `Bearer ${opts.token}` } : {}),
      ...(opts.cookie ? { Cookie: opts.cookie } : {}),
      ...(opts.body !== undefined ? { 'Content-Type': 'application/json' } : {}),
    },
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? (JSON.parse(text) as Record<string, unknown>) : null, text }
}

/** 失败时把**状态码 + 整个响应体**一起抛出去——只抛 "失败了" 的话，红了一条用例还要再跑一次才知道原因。 */
export function assertOk(res: ApiRes, step: string): void {
  if (res.status !== 200) throw new Error(`${step} 失败: HTTP ${res.status} ${res.text}`)
}

/** 管理员会话 cookie（`/api/*` 只吃 cookie，不吃 Bearer）。 */
export async function adminCookie(base: string, bootstrapKey: string): Promise<string> {
  const res = await fetch(`${base}/api/session`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: bootstrapKey }),
  })
  const raw = (res.headers.getSetCookie?.() ?? []).find((c) => c.startsWith('forge_session='))
  if (!raw) throw new Error(`登录没有返回 forge_session cookie: HTTP ${res.status} ${await res.text()}`)
  return raw.split(';')[0]!
}

/**
 * 真实 `POST /v1/builds`。测试栈里**不注册 runner**，所以提交必然落 `waiting`
 * （`routes/builds.ts` 只在"在线但全不兼容/缺能力"时才 fail fast，没有在线 runner 时
 * picker 挑不出位置 → waiting）。这正是「非活跃分支取消」想要的状态：没有 runner 在执行。
 */
export async function submitBuild(
  base: string,
  project: CreatedProject,
  marker: string,
  opts: { replaceJobId?: string } = {},
): Promise<{ jobId: string; status: string }> {
  const res = await apiReq(base, 'POST', '/v1/builds', {
    token: project.token,
    body: {
      project: project.name,
      // 命令里带一个唯一标记：列表页**没有 jobId 列**，没有它就无法把渲染出来的行对应回具体
      // job，"某行没显示"会和"我找错了行"同形。
      command: ['cancel-e2e', marker],
      artifacts: ['out.txt'],
      imageTag: 'img:latest',
      workspaceTag: `wst_${marker}`,
      config: BUILD_CONFIG,
      ...(opts.replaceJobId ? { replaceJobId: opts.replaceJobId } : {}),
    },
  })
  assertOk(res, `提交构建 ${marker}`)
  return { jobId: res.json!.jobId as string, status: res.json!.status as string }
}

/** CLI 入口：`DELETE /v1/builds/:id`（project token）⇒ kind 应为 project-token。 */
export async function cancelViaCli(base: string, project: CreatedProject, jobId: string): Promise<void> {
  assertOk(await apiReq(base, 'DELETE', `/v1/builds/${jobId}`, { token: project.token }), `CLI 取消 ${jobId}`)
}

/** 管理页入口：`DELETE /api/jobs/:id`（admin 会话）⇒ kind 应为 admin-session。 */
export async function cancelViaAdmin(base: string, cookie: string, jobId: string): Promise<void> {
  assertOk(await apiReq(base, 'DELETE', `/api/jobs/${jobId}`, { cookie }), `管理页取消 ${jobId}`)
}
