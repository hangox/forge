// manager/src/lib/errors.ts
//
// 统一错误响应（docs/manager/02-API设计.md 总则）：
//   鉴权失败 → 401 {"error":"..."}；身份不对 → 403；
//   其余业务错误 → {"error":"...", "code":"MACHINE_CODE"}，status 由 ERROR_HTTP_STATUS 权威映射。
//   body 校验失败 → 400 {"code":"INVALID_BODY","error":"<zod 摘要>"}。
//
// 路由 handler 只管 `throw new ApiError(code)`，具体 HTTP status 由这里统一查表——
// 这样 code → status 的映射只有一处（ERROR_HTTP_STATUS），不会有路由各写各的、慢慢漂移。

import type { Context } from 'hono'
import type { ContentfulStatusCode } from 'hono/utils/http-status'
import type { ZodError } from 'zod'
import { ERROR_HTTP_STATUS, type ErrorCode } from '../../schema/errors.ts'

export class ApiError extends Error {
  readonly code: ErrorCode
  constructor(code: ErrorCode, message?: string) {
    super(message ?? code)
    this.code = code
  }
}

function statusOf(code: ErrorCode): ContentfulStatusCode {
  return ERROR_HTTP_STATUS[code] as ContentfulStatusCode
}

export function errorJson(c: Context, code: ErrorCode, message?: string) {
  return c.json({ error: message ?? code, code }, statusOf(code))
}

/** app.onError 挂这个，兜住路由里 `throw new ApiError(...)` 以及意外异常。 */
export function handleError(err: Error, c: Context) {
  if (err instanceof ApiError) {
    return errorJson(c, err.code, err.message)
  }
  // 未预期的异常：不吞，打日志，500 但仍走统一错误响应形态（不暴露内部 code 命名空间，
  // 用一个不在 ErrorCode 枚举里的裸 500——协议测试只覆盖已知 code，这里是防线不是契约）。
  console.error('[manager] unhandled error:', err)
  return c.json({ error: 'internal error', code: 'INTERNAL' }, 500)
}

/** @hono/zod-validator 的 hook：校验失败时按总则的 400 INVALID_BODY 形状回，不用它的默认形状。 */
export function invalidBody(
  result: { success: boolean; error?: ZodError },
  c: Context,
) {
  if (!result.success) {
    return c.json({ code: 'INVALID_BODY', error: result.error?.message ?? 'invalid body' }, 400)
  }
}
