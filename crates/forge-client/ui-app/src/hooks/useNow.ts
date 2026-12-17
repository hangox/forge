import { useEffect, useState } from 'react'

/** 每秒推进一次的「现在」——顶部「最后一条事件 N 秒前」徽标与侧栏「疑似中断」推断共用。 */
export function useNow(intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), intervalMs)
    return () => window.clearInterval(t)
  }, [intervalMs])
  return now
}
