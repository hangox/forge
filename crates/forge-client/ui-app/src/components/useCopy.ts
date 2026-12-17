import { useCallback, useEffect, useRef, useState } from 'react'
import { copyText } from '@/lib/clipboard'

/**
 * 「点一下复制，按钮文案短暂变成『已复制 X』」——旧页面每个复制入口各自实现了
 * 一遍（产物路径、SHA、build.log 路径），这里收成一处，避免三份各自漂移。
 */
export function useCopy(flashMs = 1200): {
  flash: string | null
  copy: (text: string, opts: { flash: string; ok: string; fail: string }, toast: (t: string, k?: 'info' | 'error') => void) => Promise<boolean>
} {
  const [flash, setFlash] = useState<string | null>(null)
  const timerRef = useRef<number | null>(null)

  useEffect(
    () => () => {
      if (timerRef.current != null) window.clearTimeout(timerRef.current)
    },
    [],
  )

  const copy = useCallback(
    async (text: string, opts: { flash: string; ok: string; fail: string }, toast: (t: string, k?: 'info' | 'error') => void) => {
      const ok = await copyText(text)
      if (ok) {
        setFlash(opts.flash)
        if (timerRef.current != null) window.clearTimeout(timerRef.current)
        timerRef.current = window.setTimeout(() => setFlash(null), flashMs)
      }
      toast(ok ? opts.ok : opts.fail, ok ? 'info' : 'error')
      return ok
    },
    [flashMs],
  )

  return { flash, copy }
}
