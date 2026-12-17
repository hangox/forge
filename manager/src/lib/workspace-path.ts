// manager/src/lib/workspace-path.ts
//
// wsPath / JobSpec.workspace 的拼法。docs/manager/02-API设计.md 的示例：
//   workspaceRoot="/srv/forge"，wsPath="/srv/forge/ws/prj_k3jf9s02mfk1/acme-app/wst_…/src"
// 即 `${workspaceRoot}/ws/${projectId}/${project}/${workspaceTag 或 project}/src`。这个路径同时是
// POST /v1/builds 响应里的 wsPath（client 用来同步）和 JobSpec.workspace（runner 用来定位/校验，B2）——
// 同一份物理路径，两端各自的视角不同但值相同（runner 本机上就是这个路径）。
//
// 【developer 用真实 forge-client 阶段 1 端到端切片实测揪出的 bug，已修】这里原来漏了
// 末尾的 `/src`，跟本文件头三行的示例直接矛盾——之前没有任何单测断言过这个函数的具体
// 返回值（`grep workspacePath manager/src/**/__tests__` 是空的），所以一直没暴露。
// runner 侧的目录约定是独立确认过的权威依据：`crates/forge-runner/src/sync/mod.rs`
// 的 `Workspace.dir` 字段注释写明 projectId/project/workspaceTag 的分片路径，真正的源码落在
// `Workspace::src_dir() = self.dir.join("src")`。
// 这个函数原来返回的正是 `Workspace.dir`（没有 `/src`），而这个值同时被当成
// `JobSpec.workspace` 发给 runner 用作 `docker run -w`——后果是**每一次真实构建的容器
// 工作目录都比实际同步到的源码根目录高一级**，`./gradlew`/工程文件在容器里全部
// "No such file or directory"，产物 glob 能侥幸命中是因为约定的 glob 前缀都带 `**/`
// （`**/build/outputs/**/*.apk` 这类模式碰巧能跨过多出来的这一层目录），但构建命令本身
// 假设 cwd 就是工程根，不会因为 glob 侥幸命中而幸免——这是一个会让"当前实现的整条链路"
// 100% 构建失败的阻断性 bug，不是边界情况。
// 复现：`docker run -w {workspacePath(...)去掉/src的旧值} debian:bookworm-slim sh -c
// "cat hello.txt"` 在真实同步过 hello.txt 到 `{...}/src/hello.txt` 之后必然报
// "No such file or directory"——已经用一次真实的 register→submit→sync→reserve→ready→
// poll→result→pull 全链路跑过，加 `/src` 之后重新跑通到成功拿到产物为止。

import { hashToken } from './token.ts'

export function workspacePath(
  workspaceRoot: string,
  projectId: string,
  project: string,
  workspaceTag?: string | null,
): string {
  // 身份模型改造（定稿 15 决策 C）：deviceId 维度退场，projectId 做身份、project 名做人类可读路径、
  // workspaceTag 做分片（步骤 3 接入）。workspaceTag 为 null 时退化为「单分片」（用 project 名做分片），
  // 与旧 `ws/{projectId}/{project}` 的语义一致——client 步骤 3 起总是带 workspaceTag，null 只出现在
  // 旧 client / HTTP-only 路径。runner 侧 `Workspace.dir` 必须与这里逐段一致（见 sync/mod.rs 的 dir_for）。
  const shard = workspaceTag && workspaceTag.length > 0 ? workspaceTag : project
  return `${workspaceRoot}/ws/${projectId}/${project}/${shard}/src`
}

/** 按 UTF-8 字节序比较两个字符串（docs/client/03「syncRulesHash 的精确算法」要求）。不能
 *  用 JS 默认 `Array.prototype.sort()`——它按 UTF-16 码元比较，在 BMP 内与 UTF-8 字节序一致，
 *  但补充平面字符（emoji、部分 CJK 扩展）会排出相反顺序；exclude 通常只含 ASCII 路径看不出
 *  差异，但协议不能靠「测试用例里没有非 ASCII」这种偶然性成立。 */
function compareUtf8Bytes(a: string, b: string): number {
  return Buffer.compare(Buffer.from(a, 'utf8'), Buffer.from(b, 'utf8'))
}

/**
 * jobs.syncRulesHash：config.sync 规则的 hash（manager/01），client 没有义务算好传来，manager 算。
 *
 * 【跨端算法，必须与 runner 侧 `compute_rules_hash` 字节级一致——权威规格是
 * docs/client/03「syncRulesHash 的精确算法」，Rust 参考实现在
 * crates/forge-runner/src/api/sync.rs::compute_rules_hash】exclude 按 UTF-8 字节序升序排序
 * （不去重、不做大小写规整）→ 紧凑 JSON `{"exclude":sorted}`（JSON.stringify 默认，无空格）→
 * sha256 → `sha256:` + 小写 hex。原先漏了 `sha256:` 前缀、且用 JS 默认 UTF-16 排序，跟
 * client/runner 侧产出的值永远不可能相等——将来 `workspaces/report` 落地后拿它跟 runner 上报
 * 的 syncRulesHash 比对，会每个 job 都被误判成「规则变了」触发全量重建（见 TODO.md
 * 「hashSyncRules() 与协议标准 syncRulesHash 算法不一致」）。
 */
export function hashSyncRules(sync: { exclude: string[] }): string {
  const sorted = [...sync.exclude].sort(compareUtf8Bytes)
  const canonical = JSON.stringify({ exclude: sorted })
  return `sha256:${hashToken(canonical)}`
}
