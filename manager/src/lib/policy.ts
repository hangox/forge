// manager/src/lib/policy.ts
//
// POST /v1/builds 的 policy 校验（docs/design/04-执行环境与镜像.md:45,59）：
// command/image 白名单「默认不限制，manager 的 policy 里可选开启」；docker_args 白名单是
// 唯一「不设默认放开」的一条——**但这句话说的是结构性校验层，不是这个业务逻辑层**。
// ALLOWED_DOCKER_ARGS_KEYS 在 schema/entities.ts 的 zod refine 里做了，不在白名单的 key
// 在 `zValidator` 那一层就直接 400 INVALID_BODY 挡掉，请求根本进不到这个函数——checkBuildPolicy
// 不需要再重复检查一遍。这不是漏做，是校验点选对了地方：结构性约束（key 是否合法）交给 schema，
// 业务策略（要不要开白名单限制 command/image）才是这层该管的事，两者不是同一件事。
//
// T9 范围内没有 policy 配置文件/管理页（那是 /api/* 之后的事），这里先给出正确的调用点和
// 错误码形状，默认放行——符合 design/04 "默认不限制"的既定语义，不是遗漏。真正的白名单开关
// 接入时，只需要在这个函数体里加判断，调用方（routes/builds.ts）不用改。

import type { JobConfig } from '../../schema/entities.ts'

export interface BuildPolicyInput {
  command: string[]
  imageTag: string | null // null ⟺ config.image.source === 'none'（host executor 不需要镜像）
  config: JobConfig
}

/**
 * 目前恒放行（见文件头）。签名已经按未来形态定好——真正接入白名单时，函数体内
 * `throw new ApiError('POLICY_COMMAND' | 'POLICY_IMAGE' | 'POLICY_DOCKER_ARGS')`，
 * 调用方（routes/builds.ts）不用改一行。dockerArgs 的白名单已经在 zod 层挡过
 * （schema/entities.ts 的 ALLOWED_DOCKER_ARGS_KEYS refine），这里不重复检查。
 */
export function checkBuildPolicy(_input: BuildPolicyInput): void {
  // 默认不限制。
}
