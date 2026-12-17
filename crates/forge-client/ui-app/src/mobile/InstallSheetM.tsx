import { useEffect, useRef } from 'react'
import { Loader2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { fmtBytes } from '@/lib/format'
import type { AdbDevice, InstallOutcome } from '@/lib/api'
import { useInstallFlow } from '@/hooks/useInstallFlow'
import type { InstallSheetProps } from './contracts'
import { useI18n } from '@/i18n-react'
import { getLocale, type I18nKey } from '@/i18n'

/**
 * 移动端「安装到设备」底部 sheet（`docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md`）。
 *
 * ## 为什么不是 `ActionSheetM`/`ConfirmSheetM`
 * `ActionSheetM` 是「N 选一」菜单，`ConfirmSheetM` 是「一件事两个答案」——都不适合
 * "选一台设备 + 勾四个参数 + 看三种安装终局"这种带状态机的表单，所以另开一个组件
 * （与两者共用同一套底部 sheet 视觉：遮罩 `bg-black/50` + `rounded-t-2xl` + 安全区）。
 *
 * ## 数据/状态层与 PC 侧 `components/InstallDialog.tsx` 共用一份
 * 见 `hooks/useInstallFlow.ts` 的头部注释——两端的视觉不同，业务逻辑（拉设备/参数记忆/
 * 提交安装/三种终局）只有一份。
 *
 * ## 稳定属性
 * `#m-install-sheet` / `#m-install-sheet-backdrop` / `#m-install-devices` /
 * `[data-m-install-device]`（同类多个，值是 serial）/ `#m-install-toggle-*`（四个）/
 * `#m-install-error` / `#m-install-success` / `#m-install-launch-ok` /
 * `#m-install-launch-failed` / `#m-install-cancel` / `#m-install-confirm` / `#m-install-done`。
 */
export function InstallSheetM({ open, jobId, artifact, onDismiss, toast }: InstallSheetProps) {
  const { t } = useI18n()
  const en = getLocale() === 'en-US'
  const index = artifact && Number.isInteger(artifact.index) ? (artifact.index as number) : null
  const flow = useInstallFlow({ open, jobId, artifactIndex: index, t })

  // 出结果那一刻各弹一次 toast（同 PC 侧同一条理由——hook 不认识任何一套 toast 系统）。
  const notifiedRef = useRef<InstallOutcome | null>(null)
  const notifiedErrRef = useRef<string | null>(null)
  useEffect(() => {
    if (open) {
      notifiedRef.current = null
      notifiedErrRef.current = null
    }
  }, [open])
  useEffect(() => {
    if (flow.outcome && flow.outcome !== notifiedRef.current) {
      notifiedRef.current = flow.outcome
      const launchFailed = flow.outcome.launch != null && flow.outcome.launch.attempted && !flow.outcome.launch.ok
      toast(launchFailed ? t('已安装，但 Debug 启动未成功') : t('安装成功'), launchFailed ? 'error' : 'info')
    }
  }, [flow.outcome, t, toast])
  useEffect(() => {
    if (flow.err && flow.err !== notifiedErrRef.current) {
      notifiedErrRef.current = flow.err
      toast(flow.err, 'error')
    }
  }, [flow.err, toast])

  if (!open || !artifact) return null

  return (
    <div id="m-install-sheet" data-state={flow.busy ? 'busy' : 'open'} className="absolute inset-0 z-50 flex flex-col justify-end">
      <div id="m-install-sheet-backdrop" className="absolute inset-0 bg-black/50" onClick={flow.busy ? undefined : onDismiss} />
      <div className="relative flex max-h-[80vh] flex-col rounded-t-2xl border-t border-border bg-background pb-[calc(10px+env(safe-area-inset-bottom))]">
        <div className="px-4 pt-3 pb-1 text-sm font-semibold">{t('安装到设备')}</div>
        <div className="px-4 pb-1 font-mono text-[11px] break-all text-muted-foreground">
          {artifact.name || t('产物')}
          {artifact.size != null ? ` · ${fmtBytes(artifact.size)}` : ''}
        </div>
        {/* 🔴 移动端专属的一条提醒（PC 上不需要——那边执行的就是同一台机器，没有这个混淆点）：
            这台手机只是**看**这个页面，真正跑 adb 的是 daemon 所在的那台电脑；下面列出的设备
            也是那台电脑能看到的，**不会**是这部手机自己。不点破的话，用户很容易以为"安装到设备"
            指的是装到手里这部手机上。 */}
        {!flow.outcome ? (
          <div id="m-install-host-hint" className="px-4 pb-1.5 text-[11px] text-muted-foreground">
            {t('安装将在运行 daemon 的那台电脑上执行；下面是那台电脑能看到的 adb 设备，不是这部手机')}
          </div>
        ) : null}

        <div className="scroll-thin flex-1 overflow-y-auto px-4 py-2">
          {flow.outcome ? (
            <InstallOutcomeView outcome={flow.outcome} prefsWarn={flow.prefsWarn} />
          ) : (
            <>
              <DeviceList devState={flow.devState} devices={flow.devices} devErr={flow.devErr} serial={flow.serial} onSelect={flow.selectDevice} busy={flow.busy} />

              <div className="mt-2 flex flex-col gap-2 rounded-lg border border-border bg-muted/40 px-3 py-2.5">
                <ToggleRow id="m-install-toggle-reinstall" label={t('覆盖安装（保留数据）')} checked={flow.reinstall} onChange={flow.setReinstall} disabled={flow.busy} />
                <ToggleRow
                  id="m-install-toggle-downgrade"
                  label={en ? 'Allow downgrade' : '允许降级（版本号可以比已装的低）'}
                  checked={flow.allowDowngrade}
                  onChange={flow.setAllowDowngrade}
                  disabled={flow.busy}
                />
                <ToggleRow id="m-install-toggle-grant" label={t('安装时授予全部运行时权限')} checked={flow.grantPermissions} onChange={flow.setGrantPermissions} disabled={flow.busy} />
                <ToggleRow id="m-install-toggle-launch" label={t('安装成功后以 Debug 方式启动')} checked={flow.launchDebug} onChange={flow.setLaunchDebug} disabled={flow.busy} />
              </div>

              {flow.err ? (
                <div id="m-install-error" className="mt-2 rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
                  {flow.err}
                </div>
              ) : null}
            </>
          )}
        </div>

        <div className="flex gap-2 px-4 pt-2">
          {flow.outcome ? (
            <Button id="m-install-done" type="button" onClick={onDismiss} className="h-11 flex-1">
              {t('完成')}
            </Button>
          ) : (
            <>
              <Button id="m-install-cancel" type="button" variant="outline" disabled={flow.busy} onClick={onDismiss} className="h-11 flex-1">
                {t('取消')}
              </Button>
              <Button id="m-install-confirm" type="button" disabled={!flow.canConfirm} onClick={flow.confirm} className="h-11 flex-1">
                {flow.busy ? t('安装中…') : t('安装')}
              </Button>
            </>
          )}
        </div>
      </div>
    </div>
  )
}

function ToggleRow({
  id,
  label,
  checked,
  onChange,
  disabled,
}: {
  id: string
  label: string
  checked: boolean
  onChange: (v: boolean) => void
  disabled?: boolean
}) {
  return (
    <label className="flex min-h-8 items-center justify-between gap-2 text-xs">
      <span>{label}</span>
      <Switch id={id} checked={checked} onCheckedChange={onChange} disabled={disabled} />
    </label>
  )
}

function DeviceList({
  devState,
  devices,
  devErr,
  serial,
  onSelect,
  busy,
}: {
  devState: 'loading' | 'ready' | 'error'
  devices: AdbDevice[]
  devErr: string | null
  serial: string | null
  onSelect: (serial: string) => void
  busy: boolean
}) {
  const { t } = useI18n()
  if (devState === 'loading') {
    return (
      <div className="flex items-center gap-1.5 py-2 text-xs text-muted-foreground">
        <Loader2 className="size-3 animate-spin" />
        {t('正在查找已连接的设备…')}
      </div>
    )
  }
  if (devState === 'error') {
    return (
      <div id="m-install-devices-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
        {devErr}
      </div>
    )
  }
  if (!devices.length) {
    return <div className="py-2 text-xs text-muted-foreground">{t('没有找到任何设备——检查 USB 连接与授权')}</div>
  }
  return (
    <div id="m-install-devices" className="flex flex-col gap-1">
      {devices.map((d) => {
        const selectable = d.state === 'device'
        const selected = selectable && serial === d.serial
        return (
          <button
            key={d.serial}
            type="button"
            data-m-install-device={d.serial}
            data-state={selected ? 'selected' : 'idle'}
            disabled={!selectable || busy}
            title={selectable ? undefined : stateReason(d.state, t)}
            onClick={() => selectable && onSelect(d.serial)}
            className={`flex min-h-11 items-center justify-between rounded-lg border px-2.5 py-2 text-left text-xs ${
              selected ? 'border-primary bg-primary/5' : 'border-border'
            } ${selectable ? '' : 'opacity-50'}`}
          >
            <span className="min-w-0 truncate font-mono">{d.model || d.serial}</span>
            <span className="shrink-0 text-muted-foreground">{selectable ? d.serial : stateReason(d.state, t)}</span>
          </button>
        )
      })}
    </div>
  )
}

function stateReason(state: string, t: (key: I18nKey) => string): string {
  if (state === 'offline') return t('离线')
  if (state === 'unauthorized') return t('未授权（去设备上确认调试授权）')
  return state
}

function InstallOutcomeView({ outcome, prefsWarn }: { outcome: InstallOutcome; prefsWarn: string | null }) {
  const { t } = useI18n()
  const launch = outcome.launch
  return (
    <div className="flex flex-col gap-2">
      <div id="m-install-success" className="rounded-lg border border-border bg-muted/40 px-3 py-2 text-xs">
        {t('安装成功')}
      </div>
      {launch ? (
        launch.ok ? (
          <div id="m-install-launch-ok" className="rounded-lg border border-border bg-muted/40 px-3 py-2 text-xs">
            {t('已以 Debug 方式启动')}
            {launch.package ? <div className="mt-0.5 font-mono text-[11px] text-muted-foreground">{launch.package}/{launch.activity}</div> : null}
          </div>
        ) : (
          <div id="m-install-launch-failed" className="rounded-lg border border-warn-bd bg-warn-bg px-3 py-2 text-xs text-warn">
            {t('Debug 启动未成功')}：{launch.reason || t('未知原因')}
          </div>
        )
      ) : null}
      {prefsWarn ? <div className="text-[11px] text-muted-foreground">{prefsWarn}</div> : null}
    </div>
  )
}
