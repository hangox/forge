// manager/src/lib/runner-grace.ts
//
// Runner 部署维护窗口与优雅退出宽限期的共享判定及心跳清除计算：
//   - 维护窗口（POST /api/runners/:id/maintenance）与优雅退出宽限（POST /v1/runners/shutting-down）
//     共用一套“未过期即从调度剔除并抑制离线/隧道告警”语义；
//   - 仅当带着严格更高 epoch（heartbeatEpoch > startEpoch）或窗口已自然过期（t >= until）的心跳到来时
//     才清零对应字段，防止旧进程在退出临界期发出的同 epoch 心跳误清窗口。

export interface RunnerGraceColumns {
  maintenanceUntil: number | null
  maintenanceReason?: string | null
  maintenanceStartEpoch: number | null
  gracefulShutdownUntil: number | null
  gracefulShutdownEpoch: number | null
}

export function isRunnerInMaintenance(row: Pick<RunnerGraceColumns, 'maintenanceUntil'>, t: number): boolean {
  return row.maintenanceUntil !== null && t < row.maintenanceUntil
}

export function isRunnerInGracefulShutdown(
  row: Pick<RunnerGraceColumns, 'gracefulShutdownUntil'>,
  t: number,
): boolean {
  return row.gracefulShutdownUntil !== null && t < row.gracefulShutdownUntil
}

export function isRunnerInDeployGrace(
  row: Pick<RunnerGraceColumns, 'maintenanceUntil' | 'gracefulShutdownUntil'>,
  t: number,
): boolean {
  return isRunnerInMaintenance(row, t) || isRunnerInGracefulShutdown(row, t)
}

/** 计算心跳落库时应自动清除的维护窗口/优雅退出宽限列（无变化时返回空对象）。 */
export function graceClearPatchOnHeartbeat(
  row: RunnerGraceColumns,
  heartbeatEpoch: number,
  t: number,
): Partial<{
  maintenanceUntil: null
  maintenanceReason: null
  maintenanceStartEpoch: null
  gracefulShutdownUntil: null
  gracefulShutdownEpoch: null
}> {
  const patch: Partial<{
    maintenanceUntil: null
    maintenanceReason: null
    maintenanceStartEpoch: null
    gracefulShutdownUntil: null
    gracefulShutdownEpoch: null
  }> = {}

  if (
    row.maintenanceUntil !== null &&
    ((row.maintenanceStartEpoch !== null && heartbeatEpoch > row.maintenanceStartEpoch) || t >= row.maintenanceUntil)
  ) {
    patch.maintenanceUntil = null
    patch.maintenanceReason = null
    patch.maintenanceStartEpoch = null
  }

  if (
    row.gracefulShutdownUntil !== null &&
    ((row.gracefulShutdownEpoch !== null && heartbeatEpoch > row.gracefulShutdownEpoch) ||
      t >= row.gracefulShutdownUntil)
  ) {
    patch.gracefulShutdownUntil = null
    patch.gracefulShutdownEpoch = null
  }

  return patch
}
