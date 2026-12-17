import { useEffect, useState } from 'react'
import {
  fetchAdbDevices,
  fetchInstallPrefs,
  postInstall,
  putInstallPrefs,
  type AdbDevice,
  type InstallOutcome,
} from '@/lib/api'
import type { I18nKey } from '@/i18n'

/**
 * 「安装到设备」的数据/状态层——**PC `InstallDialog` 与移动端 `InstallSheetM` 共用一份**。
 *
 * 与 `useDiag`/`DiagDrawer` 同一分工：两个外壳的视觉（ModalShell 对话框 vs 底部 sheet）
 * 完全不同，但"拉设备列表 → 读参数记忆 → 提交安装 → 写回参数记忆 → 呈现三种终局"这条
 * 业务逻辑只有一份，写两遍迟早分叉（CLAUDE.md §67）。
 *
 * ## 三个不变量（消费方渲染时依赖它们，别在展示层重新判断）
 * - `online.length !== 1` 时 `serial` 恒为 `null`（多台不预选、零台无从选）——
 *   "恰好一台在线才自动选中"是这里唯一发生自动选择的地方。
 * - `canConfirm` 已经把"设备没加载好/没有在线设备/没选设备/正忙/已出结果"全部并进去，
 *   消费方直接把它接到确认按钮的 `disabled` 上即可。
 * - `outcome` 非空时**不再理会** `err`——安装已经有结果了，前一次的请求错误不该继续显示
 *   （这条只在同一次打开里重试过才会踩到，写出来避免以后加"重试"时忘记清）。
 */
export interface InstallFlow {
  devState: 'loading' | 'ready' | 'error'
  devices: AdbDevice[]
  online: AdbDevice[]
  devErr: string | null
  serial: string | null
  reinstall: boolean
  allowDowngrade: boolean
  grantPermissions: boolean
  launchDebug: boolean
  busy: boolean
  err: string | null
  outcome: InstallOutcome | null
  prefsWarn: string | null
  canConfirm: boolean
  selectDevice: (serial: string) => void
  setReinstall: (v: boolean) => void
  setAllowDowngrade: (v: boolean) => void
  setGrantPermissions: (v: boolean) => void
  setLaunchDebug: (v: boolean) => void
  confirm: () => void
}

export function useInstallFlow(opts: {
  open: boolean
  jobId: string | null
  artifactIndex: number | null
  /** 来自 `useI18n()`，用于拼失败文案里的动作名（"列出设备"/"安装"）。 */
  t: (key: I18nKey) => string
}): InstallFlow {
  const { open, jobId, artifactIndex, t } = opts

  const [devState, setDevState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [devices, setDevices] = useState<AdbDevice[]>([])
  const [devErr, setDevErr] = useState<string | null>(null)
  const [serial, setSerial] = useState<string | null>(null)

  const [reinstall, setReinstall] = useState(true)
  const [allowDowngrade, setAllowDowngrade] = useState(false)
  const [grantPermissions, setGrantPermissions] = useState(true)
  const [launchDebug, setLaunchDebug] = useState(true)

  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const [outcome, setOutcome] = useState<InstallOutcome | null>(null)
  const [prefsWarn, setPrefsWarn] = useState<string | null>(null)

  useEffect(() => {
    if (!open) return
    let alive = true
    setOutcome(null)
    setErr(null)
    setPrefsWarn(null)
    setSerial(null)
    setDevState('loading')
    setDevices([])

    fetchAdbDevices()
      .then((r) => {
        if (!alive) return
        if (r.ok) {
          const list = (r.data.devices as AdbDevice[] | undefined) ?? []
          setDevices(list)
          setDevState('ready')
          const onlineNow = list.filter((d) => d.state === 'device')
          // 恰好一台在线才预选；多台必须让用户显式点一下（产品要求：误装到错误设备代价不小）。
          if (onlineNow.length === 1) setSerial(onlineNow[0].serial)
        } else {
          // 🔴 **不走 `writeFailureText`**：那个函数是为 forge 子进程 spawn 契约设计的
          // 二选一分支（有 `exitCode` ⇒ "命令跑起来了但自己拒绝"；没有 ⇒ 恒定一句
          // "请求没送到 daemon，或 daemon 在入口就拒了它"）。这个端点从设计上就不带
          // `exitCode`（它不是 spawn_forge 语义），走那个函数会**永远落进后一个分支**——
          // 即使 adb 已经给出了明确原因（架构不匹配/设备未授权/adb 未安装），界面上仍会
          // 在真实原因后面拼一句误导性的"请求没送到 daemon"，把用户带偏去怀疑网络/CSRF。
          // `r.error` 本身已经是 `readWriteResult`/`failureReasonFrom` 拼好的人话
          // （`RemoteHelpPanel.tsx`/`CleanupDialog.tsx` 等非 spawn 端点都是这么用的），
          // 这里只加一句"在做什么"的前缀，不需要再判一次 exitCode。
          setDevErr(`${t('列出设备失败')}：${r.error}`)
          setDevState('error')
        }
      })
      .catch((e: unknown) => {
        if (!alive) return
        setDevErr(String((e as Error)?.message ?? e))
        setDevState('error')
      })

    fetchInstallPrefs()
      .then((p) => {
        if (!alive) return
        setReinstall(p.reinstall)
        setAllowDowngrade(p.allowDowngrade)
        setGrantPermissions(p.grantPermissions)
        setLaunchDebug(p.launchDebug)
      })
      .catch(() => {
        /* 拿不到就用 hook 自带的默认值——不阻塞可用性，见头部注释「无论成功失败」那条。 */
      })

    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- t 不参与判据，跟其它数据 hook 同一取舍
  }, [open, jobId, artifactIndex])

  const online = devices.filter((d) => d.state === 'device')
  const canConfirm = !busy && !outcome && devState === 'ready' && online.length > 0 && !!serial

  const confirm = () => {
    if (busy || !serial || !jobId || artifactIndex == null) return
    setBusy(true)
    setErr(null)
    void (async () => {
      try {
        const r = await postInstall(jobId, artifactIndex, { serial, reinstall, allowDowngrade, grantPermissions, launchDebug })
        const device = devices.find((d) => d.serial === serial)
        const label = device ? (device.model ? `${device.model} (${device.serial})` : device.serial) : serial
        try {
          await putInstallPrefs({ reinstall, allowDowngrade, grantPermissions, launchDebug, lastDeviceLabel: label })
        } catch {
          setPrefsWarn(t('已安装，但保存这次的参数选择失败（下次要重新选）'))
        }
        if (r.ok) {
          setOutcome({ installed: Boolean(r.data.installed), launch: (r.data.launch as InstallOutcome['launch']) ?? null })
        } else {
          // 同上：`/install` 端点同样不带 `exitCode`，不能走 `writeFailureText`（理由见上面
          // devices 那处的注释）——`r.error` 已经是拼好的人话，直接用。
          setErr(`${t('安装失败')}：${r.error}`)
        }
      } catch (e) {
        setErr(`${t('安装失败')}：${String((e as Error)?.message ?? e)}`)
      } finally {
        setBusy(false)
      }
    })()
  }

  return {
    devState,
    devices,
    online,
    devErr,
    serial,
    reinstall,
    allowDowngrade,
    grantPermissions,
    launchDebug,
    busy,
    err,
    outcome,
    prefsWarn,
    canConfirm,
    selectDevice: setSerial,
    setReinstall,
    setAllowDowngrade,
    setGrantPermissions,
    setLaunchDebug,
    confirm,
  }
}
