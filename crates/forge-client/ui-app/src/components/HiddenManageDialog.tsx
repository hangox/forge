import { Button } from '@/components/ui/button'
import { ModalShell } from '@/components/Feedback'
import type { PrefsApi } from '@/hooks/usePrefs'

/**
 * 「已隐藏的项目与目录」管理对话框（设计稿 §9.2/9.3）。
 *
 * 纯本地状态的投影——不发请求（`prefsApi` 已经在外壳里拉过），点「恢复显示」直接调
 * `unhideProject`/`unhideCwd`（乐观更新，见 `usePrefs`）。空态："没有隐藏任何东西"。
 */
export function HiddenManageDialog({ open, onClose, prefsApi }: { open: boolean; onClose: () => void; prefsApi: PrefsApi }) {
  const { prefs, unhideProject, unhideCwd } = prefsApi
  const empty = prefs.hiddenProjects.length === 0 && prefs.hiddenCwds.length === 0

  return (
    <ModalShell
      open={open}
      title="已隐藏的项目与目录"
      width="md"
      onDismiss={onClose}
      footer={
        <div className="flex justify-end">
          <Button type="button" variant="outline" onClick={onClose}>
            关闭
          </Button>
        </div>
      }
    >
      {empty ? (
        <div id="hidden-empty" className="py-6 text-center text-xs text-muted-foreground">
          没有隐藏任何东西
        </div>
      ) : (
        <div className="flex flex-col gap-3 text-xs">
          {prefs.hiddenProjects.length > 0 ? (
            <div>
              <div className="mb-1 font-medium text-muted-foreground">项目</div>
              <ul className="flex flex-col gap-1">
                {prefs.hiddenProjects.map((p) => (
                  <li key={p} className="flex items-center gap-2 rounded-md border border-border px-2 py-1.5">
                    <span className="min-w-0 flex-1 truncate">{p}</span>
                    <Button type="button" variant="outline" size="xs" onClick={() => unhideProject(p)}>
                      恢复显示
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          ) : null}
          {prefs.hiddenCwds.length > 0 ? (
            <div>
              <div className="mb-1 font-medium text-muted-foreground">工作目录</div>
              <ul className="flex flex-col gap-1">
                {prefs.hiddenCwds.map((c) => (
                  <li key={c} className="flex items-center gap-2 rounded-md border border-border px-2 py-1.5">
                    <span className="min-w-0 flex-1 truncate font-mono" title={c}>
                      {c}
                    </span>
                    <Button type="button" variant="outline" size="xs" onClick={() => unhideCwd(c)}>
                      恢复显示
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          ) : null}
        </div>
      )}
    </ModalShell>
  )
}
