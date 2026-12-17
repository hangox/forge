// manager/web/src/pages/settings.tsx —— 管理页运行时设置
//
// 负载感知调度与 Runner 告警阈值设置页（告警通知渠道、个人订阅与投递历史独立于 /webhooks）。
// 页面只负责调用管理 API；配置的持久化与进程内热投影由 manager 负责，保存后立即生效。

import { useState } from 'react'
import { Bell, Settings as SettingsIcon, TriangleAlert } from 'lucide-react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { Switch } from '@/components/ui/switch'
import { Input } from '@/components/ui/input'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'

export default function Settings() {
  const { locale, t } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()
  const [error, setError] = useState<string | null>(null)
  const [threshold, setThreshold] = useState('30')
  const [thresholdDirty, setThresholdDirty] = useState(false)
  const query = useQuery({
    queryKey: ['settings', 'load-aware-scheduling'],
    queryFn: api.loadAwareScheduling.get,
    retry: false,
  })
  const mutation = useMutation({
    mutationFn: (body: { enabled?: boolean; threshold?: number }) => api.loadAwareScheduling.set(body),
    onMutate: () => setError(null),
    onSuccess: (next) => {
      qc.setQueryData(['settings', 'load-aware-scheduling'], next)
      setThreshold(String(next.threshold))
      setThresholdDirty(false)
    },
    onError: (err) => {
      setError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const enabled = query.data?.enabled ?? false
  const disabled = !isAdmin || query.isLoading || query.isError || mutation.isPending
  const displayedThreshold = thresholdDirty || !query.data ? threshold : String(query.data.threshold)
  const parsedThreshold = Number(displayedThreshold)
  const thresholdValid = Number.isFinite(parsedThreshold) && parsedThreshold > 0

  return (
    <div className="space-y-6">
      <header>
        <p className="mb-1 text-sm text-zinc-500">
          <Localized zh="manager 运行时行为" en="Manager runtime behavior" />
        </p>
        <h1 className="text-2xl font-semibold tracking-tight">{t('settings')}</h1>
      </header>

      {query.isError && (
        <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          <span><Localized zh="加载设置失败：" en="Failed to load settings: " />{query.error instanceof Error ? query.error.message : String(query.error)}</span>
        </div>
      )}
      {error && <p className="text-sm text-red-600">✕ {error}</p>}

      <Card className="max-w-2xl">
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-base">
            <SettingsIcon className="size-4" aria-hidden="true" />
            <Localized zh="负载感知调度" en="Load-aware scheduling" />
          </CardTitle>
          <CardDescription>
            <Localized zh="开启后，后续调度决策可以使用 runner 负载信号；关闭后回退到现有调度路径。修改会立即写入 manager，不需要重启。" en="When enabled, future scheduling decisions can use runner load signals; when disabled, scheduling falls back to the existing path. Changes are written immediately and require no restart." />
          </CardDescription>
        </CardHeader>
        <CardContent>
          <label className="flex items-center justify-between gap-4 rounded-md border border-zinc-200 px-4 py-3">
            <span>
              <span className="block text-sm font-medium"><Localized zh="启用负载感知调度" en="Enable load-aware scheduling" /></span>
              <span className="mt-1 block text-xs text-zinc-500">
                <Localized zh="当前状态：" en="Current status: " />{query.isLoading ? t('loading') : query.isError ? t('errorLoading') : enabled ? (locale === 'en-US' ? 'Enabled' : '已开启') : (locale === 'en-US' ? 'Disabled' : '已关闭')}
              </span>
            </span>
            <Switch
              checked={enabled}
              disabled={disabled}
              aria-label={locale === 'en-US' ? 'Enable load-aware scheduling' : '启用负载感知调度'}
              onCheckedChange={(next) => mutation.mutate({ enabled: next })}
            />
          </label>
          <div className="mt-4 rounded-md border border-zinc-200 px-4 py-3">
            <label className="block text-sm font-medium" htmlFor="load-aware-threshold"><Localized zh="覆写门槛" en="Override threshold" /></label>
            <p className="mt-1 text-xs text-zinc-500"><Localized zh="等效差必须大于此正数才会覆写 baseline。" en="The equivalent difference must exceed this positive value to override the baseline." /></p>
            <div className="mt-2 flex max-w-sm items-center gap-2">
              <Input
                id="load-aware-threshold"
                type="number"
                min="0.000001"
                step="any"
                value={displayedThreshold}
                disabled={disabled}
                aria-invalid={!thresholdValid}
                onChange={(event) => {
                  setThresholdDirty(true)
                  setThreshold(event.target.value)
                }}
              />
              <Button
                type="button"
                variant="outline"
                disabled={disabled || !thresholdValid}
                onClick={() => mutation.mutate({ threshold: parsedThreshold })}
              >
                {locale === 'en-US' ? 'Save' : '保存'}
              </Button>
            </div>
            {!thresholdValid && <p className="mt-1 text-xs text-red-600"><Localized zh="请输入大于 0 的数字。" en="Enter a number greater than 0." /></p>}
          </div>
          {!isAdmin && <p className="mt-2 text-xs text-zinc-500"><Localized zh="readonly 会话只能查看，不能修改设置。" en="Readonly sessions can view settings but cannot change them." /></p>}
        </CardContent>
      </Card>

      <AlertSettingsCard isAdmin={isAdmin} />
    </div>
  )
}

function AlertSettingsCard({ isAdmin }: { isAdmin: boolean }) {
  const { locale, t } = useLocale()
  const qc = useQueryClient()
  const [error, setError] = useState<string | null>(null)
  const [savedTip, setSavedTip] = useState(false)

  const [offlineInput, setOfflineInput] = useState('60')
  const [tunnelInput, setTunnelInput] = useState('60')
  const [diskInput, setDiskInput] = useState('15')
  const [publicUrlInput, setPublicUrlInput] = useState('')
  const [dirty, setDirty] = useState(false)

  const query = useQuery({
    queryKey: ['settings', 'alerts'],
    queryFn: api.alertSettings.get,
    retry: false,
  })

  const mutation = useMutation({
    mutationFn: (body: {
      offlineThresholdSeconds: number
      tunnelThresholdSeconds: number
      diskRecoveryPct: number
      managerPublicUrl: string
    }) => api.alertSettings.set(body),
    onMutate: () => {
      setError(null)
      setSavedTip(false)
    },
    onSuccess: (next) => {
      qc.setQueryData(['settings', 'alerts'], next)
      setOfflineInput(String(next.offlineThresholdSeconds))
      setTunnelInput(String(next.tunnelThresholdSeconds))
      setDiskInput(String(next.diskRecoveryPct))
      setPublicUrlInput(next.managerPublicUrl)
      setDirty(false)
      setSavedTip(true)
    },
    onError: (err) => {
      setError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const displayedOffline = dirty || !query.data ? offlineInput : String(query.data.offlineThresholdSeconds)
  const displayedTunnel = dirty || !query.data ? tunnelInput : String(query.data.tunnelThresholdSeconds)
  const displayedDisk = dirty || !query.data ? diskInput : String(query.data.diskRecoveryPct)
  const displayedPublicUrl = dirty || !query.data ? publicUrlInput : query.data.managerPublicUrl

  const parsedOffline = Number(displayedOffline)
  const parsedTunnel = Number(displayedTunnel)
  const parsedDisk = Number(displayedDisk)

  const offlineValid = Number.isInteger(parsedOffline) && parsedOffline >= 30 && parsedOffline <= 3600
  const tunnelValid = Number.isInteger(parsedTunnel) && parsedTunnel >= 15 && parsedTunnel <= 3600
  const diskValid = Number.isFinite(parsedDisk) && parsedDisk > 10 && parsedDisk <= 90
  const allValid = offlineValid && tunnelValid && diskValid
  const disabled = !isAdmin || query.isLoading || query.isError || mutation.isPending

  const syncFromQueryIfClean = () => {
    if (!dirty && query.data) {
      setOfflineInput(String(query.data.offlineThresholdSeconds))
      setTunnelInput(String(query.data.tunnelThresholdSeconds))
      setDiskInput(String(query.data.diskRecoveryPct))
      setPublicUrlInput(query.data.managerPublicUrl)
    }
    setDirty(true)
    setSavedTip(false)
  }

  return (
    <Card className="max-w-2xl">
      <CardHeader>
        <CardTitle className="flex items-center gap-2 text-base">
          <Bell className="size-4" aria-hidden="true" />
          <Localized zh="Runner 告警阈值与链接" en="Runner Alert Thresholds & Links" />
        </CardTitle>
        <CardDescription>
          <Localized
            zh="配置后台巡检离线/隧道断连阈值、磁盘恢复滞回线以及告警消息中附带的外部管理页地址，保存后立即热生效。"
            en="Configure offline/tunnel thresholds, disk recovery hysteresis, and optional public manager URL for alert links. Changes take effect immediately."
          />
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {query.isLoading && <p className="text-xs text-zinc-400">{t('loading')}</p>}
        {query.isError && (
          <p className="text-xs text-red-600">
            <Localized zh="加载告警设置失败" en="Failed to load alert settings" />
          </p>
        )}

        <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
          <div className="space-y-1.5">
            <label className="block text-sm font-medium" htmlFor="alert-offline-sec">
              <Localized zh="离线判定（秒）" en="Offline threshold (s)" />
            </label>
            <Input
              id="alert-offline-sec"
              type="number"
              min={30}
              max={3600}
              value={displayedOffline}
              disabled={disabled}
              aria-invalid={!offlineValid}
              onChange={(e) => {
                syncFromQueryIfClean()
                setOfflineInput(e.target.value)
              }}
            />
            <p className="text-[11px] text-zinc-500">30 ~ 3600</p>
          </div>

          <div className="space-y-1.5">
            <label className="block text-sm font-medium" htmlFor="alert-tunnel-sec">
              <Localized zh="隧道断连（秒）" en="Tunnel threshold (s)" />
            </label>
            <Input
              id="alert-tunnel-sec"
              type="number"
              min={15}
              max={3600}
              value={displayedTunnel}
              disabled={disabled}
              aria-invalid={!tunnelValid}
              onChange={(e) => {
                syncFromQueryIfClean()
                setTunnelInput(e.target.value)
              }}
            />
            <p className="text-[11px] text-zinc-500">15 ~ 3600</p>
          </div>

          <div className="space-y-1.5">
            <label className="block text-sm font-medium" htmlFor="alert-disk-recovery">
              <Localized zh="磁盘恢复线（%）" en="Disk recovery (%)" />
            </label>
            <Input
              id="alert-disk-recovery"
              type="number"
              min={10.1}
              max={90}
              step="0.5"
              value={displayedDisk}
              disabled={disabled}
              aria-invalid={!diskValid}
              onChange={(e) => {
                syncFromQueryIfClean()
                setDiskInput(e.target.value)
              }}
            />
            <p className="text-[11px] text-zinc-500">&gt; 10% ~ 90%</p>
          </div>
        </div>

        <div className="space-y-1.5">
          <label className="block text-sm font-medium" htmlFor="alert-public-url">
            <Localized zh="管理页外部地址（可选）" en="Public Manager URL (optional)" />
          </label>
          <Input
            id="alert-public-url"
            type="url"
            value={displayedPublicUrl}
            disabled={disabled}
            placeholder="https://forge.internal"
            onChange={(e) => {
              syncFromQueryIfClean()
              setPublicUrlInput(e.target.value)
            }}
          />
          <p className="text-xs text-zinc-500">
            <Localized
              zh="非空时，Webhook 告警消息会自动附带对应 Runner 详情直达链接。"
              en="When set, alert messages include a direct link to the runner detail page."
            />
          </p>
        </div>

        {error && <p className="text-xs text-red-600">✕ {error}</p>}
        {savedTip && (
          <p className="text-xs text-emerald-700">
            ✓ <Localized zh="告警设置已保存并立即生效" en="Alert settings saved and active" />
          </p>
        )}

        <div className="flex items-center justify-between gap-4">
          {!isAdmin ? (
            <p className="text-xs text-zinc-500">
              <Localized zh="readonly 会话只能查看，不能修改设置。" en="Readonly sessions can view settings but cannot change them." />
            </p>
          ) : (
            <span />
          )}
          <Button
            type="button"
            variant="outline"
            disabled={disabled || !allValid}
            onClick={() =>
              mutation.mutate({
                offlineThresholdSeconds: parsedOffline,
                tunnelThresholdSeconds: parsedTunnel,
                diskRecoveryPct: parsedDisk,
                managerPublicUrl: displayedPublicUrl,
              })
            }
          >
            {mutation.isPending ? <Localized zh="保存中…" en="Saving…" /> : t('save')}
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}
