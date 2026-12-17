// manager/src/lib/time.ts
//
// 唯一的系统时钟读取点。loadModelSlice(db, selector, now) 要求调用方显式传入 now——
// 这里集中一处，方便未来测试注入固定时钟，不必满仓库找 Date.now() 调用点。

export function now(): number {
  return Date.now()
}
