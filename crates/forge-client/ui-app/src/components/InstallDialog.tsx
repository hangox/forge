import { useEffect, useRef } from 'react'
import { Loader2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { ModalShell } from '@/components/Feedback'
import { fmtBytes } from '@/lib/format'
import type { AdbDevice, InstallOutcome } from '@/lib/api'
import type { Artifact } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { getLocale, type I18nKey } from '@/i18n'
import { useInstallFlow } from '@/hooks/useInstallFlow'

/**
 * 「安装到设备」对话框（`docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md`）。
 *
 * ## 这次推翻了什么
 * `Inspector.tsx` 原来的「adb install」按钮**只复制命令**，理由写的是"不在页面上直接跑
 * adb：那是用户的机器"。这次按待办明确要求改成**真的执行**——daemon 本来就在这台机器上
 * 常驻，`reveal`/`build`/`rerun` 早就在替用户跑本机命令，"不跑 adb"这条豁免没有站得住的
 * 理由，已跟 team-lead 核实推翻。
 *
 * ## 数据/状态层在 `hooks/useInstallFlow.ts`
 * 拉设备、读参数记忆、提交安装、写回参数记忆、判断三种终局——这条业务逻辑
 * **与移动端 `mobile/InstallSheetM.tsx` 共用一份**（那边的视觉是底部 sheet，不是对话框，
 * 但逻辑相同，写两遍迟早分叉，见 hook 自己的头部注释）。这个组件只管 ModalShell 那层呈现。
 */
export function InstallDialog({
  open,
  onClose,
  jobId,
  artifact,
  toast,
}: {
  open: boolean
  onClose: () => void
  jobId: string
  /** 调用方保证 `artifact.index != null` 且是 apk（`Inspector` 已经过滤）。 */
  artifact: Artifact
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { t } = useI18n()
  const en = getLocale() === 'en-US'
  const index = artifact.index as number
  const flow = useInstallFlow({ open, jobId, artifactIndex: index, t })

  // 出结果那一刻各弹一次 toast（hook 本身不弹——它对 PC/移动端两套 toast 系统一无所知）。
  // 🔴 两个 ref 必须在**每次重新打开**时清空：这个对话框不会因为 `onClose` 而卸载
  // （`open` 只是个 prop），refs 会跨会话存活——不清空的话，"关掉再开、又撞上同一句错误"
  // 会因为 ref 里还留着上次那句话而被误判成"已经弹过了"，第二次的 toast 就此消失。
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

  return (
    <ModalShell
      open={open}
      title={t('安装到设备')}
      width="md"
      onDismiss={onClose}
      footer={
        flow.outcome ? (
          <div className="flex justify-end">
            <Button type="button" id="install-done" onClick={onClose}>
              {t('完成')}
            </Button>
          </div>
        ) : (
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" id="install-cancel" onClick={onClose}>
              {t('取消')}
            </Button>
            <Button type="button" id="install-confirm" disabled={!flow.canConfirm} onClick={flow.confirm}>
              {flow.busy ? t('安装中…') : t('安装')}
            </Button>
          </div>
        )
      }
    >
      <div id="install-artifact-summary" className="font-mono text-[12px] break-all text-muted-foreground">
        {artifact.name || t('产物')}
        {artifact.size != null ? ` · ${fmtBytes(artifact.size)}` : ''}
      </div>

      {flow.outcome ? (
        <InstallOutcomeView outcome={flow.outcome} prefsWarn={flow.prefsWarn} />
      ) : (
        <>
          <DeviceList devState={flow.devState} devices={flow.devices} devErr={flow.devErr} serial={flow.serial} onSelect={flow.selectDevice} busy={flow.busy} />

          <div className="flex flex-col gap-2 rounded-lg border border-border bg-muted/40 px-3 py-2.5">
            <ToggleRow id="install-toggle-reinstall" label={t('覆盖安装（保留数据）')} checked={flow.reinstall} onChange={flow.setReinstall} disabled={flow.busy} />
            <ToggleRow
              id="install-toggle-downgrade"
              label={en ? 'Allow downgrade' : '允许降级（版本号可以比已装的低）'}
              checked={flow.allowDowngrade}
              onChange={flow.setAllowDowngrade}
              disabled={flow.busy}
            />
            <ToggleRow id="install-toggle-grant" label={t('安装时授予全部运行时权限')} checked={flow.grantPermissions} onChange={flow.setGrantPermissions} disabled={flow.busy} />
            <ToggleRow id="install-toggle-launch" label={t('安装成功后以 Debug 方式启动')} checked={flow.launchDebug} onChange={flow.setLaunchDebug} disabled={flow.busy} />
          </div>

          {flow.err ? (
            <div id="install-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
              {flow.err}
            </div>
          ) : null}
        </>
      )}
    </ModalShell>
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
    <label className="flex items-center justify-between gap-2 text-xs">
      <span>{label}</span>
      <Switch id={id} checked={checked} onCheckedChange={onChange} disabled={disabled} />
    </label>
  )
}

/** 设备选择：只有 `state === 'device'` 的行可点；其它状态展示原因、禁用。 */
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
      <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
        <Loader2 className="size-3 animate-spin" />
        {t('正在查找已连接的设备…')}
      </div>
    )
  }
  if (devState === 'error') {
    return (
      <div id="install-devices-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
        {devErr}
      </div>
    )
  }
  if (!devices.length) {
    return <div className="text-xs text-muted-foreground">{t('没有找到任何设备——检查 USB 连接与授权')}</div>
  }
  return (
    <div id="install-devices" className="flex flex-col gap-1">
      {devices.map((d) => {
        const selectable = d.state === 'device'
        const selected = selectable && serial === d.serial
        return (
          <button
            key={d.serial}
            type="button"
            data-install-device={d.serial}
            data-state={selected ? 'selected' : 'idle'}
            disabled={!selectable || busy}
            title={selectable ? undefined : stateReason(d.state, t)}
            onClick={() => selectable && onSelect(d.serial)}
            className={`flex items-center justify-between rounded-lg border px-2.5 py-2 text-left text-xs ${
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
      <div id="install-success" className="rounded-lg border border-border bg-muted/40 px-3 py-2 text-xs">
        {t('安装成功')}
      </div>
      {launch ? (
        launch.ok ? (
          <div id="install-launch-ok" className="rounded-lg border border-border bg-muted/40 px-3 py-2 text-xs">
            {t('已以 Debug 方式启动')}
            {launch.package ? <div className="mt-0.5 font-mono text-[11px] text-muted-foreground">{launch.package}/{launch.activity}</div> : null}
          </div>
        ) : (
          <div id="install-launch-failed" className="rounded-lg border border-warn-bd bg-warn-bg px-3 py-2 text-xs text-warn">
            {t('Debug 启动未成功')}：{launch.reason || t('未知原因')}
          </div>
        )
      ) : null}
      {prefsWarn ? <div className="text-[11px] text-muted-foreground">{prefsWarn}</div> : null}
    </div>
  )
}
