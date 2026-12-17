/**
 * 复制到剪贴板。
 *
 * `navigator.clipboard` 在非安全上下文 / 权限被拒时会失败，旧页面用临时 textarea +
 * `document.execCommand('copy')` 兜底、**不弹 alert 打断用户**。这条行为搬过来了。
 */
export async function copyText(text: string): Promise<boolean> {
  if (!text) return false
  try {
    await navigator.clipboard.writeText(text)
    return true
  } catch {
    try {
      const ta = document.createElement('textarea')
      ta.value = text
      ta.style.position = 'fixed'
      ta.style.opacity = '0'
      document.body.appendChild(ta)
      ta.select()
      const ok = document.execCommand('copy')
      ta.remove()
      return ok
    } catch {
      return false
    }
  }
}
